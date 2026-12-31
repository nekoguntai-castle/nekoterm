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
use crate::ui::scale::T_CAPTION;
use crate::ui::toolbar::{
    TOOLBAR_HEIGHT, ToolbarHooks, ToolbarLiveState, ToolbarLogState, build_dropdown_menu,
    render_toolbar,
};
use nekoterm_store::quick_commands::{content_fingerprint, has_line_break};
use nekoterm_store::toolbar::{
    self, ToolbarConfig, ToolbarItemKind, ToolbarLabelMode, ToolbarPosition, ToolbarWidgetKind,
};
use std::collections::{HashMap, HashSet};

/// A one-step toolbar edit (a right-click menu choice, the toggle). It is kept as the edit itself
/// until its write starts, so it applies to what the writes before it really left, not to a
/// guess made when it was asked (an editor Done before it may still be withdrawn or refused).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum ToolbarStep {
    Toggle,
    Hide,
    LabelMode(ToolbarLabelMode),
}

impl ToolbarStep {
    fn apply(self, c: &mut ToolbarConfig) {
        match self {
            ToolbarStep::Toggle => {
                c.position = match c.position {
                    ToolbarPosition::Hidden => ToolbarPosition::Top,
                    ToolbarPosition::Top => ToolbarPosition::Hidden,
                }
            }
            ToolbarStep::Hide => c.position = ToolbarPosition::Hidden,
            ToolbarStep::LabelMode(m) => c.label_mode = m,
        }
    }
}

/// What a toolbar write asks for.
#[derive(Clone)]
enum ToolbarChange {
    /// A one-step edit; its `opened` and `mine` are worked out when its write starts.
    Step(ToolbarStep),
    /// A change from `opened` to `mine` worked out by the asker (the customize editor's Done, or
    /// the answer to its "changed elsewhere" question).
    Edit {
        opened: ToolbarConfig,
        mine: ToolbarConfig,
    },
}

/// One toolbar write waiting for its turn (see `Root::commit_toolbar`).
#[derive(Clone)]
pub(super) struct ToolbarCommit {
    change: ToolbarChange,
    trust_records: Vec<String>,
    pick: Pick,
    /// The customize editor this is the Done of.
    editor: Option<gpui::EntityId>,
}

impl ToolbarCommit {
    /// What this write makes of `base`.
    fn mine_over(&self, base: &ToolbarConfig) -> ToolbarConfig {
        match &self.change {
            ToolbarChange::Step(step) => {
                let mut c = base.clone();
                step.apply(&mut c);
                c
            }
            ToolbarChange::Edit { mine, .. } => mine.clone(),
        }
    }

    /// Start this write over `base` (what the writes before it left).
    fn start(self, base: &ToolbarConfig) -> ToolbarRun {
        let (opened, mine) = match self.change {
            ToolbarChange::Step(step) => {
                let mut mine = base.clone();
                step.apply(&mut mine);
                (base.clone(), mine)
            }
            ToolbarChange::Edit { opened, mine } => (opened, mine),
        };
        ToolbarRun {
            opened,
            mine,
            trust_records: self.trust_records,
            pick: self.pick,
            editor: self.editor,
        }
    }
}

/// A toolbar write that has started: what it changes from and to is fixed.
#[derive(Clone)]
pub(super) struct ToolbarRun {
    opened: ToolbarConfig,
    mine: ToolbarConfig,
    trust_records: Vec<String>,
    pick: Pick,
    editor: Option<gpui::EntityId>,
}

/// What one toolbar write stored, read back inside the same settings transaction: the toolbar
/// and the binding trust records together, so a button it trusted is shown with its trust.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct StoredToolbar {
    config: ToolbarConfig,
    trust_records: Vec<String>,
}

/// How a toolbar write ended (see `Root::commit_toolbar`).
enum ToolbarSave {
    /// Written: what this write stored (the store's settings event brings it to every window).
    Saved(StoredToolbar),
    /// Fields changed on both sides; nothing written.
    Ask(Vec<String>),
    /// The merged toolbar is not valid; nothing written. A customize editor stays open so it can
    /// be fixed or cancelled.
    Invalid(String),
    /// No store is open (the error screen); nothing written and nothing can be. A customize
    /// editor closes.
    NoStore,
}

/// A stored toolbar this window shows until the settings reload it asked for lands.
#[derive(Clone, Debug, PartialEq)]
struct AwaitingReload {
    stored: StoredToolbar,
    /// The generation of the settings reload requested right after the commit. A reload with
    /// this generation or a later one was requested after the commit, so it was read after it;
    /// one always comes, also for a write that changed nothing.
    clear_at: u64,
}

/// This window's own toolbar writes: queued, running, and stored but not yet reloaded. It is the
/// one owner of "what this window's toolbar edits are going to make the toolbar", so a second
/// quick edit builds on the first one instead of on the stored value it is about to overtake.
#[derive(Default)]
pub(super) struct ToolbarWrites {
    /// The writes, one at a time in the order asked.
    queue: crate::edit_merge::Serial<ToolbarCommit>,
    /// The `mine` of the write running now (`None` when none runs).
    running: Option<ToolbarConfig>,
    /// The latest toolbar one of these writes stored, until the reload it asked for lands.
    awaiting: Option<AwaitingReload>,
}

impl ToolbarWrites {
    /// Ask for `job`; returns it, started, when it may start now. `current` is the toolbar the
    /// window's settings copy holds.
    fn ask(&mut self, job: ToolbarCommit, current: &ToolbarConfig) -> Option<ToolbarRun> {
        let start = self.queue.push(job)?;
        Some(self.start(start, current))
    }

    fn start(&mut self, job: ToolbarCommit, current: &ToolbarConfig) -> ToolbarRun {
        // Nothing runs now: the writes before this one have ended, and what they stored is
        // `awaiting` until its reload lands.
        let base = self.awaiting.as_ref().map_or(current, |a| &a.stored.config);
        let run = job.start(base);
        self.running = Some(run.mine.clone());
        run
    }

    /// The running write ended. `saved` is what it stored and the generation of the reload
    /// requested after the commit (`None`: nothing stored, or no reload could be requested).
    /// Returns the next write, started.
    fn finish(
        &mut self,
        saved: Option<(StoredToolbar, u64)>,
        current: &ToolbarConfig,
    ) -> Option<ToolbarRun> {
        if let Some((stored, clear_at)) = saved {
            self.awaiting = Some(AwaitingReload { stored, clear_at });
        }
        self.running = None;
        let next = self.queue.finish()?;
        Some(self.start(next, current))
    }

    /// Drop the waiting writes that match `drop`.
    fn forget_waiting(&mut self, drop: impl Fn(&ToolbarCommit) -> bool) {
        self.queue.forget_waiting(drop);
    }

    /// A settings reload with `generation` was applied in this window. Returns whether the
    /// stored toolbar was forgotten (the reload, or a later one, carries it or something newer).
    fn reload_landed(&mut self, generation: u64) -> bool {
        let done = self
            .awaiting
            .as_ref()
            .is_some_and(|a| generation >= a.clear_at);
        if done {
            self.awaiting = None;
        }
        done
    }

    /// The store is gone (the error screen): no reload will come, and the settings copy is all
    /// there is.
    fn store_gone(&mut self) {
        self.awaiting = None;
    }

    /// What a new edit starts from: what the running write asks for, else what was stored and
    /// has not reloaded yet, else `current` (the settings copy); then each waiting write over it.
    fn base(&self, current: &ToolbarConfig) -> ToolbarConfig {
        let start = self
            .running
            .as_ref()
            .or(self.awaiting.as_ref().map(|a| &a.stored.config))
            .unwrap_or(current);
        self.queue
            .waiting()
            .fold(start.clone(), |b, j| j.mine_over(&b))
    }

    /// The toolbar stored by this window and not yet reloaded: shown in place of the settings
    /// copy, which is behind the store until the reload lands. Never a value not yet stored.
    fn shown(&self) -> Option<&ToolbarConfig> {
        self.awaiting.as_ref().map(|a| &a.stored.config)
    }

    /// A change was asked and is not stored yet (running or waiting its turn). The bar shows a
    /// mark meanwhile; once stored, the stored toolbar is shown (`shown`) and the mark goes.
    fn pending(&self) -> bool {
        self.running.is_some() || self.queue.waiting().next().is_some()
    }

    /// The trust records stored with `shown` (by the same transaction).
    fn trust_records(&self) -> Option<&[String]> {
        self.awaiting
            .as_ref()
            .map(|a| a.stored.trust_records.as_slice())
    }

    #[cfg(test)]
    fn is_idle(&self) -> bool {
        self.running.is_none() && self.awaiting.is_none() && self.queue.waiting().next().is_none()
    }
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
    pub(super) fn toolbar_config(&self) -> &ToolbarConfig {
        &self.toolbar_cfg
    }

    /// The toolbar this window shows: the one it stored itself and has not reloaded yet, else
    /// its settings copy. Both are stored values.
    pub(super) fn shown_toolbar(&self) -> &ToolbarConfig {
        self.toolbar_writes.shown().unwrap_or(&self.toolbar_cfg)
    }

    /// What a one-step edit or a customize editor starts from: what this window's own queued,
    /// running or not yet reloaded writes make the toolbar, else the settings copy.
    fn toolbar_edit_base(&self) -> ToolbarConfig {
        self.toolbar_writes.base(self.toolbar_config())
    }

    /// The binding trust records that go with the toolbar shown: those stored by the same write
    /// while it is shown ahead of its reload, else the settings copy's.
    pub(super) fn toolbar_trust_records(&self) -> Vec<String> {
        match self.toolbar_writes.trust_records() {
            Some(r) => r.to_vec(),
            None => binding_trust::records(&self.settings),
        }
    }

    /// A settings reload with `generation` was applied in this window (see
    /// `Root::on_global_reloaded`). Returns whether the toolbar shown changed.
    pub(super) fn toolbar_reload_landed(&mut self, generation: Option<u64>) -> bool {
        let Some(g) = generation else {
            return false;
        };
        let before = self.shown_toolbar().clone();
        self.toolbar_writes.reload_landed(g) && before != *self.shown_toolbar()
    }

    /// The store is gone (the error screen): no reload will come for a stored toolbar.
    pub(super) fn toolbar_store_gone(&mut self) {
        self.toolbar_writes.store_gone();
    }

    pub(super) fn toolbar_visible(&self) -> bool {
        self.toolbar_editor.is_some() || self.shown_toolbar().position == ToolbarPosition::Top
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
        // The same count the broadcast bar shows (`broadcast_summary`), not a second one.
        let broadcast_panes = self
            .broadcast_summary(cx)
            .map_or(0, |(_, summary)| summary.receiving);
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

        let cfg = self.shown_toolbar();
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
        let bar = render_toolbar(cfg, &live, &self.keymap, p, &hooks);
        let mut out = self.attach_toolbar_height_measure(bar, cx);
        if self.toolbar_writes.pending() {
            // The change was asked for and is not stored yet: the bar still shows the old one.
            out = out.child(
                div()
                    .id("toolbar-pending")
                    .absolute()
                    .top_0()
                    .right(px(8.0))
                    .h_full()
                    .flex()
                    .items_center()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child("Saving..."),
            );
        }
        Some(out)
    }

    /// A one-step change to the toolbar (a menu choice, the toggle). It is queued as the step
    /// itself and applied, when its write starts, to what this window's earlier writes left
    /// (`ToolbarWrites`), so a quick second click builds on the first one. The change is merged
    /// into what is stored (so a toolbar another window changed meanwhile keeps those changes) and
    /// written. Nothing is shown before the write commits; once it has, this window shows the
    /// toolbar it stored until the settings reload it asked for lands, and every other window
    /// takes it from the reload. A write that fails changes nothing shown and says so.
    fn edit_toolbar(&mut self, step: ToolbarStep, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_toolbar(
            ToolbarChange::Step(step),
            Vec::new(),
            Pick::Mine,
            None,
            window,
            cx,
        );
    }

    /// Ask for `change` to be laid over the toolbar stored now, inside the settings write.
    /// Commits run one at a time in the order they were asked (`ToolbarWrites`), so a quick
    /// second change can never be overtaken by the first one's write. With `Pick::Ask`, a field
    /// changed on both sides writes nothing and the user is asked. `editor` is the customize
    /// editor this is the Done of: it stays open until the save is settled, and only that editor
    /// is closed by the result.
    fn commit_toolbar(
        &mut self,
        change: ToolbarChange,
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
            change,
            trust_records,
            pick,
            editor,
        };
        if let Some(run) = self.toolbar_writes.ask(job, &self.toolbar_cfg) {
            self.run_toolbar_commit(run, window, cx);
        }
        // The pending mark shows from now until the change is stored.
        cx.notify();
    }

    fn is_toolbar_editor(&self, id: gpui::EntityId) -> bool {
        self.toolbar_editor
            .as_ref()
            .is_some_and(|(e, _)| e.entity_id() == id)
    }

    fn run_toolbar_commit(&mut self, run: ToolbarRun, window: &mut Window, cx: &mut Context<Self>) {
        let Some(svc) = app::services(cx) else {
            // No store (the error screen): nothing is written, so nothing changes.
            self.toolbar_commit_done(run, Ok(ToolbarSave::NoStore), window, cx);
            return;
        };
        let (o, m, recs, pick) = (
            run.opened.clone(),
            run.mine.clone(),
            run.trust_records.clone(),
            run.pick,
        );
        app::bg_in(
            window,
            cx,
            move || {
                let mut out = None;
                let r = svc.store().update_settings(|st| {
                    let stored = toolbar::load_from_settings(st);
                    let merged = merge_toolbar(&o, &m, &stored, pick);
                    if pick == Pick::Ask && !merged.conflicts.is_empty() {
                        out = Some(ToolbarSave::Ask(merged.conflicts));
                        return;
                    }
                    if let Err(why) = toolbar::validate_config(&merged.value) {
                        out = Some(ToolbarSave::Invalid(why));
                        return;
                    }
                    toolbar::save_to_settings(st, &merged.value);
                    binding_trust::apply(st, &recs);
                    // Read back the way every window reads them: the toolbar and its trust.
                    out = Some(ToolbarSave::Saved(StoredToolbar {
                        config: toolbar::load_from_settings(st),
                        trust_records: binding_trust::records(st),
                    }));
                });
                // The closure runs whenever the update succeeds, so `out` is always set here.
                r.map(|_| out.unwrap_or_else(|| ToolbarSave::Invalid("it was not written".into())))
            },
            move |root, r, window, cx| root.toolbar_commit_done(run, r, window, cx),
        );
    }

    fn toolbar_commit_done(
        &mut self,
        run: ToolbarRun,
        r: Result<ToolbarSave, nekoterm_store::Error>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor_here = run.editor.is_some_and(|id| self.is_toolbar_editor(id));
        if run.editor.is_some() && self.toolbar_saving == run.editor {
            self.toolbar_saving = None;
        }
        // Settle this write first: what is shown, and what the next edit starts from. A write
        // that committed asks for a settings reload of its own; the stored toolbar is shown
        // until that reload (or a later one) lands. Without one (no store any more) it is not
        // kept: nothing would end it.
        let saved = match &r {
            Ok(ToolbarSave::Saved(st)) => {
                crate::window_hub::reload_all(true, None, cx).map(|g| (st.clone(), g))
            }
            _ => None,
        };
        let shown_before = self.shown_toolbar().clone();
        let next = self.toolbar_writes.finish(saved, &self.toolbar_cfg);
        let mut resize = *self.shown_toolbar() != shown_before;
        match r {
            Ok(ToolbarSave::Saved(_)) => {
                // This window shows the stored toolbar from now (`ToolbarWrites::shown`); the
                // settings reload brings it to every window.
                if editor_here {
                    self.toolbar_editor = None;
                    resize = true;
                }
            }
            Ok(ToolbarSave::Ask(fields)) => {
                if editor_here {
                    self.ask_toolbar_conflict(fields, run, window, cx);
                }
            }
            Ok(ToolbarSave::Invalid(why)) => {
                self.toast(
                    ToastLevel::Error,
                    format!("The top toolbar could not be saved: {why}."),
                    cx,
                );
            }
            Ok(ToolbarSave::NoStore) => {
                // Nothing can be saved here: a customize editor closes rather than staying open
                // to ask again.
                if editor_here {
                    self.toolbar_editor = None;
                    resize = true;
                }
                self.toast(
                    ToastLevel::Error,
                    "The top toolbar was not saved: the settings store is not open.".to_string(),
                    cx,
                );
            }
            Err(e) => {
                self.toast(
                    ToastLevel::Error,
                    format!(
                        "Could not save top toolbar settings: {}",
                        app::describe_store_error(&e)
                    ),
                    cx,
                );
            }
        }
        if resize {
            self.measured.set(None);
            self.apply_sizes(window, cx);
        }
        cx.notify();
        self.sync_focus(window, cx);
        if let Some(next) = next {
            self.run_toolbar_commit(next, window, cx);
        }
    }

    /// The toolbar was changed elsewhere (another window, a sync) in something this editor also
    /// changed. The editor stays open; the question says which parts, and the choice saves.
    fn ask_toolbar_conflict(
        &mut self,
        fields: Vec<String>,
        run: ToolbarRun,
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
        let alt_run = run.clone();
        let spec = app::ConfirmSpec {
            title: "Top toolbar changed elsewhere".into(),
            message: format!(
                "The toolbar was changed somewhere else while you were customizing it: {list}. \
                 Keep your changes to these, or take the ones stored now? Everything else you \
                 did not change stays as it is stored."
            ),
            confirm_label: "Keep mine".into(),
            cancel_label: None,
            danger: false,
            starts_on_confirm: false,
            unattended: false,
            quiet_period: false,
            alt: Some(app::ConfirmAlt {
                label: "Use the stored ones".into(),
                then: Rc::new(move |window, cx| {
                    let j = alt_run.clone();
                    alt_this.update(cx, |root, cx| {
                        root.answer_toolbar_conflict(j, Pick::Stored, window, cx)
                    });
                }),
            }),
            details: Vec::new(),
            require_phrase: None,
            then: Rc::new(move |window, cx| {
                let j = run.clone();
                this.update(cx, |root, cx| {
                    root.answer_toolbar_conflict(j, Pick::Mine, window, cx)
                });
            }),
        };
        self.open_dialog(DialogKind::Confirm(spec), window, cx);
    }

    /// The answer to "Top toolbar changed elsewhere": the same change again, with `pick`.
    fn answer_toolbar_conflict(
        &mut self,
        run: ToolbarRun,
        pick: Pick,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.commit_toolbar(
            ToolbarChange::Edit {
                opened: run.opened,
                mine: run.mine,
            },
            run.trust_records,
            pick,
            run.editor,
            window,
            cx,
        );
    }

    pub(super) fn toggle_toolbar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.edit_toolbar(ToolbarStep::Toggle, window, cx);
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
        // Opened while this window's own toolbar change is still being written: start from that
        // change, so Done does not take it for one made elsewhere.
        let cfg = initial.unwrap_or_else(|| self.toolbar_edit_base());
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
                        ToolbarChange::Edit {
                            opened,
                            mine: config.clone(),
                        },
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
                    this.toolbar_writes.forget_waiting(|j| j.editor.is_some());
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
        let cfg = self.shown_toolbar();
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
        let cfg = self.shown_toolbar();
        let mark = |active: bool, label: &str| {
            if active {
                format!("\u{2713} {label}")
            } else {
                format!("   {label}")
            }
        };
        let items = vec![
            MenuItem::new("customize", "Customize top toolbar..."),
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
            MenuItem::new("hide", "Hide top toolbar").separator(),
        ];
        let p = self.palette;
        let menu = cx.new(|cx| ContextMenu::new(items, pos, p, cx));
        let sub = cx.subscribe_in(&menu, window, |this, m, ev: &MenuEvent, window, cx| {
            this.clear_toolbar_menu_if(m.entity_id());
            if let MenuEvent::Chosen(id) = ev {
                match id.as_str() {
                    "customize" => this.open_toolbar_editor(None, window, cx),
                    "icons" => {
                        this.edit_toolbar(
                            ToolbarStep::LabelMode(ToolbarLabelMode::Icons),
                            window,
                            cx,
                        );
                    }
                    "both" => {
                        this.edit_toolbar(
                            ToolbarStep::LabelMode(ToolbarLabelMode::IconsAndLabels),
                            window,
                            cx,
                        );
                    }
                    "labels" => {
                        this.edit_toolbar(
                            ToolbarStep::LabelMode(ToolbarLabelMode::Labels),
                            window,
                            cx,
                        );
                    }
                    "hide" => {
                        this.edit_toolbar(ToolbarStep::Hide, window, cx);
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
                    .is_some_and(|r| self.toolbar_trust_records().contains(r))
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
                    cancel_label: None,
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
        if self.toolbar_trust_records().contains(&rec) {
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
            cancel_label: None,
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
        let records = self.toolbar_trust_records();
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
                    cancel_label: None,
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
        let records = self.toolbar_trust_records();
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
                    cancel_label: None,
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
                        "Text was not sent: this pane is Watch only (typing is not sent)."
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
                        cancel_label: None,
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
                    cancel_label: None,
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

    pub(super) fn deliver_send_text(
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
                let mut st = (*r.settings).clone();
                let mut cfg = toolbar::load_from_settings(&st);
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
                toolbar::save_to_settings(&mut st, &cfg);
                binding_trust::apply(&mut st, &[rec]);
                r.set_settings(Arc::new(st));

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
                let theme = r.renderer_theme(&tid, &settings);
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
                let theme = r.renderer_theme(&tid, &settings);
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

    /// Choose `id` from the toolbar's right-click menu, as a click would (the menu's event).
    fn choose_from_toolbar_menu(root: &Entity<Root>, id: &str, cx: &mut VisualTestContext) {
        let win = cx.window_handle();
        cx.update_window(win, |_, window, cx| {
            root.update(cx, |r, cx| {
                r.open_toolbar_context_menu(gpui::point(px(10.0), px(10.0)), window, cx);
                let Some(ActiveMenu::Toolbar { menu, .. }) = &r.active_menu else {
                    panic!("toolbar menu did not open");
                };
                menu.update(cx, |_, cx| cx.emit(MenuEvent::Chosen(id.to_string())));
            });
        })
        .unwrap();
    }

    fn run_root_action(root: &Entity<Root>, act: Action, cx: &mut VisualTestContext) {
        let win = cx.window_handle();
        cx.update_window(win, |_, window, cx| {
            root.update(cx, |r, cx| r.run_action(act, window, cx));
        })
        .unwrap();
    }

    fn stored_toolbar(cx: &mut VisualTestContext) -> ToolbarConfig {
        let svc = cx.update(|_, cx| app::services(cx)).expect("services");
        toolbar::load_from_settings(&svc.store().settings().expect("settings"))
    }

    /// Two quick toggles (the second asked before the first one's reload) end where they began:
    /// the second acts on what the first will store, not on the stored value it overtakes.
    #[gpui::test]
    fn two_quick_toolbar_toggles_end_hidden(cx: &mut gpui::TestAppContext) {
        let (root, cx) = test_root(cx);
        run_root_action(&root, Action::ToggleToolbar, cx);
        run_root_action(&root, Action::ToggleToolbar, cx);
        cx.run_until_parked();
        assert_eq!(stored_toolbar(cx).position, ToolbarPosition::Hidden);
        root.read_with(cx, |r, _| {
            assert_eq!(r.toolbar_config().position, ToolbarPosition::Hidden);
            assert!(!r.toolbar_visible());
            assert!(r.toolbar_writes.is_idle(), "nothing left once reloaded");
        });
    }

    /// "Hide toolbar" from the menu, then the toggle shortcut before the reload: the bar is shown.
    #[gpui::test]
    fn hide_from_menu_then_toggle_before_the_reload_shows_the_bar(cx: &mut gpui::TestAppContext) {
        let (root, cx) = test_root(cx);
        run_root_action(&root, Action::ToggleToolbar, cx);
        cx.run_until_parked();
        assert_eq!(stored_toolbar(cx).position, ToolbarPosition::Top);

        choose_from_toolbar_menu(&root, "hide", cx);
        run_root_action(&root, Action::ToggleToolbar, cx);
        cx.run_until_parked();
        assert_eq!(stored_toolbar(cx).position, ToolbarPosition::Top);
        root.read_with(cx, |r, _| {
            assert_eq!(r.toolbar_config().position, ToolbarPosition::Top);
            assert!(r.toolbar_visible());
        });
    }

    /// A write that fails while the next click waits behind it leaves nothing behind for that
    /// click to build on: the store refuses the first write (icons only) and takes the second.
    #[gpui::test]
    fn failed_toolbar_write_between_two_clicks_leaves_no_stale_base(cx: &mut gpui::TestAppContext) {
        let (root, cx) = test_root(cx);
        let svc = cx.update(|_, cx| app::services(cx)).expect("services");
        svc.store()
            .with_raw_for_tests(|c| {
                c.execute_batch(
                    "CREATE TRIGGER refuse_icons_insert BEFORE INSERT ON settings \
                     WHEN NEW.key = 'ui.toolbar' AND NEW.value LIKE '%\"icons\"%' \
                     BEGIN SELECT RAISE(ABORT, 'refused'); END; \
                     CREATE TRIGGER refuse_icons_update BEFORE UPDATE ON settings \
                     WHEN NEW.key = 'ui.toolbar' AND NEW.value LIKE '%\"icons\"%' \
                     BEGIN SELECT RAISE(ABORT, 'refused'); END;",
                )
            })
            .expect("install refusing triggers");
        // Both asked before either is written: the second waits behind the first.
        choose_from_toolbar_menu(&root, "icons", cx);
        run_root_action(&root, Action::ToggleToolbar, cx);
        cx.run_until_parked();
        let stored = stored_toolbar(cx);
        assert_eq!(stored.position, ToolbarPosition::Top);
        assert_eq!(stored.label_mode, ToolbarLabelMode::IconsAndLabels);
        root.read_with(cx, |r, _| {
            assert!(r.toolbar_writes.is_idle(), "nothing left once reloaded");
            assert_eq!(r.shown_toolbar(), &stored);
        });
    }

    /// A write that commits asks for a settings reload of its own, so the toolbar it stored is
    /// shown until a reload read after the commit lands, and one always comes.
    #[gpui::test]
    fn a_committed_toolbar_write_asks_for_its_own_reload(cx: &mut gpui::TestAppContext) {
        let (root, cx) = test_root(cx);
        let win = cx.window_handle();
        cx.update_window(win, |_, window, cx| {
            root.update(cx, |r, cx| {
                let hidden = r.toolbar_config().clone();
                let mut top = hidden.clone();
                top.position = ToolbarPosition::Top;
                let job = ToolbarCommit {
                    change: ToolbarChange::Step(ToolbarStep::Toggle),
                    trust_records: Vec::new(),
                    pick: Pick::Mine,
                    editor: None,
                };
                let run = r.toolbar_writes.ask(job, &hidden).expect("starts now");
                assert_eq!(run.mine, top);
                let before = crate::window_hub::current_read_gen(cx);
                let stored = StoredToolbar {
                    config: top.clone(),
                    trust_records: Vec::new(),
                };
                r.toolbar_commit_done(run, Ok(ToolbarSave::Saved(stored)), window, cx);
                assert!(
                    crate::window_hub::current_read_gen(cx) > before,
                    "the commit asks for a reload"
                );
                assert_eq!(r.shown_toolbar(), &top);
            });
        })
        .unwrap();
        cx.run_until_parked();
        root.read_with(cx, |r, _| {
            assert!(
                r.toolbar_writes.is_idle(),
                "the reload it asked for ends the wait"
            );
        });
    }

    /// A button the Done trusted runs without asking again while the window shows the stored
    /// toolbar ahead of the reload: the trust stored by the same write comes with it.
    #[gpui::test]
    fn a_button_trusted_by_the_stored_write_runs_before_the_reload(cx: &mut gpui::TestAppContext) {
        let (root, cx) = test_root(cx);
        let win = cx.window_handle();
        cx.update_window(win, |_, window, cx| {
            root.update(cx, |r, cx| {
                let act = Action::SendText {
                    text: "uname -a".into(),
                    enter: true,
                };
                let svc = app::services(cx).expect("services");
                let fp = svc.trust_key().send_text_fingerprint("uname -a", true);
                let rec = binding_trust::toolbar_record(&act, &fp);
                let opened = r.toolbar_config().clone();
                let mut mine = opened.clone();
                mine.position = ToolbarPosition::Top;
                mine.add_item(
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
                let job = ToolbarCommit {
                    change: ToolbarChange::Edit {
                        opened: opened.clone(),
                        mine: mine.clone(),
                    },
                    trust_records: vec![rec.clone()],
                    pick: Pick::Ask,
                    editor: None,
                };
                let run = r.toolbar_writes.ask(job, &opened).expect("starts now");
                // What the transaction stored: the toolbar and, with it, the trust record.
                let stored = StoredToolbar {
                    config: mine,
                    trust_records: vec![rec.clone()],
                };
                r.toolbar_commit_done(run, Ok(ToolbarSave::Saved(stored)), window, cx);
                r.run_toolbar_action(act, window, cx);
                assert!(
                    !r.modals
                        .iter()
                        .any(|m| matches!(m.role, ModalRole::ShortcutTrust(_))),
                    "the button was trusted by the write that stored it"
                );
            });
        })
        .unwrap();
    }

    /// An editor Done withdrawn by Cancel is not what a one-step edit queued behind it, or an
    /// editor opened after, starts from.
    #[gpui::test]
    fn a_cancelled_done_is_not_the_base_of_an_edit_queued_behind_it(cx: &mut gpui::TestAppContext) {
        let (root, cx) = test_root(cx);
        run_root_action(&root, Action::CustomizeToolbar, cx);
        cx.run_until_parked();
        let ed = root
            .read_with(cx, |r, _| r.toolbar_editor.as_ref().map(|(e, _)| e.clone()))
            .expect("toolbar editor open");
        // A toggle runs; the Done waits behind it; a second toggle waits behind the Done.
        run_root_action(&root, Action::ToggleToolbar, cx);
        let mut mine = ed.read_with(cx, |e, _| e.config().clone());
        mine.label_mode = ToolbarLabelMode::Icons;
        ed.update(cx, |_, cx| {
            cx.emit(ToolbarEditorEvent::Done {
                config: mine,
                trusted_external: Vec::new(),
            })
        });
        run_root_action(&root, Action::ToggleToolbar, cx);
        ed.update(cx, |e, cx| e.emit_cancel(cx));
        run_root_action(&root, Action::CustomizeToolbar, cx);
        cx.run_until_parked();
        let ed = root
            .read_with(cx, |r, _| r.toolbar_editor.as_ref().map(|(e, _)| e.clone()))
            .expect("toolbar editor open again");
        ed.read_with(cx, |e, _| {
            assert_eq!(
                e.original().label_mode,
                ToolbarLabelMode::IconsAndLabels,
                "the cancelled Done's change is not the base"
            );
        });
        let stored = stored_toolbar(cx);
        assert_eq!(stored.label_mode, ToolbarLabelMode::IconsAndLabels);
        assert_eq!(stored.position, ToolbarPosition::Hidden);
    }

    /// Customize opened while this window's menu change is still being written starts from that
    /// change, so Done does not ask about the user's own change as one made elsewhere.
    #[gpui::test]
    fn customize_opened_during_a_menu_change_starts_from_it(cx: &mut gpui::TestAppContext) {
        let (root, cx) = test_root(cx);
        choose_from_toolbar_menu(&root, "labels", cx);
        run_root_action(&root, Action::CustomizeToolbar, cx);
        cx.run_until_parked();
        let ed = root
            .read_with(cx, |r, _| r.toolbar_editor.as_ref().map(|(e, _)| e.clone()))
            .expect("toolbar editor open");
        let mut mine = ed.read_with(cx, |e, _| {
            assert_eq!(e.original().label_mode, ToolbarLabelMode::Labels);
            e.config().clone()
        });
        mine.label_mode = ToolbarLabelMode::Icons;
        ed.update(cx, |_, cx| {
            cx.emit(ToolbarEditorEvent::Done {
                config: mine,
                trusted_external: Vec::new(),
            })
        });
        cx.run_until_parked();
        root.read_with(cx, |r, _| {
            assert!(r.modals.is_empty(), "no 'changed elsewhere' question");
            assert!(r.toolbar_editor.is_none());
        });
        let stored = stored_toolbar(cx);
        assert_eq!(stored.label_mode, ToolbarLabelMode::Icons);
        assert_eq!(stored.position, ToolbarPosition::Top);
    }

    /// Done from a hidden toolbar: the bar stays shown from Done to the reload (no collapse and
    /// reappear in between).
    #[gpui::test]
    fn customize_done_from_hidden_never_collapses_the_bar(cx: &mut gpui::TestAppContext) {
        let (root, cx) = test_root(cx);
        run_root_action(&root, Action::CustomizeToolbar, cx);
        cx.run_until_parked();
        let ed = root
            .read_with(cx, |r, _| r.toolbar_editor.as_ref().map(|(e, _)| e.clone()))
            .expect("toolbar editor open");
        let seen = Rc::new(std::cell::RefCell::new(Vec::new()));
        let rec = seen.clone();
        let _obs = cx.update(|_, cx| {
            cx.observe(&root, move |r, cx| {
                rec.borrow_mut().push(r.read(cx).toolbar_visible());
            })
        });
        ed.update(cx, |e, cx| e.emit_done(cx));
        cx.run_until_parked();
        root.read_with(cx, |r, _| {
            assert!(r.toolbar_editor.is_none());
            assert_eq!(r.toolbar_config().position, ToolbarPosition::Top);
        });
        let seen = seen.borrow();
        assert!(!seen.is_empty());
        assert!(
            seen.iter().all(|v| *v),
            "the bar was hidden between Done and the reload: {seen:?}"
        );
    }

    /// With no store (the error screen), Done closes the editor and says once that nothing was saved.
    #[gpui::test]
    fn customize_done_without_a_store_closes_the_editor_with_one_toast(
        cx: &mut gpui::TestAppContext,
    ) {
        let (root, cx) = test_root(cx);
        run_root_action(&root, Action::CustomizeToolbar, cx);
        cx.run_until_parked();
        let ed = root
            .read_with(cx, |r, _| r.toolbar_editor.as_ref().map(|(e, _)| e.clone()))
            .expect("toolbar editor open");
        cx.update(|_, cx| {
            cx.remove_global::<Services>();
        });
        ed.update(cx, |e, cx| e.emit_done(cx));
        cx.run_until_parked();
        ed.update(cx, |e, cx| e.emit_done(cx));
        cx.run_until_parked();
        root.read_with(cx, |r, cx| {
            assert!(r.toolbar_editor.is_none(), "the editor closes");
            assert_eq!(r.toasts.read(cx).items().len(), 1);
            assert_eq!(r.toolbar_config().position, ToolbarPosition::Hidden);
        });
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

    #[gpui::test]
    fn set_settings_keeps_cached_toolbar_config_in_sync(cx: &mut gpui::TestAppContext) {
        let (root, cx) = test_root(cx);
        root.read_with(cx, |r, _| {
            assert_eq!(r.toolbar_config().position, ToolbarPosition::Hidden);
            assert!(!r.toolbar_visible());
            assert_eq!(r.toolbar_height(), 0.0);
        });

        root.update(cx, |r, _| {
            let mut s = (*r.settings).clone();
            let mut cfg = toolbar::load_from_settings(&s);
            cfg.position = ToolbarPosition::Top;
            cfg.label_mode = ToolbarLabelMode::IconsAndLabels;
            toolbar::save_to_settings(&mut s, &cfg);
            r.set_settings(Arc::new(s));
        });

        root.read_with(cx, |r, _| {
            assert_eq!(r.toolbar_config().position, ToolbarPosition::Top);
            assert_eq!(
                r.toolbar_config().label_mode,
                ToolbarLabelMode::IconsAndLabels
            );
            assert!(r.toolbar_visible());
            assert_eq!(r.toolbar_height(), TOOLBAR_HEIGHT);
        });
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

    /// The window code writes a toolbar into settings in one place only: inside the store's
    /// settings update in `run_toolbar_commit`. A source scan, not a proof: it reads the listed
    /// files (a new file under `root/` must be added here) up to their first test module, and
    /// looks for the toolbar writer and the toolbar's settings key by name. The behaviour tests
    /// are the real guard.
    #[test]
    fn the_window_writes_a_toolbar_into_settings_only_inside_the_store_update() {
        let files = [
            ("root.rs", include_str!("../root.rs")),
            ("root/ctx_menu.rs", include_str!("ctx_menu.rs")),
            ("root/external.rs", include_str!("external.rs")),
            ("root/layouts.rs", include_str!("layouts.rs")),
            ("root/left.rs", include_str!("left.rs")),
            ("root/look.rs", include_str!("look.rs")),
            ("root/quick.rs", include_str!("quick.rs")),
            ("root/strip.rs", include_str!("strip.rs")),
            ("root/tab_menu.rs", include_str!("tab_menu.rs")),
            ("root/tmux.rs", include_str!("tmux.rs")),
            ("root/toolbar.rs", include_str!("toolbar.rs")),
        ]
        .map(|(name, src)| (name, src.replace("\r\n", "\n")));
        let needles = [
            concat!("save_to", "_settings("),
            concat!("toolbar::SETTING", "_KEY"),
            concat!("ui_keys::", "TOOLBAR"),
            concat!("\"", "ui.toolbar\""),
        ];
        let mut found = Vec::new();
        for &(name, ref src) in &files {
            // Code before the first test module only.
            let end = [
                "\n#[cfg(test)]\nmod ",
                "\n#[cfg(all(test, not(windows)))]\nmod ",
            ]
            .iter()
            .filter_map(|m| src.find(m))
            .min()
            .unwrap_or(src.len());
            let code = &src[..end];
            for needle in needles {
                for (at, _) in code.match_indices(needle) {
                    found.push((name, at, code));
                }
            }
        }
        assert_eq!(
            found.len(),
            1,
            "toolbar written into settings in {} places",
            found.len()
        );
        let (name, at, code) = found[0];
        assert_eq!(name, "root/toolbar.rs");
        let before = &code[..at];
        let update = before
            .rfind("update_settings(|st|")
            .expect("inside a store update");
        // No function starts between the update and the write (comments do not count).
        let starts_fn = before[update..].lines().any(|l| {
            let l = l.trim_start();
            !l.starts_with("//")
                && ["fn ", "pub fn ", "pub(super) fn ", "pub(crate) fn "]
                    .iter()
                    .any(|p| l.starts_with(p))
        });
        assert!(
            !starts_fn,
            "the toolbar write is not inside the store's settings update"
        );
    }
}

#[cfg(test)]
mod writes_tests {
    use super::*;

    fn cfg(position: ToolbarPosition, label_mode: ToolbarLabelMode) -> ToolbarConfig {
        ToolbarConfig {
            position,
            label_mode,
            ..Default::default()
        }
    }

    fn step(s: ToolbarStep) -> ToolbarCommit {
        ToolbarCommit {
            change: ToolbarChange::Step(s),
            trust_records: Vec::new(),
            pick: Pick::Mine,
            editor: None,
        }
    }

    fn done(opened: &ToolbarConfig, mine: &ToolbarConfig, editor: u64) -> ToolbarCommit {
        ToolbarCommit {
            change: ToolbarChange::Edit {
                opened: opened.clone(),
                mine: mine.clone(),
            },
            trust_records: Vec::new(),
            pick: Pick::Ask,
            editor: Some(gpui::EntityId::from(editor)),
        }
    }

    fn stored(c: &ToolbarConfig) -> StoredToolbar {
        StoredToolbar {
            config: c.clone(),
            trust_records: Vec::new(),
        }
    }

    const HIDDEN: ToolbarPosition = ToolbarPosition::Hidden;
    const TOP: ToolbarPosition = ToolbarPosition::Top;
    const BOTH: ToolbarLabelMode = ToolbarLabelMode::IconsAndLabels;
    const ICONS: ToolbarLabelMode = ToolbarLabelMode::Icons;

    /// Audit 3 P12: a toolbar change is "pending" from the moment it is asked until it is
    /// stored; the bar shows a mark for that, and drops it once the stored toolbar is shown.
    #[test]
    fn a_toolbar_change_is_pending_until_it_is_stored() {
        let hidden = cfg(HIDDEN, BOTH);
        let top = cfg(TOP, BOTH);
        let mut w = ToolbarWrites::default();
        assert!(!w.pending());
        w.ask(step(ToolbarStep::Toggle), &hidden);
        assert!(w.pending(), "running");
        w.ask(step(ToolbarStep::Toggle), &hidden);
        assert!(w.finish(Some((stored(&top), 5)), &hidden).is_some());
        assert!(w.pending(), "the second one still runs");
        assert!(w.finish(Some((stored(&hidden), 6)), &hidden).is_none());
        assert!(!w.pending(), "stored: the bar shows it, no mark");
        // A write that failed ends the wait too.
        let mut w = ToolbarWrites::default();
        w.ask(step(ToolbarStep::Toggle), &hidden);
        assert!(w.finish(None, &hidden).is_none());
        assert!(!w.pending());
    }

    #[test]
    fn a_second_toggle_builds_on_the_first_one() {
        let hidden = cfg(HIDDEN, BOTH);
        let top = cfg(TOP, BOTH);
        let mut w = ToolbarWrites::default();
        assert_eq!(w.base(&hidden), hidden);
        let a = w
            .ask(step(ToolbarStep::Toggle), &hidden)
            .expect("starts now");
        assert_eq!((&a.opened, &a.mine), (&hidden, &top));
        assert_eq!(w.base(&hidden), top);
        assert!(
            w.ask(step(ToolbarStep::Toggle), &hidden).is_none(),
            "waits its turn"
        );
        assert_eq!(w.base(&hidden), hidden);
        assert_eq!(w.shown(), None, "nothing is shown before it is stored");

        // A is stored and asked for reload 5; B starts from what A stored.
        let b = w
            .finish(Some((stored(&top), 5)), &hidden)
            .expect("B starts");
        assert_eq!((&b.opened, &b.mine), (&top, &hidden));
        assert_eq!(w.shown(), Some(&top));
    }

    /// Toggle A (to Top) and B (back to Hidden): once B is stored, the reload A asked for, which
    /// may carry Top, does not end the wait, so the bar does not flash; B's own reload does.
    #[test]
    fn an_intermediate_reload_does_not_end_the_wait_for_the_last_write() {
        let hidden = cfg(HIDDEN, BOTH);
        let top = cfg(TOP, BOTH);
        let mut w = ToolbarWrites::default();
        w.ask(step(ToolbarStep::Toggle), &hidden);
        w.ask(step(ToolbarStep::Toggle), &hidden);
        assert!(w.finish(Some((stored(&top), 5)), &hidden).is_some());
        // B stored and asked for reload 6; the window's settings copy is still the old Hidden,
        // equal to what B stored, and that ends nothing.
        assert!(w.finish(Some((stored(&hidden), 6)), &hidden).is_none());
        assert_eq!(w.shown(), Some(&hidden));
        // Reload 5 (read after A, maybe before B) lands holding Top: still Hidden shown.
        assert!(!w.reload_landed(5));
        assert_eq!(w.shown(), Some(&hidden));
        assert!(w.reload_landed(6));
        assert!(w.is_idle());
    }

    /// Another writer's change carried by reloads numbered before ours ends nothing early, and
    /// the wait still ends: the reload this window asked for always comes, whatever it holds.
    #[test]
    fn a_foreign_change_before_the_commit_point_does_not_leave_the_stored_toolbar_stuck() {
        let hidden = cfg(HIDDEN, BOTH);
        let top = cfg(TOP, BOTH);
        let mut w = ToolbarWrites::default();
        w.ask(step(ToolbarStep::Toggle), &hidden);
        w.finish(Some((stored(&top), 7)), &hidden);
        // Reload 6 (requested before the commit) holds another window's change: not ours yet.
        assert!(!w.reload_landed(6));
        assert_eq!(w.shown(), Some(&top));
        // Reload 7 holds ours and anything newer: the settings copy is the truth now.
        assert!(w.reload_landed(7));
        assert_eq!(w.shown(), None);
    }

    /// A later reload superseding the requested one (the requested one is then never applied)
    /// ends the wait too.
    #[test]
    fn a_later_reload_ends_the_wait() {
        let hidden = cfg(HIDDEN, BOTH);
        let top = cfg(TOP, BOTH);
        let mut w = ToolbarWrites::default();
        w.ask(step(ToolbarStep::Toggle), &hidden);
        w.finish(Some((stored(&top), 7)), &hidden);
        assert!(w.reload_landed(9));
        assert!(w.is_idle());
    }

    /// A write that changed nothing sends no settings event, but still asked for its reload.
    #[test]
    fn a_write_that_changed_nothing_ends_with_its_own_reload() {
        let hidden = cfg(HIDDEN, BOTH);
        let mut w = ToolbarWrites::default();
        let run = w
            .ask(step(ToolbarStep::LabelMode(BOTH)), &hidden)
            .expect("starts now");
        assert_eq!(run.opened, run.mine);
        w.finish(Some((stored(&hidden), 3)), &hidden);
        assert_eq!(w.shown(), Some(&hidden));
        assert!(w.reload_landed(3));
        assert!(w.is_idle());
    }

    #[test]
    fn a_failed_last_write_leaves_no_base() {
        let hidden = cfg(HIDDEN, BOTH);
        let mut w = ToolbarWrites::default();
        assert!(w.ask(step(ToolbarStep::Toggle), &hidden).is_some());
        assert!(w.finish(None, &hidden).is_none());
        assert!(w.is_idle());
        assert_eq!(w.base(&hidden), hidden);
        assert_eq!(w.shown(), None);
    }

    #[test]
    fn a_failed_write_after_a_stored_one_keeps_the_stored_one_until_its_reload() {
        let hidden = cfg(HIDDEN, BOTH);
        let top = cfg(TOP, BOTH);
        let mut w = ToolbarWrites::default();
        w.ask(step(ToolbarStep::Toggle), &hidden);
        w.ask(step(ToolbarStep::LabelMode(ICONS)), &hidden);
        assert!(w.finish(Some((stored(&top), 4)), &hidden).is_some());
        assert!(w.finish(None, &hidden).is_none());
        assert_eq!(w.base(&hidden), top);
        assert_eq!(w.shown(), Some(&top));
        assert!(w.reload_landed(4));
        assert!(w.is_idle());
    }

    /// A one-step edit queued behind an editor Done is applied, when it starts, to what was
    /// really stored before it: a withdrawn Done is not part of it.
    #[test]
    fn a_withdrawn_done_is_not_the_base_of_a_step_behind_it() {
        let hidden = cfg(HIDDEN, BOTH);
        let top = cfg(TOP, BOTH);
        let edited = cfg(TOP, ICONS);
        let mut w = ToolbarWrites::default();
        w.ask(step(ToolbarStep::Toggle), &hidden);
        assert!(w.ask(done(&top, &edited, 1), &hidden).is_none());
        assert!(w.ask(step(ToolbarStep::Hide), &hidden).is_none());
        assert_eq!(w.base(&hidden), cfg(HIDDEN, ICONS));
        w.forget_waiting(|j| j.editor.is_some());
        assert_eq!(w.base(&hidden), hidden, "the Done's label is gone");
        let t = w
            .finish(Some((stored(&top), 2)), &hidden)
            .expect("the step starts");
        assert_eq!((&t.opened, &t.mine), (&top, &hidden));
        assert_eq!(w.base(&hidden), hidden);
    }

    /// Same for a Done that comes back with a question (nothing written): the step behind it
    /// starts from what was stored, not from the Done's change.
    #[test]
    fn a_step_behind_a_refused_done_starts_from_what_was_stored() {
        let hidden = cfg(HIDDEN, BOTH);
        let edited = cfg(TOP, ICONS);
        let mut w = ToolbarWrites::default();
        let e = w
            .ask(done(&hidden, &edited, 1), &hidden)
            .expect("starts now");
        assert_eq!(e.mine, edited);
        w.ask(step(ToolbarStep::Toggle), &hidden);
        let t = w.finish(None, &hidden).expect("the step starts");
        assert_eq!((&t.opened, &t.mine), (&hidden, &cfg(TOP, BOTH)));
    }

    #[test]
    fn the_stored_trust_records_go_with_the_stored_toolbar() {
        let hidden = cfg(HIDDEN, BOTH);
        let top = cfg(TOP, BOTH);
        let mut w = ToolbarWrites::default();
        assert_eq!(w.trust_records(), None);
        w.ask(step(ToolbarStep::Toggle), &hidden);
        let st = StoredToolbar {
            config: top.clone(),
            trust_records: vec!["toolbar send_text fp".into()],
        };
        w.finish(Some((st, 2)), &hidden);
        assert_eq!(
            w.trust_records(),
            Some(&["toolbar send_text fp".to_string()][..])
        );
        assert!(w.reload_landed(2));
        assert_eq!(w.trust_records(), None);
    }

    /// The store gone (error screen): no reload comes, so the stored toolbar is dropped.
    #[test]
    fn the_store_going_away_ends_the_wait() {
        let hidden = cfg(HIDDEN, BOTH);
        let top = cfg(TOP, BOTH);
        let mut w = ToolbarWrites::default();
        w.ask(step(ToolbarStep::Toggle), &hidden);
        w.finish(Some((stored(&top), 2)), &hidden);
        w.store_gone();
        assert!(w.is_idle());
        assert_eq!(w.shown(), None);
    }
}
