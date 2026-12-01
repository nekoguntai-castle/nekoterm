//! The tab strip's window side: the right-click menu of a tab (Move left, Move right, Close
//! tab), the hooks the strip uses for dragging a tab (`ui/tab_drag.rs`), and the move itself.

use super::*;
use crate::ui::dock::Docked;
use crate::ui::menu::{ContextMenu, MenuEvent, MenuItem};
use crate::ui::tab_drag::{self, DropTarget, TabHooks};
use crate::ui::tab_number;
use crate::ui::tiles::Dir;
use gpui::Point;

/// The open shell-picker menu (`tab-new-menu` or right-click on `+`): holds the profile
/// snapshot it was built from so an async refresh cannot shift indices underneath a click.
pub(super) struct ShellMenu {
    plan: crate::shell_picker::ShellMenuPlan,
    menu: Entity<ContextMenu>,
    _sub: Subscription,
}

impl ShellMenu {
    pub(super) fn element(&self) -> Entity<ContextMenu> {
        self.menu.clone()
    }
}

/// How long discovered shells stay fresh before re-probing in the background on menu open.
const SHELL_REFRESH_TTL: std::time::Duration = std::time::Duration::from_secs(30);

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

/// What a dragged tab is currently hovering over: either a strip insertion slot or a terminal-area
/// dock zone, never both at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TabDragHover {
    Strip {
        tab_id: u64,
        slot: usize,
    },
    Dock {
        tab_id: u64,
        pane: PaneId,
        dir: Dir,
        allowed: bool,
    },
}

/// The strip slot hovered by `id`, or `None` if nothing or a different tab/zone is hovered.
fn strip_drop_slot(hover: Option<TabDragHover>, id: u64) -> Option<usize> {
    match hover {
        Some(TabDragHover::Strip { tab_id, slot }) if tab_id == id => Some(slot),
        _ => None,
    }
}

/// The dock zone hovered by `id`, or `None` if nothing or a different tab/zone is hovered.
fn dock_drop_target(hover: Option<TabDragHover>, id: u64) -> Option<(PaneId, Dir)> {
    match hover {
        Some(TabDragHover::Dock {
            tab_id, pane, dir, ..
        }) if tab_id == id => Some((pane, dir)),
        _ => None,
    }
}

/// The menu's entries for the tab at `idx` of `len`: a move that has nowhere to go is disabled.
fn menu_items(idx: usize, len: usize, keymap: &Keymap) -> Vec<MenuItem> {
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
    vec![
        left,
        right,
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
            self.tab_drag_hover = None;
        }
        let indicator = match self.tab_drag_hover {
            Some(TabDragHover::Strip { tab_id, slot }) => {
                let from = self.ws.tab_index_by_id(tab_id);
                from.and_then(|from| tab_drag::drop_move(from, slot, self.ws.tabs.len()))
                    .map(|_| slot)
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
            indicator,
            dock,
            content,
            numbers: tab_number::enabled(&self.settings),
            on_hover: Rc::new(move |id, target, window, cx| {
                a.update(cx, |r, cx| {
                    let next = match target {
                        Some(DropTarget::Slot(slot)) => {
                            Some(TabDragHover::Strip { tab_id: id, slot })
                        }
                        Some(DropTarget::Dock { pane, dir }) => {
                            let allowed = r.dock_allowed(id, pane, dir, window, cx);
                            Some(TabDragHover::Dock {
                                tab_id: id,
                                pane,
                                dir,
                                allowed,
                            })
                        }
                        None => None,
                    };
                    if r.tab_drag_hover != next {
                        r.tab_drag_hover = next;
                        cx.notify();
                    }
                })
            }),
            on_strip_drop: Rc::new(move |id, window, cx| {
                b_strip.update(cx, |r, cx| r.drop_on_strip(id, window, cx))
            }),
            on_dock_drop: Rc::new(move |id, window, cx| {
                b_dock.update(cx, |r, cx| r.drop_on_dock(id, window, cx))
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
                e.update(cx, |r, cx| r.open_shell_menu(at, window, cx))
            }),
            new_tip: crate::discover::action_tip(&self.keymap, "New tab", &Action::NewTab),
            close_tip: crate::discover::action_tip(&self.keymap, "Close tab", &Action::CloseTab),
        }
    }

    /// A dragged tab was released over the strip: move it only if the active hover is a strip slot
    /// for this tab.
    fn drop_on_strip(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(slot) = strip_drop_slot(self.tab_drag_hover.take(), id) else {
            cx.notify();
            return;
        };
        if let Some(from) = self.ws.tab_index_by_id(id)
            && let Some(to) = tab_drag::drop_move(from, slot, self.ws.tabs.len())
        {
            self.move_tab_to(from, to, window, cx);
        }
        cx.notify();
    }

    /// A dragged tab was released over the terminal dock area: dock it only if the active hover is
    /// a dock target for this tab.
    fn drop_on_dock(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some((pane, dir)) = dock_drop_target(self.tab_drag_hover.take(), id) else {
            cx.notify();
            return;
        };
        self.dock_tab_onto(id, pane, dir, window, cx);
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
                self.sync_pane_visibility(cx);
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
        let items = menu_items(idx, self.ws.tabs.len(), &self.keymap);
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
                this.tab_menu_chosen(id, open.tab_id, window, cx);
            }
            cx.notify();
        });
        self.active_menu = Some(ActiveMenu::Tab(TabMenu {
            tab_id,
            menu,
            _sub: sub,
        }));
        self.sync_focus(window, cx);
        cx.notify();
    }

    /// Close the menu without an answer when what it was for is gone: the window lost focus, a
    /// dialog or the palette opened, or its tab closed.
    pub(super) fn check_tab_menu(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(ActiveMenu::Tab(open)) = &self.active_menu else {
            return;
        };
        let stale = !window.is_window_active()
            || self.palette_view.is_some()
            || !self.modals.is_empty()
            || self.ws.tab_index_by_id(open.tab_id).is_none();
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
        if let Some(ActiveMenu::Shell(sm)) = &mut self.active_menu {
            let qc_tip = self.keymap.label(&Action::QuickConnect);
            let new_plan = crate::shell_picker::build_menu(&profiles, qc_tip.as_deref());
            if sm.plan != new_plan {
                let items = new_plan.items.clone();
                sm.plan = new_plan;
                sm.menu.update(cx, |m, cx| m.set_items(items, cx));
            }
        }
        cx.notify();
    }

    /// Open the new-tab shell picker menu at `at`, never blocking the UI thread.
    /// If the menu is already open (or was just dismissed by clicking the `▾` toggle), closes it
    /// instead of re-opening.
    pub(super) fn open_shell_menu(
        &mut self,
        at: Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(self.active_menu, Some(ActiveMenu::Shell(_))) {
            self.active_menu = None;
            self.intent = Some(Intent::ActivePane);
            self.sync_focus(window, cx);
            cx.notify();
            return;
        }
        if let Some((when, pos)) = self.shell_menu_dismissed.take()
            && when.elapsed() < std::time::Duration::from_millis(500)
            && (pos.x - at.x).abs() <= px(24.0)
            && (pos.y - at.y).abs() <= px(32.0)
        {
            return;
        }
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
        let qc_tip = self.keymap.label(&Action::QuickConnect);
        let plan = crate::shell_picker::build_menu(profiles, qc_tip.as_deref());
        let menu = cx.new(|cx| ContextMenu::new(plan.items.clone(), at, self.palette, cx));
        let sub = cx.subscribe_in(&menu, window, move |this, m, ev: &MenuEvent, window, cx| {
            let open = match this.active_menu.take() {
                Some(ActiveMenu::Shell(open)) => Some(open),
                other => {
                    this.active_menu = other;
                    None
                }
            };
            let back = match ev {
                MenuEvent::Chosen(_) => true,
                MenuEvent::Dismissed => {
                    if let Some(pos) = m.read(cx).dismissed_outside_at() {
                        this.shell_menu_dismissed = Some((std::time::Instant::now(), pos));
                    }
                    crate::ui::focus::restore_after_dismiss(window.focused(cx), m.focus_handle(cx))
                }
            };
            if back {
                this.intent = Some(Intent::ActivePane);
            }
            this.sync_focus(window, cx);
            if let (MenuEvent::Chosen(id), Some(open)) = (ev, open) {
                this.shell_menu_chosen(id, &open.plan, window, cx);
            }
            cx.notify();
        });
        self.active_menu = Some(ActiveMenu::Shell(ShellMenu {
            plan,
            menu,
            _sub: sub,
        }));
        self.sync_focus(window, cx);
        cx.notify();
    }

    pub(super) fn check_shell_menu(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !matches!(self.active_menu, Some(ActiveMenu::Shell(_))) {
            return;
        }
        let stale =
            !window.is_window_active() || self.palette_view.is_some() || !self.modals.is_empty();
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

    fn shell_menu_chosen(
        &mut self,
        id: &str,
        plan: &crate::shell_picker::ShellMenuPlan,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if id == crate::shell_picker::QUICK_CONNECT_ID {
            self.open_quick_connect(None, window, cx);
            return;
        }
        if let Some(profile) = crate::shell_picker::chosen_profile(plan, id) {
            self.new_local_tab_with_profile(profile, window, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_move_with_nowhere_to_go_is_disabled() {
        let km = Keymap::from_overrides(&std::collections::BTreeMap::new());
        let on = |v: &[MenuItem]| v.iter().map(|i| i.enabled).collect::<Vec<_>>();
        assert_eq!(on(&menu_items(0, 3, &km)), [false, true, true, true]);
        assert_eq!(on(&menu_items(1, 3, &km)), [true, true, true, true]);
        assert_eq!(on(&menu_items(2, 3, &km)), [true, false, true, true]);
        assert_eq!(on(&menu_items(0, 1, &km)), [false, false, true, true]);
    }

    #[test]
    fn the_menu_offers_rename_before_close() {
        let km = Keymap::from_overrides(&std::collections::BTreeMap::new());
        let ids: Vec<String> = menu_items(0, 1, &km).into_iter().map(|i| i.id).collect();
        assert_eq!(ids, ["move_left", "move_right", "rename", "close"]);
    }

    #[test]
    fn drop_helpers_enforce_zone_and_tab_id() {
        let pane = PaneId::alloc();
        let strip = Some(TabDragHover::Strip { tab_id: 7, slot: 2 });
        let dock = Some(TabDragHover::Dock {
            tab_id: 7,
            pane,
            dir: Dir::Right,
            allowed: true,
        });
        assert_eq!(strip_drop_slot(strip, 7), Some(2));
        assert_eq!(strip_drop_slot(strip, 8), None);
        assert_eq!(strip_drop_slot(dock, 7), None);
        assert_eq!(strip_drop_slot(None, 7), None);

        assert_eq!(dock_drop_target(dock, 7), Some((pane, Dir::Right)));
        assert_eq!(dock_drop_target(dock, 8), None);
        assert_eq!(dock_drop_target(strip, 7), None);
        assert_eq!(dock_drop_target(None, 7), None);
    }

    #[test]
    fn move_items_use_custom_keybindings_and_omit_when_unbound() {
        let mut overrides = std::collections::BTreeMap::new();
        overrides.insert("move_tab_left".to_string(), "ctrl-alt-h".to_string());
        overrides.insert("move_tab_right".to_string(), "ctrl-alt-l".to_string());
        let custom = Keymap::from_overrides(&overrides);
        let items = menu_items(1, 3, &custom);
        assert_eq!(items[0].shortcut.as_deref(), Some("Ctrl+Alt+H"));
        assert_eq!(items[1].shortcut.as_deref(), Some("Ctrl+Alt+L"));

        let mut unbound_map = std::collections::BTreeMap::new();
        unbound_map.insert("move_tab_left".to_string(), String::new());
        unbound_map.insert("move_tab_right".to_string(), String::new());
        let unbound = Keymap::from_overrides(&unbound_map);
        let items = menu_items(1, 3, &unbound);
        assert_eq!(items[0].shortcut, None);
        assert_eq!(items[1].shortcut, None);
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
        assert!(vcx.read(crate::ui::focus::terminal_accepts_click));

        // Open shell_menu via Action::NewTabWithShell.
        root.update_in(vcx, |r, window, cx| {
            r.run_action(Action::NewTabWithShell, window, cx);
        });
        assert!(root.read_with(vcx, |r, _| matches!(
            r.active_menu,
            Some(ActiveMenu::Shell(_))
        )));
        assert!(
            !vcx.read(crate::ui::focus::terminal_accepts_click),
            "terminal_accepts_click must be false while shell_menu is open"
        );

        // Render so ContextMenu takes focus, then dismiss with Escape.
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();

        assert!(root.read_with(vcx, |r, _| r.active_menu.is_none()));
        assert!(
            vcx.read(crate::ui::focus::terminal_accepts_click),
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
            r.open_shell_menu(gpui::point(gpui::px(200.0), gpui::px(30.0)), window, cx);
        });
        let initial_len = root.read_with(vcx, |r, _| match &r.active_menu {
            Some(ActiveMenu::Shell(sm)) => sm.plan.profiles.len(),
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
            Some(ActiveMenu::Shell(sm)) => sm.plan.profiles.iter().map(|p| p.id.clone()).collect(),
            _ => panic!("expected shell menu still open"),
        });
        assert_eq!(ids, vec!["shell", "unix:/opt/fish"]);
    }

    #[gpui::test]
    fn clicking_chevron_while_shell_menu_is_open_closes_instead_of_reopening(
        cx: &mut TestAppContext,
    ) {
        let (root, vcx): (_, &mut VisualTestContext) = cx.add_window_view(Root::new_for_test);
        vcx.update(|w, _| w.activate_window());
        vcx.simulate_resize(size(gpui::px(800.0), gpui::px(600.0)));
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();

        let chev = vcx
            .debug_bounds("tab-new-menu")
            .expect("tab-new-menu rendered");

        // First click opens shell_menu.
        vcx.simulate_mouse_move(chev.center(), None, gpui::Modifiers::default());
        vcx.simulate_mouse_down(
            chev.center(),
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        vcx.simulate_mouse_up(
            chev.center(),
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();
        assert!(root.read_with(vcx, |r, _| matches!(
            r.active_menu,
            Some(ActiveMenu::Shell(_))
        )));

        // Second click on chevron toggles it closed rather than reopening.
        vcx.simulate_mouse_down(
            chev.center(),
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        vcx.simulate_mouse_up(
            chev.center(),
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        vcx.run_until_parked();
        assert!(root.read_with(vcx, |r, _| r.active_menu.is_none()));

        // Third click on chevron re-opens it.
        vcx.simulate_mouse_down(
            chev.center(),
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        vcx.simulate_mouse_up(
            chev.center(),
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        vcx.run_until_parked();
        assert!(root.read_with(vcx, |r, _| matches!(
            r.active_menu,
            Some(ActiveMenu::Shell(_))
        )));
    }
}
