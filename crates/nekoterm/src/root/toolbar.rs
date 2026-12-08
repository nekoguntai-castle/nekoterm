//! Global toolbar runtime integration: live state collection, dropdown & right-click menus,
//! interactive customize mode lifecycle, external-action trust checks, and `Action::SendText`
//! delivery.

use super::*;
use crate::edit_merge::{Pick, merge_toolbar};
use crate::quick_review;
use crate::quick_run::{self, Decision, Facts, FinishFacts, Gate, Outcome};
use crate::streams::logging::LogStatus;
use crate::streams::plan::StreamKind;
use crate::toolbar_editor::{ToolbarEditor, ToolbarEditorEvent};
use crate::ui::menu::{ContextMenu, MenuEvent, MenuItem};
use crate::ui::toolbar::{
    TOOLBAR_HEIGHT, ToolbarHooks, ToolbarLiveState, ToolbarLogState, build_dropdown_menu,
    render_toolbar,
};
use nekoterm_store::quick_commands::{content_fingerprint, has_line_break};
use nekoterm_store::toolbar::{
    self, ToolbarConfig, ToolbarItemKind, ToolbarLabelMode, ToolbarPosition, ToolbarWidgetKind,
};
use std::collections::{HashMap, HashSet};

/// One toolbar write waiting for its turn (see `Root::commit_toolbar`).
#[derive(Clone)]
pub(super) struct ToolbarCommit {
    opened: ToolbarConfig,
    mine: ToolbarConfig,
    trust_records: Vec<String>,
    pick: Pick,
    /// The customize editor this is the Done of.
    editor: Option<gpui::EntityId>,
}

/// How a toolbar write ended (see `Root::commit_toolbar`).
enum ToolbarSave {
    /// Written (the store's settings event brings it to every window).
    Saved,
    /// Fields changed on both sides; nothing written.
    Ask(Vec<String>),
    /// The merged toolbar is not valid; nothing written.
    Invalid(String),
}

fn load_toolbar_picker_lists(store: &Store) -> (Vec<(String, String)>, Vec<(String, String)>) {
    let bms = store
        .list_bookmarks()
        .map(|v| {
            v.into_iter()
                .map(|b| (b.id, crate::ui::display::display_text(&b.title, 60)))
                .collect()
        })
        .unwrap_or_default();
    let qcs = store
        .list_quick_commands()
        .map(|v| {
            v.into_iter()
                .map(|q| (q.id, crate::ui::display::display_text(&q.name, 60)))
                .collect()
        })
        .unwrap_or_default();
    (bms, qcs)
}

/// Resolve the effective toolbar height from visibility and the last measured height.
pub(crate) fn resolved_toolbar_height(visible: bool, measured: Option<f32>) -> f32 {
    if !visible {
        0.0
    } else {
        measured
            .filter(|h| h.is_finite() && *h > 0.0)
            .unwrap_or(TOOLBAR_HEIGHT)
    }
}

impl Root {
    pub(super) fn toolbar_config(&self) -> ToolbarConfig {
        toolbar::load_from_settings(&self.settings)
    }

    pub(super) fn toolbar_visible(&self) -> bool {
        self.toolbar_editor.is_some() || self.toolbar_config().position == ToolbarPosition::Top
    }

    pub(super) fn toolbar_height(&self) -> f32 {
        resolved_toolbar_height(self.toolbar_visible(), self.measured_toolbar_height.get())
    }

    /// Refresh the sets of existing bookmark and quick-command IDs used to mark missing targets
    /// as unavailable without touching the store on the UI thread, and refresh any open
    /// [`ToolbarEditor`] pickers.
    pub(super) fn refresh_toolbar_refs(&mut self, cx: &mut Context<Self>) {
        let Some(svc) = app::services(cx) else {
            return;
        };
        app::bg(
            cx,
            move || load_toolbar_picker_lists(svc.store()),
            |root, (bm_list, qc_list), cx| {
                let bms: HashSet<String> = bm_list.iter().map(|(id, _)| id.clone()).collect();
                let qcs: HashSet<String> = qc_list.iter().map(|(id, _)| id.clone()).collect();
                if root.known_bookmarks != bms || root.known_quick_commands != qcs {
                    root.known_bookmarks = bms;
                    root.known_quick_commands = qcs;
                    cx.notify();
                }
                if let Some((ed, _)) = &root.toolbar_editor {
                    ed.update(cx, |ed, cx| ed.refresh_targets(bm_list, qc_list, cx));
                }
            },
        );
    }

    pub(super) fn toolbar_live_state(&self, cx: &gpui::App) -> ToolbarLiveState {
        let broadcast_scope = self.effective_broadcast(cx).scope();
        let broadcast_panes = if self.effective_broadcast(cx).is_on() {
            self.broadcast_targets(cx).len()
        } else {
            0
        };
        let (session_label, session_connected) = match self.ws.active_pane() {
            Some((_, p)) => match &p.view {
                Pane::Local(_) => (Some("Local".into()), p.view.is_live(cx)),
                Pane::Ssh(v) => {
                    let r = v.read(cx);
                    let lbl = if r.is_files_pane() { "Files" } else { "SSH" };
                    (Some(lbl.into()), r.is_files_pane() || p.view.is_live(cx))
                }
                Pane::Stream(v) => {
                    let lbl = match v.read(cx).kind() {
                        StreamKind::Serial => "Serial",
                        StreamKind::Telnet => "Telnet",
                    };
                    (Some(lbl.into()), p.view.is_live(cx))
                }
                Pane::RemoteDesktop(v) => {
                    (Some(v.read(cx).protocol_label().into()), p.view.is_live(cx))
                }
                Pane::Notice(_) => (Some("Notice".into()), false),
            },
            None => (None, false),
        };
        let log_status = self
            .ws
            .active_pane()
            .and_then(|(_, p)| p.view.terminal(cx))
            .map(|t| match t.read(cx).log_status() {
                LogStatus::Off => ToolbarLogState::Off,
                LogStatus::Logging(_) => ToolbarLogState::Logging,
                LogStatus::Failed(_, why) => ToolbarLogState::Failed(why),
            })
            .unwrap_or(ToolbarLogState::Off);
        let log_stopped = self.ws.active_pane().is_some_and(|(_, p)| {
            p.view.terminal(cx).is_some() && p.log.excluded(&self.settings.session_log)
        });
        let has_active_terminal = self
            .ws
            .active_pane()
            .is_some_and(|(_, p)| p.view.at_terminal(cx));

        ToolbarLiveState {
            broadcast_scope,
            broadcast_panes,
            session_label,
            session_connected,
            log_status,
            log_stopped,
            has_active_terminal,
            known_bookmarks: self.known_bookmarks.clone(),
            known_quick_commands: self.known_quick_commands.clone(),
        }
    }

    fn attach_toolbar_height_measure(
        &self,
        bar: gpui::Stateful<gpui::Div>,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let measured = self.measured_toolbar_height.clone();
        let measure_this = cx.entity();
        let measure = gpui::canvas(
            move |bounds, window, cx| {
                let h = f32::from(bounds.size.height);
                if h > 0.0 && measured.get().is_none_or(|prev| (prev - h).abs() > 0.25) {
                    measured.set(Some(h));
                    let this = measure_this.clone();
                    window.defer(cx, move |window, cx| {
                        this.update(cx, |r, cx| {
                            r.apply_sizes(window, cx);
                            cx.notify();
                        });
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        // Wrap in a borderless container so `.size_full()` measures the toolbar's full border-box
        // height (34.0 px in normal mode, not 33.0 px minus `.border_b_1()`).
        div()
            .relative()
            .w_full()
            .flex_none()
            .child(bar)
            .child(measure)
    }

    pub(super) fn render_global_toolbar(
        &self,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        if let Some((ed, _)) = &self.toolbar_editor {
            let ed_ref = ed.read(cx);
            let cfg = ed_ref.config().clone();
            let live = self.toolbar_live_state(cx);
            let hooks = ToolbarHooks {
                on_action: Rc::new(|_, _, _, _| {}),
                on_widget_click: Rc::new(|_, _, _| {}),
                on_open_menu: Rc::new(|_, _, _, _| {}),
                on_context_menu: Rc::new(|_, _, _| {}),
                edit: Some(ed_ref.edit_hooks(ed.clone(), cx)),
            };
            let bar = render_toolbar(&cfg, &live, &self.keymap, p, &hooks);
            return Some(self.attach_toolbar_height_measure(bar, cx));
        }

        let cfg = self.toolbar_config();
        if cfg.position != ToolbarPosition::Top {
            self.measured_toolbar_height.set(None);
            return None;
        }
        let live = self.toolbar_live_state(cx);
        let this = cx.entity();
        let this_act = this.clone();
        let this_widget = this.clone();
        let this_menu = this.clone();
        let this_ctx = this;
        let hooks = ToolbarHooks {
            on_action: Rc::new(move |_id, action, window, cx| {
                this_act.update(cx, |r, cx| r.run_toolbar_action(action, window, cx));
            }),
            on_widget_click: Rc::new(move |kind, window, cx| {
                this_widget.update(cx, |r, cx| r.run_toolbar_widget(kind, window, cx));
            }),
            on_open_menu: Rc::new(move |menu_id, pos, window, cx| {
                this_menu.update(cx, |r, cx| r.open_toolbar_menu(&menu_id, pos, window, cx));
            }),
            on_context_menu: Rc::new(move |pos, window, cx| {
                this_ctx.update(cx, |r, cx| r.open_toolbar_context_menu(pos, window, cx));
            }),
            edit: None,
        };
        let bar = render_toolbar(&cfg, &live, &self.keymap, p, &hooks);
        Some(self.attach_toolbar_height_measure(bar, cx))
    }

    /// A one-step change to the toolbar (a menu choice): merged into what is stored (so a toolbar
    /// another window changed meanwhile keeps those changes) and written. Nothing is shown before
    /// the write commits: the toolbar every window shows is the stored one, and the store's
    /// settings event brings the new one to every window, this one included (the settings
    /// reload, `Root::apply_settings`). A write that fails changes nothing shown and says so.
    pub(super) fn update_toolbar_config(
        &mut self,
        cfg: ToolbarConfig,
        trust_records: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let opened = self.toolbar_config();
        self.commit_toolbar(opened, cfg, trust_records, Pick::Mine, None, window, cx);
    }

    /// Ask for `mine` (a change from `opened`) to be laid over the toolbar stored now, inside the
    /// settings write. Commits run one at a time in the order they were asked (`Serial`), so a
    /// quick second change can never be overtaken by the first one's write, and only the last
    /// result is shown. With `Pick::Ask`, a field changed on both sides writes nothing and the
    /// user is asked. `editor` is the customize editor this is the Done of: it stays open until
    /// the save is settled, and only that editor is closed by the result.
    #[allow(clippy::too_many_arguments)]
    fn commit_toolbar(
        &mut self,
        opened: ToolbarConfig,
        mine: ToolbarConfig,
        trust_records: Vec<String>,
        pick: Pick,
        editor: Option<gpui::EntityId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(id) = editor {
            // A second Done, or an answer for an editor that is gone, does nothing.
            if self.toolbar_saving == Some(id) || !self.is_toolbar_editor(id) {
                return;
            }
            self.toolbar_saving = Some(id);
        }
        let job = ToolbarCommit {
            opened,
            mine,
            trust_records,
            pick,
            editor,
        };
        if let Some(job) = self.toolbar_commits.push(job) {
            self.run_toolbar_commit(job, window, cx);
        }
    }

    fn is_toolbar_editor(&self, id: gpui::EntityId) -> bool {
        self.toolbar_editor
            .as_ref()
            .is_some_and(|(e, _)| e.entity_id() == id)
    }

    fn run_toolbar_commit(
        &mut self,
        job: ToolbarCommit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(svc) = app::services(cx) else {
            // No store (the error screen): nothing is written, so nothing changes.
            let why = "the settings store is not open".to_string();
            self.toolbar_commit_done(job, Ok(ToolbarSave::Invalid(why)), window, cx);
            return;
        };
        let (o, m, recs, pick) = (
            job.opened.clone(),
            job.mine.clone(),
            job.trust_records.clone(),
            job.pick,
        );
        app::bg_in(
            window,
            cx,
            move || {
                let mut out = ToolbarSave::Saved;
                let r = svc.store().update_settings(|st| {
                    let stored = toolbar::load_from_settings(st);
                    let merged = merge_toolbar(&o, &m, &stored, pick);
                    if pick == Pick::Ask && !merged.conflicts.is_empty() {
                        out = ToolbarSave::Ask(merged.conflicts);
                        return;
                    }
                    if let Err(why) = toolbar::validate_config(&merged.value) {
                        out = ToolbarSave::Invalid(why);
                        return;
                    }
                    toolbar::save_to_settings(st, &merged.value);
                    binding_trust::apply(st, &recs);
                    out = ToolbarSave::Saved;
                });
                r.map(|_| out)
            },
            move |root, r, window, cx| root.toolbar_commit_done(job, r, window, cx),
        );
    }

    fn toolbar_commit_done(
        &mut self,
        job: ToolbarCommit,
        r: Result<ToolbarSave, nekoterm_store::Error>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor_here = job.editor.is_some_and(|id| self.is_toolbar_editor(id));
        if job.editor.is_some() && self.toolbar_saving == job.editor {
            self.toolbar_saving = None;
        }
        match r {
            Ok(ToolbarSave::Saved) => {
                // The stored toolbar reaches every window through the settings reload.
                if editor_here {
                    self.toolbar_editor = None;
                    self.measured.set(None);
                    self.apply_sizes(window, cx);
                    cx.notify();
                }
            }
            Ok(ToolbarSave::Ask(fields)) => {
                if editor_here {
                    self.ask_toolbar_conflict(fields, job, window, cx);
                }
            }
            Ok(ToolbarSave::Invalid(why)) => {
                self.toast(
                    ToastLevel::Error,
                    format!("The toolbar could not be saved: {why}."),
                    cx,
                );
            }
            Err(e) => {
                self.toast(
                    ToastLevel::Error,
                    format!(
                        "Could not save toolbar settings: {}",
                        app::describe_store_error(&e)
                    ),
                    cx,
                );
            }
        }
        self.sync_focus(window, cx);
        if let Some(next) = self.toolbar_commits.finish() {
            self.run_toolbar_commit(next, window, cx);
        }
    }

    /// The toolbar was changed elsewhere (another window, a sync) in something this editor also
    /// changed. The editor stays open; the question says which parts, and the choice saves.
    fn ask_toolbar_conflict(
        &mut self,
        fields: Vec<String>,
        job: ToolbarCommit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let list = fields
            .iter()
            .map(|f| crate::ui::display::display_text(f, 60))
            .collect::<Vec<_>>()
            .join(", ");
        let this = cx.entity();
        let alt_this = this.clone();
        let alt_job = job.clone();
        let spec = app::ConfirmSpec {
            title: "Toolbar changed elsewhere".into(),
            message: format!(
                "The toolbar was changed somewhere else while you were customizing it: {list}. \
                 Keep your changes to these, or take the ones stored now? Everything else you \
                 did not change stays as it is stored."
            ),
            confirm_label: "Keep mine".into(),
            danger: false,
            starts_on_confirm: false,
            unattended: false,
            quiet_period: false,
            alt: Some(app::ConfirmAlt {
                label: "Use the stored ones".into(),
                then: Rc::new(move |window, cx| {
                    let j = alt_job.clone();
                    alt_this.update(cx, |root, cx| {
                        root.commit_toolbar(
                            j.opened,
                            j.mine,
                            j.trust_records,
                            Pick::Stored,
                            j.editor,
                            window,
                            cx,
                        )
                    });
                }),
            }),
            details: Vec::new(),
            require_phrase: None,
            then: Rc::new(move |window, cx| {
                let j = job.clone();
                this.update(cx, |root, cx| {
                    root.commit_toolbar(
                        j.opened,
                        j.mine,
                        j.trust_records,
                        Pick::Mine,
                        j.editor,
                        window,
                        cx,
                    )
                });
            }),
        };
        self.open_dialog(DialogKind::Confirm(spec), window, cx);
    }

    pub(super) fn toggle_toolbar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut cfg = self.toolbar_config();
        cfg.position = match cfg.position {
            ToolbarPosition::Hidden => ToolbarPosition::Top,
            ToolbarPosition::Top => ToolbarPosition::Hidden,
        };
        self.update_toolbar_config(cfg, Vec::new(), window, cx);
    }

    pub(super) fn open_toolbar_editor(
        &mut self,
        initial: Option<ToolbarConfig>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.toolbar_editor.is_some() {
            self.sync_focus(window, cx);
            return;
        }
        self.active_menu = None;
        if self.palette_view.is_some() {
            self.close_palette(window, cx);
        }
        let cfg = initial.unwrap_or_else(|| self.toolbar_config());
        let Some(svc) = app::services(cx) else {
            self.install_toolbar_editor(cfg, Vec::new(), Vec::new(), window, cx);
            return;
        };
        app::bg_in(
            window,
            cx,
            move || load_toolbar_picker_lists(svc.store()),
            move |root, (bms, qcs), window, cx| {
                root.install_toolbar_editor(cfg, bms, qcs, window, cx);
            },
        );
    }

    pub(super) fn install_toolbar_editor(
        &mut self,
        cfg: ToolbarConfig,
        bookmarks: Vec<(String, String)>,
        quick_commands: Vec<(String, String)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.toolbar_editor.is_some() {
            return;
        }
        let p = self.palette;
        let ed = cx.new(|cx| ToolbarEditor::new(cfg, bookmarks, quick_commands, p, cx));
        let sub = cx.subscribe_in(
            &ed,
            window,
            |this, ed, ev: &ToolbarEditorEvent, window, cx| match ev {
                ToolbarEditorEvent::Done {
                    config,
                    trusted_external,
                } => {
                    let mut recs = Vec::new();
                    if let Some(svc) = app::services(cx) {
                        for act in trusted_external {
                            match act {
                                Action::SendText { text, enter } => {
                                    let fp = svc.trust_key().send_text_fingerprint(text, *enter);
                                    recs.push(binding_trust::toolbar_record(act, &fp));
                                }
                                Action::ToggleBroadcast { .. } => {
                                    if let Some(word) = act.fixed_fingerprint() {
                                        let fp = svc.trust_key().fixed_fingerprint(word);
                                        recs.push(binding_trust::toolbar_record(act, &fp));
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    // The editor stays open until the save is settled: a toolbar changed
                    // elsewhere in the same parts is a question, and Cancel must still work.
                    let opened = ed.read(cx).original().clone();
                    this.commit_toolbar(
                        opened,
                        config.clone(),
                        recs,
                        Pick::Ask,
                        Some(ed.entity_id()),
                        window,
                        cx,
                    );
                }
                ToolbarEditorEvent::Cancel => {
                    this.toolbar_editor = None;
                    // A Done that has not started writing is withdrawn; one already writing finishes.
                    this.toolbar_commits.forget_waiting(|j| j.editor.is_some());
                    this.toolbar_saving = None;
                    this.measured.set(None);
                    this.apply_sizes(window, cx);
                    this.sync_focus(window, cx);
                    cx.notify();
                }
            },
        );
        self.toolbar_editor = Some((ed, sub));
        self.measured.set(None);
        self.apply_sizes(window, cx);
        self.sync_focus(window, cx);
        cx.notify();
    }

    fn clear_toolbar_menu_if(&mut self, id: gpui::EntityId) {
        if matches!(
            &self.active_menu,
            Some(ActiveMenu::Toolbar { menu, .. }) if menu.entity_id() == id
        ) {
            self.active_menu = None;
        }
    }

    pub(super) fn open_toolbar_menu(
        &mut self,
        menu_id: &str,
        pos: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.focus_state(window, cx).blocks_content() {
            return;
        }
        let cfg = self.toolbar_config();
        let Some(item) = cfg.find_item(menu_id) else {
            return;
        };
        let ToolbarItemKind::Menu {
            items: children, ..
        } = &item.kind
        else {
            return;
        };
        let live = self.toolbar_live_state(cx);
        let (menu_items, action_map) = build_dropdown_menu(children, &live, &self.keymap);
        let p = self.palette;
        let menu = cx.new(|cx| ContextMenu::new(menu_items, pos, p, cx));
        let sub = cx.subscribe_in(&menu, window, move |this, m, ev: &MenuEvent, window, cx| {
            this.clear_toolbar_menu_if(m.entity_id());
            if let MenuEvent::Chosen(id) = ev
                && let Some((_, act)) = action_map.iter().find(|(k, _)| k == id)
            {
                this.run_toolbar_action(act.clone(), window, cx);
            }
            this.sync_focus(window, cx);
            cx.notify();
        });
        self.active_menu = Some(ActiveMenu::Toolbar { menu, _sub: sub });
        self.sync_focus(window, cx);
        cx.notify();
    }

    pub(super) fn open_toolbar_context_menu(
        &mut self,
        pos: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.focus_state(window, cx).blocks_content() {
            return;
        }
        let cfg = self.toolbar_config();
        let mark = |active: bool, label: &str| {
            if active {
                format!("\u{2713} {label}")
            } else {
                format!("   {label}")
            }
        };
        let items = vec![
            MenuItem::new("customize", "Customize toolbar..."),
            MenuItem::new(
                "icons",
                mark(cfg.label_mode == ToolbarLabelMode::Icons, "Show icons"),
            )
            .separator(),
            MenuItem::new(
                "both",
                mark(
                    cfg.label_mode == ToolbarLabelMode::IconsAndLabels,
                    "Show icons and labels",
                ),
            ),
            MenuItem::new(
                "labels",
                mark(cfg.label_mode == ToolbarLabelMode::Labels, "Show labels"),
            ),
            MenuItem::new("hide", "Hide toolbar").separator(),
        ];
        let p = self.palette;
        let menu = cx.new(|cx| ContextMenu::new(items, pos, p, cx));
        let sub = cx.subscribe_in(&menu, window, |this, m, ev: &MenuEvent, window, cx| {
            this.clear_toolbar_menu_if(m.entity_id());
            if let MenuEvent::Chosen(id) = ev {
                match id.as_str() {
                    "customize" => this.open_toolbar_editor(None, window, cx),
                    "icons" => {
                        let mut c = this.toolbar_config();
                        c.label_mode = ToolbarLabelMode::Icons;
                        this.update_toolbar_config(c, Vec::new(), window, cx);
                    }
                    "both" => {
                        let mut c = this.toolbar_config();
                        c.label_mode = ToolbarLabelMode::IconsAndLabels;
                        this.update_toolbar_config(c, Vec::new(), window, cx);
                    }
                    "labels" => {
                        let mut c = this.toolbar_config();
                        c.label_mode = ToolbarLabelMode::Labels;
                        this.update_toolbar_config(c, Vec::new(), window, cx);
                    }
                    "hide" => {
                        let mut c = this.toolbar_config();
                        c.position = ToolbarPosition::Hidden;
                        this.update_toolbar_config(c, Vec::new(), window, cx);
                    }
                    _ => {}
                }
            }
            this.sync_focus(window, cx);
            cx.notify();
        });
        self.active_menu = Some(ActiveMenu::Toolbar { menu, _sub: sub });
        self.sync_focus(window, cx);
        cx.notify();
    }

    pub(super) fn check_toolbar_menu(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !matches!(self.active_menu, Some(ActiveMenu::Toolbar { .. })) {
            return;
        }
        if !window.is_window_active()
            || self.palette_view.is_some()
            || !self.modals.is_empty()
            || self.toolbar_editor.is_some()
            || self.toolbar_height() == 0.0
        {
            self.active_menu = None;
            let this = cx.entity();
            window.defer(cx, move |window, cx| {
                this.update(cx, |r, cx| {
                    r.sync_focus(window, cx);
                    cx.notify();
                })
            });
        }
    }

    /// Route clicks on built-in status widgets directly to their handlers without passing
    /// through imported-button `binding_trust` checks.
    pub(super) fn run_toolbar_widget(
        &mut self,
        kind: ToolbarWidgetKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match kind {
            ToolbarWidgetKind::BroadcastIndicator => {
                if self.effective_broadcast(cx).is_on() {
                    self.stop_broadcast(window, cx);
                } else {
                    self.toggle_broadcast(broadcast::Scope::Tab, window, cx);
                }
            }
            ToolbarWidgetKind::LoggingToggle => {
                self.toggle_logging(cx);
            }
            ToolbarWidgetKind::SessionStatus => {}
        }
    }

    /// Execute an action from a toolbar button or dropdown menu item. External actions
    /// (`SendText`, `OpenBookmark`, `RunQuickCommand`, `ToggleBroadcast`) check machine-local
    /// `binding_trust` first so imported toolbars always show full details and confirm before
    /// first run on this machine.
    pub(super) fn run_toolbar_action(
        &mut self,
        action: Action,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(e) = action.validate() {
            self.toast(
                ToastLevel::Error,
                format!("\"{}\" was not run: {e}.", action.text()),
                cx,
            );
            return;
        }
        if !action.is_external() {
            self.run_action(action, window, cx);
            return;
        }
        match action {
            Action::SendText { text, enter } => {
                self.run_trusted_toolbar_send_text(text, enter, window, cx);
            }
            Action::OpenBookmark { id } => {
                self.run_trusted_toolbar_bookmark(id, window, cx);
            }
            Action::RunQuickCommand { id } => {
                self.run_trusted_toolbar_quick_command(id, window, cx);
            }
            Action::ToggleBroadcast { scope } => {
                let act = Action::ToggleBroadcast { scope };
                let rec = app::services(cx).and_then(|svc| {
                    act.fixed_fingerprint().map(|w| {
                        let fp = svc.trust_key().fixed_fingerprint(w);
                        binding_trust::toolbar_record(&act, &fp)
                    })
                });
                if rec
                    .as_ref()
                    .is_some_and(|r| binding_trust::records(&self.settings).contains(r))
                {
                    self.toggle_broadcast(scope, window, cx);
                    return;
                }
                let pending_key = format!("toolbar {}", act.text());
                if self.shortcut_is_pending(&pending_key) {
                    return;
                }
                let this = cx.entity();
                let spec = app::ConfirmSpec {
                    title: "Run this toolbar button?".into(),
                    message: format!(
                        "This toolbar button starts broadcast typing ({}). Confirm once to run it and allow this button on this device.",
                        match scope {
                            broadcast::Scope::All => "in every tab",
                            broadcast::Scope::Tab => "in this tab",
                        }
                    ),
                    confirm_label: "Run and allow".into(),
                    danger: true,
                    starts_on_confirm: false,
                    unattended: false,
                    quiet_period: false,
                    alt: None,
                    details: Vec::new(),
                    require_phrase: None,
                    then: Rc::new(move |window, cx| {
                        let rec = rec.clone();
                        this.update(cx, |r, cx| {
                            if let Some(rec) = rec {
                                r.remember_binding(rec, cx);
                            }
                            r.toggle_broadcast(scope, window, cx);
                        });
                    }),
                };
                self.open_dialog_with_role(
                    DialogKind::Confirm(spec),
                    ModalRole::ShortcutTrust(pending_key),
                    window,
                    cx,
                );
            }
            other => self.run_action(other, window, cx),
        }
    }

    fn run_trusted_toolbar_send_text(
        &mut self,
        text: String,
        enter: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let act = Action::SendText {
            text: text.clone(),
            enter,
        };
        let Some(svc) = app::services(cx) else {
            // Without storage (e.g. standalone test window), still show full text confirmation
            // before sending external text.
            self.confirm_and_send_text(text, enter, None, false, window, cx);
            return;
        };
        let fp = svc.trust_key().send_text_fingerprint(&text, enter);
        let rec = binding_trust::toolbar_record(&act, &fp);
        if binding_trust::records(&self.settings).contains(&rec) {
            self.run_send_text(text, enter, false, false, window, cx);
        } else {
            self.confirm_and_send_text(text, enter, Some(rec), false, window, cx);
        }
    }

    fn confirm_and_send_text(
        &mut self,
        text: String,
        enter: bool,
        record: Option<String>,
        unattended: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let act = Action::SendText {
            text: text.clone(),
            enter,
        };
        let pending_key = format!(
            "{} {}",
            if unattended { "shortcut" } else { "toolbar" },
            act.text()
        );
        if self.shortcut_is_pending(&pending_key) {
            return;
        }
        let this = cx.entity();
        let spec = app::ConfirmSpec {
            title: if unattended {
                "Run this keyboard shortcut?".into()
            } else {
                "Send this text to the terminal?".into()
            },
            message: format!(
                "This {} sends the text below to the active terminal{}. The whole text is listed ({}); scroll to read all of it. Confirm once on this device before running it.",
                if unattended {
                    "shortcut"
                } else {
                    "toolbar button"
                },
                if enter { " and presses Enter" } else { "" },
                quick_review::summary(&text),
            ),
            confirm_label: "Run and allow".into(),
            danger: true,
            starts_on_confirm: false,
            unattended,
            quiet_period: false,
            alt: None,
            details: quick_review::detail_rows(&text, enter),
            require_phrase: None,
            then: Rc::new(move |window, cx| {
                let (record, text) = (record.clone(), text.clone());
                this.update(cx, |r, cx| {
                    if let Some(rec) = record {
                        r.remember_binding(rec, cx);
                    }
                    r.run_send_text(text, enter, true, unattended, window, cx);
                });
            }),
        };
        self.open_dialog_with_role(
            DialogKind::Confirm(spec),
            ModalRole::ShortcutTrust(pending_key),
            window,
            cx,
        );
    }

    fn run_trusted_toolbar_bookmark(
        &mut self,
        id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let act = Action::OpenBookmark { id: id.clone() };
        let Some(svc) = app::services(cx) else {
            self.toast(
                ToastLevel::Error,
                "Storage is not available, so this toolbar button was not run.".into(),
                cx,
            );
            return;
        };
        let pending_key = format!("toolbar {}", act.text());
        if self.shortcut_is_pending(&pending_key) {
            return;
        }
        self.shortcut_lookups.insert(pending_key.clone());
        let records = binding_trust::records(&self.settings);
        let lookup_id = id.clone();
        app::bg_in(
            window,
            cx,
            move || {
                let store = svc.store();
                let b = store.get_bookmark(&lookup_id).ok()?;
                let r = binding_trust::resolve(&b, &|i| store.get_bookmark(i).ok());
                Some(binding_trust::Trust::of(svc.trust_key(), &r))
            },
            move |root: &mut Root, trust, window, cx| {
                root.shortcut_lookups.remove(&pending_key);
                let Some(trust) = trust else {
                    root.toast(
                        ToastLevel::Error,
                        format!(
                            "\"{}\" was not run: that bookmark does not exist (any more).",
                            act.text()
                        ),
                        cx,
                    );
                    return;
                };
                let fp = trust.fingerprint.clone();
                let rec = binding_trust::toolbar_record(&act, &fp);
                if records.contains(&rec) {
                    return root.connect_bookmark_expect(
                        id,
                        Dest::ActiveIfDead,
                        Some(fp),
                        window,
                        cx,
                    );
                }
                let this = cx.entity();
                let spec = app::ConfirmSpec {
                    title: "Run this toolbar button?".into(),
                    message: format!(
                        "This toolbar button opens the bookmark \"{}\". Opening it does the following. Run it now and allow this button?",
                        crate::ui::display::display_text(&trust.title, 60),
                    ),
                    confirm_label: "Run and allow".into(),
                    danger: true,
                    starts_on_confirm: false,
                    unattended: false,
                    quiet_period: false,
                    alt: None,
                    details: trust.lines.clone(),
                    require_phrase: None,
                    then: Rc::new(move |window, cx| {
                        let (rec, id, fp) = (rec.clone(), id.clone(), fp.clone());
                        this.update(cx, |r, cx| {
                            r.remember_binding(rec, cx);
                            r.connect_bookmark_expect(id, Dest::ActiveIfDead, Some(fp), window, cx);
                        });
                    }),
                };
                root.open_dialog_with_role(
                    DialogKind::Confirm(spec),
                    ModalRole::ShortcutTrust(pending_key),
                    window,
                    cx,
                );
            },
        );
    }

    fn run_trusted_toolbar_quick_command(
        &mut self,
        id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let act = Action::RunQuickCommand { id: id.clone() };
        let Some(svc) = app::services(cx) else {
            self.toast(
                ToastLevel::Error,
                "Storage is not available, so this toolbar button was not run.".into(),
                cx,
            );
            return;
        };
        let pending_key = format!("toolbar {}", act.text());
        if self.shortcut_is_pending(&pending_key) {
            return;
        }
        self.shortcut_lookups.insert(pending_key.clone());
        let records = binding_trust::records(&self.settings);
        let want = id.clone();
        app::bg_in(
            window,
            cx,
            move || {
                let q = svc.store().get_quick_command(&want).ok()?;
                let fp = q.fingerprint();
                let bound = svc.trust_key().quick_command_fingerprint(&want, &fp);
                Some((q, bound))
            },
            move |root: &mut Root, found, window, cx| {
                root.shortcut_lookups.remove(&pending_key);
                let Some((q, bound)) = found else {
                    return root.quick_command_gone(id, window, cx);
                };
                let rec = binding_trust::toolbar_record(&act, &bound);
                if records.contains(&rec) {
                    return root.run_quick_command(id, None, false, window, cx);
                }
                let content = q.fingerprint();
                let this = cx.entity();
                let spec = app::ConfirmSpec {
                    title: "Run this toolbar button?".into(),
                    message: format!(
                        "This toolbar button runs the quick command \"{}\". It sends the text below{}. The whole text is listed ({}); scroll to read all of it. Run it now and allow this button?",
                        crate::ui::display::display_text(&q.name, 60),
                        if q.enter { " and presses Enter" } else { "" },
                        quick_review::summary(&q.text),
                    ),
                    confirm_label: "Run and allow".into(),
                    danger: true,
                    starts_on_confirm: false,
                    unattended: false,
                    quiet_period: false,
                    alt: None,
                    details: quick_run::detail_lines(&q.text, q.enter),
                    require_phrase: None,
                    then: Rc::new(move |window, cx| {
                        let (rec, id, content) = (rec.clone(), id.clone(), content.clone());
                        this.update(cx, |r, cx| {
                            r.remember_binding(rec, cx);
                            r.run_quick_command(id, Some(content), false, window, cx);
                        });
                    }),
                };
                root.open_dialog_with_role(
                    DialogKind::Confirm(spec),
                    ModalRole::ShortcutTrust(pending_key),
                    window,
                    cx,
                );
            },
        );
    }

    pub(super) fn run_bound_send_text(
        &mut self,
        chord: Chord,
        action: Action,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Action::SendText { text, enter } = &action else {
            return;
        };
        let Some(svc) = app::services(cx) else {
            self.toast(
                ToastLevel::Error,
                "Storage is not available, so this shortcut was not run.".into(),
                cx,
            );
            return;
        };
        let fp = svc.trust_key().send_text_fingerprint(text, *enter);
        let rec = binding_trust::record(&chord, &action, &fp);
        if binding_trust::records(&self.settings).contains(&rec) {
            self.run_send_text(text.clone(), *enter, false, true, window, cx);
        } else {
            self.confirm_and_send_text(text.clone(), *enter, Some(rec), true, window, cx);
        }
    }

    /// Deliver literal `text` through NekoTerm's paste/terminal path (`TerminalView::run_text`),
    /// honoring broadcast rules and refusing password prompts / ended panes.
    pub(super) fn run_send_text(
        &mut self,
        text: String,
        enter: bool,
        shown: bool,
        unattended: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let action = Action::SendText {
            text: text.clone(),
            enter,
        };
        let Some(src) = self.ws.active_pane_id() else {
            self.toast(
                ToastLevel::Info,
                "There is no pane to send text to.".into(),
                cx,
            );
            return;
        };
        let (go, skipped) = self.quick_targets(src, cx);
        let session = self.quick_session(src, cx);
        let facts = Facts {
            gate: self.quick_gate(src, cx),
            others: go.len().saturating_sub(1),
            has_break: has_line_break(&text),
            enter,
            lines: quick_review::line_total(&text),
            chars: text.chars().count(),
            reviewed: true,
            shown,
            damaged: action.validate().is_err(),
        };
        let fw_hit = if (enter || facts.has_break)
            && crate::prod_shield::firewall_enabled(&self.settings)
            && self.any_pane_is_prod(&go, cx)
        {
            let custom = crate::prod_shield::custom_rules(&self.settings);
            crate::prod_shield::inspect_multiline(&text, &custom)
        } else {
            None
        };
        match quick_run::decide(&facts) {
            Decision::Refuse(r) => {
                let msg = match r {
                    quick_run::Refusal::Damaged => {
                        "Text was not sent: it contains invalid characters or exceeds size limits."
                    }
                    quick_run::Refusal::Hidden => {
                        "Text was not sent: the program in this pane is asking for a password."
                    }
                    quick_run::Refusal::AppPrompt => {
                        "Text was not sent: this pane is showing a prompt that needs an answer first."
                    }
                    quick_run::Refusal::ObserveMode => {
                        "Text was not sent: this pane is in Observe mode (read-only)."
                    }
                    quick_run::Refusal::NotAtTerminal => {
                        "Text was not sent: this pane has ended or is not at its terminal yet."
                    }
                };
                self.toast(ToastLevel::Info, msg.into(), cx);
            }
            Decision::Send => match fw_hit {
                None => self.deliver_send_text(&text, enter, &go, skipped, window, cx),
                Some(hit) => {
                    let fp = content_fingerprint(&text, enter);
                    let this = cx.entity();
                    let mut details = vec![binding_trust::DetailLine {
                        label: "Prod Shield rule".into(),
                        text: crate::ui::display::display_text(&hit.detail, 200),
                        danger: true,
                    }];
                    details.extend(quick_review::detail_rows(&text, enter));
                    let spec = app::ConfirmSpec {
                        title: "PROD SHIELD: Send destructive command to Production?".into(),
                        message: format!(
                            "This toolbar action targets a Production pane and matched a destructive command rule ({}). Review the text below before sending.",
                            crate::ui::display::display_text(&hit.detail, 160)
                        ),
                        confirm_label: "Send anyway".into(),
                        danger: true,
                        starts_on_confirm: false,
                        unattended,
                        quiet_period: false,
                        alt: None,
                        details,
                        require_phrase: None,
                        then: Rc::new(move |window, cx| {
                            let (text, fp, go) = (text.clone(), fp.clone(), go.clone());
                            this.update(cx, |r, cx| {
                                r.finish_send_text(
                                    text, enter, fp, src, session, go, skipped, window, cx,
                                );
                            });
                        }),
                    };
                    self.open_dialog(DialogKind::Confirm(spec), window, cx);
                }
            },
            Decision::Ask(question) => {
                let fp = content_fingerprint(&text, enter);
                let this = cx.entity();
                let base_title = if question.panes > 1 {
                    format!("Send text to {} panes?", question.panes)
                } else {
                    format!(
                        "Send {} line{} to terminal?",
                        question.lines,
                        if question.lines == 1 { "" } else { "s" }
                    )
                };
                let mut details = Vec::new();
                let (title, message, confirm_label, starts_on_confirm) = if let Some(hit) = fw_hit {
                    details.push(binding_trust::DetailLine {
                        label: "Prod Shield rule".into(),
                        text: crate::ui::display::display_text(&hit.detail, 200),
                        danger: true,
                    });
                    (
                        format!("PROD SHIELD: {base_title}"),
                        format!(
                            "Destructive command detected on a Production pane ({}). {}",
                            crate::ui::display::display_text(&hit.detail, 160),
                            quick_run::question_message(&question)
                        ),
                        "Send anyway".into(),
                        false,
                    )
                } else {
                    (
                        base_title,
                        quick_run::question_message(&question),
                        "Send".into(),
                        // The user's own text: Enter sends, unless the question came up without them
                        // (a shortcut run), where typing underneath could reach it.
                        !unattended,
                    )
                };
                details.extend(quick_review::detail_rows(&text, enter));
                let spec = app::ConfirmSpec {
                    title,
                    message,
                    confirm_label,
                    danger: true,
                    starts_on_confirm,
                    unattended,
                    quiet_period: false,
                    alt: None,
                    details,
                    require_phrase: None,
                    then: Rc::new(move |window, cx| {
                        let (text, fp, go) = (text.clone(), fp.clone(), go.clone());
                        this.update(cx, |r, cx| {
                            r.finish_send_text(
                                text, enter, fp, src, session, go, skipped, window, cx,
                            );
                        });
                    }),
                };
                self.open_dialog(DialogKind::Confirm(spec), window, cx);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_send_text(
        &mut self,
        text: String,
        enter: bool,
        shown: String,
        src: PaneId,
        session: u64,
        planned: Vec<PaneId>,
        skipped: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if planned.len() > 1 {
            self.broadcast_reconcile(true, cx);
        }
        let broadcast_now = if planned.len() > 1 {
            self.broadcast_targets(cx)
        } else {
            Vec::new()
        };
        let gates: HashMap<PaneId, Gate> = planned
            .iter()
            .map(|p| {
                let gate = if self.ws.pane(*p).is_some() {
                    self.quick_gate(*p, cx)
                } else {
                    crate::window_hub::quick_gate_any_excluding(Some(self.window_id), *p, cx)
                };
                (*p, gate)
            })
            .collect();
        let session_now = self
            .ws
            .pane(src)
            .and_then(|p| p.view.terminal(cx))
            .map(|t| t.read(cx).session_token());
        let gate_of = |p: PaneId| gates.get(&p).copied().unwrap_or(Gate::NotAtTerminal);
        let now_fp = content_fingerprint(&text, enter);
        let outcome = quick_run::finish(&FinishFacts {
            shown: &shown,
            now: Some(&now_fp),
            damaged: Action::SendText {
                text: text.clone(),
                enter,
            }
            .validate()
            .is_err(),
            src,
            active: self.ws.active_pane_id(),
            session_then: session,
            session_now,
            src_gate: gate_of(src),
            planned: &planned,
            skipped,
            broadcast_now: &broadcast_now,
            gate_of: &gate_of,
        });
        match outcome {
            Outcome::Stop(a) => {
                if let Some(m) = quick_run::answer_message("Send text", a) {
                    self.toast(ToastLevel::Info, m, cx);
                }
            }
            Outcome::Refuse(why) => {
                self.toast(
                    ToastLevel::Info,
                    quick_run::refusal_message("Send text", why),
                    cx,
                );
            }
            Outcome::Send { panes, skipped } => {
                self.deliver_send_text(&text, enter, &panes, skipped, window, cx);
            }
        }
    }

    fn deliver_send_text(
        &mut self,
        text: &str,
        enter: bool,
        go: &[PaneId],
        skipped: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let fleet_submit = if go.len() >= 2
            && (enter || text.contains(['\r', '\n']))
            && let Some(scope) = self.effective_broadcast(cx).scope()
        {
            let multiline = text.contains(['\r', '\n']);
            let src = self
                .ws
                .active_pane_id()
                .filter(|id| go.contains(id))
                .unwrap_or(go[0]);
            let snap = self.snapshot_fleet_panes(None, go, multiline, false, cx);
            Some((src, scope, snap))
        } else {
            None
        };
        let mut remote = Vec::new();
        for id in go {
            if let Some(t) = self.ws.pane(*id).and_then(|p| p.view.terminal(cx)) {
                t.update(cx, |v, cx| v.run_text(text, enter, cx));
            } else {
                remote.push(*id);
            }
        }
        if !remote.is_empty() {
            crate::window_hub::run_quick_in_panes(Some(self.window_id), &remote, text, enter, cx);
        }
        if let Some((src, scope, snap)) = fleet_submit {
            let hint = if self.ws.pane(src).is_some_and(|p| p.private) {
                ""
            } else {
                text
            };
            self.commit_fleet_round(src, scope, hint, snap, window, cx);
        }
        if go.len() > 1 || skipped > 0 {
            let mut m = format!(
                "Text sent to {} pane{}.",
                go.len(),
                if go.len() == 1 { "" } else { "s" }
            );
            if skipped > 0 {
                m.push_str(&format!(
                    " {skipped} other pane(s) were skipped: not ready for text."
                ));
            }
            self.toast(ToastLevel::Info, m, cx);
        }
        cx.notify();
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;
    use gpui::{VisualContext, VisualTestContext, size};

    fn test_root(cx: &mut gpui::TestAppContext) -> (Entity<Root>, &mut VisualTestContext) {
        let store = Store::open_in_memory().unwrap();
        let (root, cx): (_, &mut VisualTestContext) =
            cx.add_window_view(|window, cx| Root::new_in_memory_for_test(store, window, cx));
        cx.simulate_resize(size(px(1000.0), px(640.0)));
        cx.run_until_parked();
        (root, cx)
    }

    #[gpui::test]
    fn root_toolbar_hidden_by_default_toggle_and_customize_revert_work(
        cx: &mut gpui::TestAppContext,
    ) {
        let (root, cx) = test_root(cx);

        root.read_with(cx, |r, _| {
            assert_eq!(r.toolbar_config().position, ToolbarPosition::Hidden);
            assert_eq!(r.toolbar_height(), 0.0);
        });

        // ToggleToolbar reveals the bar and shifts height by TOOLBAR_HEIGHT.
        let win = cx.window_handle();
        cx.update_window(win, |_, window, cx| {
            root.update(cx, |r, cx| r.run_action(Action::ToggleToolbar, window, cx));
        })
        .unwrap();
        cx.run_until_parked();
        root.read_with(cx, |r, _| {
            assert_eq!(r.toolbar_config().position, ToolbarPosition::Top);
            assert_eq!(r.toolbar_height(), TOOLBAR_HEIGHT);
        });

        // Toggle again hides it.
        cx.update_window(win, |_, window, cx| {
            root.update(cx, |r, cx| r.run_action(Action::ToggleToolbar, window, cx));
        })
        .unwrap();
        cx.run_until_parked();
        root.read_with(cx, |r, _| {
            assert_eq!(r.toolbar_config().position, ToolbarPosition::Hidden);
            assert_eq!(r.toolbar_height(), 0.0);
        });

        // CustomizeToolbar opens ToolbarEditor with Layer::ToolbarEditor; Cancel restores Hidden.
        cx.update_window(win, |_, window, cx| {
            root.update(cx, |r, cx| {
                r.run_action(Action::CustomizeToolbar, window, cx)
            });
        })
        .unwrap();
        cx.run_until_parked();
        let ed = root.read_with(cx, |r, _| r.toolbar_editor.as_ref().map(|(e, _)| e.clone()));
        let ed = ed.expect("toolbar editor opened");
        cx.update_window(win, |_, window, cx| {
            root.read_with(cx, |r, cx| {
                assert_eq!(r.focus_state(window, cx).owner(), Layer::ToolbarEditor);
            });
            ed.update(cx, |e, cx| {
                e.add_from_catalog("special-send-text", None, None, cx);
                e.emit_cancel(cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        root.read_with(cx, |r, _| {
            assert!(r.toolbar_editor.is_none());
            assert_eq!(r.toolbar_config().position, ToolbarPosition::Hidden);
        });
    }

    #[gpui::test]
    fn imported_send_text_button_requires_first_run_trust_confirmation(
        cx: &mut gpui::TestAppContext,
    ) {
        let (root, cx) = test_root(cx);
        let win = cx.window_handle();
        let act = Action::SendText {
            text: "uname -a\nuptime".into(),
            enter: true,
        };

        // Clicking an unconfirmed SendText toolbar button opens a dangerous Confirm modal
        // showing full text (lines + Enter) instead of running immediately.
        cx.update_window(win, |_, window, cx| {
            root.update(cx, |r, cx| r.run_toolbar_action(act.clone(), window, cx));
        })
        .unwrap();
        cx.run_until_parked();
        root.read_with(cx, |r, _| {
            assert_eq!(r.modals.len(), 1, "first-run confirmation modal must open");
            assert!(matches!(
                r.modals[0].role,
                ModalRole::ShortcutTrust(ref k) if k.starts_with("toolbar send_text:")
            ));
        });

        // Close modal without confirming, then store trust record for exact payload and re-verify
        // modifying text invalidates trust.
        cx.update_window(win, |_, window, cx| {
            root.update(cx, |r, cx| {
                let id = r.modals[0].id;
                r.remove_modal(id, window, cx);
                let svc = app::services(cx).unwrap();
                let fp = svc
                    .trust_key()
                    .send_text_fingerprint("uname -a\nuptime", true);
                let rec = binding_trust::toolbar_record(&act, &fp);
                let st = Arc::make_mut(&mut r.settings);
                let mut cfg = toolbar::load_from_settings(st);
                cfg.add_item(
                    nekoterm_store::toolbar::ToolbarItem {
                        id: "st".into(),
                        kind: ToolbarItemKind::Button {
                            action: act.text(),
                            icon: None,
                            label: Some("Uname".into()),
                            tooltip: None,
                        },
                    },
                    None,
                );
                toolbar::save_to_settings(st, &cfg);
                binding_trust::apply(st, &[rec]);

                // Trusted action bypasses the ShortcutTrust modal (a live pane may still show the
                // separate multi-line confirmation with `ModalRole::General`, never `ShortcutTrust`).
                r.run_toolbar_action(act.clone(), window, cx);
                assert!(
                    !r.modals
                        .iter()
                        .any(|m| matches!(m.role, ModalRole::ShortcutTrust(_))),
                    "trusted button must not re-ask ShortcutTrust"
                );
                while let Some(id) = r.modals.last().map(|m| m.id) {
                    r.remove_modal(id, window, cx);
                }

                // Changed payload must still ask again via ShortcutTrust.
                let changed = Action::SendText {
                    text: "rm -rf /".into(),
                    enter: true,
                };
                r.run_toolbar_action(changed, window, cx);
                assert_eq!(
                    r.modals.len(),
                    1,
                    "changed text must require fresh confirmation"
                );
                assert!(matches!(
                    r.modals[0].role,
                    ModalRole::ShortcutTrust(ref k) if k.starts_with("toolbar send_text:")
                ));
            });
        })
        .unwrap();
    }

    #[gpui::test]
    fn broadcast_indicator_widget_runs_without_trust_prompt_or_unpruned_record(
        cx: &mut gpui::TestAppContext,
    ) {
        let (root, cx) = test_root(cx);
        let win = cx.window_handle();

        // Turn the toolbar on and trigger the built-in BroadcastIndicator widget repeatedly.
        cx.update_window(win, |_, window, cx| {
            root.update(cx, |r, cx| {
                r.run_action(Action::ToggleToolbar, window, cx);
                for _ in 0..3 {
                    r.run_toolbar_widget(ToolbarWidgetKind::BroadcastIndicator, window, cx);
                    assert!(
                        r.modals.is_empty(),
                        "built-in BroadcastIndicator must not open a ShortcutTrust confirmation modal"
                    );
                    assert!(
                        binding_trust::records(&r.settings).is_empty(),
                        "built-in BroadcastIndicator must not create binding_trust records"
                    );
                }
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|w, _| w.refresh());
        cx.run_until_parked();
    }

    #[gpui::test]
    fn session_status_uses_typed_stream_kind_not_title_substring(cx: &mut gpui::TestAppContext) {
        use crate::streams::plan::{StreamPlan, StreamTarget};
        use nekoterm_store::stream_model::{SerialSession, TelnetSession};

        let (root, cx) = test_root(cx);
        let win = cx.window_handle();

        let make_plan = |target: StreamTarget, label: &str| StreamPlan {
            target,
            label: label.into(),
            bookmark_id: None,
            trust: None,
            log: None,
            terminal: Default::default(),
            notices: Vec::new(),
            private: false,
        };

        // 1. Serial stream titled "COM3" (no "serial" substring in title) -> must report "Serial".
        let serial_plan = make_plan(
            StreamTarget::Serial(SerialSession {
                port: "COM3".into(),
                ..Default::default()
            }),
            "COM3",
        );
        cx.update_window(win, |_, window, cx| {
            root.update(cx, |r, cx| {
                let ov = Default::default();
                let settings = r.term_settings(&ov, cx);
                let tid = r.theme_id_of(&ov, None, true).to_string();
                let theme = r.renderer_theme(&tid, settings.min_contrast);
                let view = cx.new(|cx| StreamView::new_for_test(serial_plan, settings, theme, cx));
                let id = PaneId::alloc();
                let sub = cx.subscribe(&view, |_, _, _, _| {});
                assert!(r.push_tab(
                    id,
                    Pane::Stream(view),
                    "COM3".into(),
                    None,
                    Default::default(),
                    Default::default(),
                    None,
                    sub,
                    Placement::NewTab,
                    window,
                    cx,
                ));
                assert_eq!(
                    r.toolbar_live_state(cx).session_label.as_deref(),
                    Some("Serial")
                );
            });
        })
        .unwrap();

        // 2. Telnet stream titled "serial-box" (contains "serial" substring) -> must report "Telnet".
        let telnet_plan = make_plan(
            StreamTarget::Telnet {
                session: TelnetSession {
                    host: "serial-box".into(),
                    ..Default::default()
                },
                password: None,
            },
            "serial-box",
        );
        cx.update_window(win, |_, window, cx| {
            root.update(cx, |r, cx| {
                let ov = Default::default();
                let settings = r.term_settings(&ov, cx);
                let tid = r.theme_id_of(&ov, None, true).to_string();
                let theme = r.renderer_theme(&tid, settings.min_contrast);
                let view = cx.new(|cx| StreamView::new_for_test(telnet_plan, settings, theme, cx));
                let id = PaneId::alloc();
                let sub = cx.subscribe(&view, |_, _, _, _| {});
                assert!(r.push_tab(
                    id,
                    Pane::Stream(view),
                    "serial-box".into(),
                    None,
                    Default::default(),
                    Default::default(),
                    None,
                    sub,
                    Placement::NewTab,
                    window,
                    cx,
                ));
                assert_eq!(
                    r.toolbar_live_state(cx).session_label.as_deref(),
                    Some("Telnet")
                );
            });
        })
        .unwrap();
    }

    #[gpui::test]
    fn toolbar_height_tracks_wrapped_edit_mode_and_resets_when_hidden(
        cx: &mut gpui::TestAppContext,
    ) {
        let (root, cx) = test_root(cx);
        cx.simulate_resize(size(px(640.0), px(640.0)));
        cx.run_until_parked();

        root.read_with(cx, |r, _| {
            assert_eq!(r.toolbar_height(), 0.0);
        });

        let win = cx.window_handle();
        cx.update_window(win, |_, window, cx| {
            root.update(cx, |r, cx| {
                r.run_action(Action::CustomizeToolbar, window, cx)
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|w, _| w.refresh());
        cx.run_until_parked();

        root.read_with(cx, |r, _| {
            assert!(
                r.toolbar_height() > TOOLBAR_HEIGHT,
                "expected wrapped customize toolbar_height() > {TOOLBAR_HEIGHT}, got {}",
                r.toolbar_height()
            );
        });

        let ed = root.read_with(cx, |r, _| r.toolbar_editor.as_ref().map(|(e, _)| e.clone()));
        let ed = ed.expect("toolbar editor open");
        ed.update(cx, |e, cx| e.emit_cancel(cx));
        cx.run_until_parked();
        cx.update(|w, _| w.refresh());
        cx.run_until_parked();

        root.read_with(cx, |r, _| {
            assert_eq!(r.toolbar_height(), 0.0);
            assert_eq!(r.measured_toolbar_height.get(), None);
        });
    }

    #[gpui::test]
    fn toolbar_change_that_fails_to_save_is_not_shown_in_any_window(cx: &mut gpui::TestAppContext) {
        let (root, cx) = test_root(cx);
        // Every settings write fails from here on.
        let svc = cx.update(|_, cx| app::services(cx)).expect("services");
        svc.store()
            .with_raw_for_tests(|c| {
                c.execute_batch(
                    "CREATE TRIGGER refuse_settings_insert BEFORE INSERT ON settings \
                     BEGIN SELECT RAISE(ABORT, 'refused'); END; \
                     CREATE TRIGGER refuse_settings_update BEFORE UPDATE ON settings \
                     BEGIN SELECT RAISE(ABORT, 'refused'); END;",
                )
            })
            .expect("install refusing triggers");

        let win = cx.window_handle();
        cx.update_window(win, |_, window, cx| {
            root.update(cx, |r, cx| r.run_action(Action::ToggleToolbar, window, cx));
        })
        .unwrap();
        cx.run_until_parked();

        // Not stored, so not shown: neither here nor in the runtime copy other windows read.
        root.read_with(cx, |r, _| {
            assert_eq!(r.toolbar_config().position, ToolbarPosition::Hidden);
            assert_eq!(r.toolbar_height(), 0.0);
        });
        cx.update(|_, cx| {
            let rt = cx.global::<crate::window_hub::AppRuntime>();
            assert_eq!(
                toolbar::load_from_settings(&rt.settings).position,
                ToolbarPosition::Hidden
            );
        });
        let stored = svc.store().settings().expect("settings");
        assert_eq!(
            toolbar::load_from_settings(&stored).position,
            ToolbarPosition::Hidden
        );
    }

    #[gpui::test]
    fn toolbar_menu_guards_modal_and_stale_dismiss_does_not_clobber_active_menu(
        cx: &mut gpui::TestAppContext,
    ) {
        let (root, cx) = test_root(cx);
        let win = cx.window_handle();

        cx.update_window(win, |_, window, cx| {
            root.update(cx, |r, cx| {
                // Open context menu normally.
                r.open_toolbar_context_menu(gpui::point(px(10.0), px(10.0)), window, cx);
                let first_id = match &r.active_menu {
                    Some(ActiveMenu::Toolbar { menu, .. }) => menu.entity_id(),
                    _ => panic!("expected first toolbar menu"),
                };
                assert!(r.focus_state(window, cx).blocks_content());

                // With a menu already open (blocks_content), opening another menu is refused.
                r.open_toolbar_context_menu(gpui::point(px(20.0), px(20.0)), window, cx);
                assert!(matches!(
                    &r.active_menu,
                    Some(ActiveMenu::Toolbar { menu, .. }) if menu.entity_id() == first_id
                ));

                // A dismiss event from a different (stale) menu entity ID must not clobber the active menu.
                let other_menu = cx.new(|cx| {
                    ContextMenu::new(Vec::new(), gpui::point(px(0.0), px(0.0)), r.palette, cx)
                });
                assert_ne!(other_menu.entity_id(), first_id);
                r.clear_toolbar_menu_if(other_menu.entity_id());
                assert!(matches!(
                    &r.active_menu,
                    Some(ActiveMenu::Toolbar { menu, .. }) if menu.entity_id() == first_id
                ));

                // Dismissing the matching ID clears it.
                r.clear_toolbar_menu_if(first_id);
                assert!(r.active_menu.is_none());

                // With a modal open (blocks_content), opening a toolbar menu is refused.
                r.run_action(Action::ShowAbout, window, cx);
                assert!(r.focus_state(window, cx).blocks_content());
                r.open_toolbar_context_menu(gpui::point(px(30.0), px(30.0)), window, cx);
                assert!(r.active_menu.is_none());
            });
        })
        .unwrap();
    }
}

#[cfg(test)]
mod height_tests {
    use super::*;

    #[test]
    fn resolved_toolbar_height_uses_measured_when_visible_and_zero_when_hidden() {
        assert_eq!(resolved_toolbar_height(false, None), 0.0);
        assert_eq!(resolved_toolbar_height(false, Some(64.0)), 0.0);
        assert_eq!(resolved_toolbar_height(true, None), TOOLBAR_HEIGHT);
        assert_eq!(resolved_toolbar_height(true, Some(0.0)), TOOLBAR_HEIGHT);
        assert_eq!(resolved_toolbar_height(true, Some(-5.0)), TOOLBAR_HEIGHT);
        assert_eq!(
            resolved_toolbar_height(true, Some(f32::NAN)),
            TOOLBAR_HEIGHT
        );
        assert_eq!(resolved_toolbar_height(true, Some(64.0)), 64.0);
    }
}

#[cfg(test)]
mod apply_on_commit_tests {
    /// The toolbar a window shows is the stored one. A toolbar change reaches this window, and
    /// every other window, only through the store's settings event (the settings reload), never
    /// by writing a settings copy before the store has the change.
    #[test]
    fn toolbar_code_never_writes_a_settings_copy_ahead_of_the_store() {
        let src = include_str!("toolbar.rs");
        let code = src
            .split("#[cfg(all(test, not(windows)))]")
            .next()
            .unwrap_or(src);
        for needle in [
            concat!("update_settings", "_optimistic"),
            concat!("make_mut(&mut ", "self.settings)"),
        ] {
            assert!(
                !code.contains(needle),
                "toolbar.rs writes `{needle}` before the store write has committed"
            );
        }
    }
}
