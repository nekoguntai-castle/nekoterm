//! Saved workspace layouts and startup session restore (`root/layouts.rs`).

use super::*;
use crate::layouts_ui::{
    self, CaptureSource, StartupRestoreMode, layout_security_details, startup_layout_id,
    template_to_quick_text,
};
use crate::pane_origin::{LocalOrigin, OriginRecord};
use crate::session_restore::{
    self, RestoredPaneKind, RestoredTab, SessionLeafSource, SessionSnapshot, SessionWindow,
    StartupAction,
};
use crate::update::restore::{TabKind, TabRecord};
use nekoterm_store::Error as StoreError;
use nekoterm_store::layouts::{self, LayoutNode, PaneTemplateKind, SavedLayout};
use nekoterm_store::model::LocalSession;
use std::collections::HashMap;
use std::time::Duration;

const SESSION_SAVE_DEBOUNCE: Duration = Duration::from_millis(1500);

/// Resolve a tab's layout tree for layout/session capture, including floating panes and
/// arranging floating-only tabs as a grid.
fn tab_capture_layout(tab: &crate::ui::panes::Tab) -> Option<crate::ui::panes::Layout> {
    crate::ui::dock::effective_source_layout(tab)
}

/// The workspace tab a saved session marks as active. A shown tmux window has no tab of its own
/// in the file (its panes are the gateway's mirror), so it is saved as the tab hosting its
/// gateway, which is what comes back as the session's tab. `gateway_tab_of(i)` is that tab's
/// index when tab `i` is a tmux window tab.
fn saved_active_tab(active: usize, gateway_tab_of: impl Fn(usize) -> Option<usize>) -> usize {
    gateway_tab_of(active).unwrap_or(active)
}

/// The last error `Root::reload_layouts` told the person about (cleared by a good read).
static LAST_LAYOUT_READ_ERROR: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

impl Root {
    /// Reload the cached list of saved layouts off the UI thread (for the `+` menu).
    pub(super) fn reload_layouts(&self, cx: &mut Context<Self>) {
        app::with_store(
            cx,
            |svc| svc.store().list_layouts().map_err(|e| e.to_string()),
            |root: &mut Root, list, cx| match list {
                Some(Ok(layouts)) => {
                    *LAST_LAYOUT_READ_ERROR
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = None;
                    crate::window_hub::update_runtime_layouts(layouts.clone(), cx);
                    root.layouts = layouts;
                    cx.notify();
                }
                // The menu keeps the list it had; the person is told it may be out of date.
                // Said once per error across the windows: every window reloads on each change.
                Some(Err(e)) => {
                    let new = {
                        let mut last = LAST_LAYOUT_READ_ERROR
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        let new = last.as_deref() != Some(e.as_str());
                        *last = Some(e.clone());
                        new
                    };
                    if new {
                        root.toast(
                            ToastLevel::Warning,
                            format!("Saved layouts could not be read: {e}"),
                            cx,
                        );
                    }
                }
                None => {}
            },
        );
    }

    /// What a pane was opened as, for everything written down about it (a tmux gateway pane shows
    /// its gateway title while attached; the host label stands in for it).
    fn saved_label(&self, id: PaneId, ps: &PaneState) -> String {
        super::tmux::saved_pane_label(
            &ps.open_label,
            self.tmux_gateways.get(&id).map(|g| g.host_label.as_str()),
        )
        .to_string()
    }

    /// Capture a live pane as a layout template source (`CaptureSource`).
    pub(super) fn pane_capture_source(
        &self,
        id: PaneId,
        ps: &PaneState,
        cx: &gpui::App,
    ) -> CaptureSource {
        if ps.private {
            return CaptureSource::Private;
        }
        // A tmux window's pane is virtual: it would be captured as the gateway's bookmark or a
        // plain local shell, which is not the window.
        if super::tab_menu::tmux_window_copy_refusal(
            self.is_tmux_pane(id),
            super::tab_menu::TabCopy::SaveLayout,
        )
        .is_some()
        {
            return CaptureSource::Tmux;
        }
        let saved_label = self.saved_label(id, ps);
        match &ps.view {
            Pane::Notice(_) | Pane::CastReplay(_) => CaptureSource::Notice,
            Pane::Ssh(v) if v.read(cx).is_files_pane() => CaptureSource::Files,
            Pane::Local(_) => match ps.local_origin_record(&saved_label, cx) {
                Some(OriginRecord::Bookmark { id, label }) => CaptureSource::Bookmark {
                    bookmark_id: id,
                    fallback_label: label,
                },
                Some(OriginRecord::Local { cwd }) => CaptureSource::Local { cwd },
                // A container, discovered host or listed shell has no template to open it again.
                Some(OriginRecord::Target { .. }) => CaptureSource::Target,
                None => CaptureSource::NoAddress,
            },
            Pane::Ssh(_) | Pane::Stream(_) | Pane::RemoteDesktop(_) => {
                if let Some(id) = ps.live_bookmark_id(cx) {
                    CaptureSource::Bookmark {
                        bookmark_id: id.to_string(),
                        fallback_label: saved_label.clone(),
                    }
                } else if let Some(text) = ps.live_quick_text(cx) {
                    if let Some(kind) = layouts_ui::template_from_quick_text(text) {
                        match kind {
                            PaneTemplateKind::SshQuick { host, port, user } => {
                                CaptureSource::SshQuick { host, port, user }
                            }
                            PaneTemplateKind::TelnetQuick { host, port } => {
                                CaptureSource::TelnetQuick { host, port }
                            }
                            PaneTemplateKind::SerialQuick { port, baud } => {
                                CaptureSource::SerialQuick { port, baud }
                            }
                            PaneTemplateKind::Local { cwd, .. } => CaptureSource::Local { cwd },
                            PaneTemplateKind::Bookmark {
                                bookmark_id,
                                fallback_label,
                            } => CaptureSource::Bookmark {
                                bookmark_id,
                                fallback_label: fallback_label.unwrap_or_default(),
                            },
                        }
                    } else {
                        CaptureSource::NoAddress
                    }
                } else {
                    CaptureSource::NoAddress
                }
            }
        }
    }

    /// Capture a live pane for `session-restore.json` (`SessionLeafSource`).
    pub(super) fn pane_session_source(
        &self,
        id: PaneId,
        ps: &PaneState,
        cx: &gpui::App,
    ) -> SessionLeafSource {
        if ps.private {
            return SessionLeafSource::Private;
        }
        let saved_label = self.saved_label(id, ps);
        match &ps.view {
            Pane::Notice(v) => match (v.read(cx).record(), v.read(cx).restored_target()) {
                (Some(r), _) => SessionLeafSource::Reconnect(r.clone()),
                (None, Some((target, label))) => SessionLeafSource::Target {
                    target: target.clone(),
                    label: label.to_string(),
                },
                (None, None) => SessionLeafSource::WhatsNew,
            },
            Pane::CastReplay(_) => SessionLeafSource::WhatsNew,
            Pane::Ssh(v) if v.read(cx).is_files_pane() => SessionLeafSource::Files,
            Pane::Local(_) => match ps.local_origin_record(&saved_label, cx) {
                Some(OriginRecord::Bookmark { id, label }) => {
                    SessionLeafSource::Bookmark { id, label }
                }
                Some(OriginRecord::Target { target, label }) => {
                    SessionLeafSource::Target { target, label }
                }
                Some(OriginRecord::Local { cwd }) => SessionLeafSource::Local { cwd },
                None => SessionLeafSource::WhatsNew,
            },
            Pane::Ssh(_) | Pane::Stream(_) | Pane::RemoteDesktop(_) => {
                if let Some(id) = ps.live_bookmark_id(cx) {
                    SessionLeafSource::Bookmark {
                        id: id.to_string(),
                        label: saved_label.clone(),
                    }
                } else if let Some(text) = ps.live_quick_text(cx) {
                    SessionLeafSource::Quick {
                        text: text.to_string(),
                        label: saved_label.clone(),
                    }
                } else {
                    SessionLeafSource::WhatsNew
                }
            }
        }
    }

    /// Open the "Save tab as layout" dialog for `tab_idx` (or the active tab when `None`).
    pub(super) fn save_tab_as_layout(
        &mut self,
        tab_idx: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let idx = tab_idx.unwrap_or(self.ws.active);
        let Some(tab) = self.ws.tabs.get(idx) else {
            return;
        };
        if let Some(why) = self.tab_copy_refusal(tab.id, super::tab_menu::TabCopy::SaveLayout) {
            self.toast(ToastLevel::Info, why.into(), cx);
            return;
        }
        let Some(layout) = tab_capture_layout(tab) else {
            self.toast(
                ToastLevel::Info,
                "This tab has no panes that can be saved to a layout.".into(),
                cx,
            );
            return;
        };
        let tab_title = tab.title.clone();
        let tab_name = tab.name.clone();
        let (tree, stats) = layouts_ui::capture_tree(&layout, &|id| match self.ws.pane(id) {
            Some(ps) => self.pane_capture_source(id, ps, cx),
            None => CaptureSource::Notice,
        });
        let Some(tree) = tree else {
            let msg = if stats.skipped_private > 0 {
                "This tab only has Private panes, which are never saved to a layout."
            } else {
                "This tab has no panes that can be saved to a layout."
            };
            self.toast(ToastLevel::Info, msg.into(), cx);
            return;
        };
        let initial_name =
            initial_layout_name_for_tab(&tab_title, tab_name.as_deref(), &tree, stats);
        self.open_dialog(
            DialogKind::SaveLayout(app::SaveLayoutSpec {
                initial_name,
                tree,
                stats,
            }),
            window,
            cx,
        );
    }

    /// Read a saved layout from the store and open it cleanly (prompting for parameters and
    /// unreviewed imported commands/remotes when needed).
    pub(super) fn open_layout_by_id(
        &mut self,
        id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(svc) = app::services(cx) else {
            self.toast(
                ToastLevel::Error,
                "Storage is not available, so the layout could not be opened.".into(),
                cx,
            );
            return;
        };
        app::bg_in(
            window,
            cx,
            move || svc.store().get_layout(&id),
            move |root: &mut Root, res, window, cx| match res {
                Ok(layout) => root.open_layout_value(layout, None, window, cx),
                Err(StoreError::NotFound { .. }) => {
                    root.reload_layouts(cx);
                    root.toast(
                        ToastLevel::Info,
                        "That saved layout no longer exists.".into(),
                        cx,
                    );
                }
                Err(e) => root.toast(ToastLevel::Error, app::describe_store_error(&e), cx),
            },
        );
    }

    fn open_layout_value(
        &mut self,
        layout: SavedLayout,
        approved_fp: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let params = layouts::extract_layout_params(&layout.tree);
        if params.is_empty() {
            let tree = layout.tree.clone();
            self.confirm_and_launch_layout(layout, tree, approved_fp, window, cx);
            return;
        }
        let has_commands = layout.tree.has_startup_command() || layout.tree.has_custom_shell();
        let danger = layout.tree.needs_review();
        let this = cx.entity();
        let layout_for_cb = layout.clone();
        self.open_dialog(
            DialogKind::LayoutParams(app::LayoutParamsSpec {
                layout_name: layout.name.clone(),
                params,
                has_commands,
                danger,
                on_submit: std::rc::Rc::new(move |values, window, cx| {
                    match layouts::resolve_layout_params(&layout_for_cb.tree, &values) {
                        Ok(resolved) => {
                            let layout_clone = layout_for_cb.clone();
                            let approved = approved_fp.clone();
                            this.update(cx, |r, cx| {
                                r.confirm_and_launch_layout(
                                    layout_clone,
                                    resolved,
                                    approved,
                                    window,
                                    cx,
                                )
                            });
                        }
                        Err(e) => {
                            this.update(cx, |r, cx| {
                                r.toast(
                                    ToastLevel::Error,
                                    app::describe_store_error(&StoreError::Layout(e)),
                                    cx,
                                );
                            });
                        }
                    }
                }),
            }),
            window,
            cx,
        );
    }

    fn confirm_and_launch_layout(
        &mut self,
        layout: SavedLayout,
        resolved: LayoutNode,
        approved_fp: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let fp = layouts::content_fingerprint(&layout.tree);
        let already_approved = layout.reviewed || approved_fp.as_deref() == Some(fp.as_str());
        if !already_approved && resolved.needs_review() {
            let details = layout_security_details(&resolved);
            let this = cx.entity();
            let layout_id = layout.id.clone();
            let layout_name = layout.name.clone();
            let fp_mark = fp;
            let spec = app::ConfirmSpec {
                title: "Open imported layout?".into(),
                message: format!(
                    "\"{}\" came from an imported file and has not been reviewed on this device. Opening it will do the following:",
                    crate::ui::display::display_text(&layout.name, 60)
                ),
                confirm_label: "Open layout".into(),
                cancel_label: None,
                danger: true,
                starts_on_confirm: false,
                unattended: false,
                quiet_period: false,
                alt: None,
                details,
                require_phrase: None,
                then: std::rc::Rc::new(move |window, cx| {
                    let layout_id = layout_id.clone();
                    let fp_mark = fp_mark.clone();
                    let resolved = resolved.clone();
                    let layout_name = layout_name.clone();
                    this.update(cx, |r, cx| {
                        let Some(svc) = app::services(cx) else {
                            r.toast(
                                ToastLevel::Error,
                                "Storage is not available, so the layout could not be opened."
                                    .into(),
                                cx,
                            );
                            return;
                        };
                        let check_id = layout_id.clone();
                        let check_fp = fp_mark.clone();
                        let shown_name = crate::ui::display::display_text(&layout_name, 60);
                        app::bg_in(
                            window,
                            cx,
                            move || svc.store().mark_layout_reviewed(&check_id, &check_fp),
                            move |root: &mut Root, res, window, cx| match res {
                                Ok(true) => {
                                    root.reload_layouts(cx);
                                    root.launch_layout_tab(
                                        &layout_name,
                                        &resolved,
                                        false,
                                        window,
                                        cx,
                                    );
                                }
                                Ok(false) => {
                                    root.reload_layouts(cx);
                                    root.toast(
                                        ToastLevel::Info,
                                        format!(
                                            "\"{shown_name}\" changed while waiting for confirmation, so it was not opened."
                                        ),
                                        cx,
                                    );
                                }
                                Err(StoreError::NotFound { .. }) => {
                                    root.reload_layouts(cx);
                                    root.toast(
                                        ToastLevel::Info,
                                        "That saved layout no longer exists.".into(),
                                        cx,
                                    );
                                }
                                Err(e) => {
                                    root.toast(ToastLevel::Error, app::describe_store_error(&e), cx)
                                }
                            },
                        );
                    });
                }),
            };
            self.open_dialog(DialogKind::Confirm(spec), window, cx);
            return;
        }
        self.launch_layout_tab(&layout.name, &resolved, false, window, cx);
    }

    /// Open a new tab reconstructing the exact n-ary split tree and ratios of `tree`.
    pub(super) fn launch_layout_tab(
        &mut self,
        layout_name: &str,
        tree: &LayoutNode,
        placeholders_for_remote: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let (layout, leaves) = layouts_ui::instantiate_tree(tree);
        if leaves.is_empty() {
            return false;
        }
        let area = self.tile_box(window);
        let rects: HashMap<PaneId, Rect> = layout.rects(area).into_iter().collect();
        let fallback_size = self.content_size(window);
        let mut entries: Vec<(PaneId, PaneState)> = Vec::with_capacity(leaves.len());
        let mut async_bookmarks: Vec<(PaneId, String)> = Vec::new();

        for (pane_id, template) in leaves {
            let size = rects
                .get(&pane_id)
                .map_or(fallback_size, |r| gpui::size(px(r.w), px(r.h)));
            let title_override = template
                .title
                .as_deref()
                .map(|t| crate::ui::display::title_text(t, ""))
                .filter(|t| !t.is_empty());
            let quick_text_opt = template_to_quick_text(&template);

            let state = match template.kind {
                PaneTemplateKind::Local {
                    shell,
                    cwd,
                    startup_command,
                } => {
                    let restored = session_restore::restored_cwd(cwd.as_deref());
                    if let Some(n) = restored.notice() {
                        self.toast(ToastLevel::Warning, n, cx);
                    }
                    let valid_cwd = restored.dir.map(|p| p.to_string_lossy().into_owned());
                    let local_session =
                        if shell.is_some() || valid_cwd.is_some() || startup_command.is_some() {
                            let ls = LocalSession {
                                shell,
                                start_directory: valid_cwd,
                                startup_input: startup_command,
                                ..Default::default()
                            };
                            let label = title_override
                                .clone()
                                .unwrap_or_else(|| shell_name(&self.settings));
                            Some((ls, label))
                        } else {
                            None
                        };
                    self.build_local_entry(
                        pane_id,
                        size,
                        local_session,
                        None,
                        None,
                        Layers::default(),
                        None,
                        None,
                        None,
                        LocalOrigin::DefaultShell,
                        window,
                        cx,
                    )
                }
                PaneTemplateKind::Bookmark {
                    bookmark_id,
                    fallback_label,
                } => {
                    let label = title_override.unwrap_or_else(|| {
                        crate::ui::display::title_text(
                            fallback_label.as_deref().unwrap_or(""),
                            "Saved connection",
                        )
                    });
                    let rec = TabRecord::new(
                        TabKind::Bookmark {
                            id: bookmark_id.clone(),
                        },
                        &label,
                    )
                    .unwrap_or(TabRecord {
                        kind: TabKind::Local,
                        title: label,
                        name: None,
                    });
                    if !placeholders_for_remote {
                        async_bookmarks.push((pane_id, bookmark_id));
                    }
                    self.build_notice_entry(
                        pane_id,
                        NoticeKind::SessionReconnect {
                            record: rec,
                            error: None,
                        },
                        window,
                        cx,
                    )
                }
                PaneTemplateKind::SshQuick { .. }
                | PaneTemplateKind::TelnetQuick { .. }
                | PaneTemplateKind::SerialQuick { .. } => {
                    if let Some(text) = quick_text_opt {
                        let label = title_override.clone().unwrap_or_else(|| text.clone());
                        if placeholders_for_remote {
                            let rec = TabRecord::new(TabKind::Quick { text }, &label).unwrap_or(
                                TabRecord {
                                    kind: TabKind::Local,
                                    title: label,
                                    name: None,
                                },
                            );
                            self.build_notice_entry(
                                pane_id,
                                NoticeKind::SessionReconnect {
                                    record: rec,
                                    error: None,
                                },
                                window,
                                cx,
                            )
                        } else {
                            match quick_form::prepare_with(&text, false, Some(&self.settings)) {
                                Ok(quick_form::Prepared::Ssh(mut start)) => {
                                    if let Some(t) = title_override {
                                        start.label = t;
                                    }
                                    let mut st = self.build_ssh_entry(
                                        pane_id,
                                        size,
                                        *start,
                                        SavedSecrets::default(),
                                        Layers::default(),
                                        None,
                                        window,
                                        cx,
                                    );
                                    st.quick_text = Some(text);
                                    st
                                }
                                Ok(quick_form::Prepared::Stream(mut stream_plan)) => {
                                    if let Some(t) = title_override {
                                        stream_plan.label = t;
                                    }
                                    let mut st = self.build_stream_entry(
                                        pane_id,
                                        size,
                                        *stream_plan,
                                        window,
                                        cx,
                                    );
                                    st.quick_text = Some(text);
                                    st
                                }
                                Ok(quick_form::Prepared::RemoteDesktop(mut plan)) => {
                                    if let Some(t) = title_override {
                                        plan.label = t;
                                    }
                                    let mut st = self.build_remote_desktop_entry(
                                        pane_id, size, *plan, window, cx,
                                    );
                                    st.quick_text = Some(text);
                                    st
                                }
                                Err(refusal) => self.build_notice_entry(
                                    pane_id,
                                    NoticeKind::Unavailable {
                                        title: crate::ui::display::title_text(
                                            &label,
                                            "Unavailable",
                                        ),
                                        message: crate::ui::display::message_text(&refusal.message),
                                    },
                                    window,
                                    cx,
                                ),
                            }
                        }
                    } else {
                        self.build_notice_entry(
                            pane_id,
                            NoticeKind::Unavailable {
                                title: title_override.unwrap_or_else(|| "Unavailable".into()),
                                message: "This pane has an invalid address.".into(),
                            },
                            window,
                            cx,
                        )
                    }
                }
            };
            entries.push((pane_id, state));
        }

        let tab_id = panes::alloc_tab_id();
        let tab_title = crate::ui::display::title_text(layout_name, "Layout");
        let Some(idx) =
            self.ws
                .push_layout_tab(tab_id, tab_title.clone(), Some(tab_title), layout, entries)
        else {
            return false;
        };
        self.select(idx, window, cx);
        self.apply_sizes(window, cx);
        self.apply_to_panes(window, cx);
        self.refresh_titles(window, cx);
        for (pane_id, bookmark_id) in async_bookmarks {
            if let Some(PaneState {
                view: Pane::Notice(v),
                ..
            }) = self.ws.pane(pane_id)
            {
                let v = v.clone();
                v.update(cx, |v, cx| {
                    v.begin_reconnect(cx);
                });
            }
            self.connect_bookmark(bookmark_id, Dest::ReplaceInPlace(pane_id), window, cx);
        }
        self.schedule_session_save(cx);
        true
    }

    /// Capture a single live tab for the per-window Undo Close Tab stack (`closed_tabs`).
    /// Skips virtual tmux tabs, and drops Private panes via `session_restore::capture_tab`
    /// (returning `None` for all-private tabs and scrubbing private titles in mixed tabs).
    pub(super) fn capture_tab_for_undo(&self, idx: usize, cx: &gpui::App) -> Option<RestoredTab> {
        let tab = self.ws.tabs.get(idx)?;
        if self.is_tmux_tab(tab.id) {
            return None;
        }
        let layout = tab_capture_layout(tab)?;
        let docked = self.ws.docked_tab_names(tab);
        let group = tab
            .group_id
            .and_then(|gid| self.ws.tab_group(gid))
            .map(|g| session_restore::RestoredTabGroup {
                name: g.name.clone(),
                color_index: g.color_index,
                collapsed: g.collapsed,
            });
        session_restore::capture_tab_with_meta(
            &layout,
            &tab.title,
            tab.name.as_deref(),
            &docked,
            tab.pinned,
            group,
            &|id| {
                if self.is_tmux_pane(id) {
                    return SessionLeafSource::WhatsNew;
                }
                match self.ws.pane(id) {
                    Some(ps) => self.pane_session_source(id, ps, cx),
                    None => SessionLeafSource::WhatsNew,
                }
            },
        )
    }

    /// Launch a single restored tab from `session-restore.json` or the Undo Close Tab stack,
    /// preserving its split tree and ratios. Remote connections open as `SessionReconnect`
    /// placeholders. Returns the created tab's id on success.
    pub(super) fn launch_restored_tab(
        &mut self,
        tab: RestoredTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<u64> {
        let (layout, leaves) = session_restore::instantiate_restored(&tab.tree);
        if leaves.is_empty() {
            return None;
        }
        let area = self.tile_box(window);
        let rects: HashMap<PaneId, Rect> = layout.rects(area).into_iter().collect();
        let fallback_size = self.content_size(window);
        let mut entries: Vec<(PaneId, PaneState)> = Vec::with_capacity(leaves.len());

        let leaf_ids: Vec<PaneId> = leaves.iter().map(|(id, _)| *id).collect();
        for (pane_id, kind) in leaves {
            let size = rects
                .get(&pane_id)
                .map_or(fallback_size, |r| gpui::size(px(r.w), px(r.h)));
            let state = match kind {
                RestoredPaneKind::Local { cwd } => {
                    let restored = session_restore::restored_cwd(cwd.as_deref());
                    if let Some(n) = restored.notice() {
                        self.toast(ToastLevel::Warning, n, cx);
                    }
                    let valid_cwd = restored.dir;
                    self.build_local_entry(
                        pane_id,
                        size,
                        None,
                        None,
                        None,
                        Layers::default(),
                        None,
                        None,
                        valid_cwd,
                        LocalOrigin::DefaultShell,
                        window,
                        cx,
                    )
                }
                RestoredPaneKind::Bookmark { id, label } => {
                    let rec =
                        TabRecord::new(TabKind::Bookmark { id }, &label).unwrap_or(TabRecord {
                            kind: TabKind::Local,
                            title: label,
                            name: None,
                        });
                    self.build_notice_entry(
                        pane_id,
                        NoticeKind::SessionReconnect {
                            record: rec,
                            error: None,
                        },
                        window,
                        cx,
                    )
                }
                RestoredPaneKind::Target { target, label } => self.build_notice_entry(
                    pane_id,
                    NoticeKind::restored_target(target, label),
                    window,
                    cx,
                ),
                // Left out when the file was read; an inert notice if one ever gets here.
                RestoredPaneKind::Unknown => self.build_notice_entry(
                    pane_id,
                    NoticeKind::Unavailable {
                        title: "Unknown pane".into(),
                        message: "This pane type is not known to this version of NekoTerm.".into(),
                    },
                    window,
                    cx,
                ),
                RestoredPaneKind::Quick { text, label } => {
                    let rec =
                        TabRecord::new(TabKind::Quick { text }, &label).unwrap_or(TabRecord {
                            kind: TabKind::Local,
                            title: label,
                            name: None,
                        });
                    self.build_notice_entry(
                        pane_id,
                        NoticeKind::SessionReconnect {
                            record: rec,
                            error: None,
                        },
                        window,
                        cx,
                    )
                }
            };
            entries.push((pane_id, state));
        }

        let tab_id = panes::alloc_tab_id();
        let idx = self
            .ws
            .push_layout_tab(tab_id, tab.title, tab.name, layout, entries)?;
        // The names its panes remembered from docked tabs come back with the panes.
        for d in tab.docked_names {
            if let Some(pane) = leaf_ids.get(d.leaf) {
                self.ws.set_docked_tab_name(*pane, d.name);
            }
        }
        if tab.pinned {
            self.ws.set_tab_pinned(tab_id, true);
        } else if let Some(g) = tab.group {
            let gid = self
                .ws
                .tab_groups
                .iter()
                .find(|existing| existing.name == g.name && existing.color_index == g.color_index)
                .map(|existing| existing.id)
                .unwrap_or_else(|| {
                    let id = self.ws.create_tab_group(g.name, g.color_index);
                    if g.collapsed
                        && let Some(grp) = self.ws.tab_group_mut(id)
                    {
                        grp.collapsed = true;
                    }
                    id
                });
            self.ws.assign_tab_group(tab_id, Some(gid));
        }
        let final_idx = self.ws.tab_index_by_id(tab_id).unwrap_or(idx);
        self.select(final_idx, window, cx);
        self.apply_sizes(window, cx);
        self.apply_to_panes(window, cx);
        self.refresh_titles(window, cx);
        Some(tab_id)
    }

    /// Open one saved window's tabs in this window and select the one that was active (tracked by
    /// tab id so pinning-induced index shifts never select the wrong tab).
    pub(super) fn restore_window_tabs(
        &mut self,
        saved: SessionWindow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut active_tab_id: Option<u64> = None;
        let mut last_tab_id: Option<u64> = None;
        for (i, tab) in saved.tabs.into_iter().enumerate() {
            if let Some(tab_id) = self.launch_restored_tab(tab, window, cx) {
                if i == saved.active {
                    active_tab_id = Some(tab_id);
                }
                last_tab_id = Some(tab_id);
            }
        }
        if let Some(target_id) = active_tab_id.or(last_tab_id)
            && let Some(active_idx) = self.ws.tab_index_by_id(target_id)
        {
            self.select(active_idx, window, cx);
        }
    }

    /// Open a saved session: its first window here, every further one as its own window (after
    /// this update, so the new windows never touch this one mid-update).
    pub(super) fn restore_session_snapshot(
        &mut self,
        snapshot: SessionSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut saved = snapshot.into_windows().into_iter();
        if let Some(first) = saved.next() {
            self.restore_window_tabs(first, window, cx);
        }
        let rest: Vec<SessionWindow> = saved.collect();
        if !rest.is_empty() {
            cx.defer(move |cx| {
                for w in rest {
                    crate::window_hub::open_new_window(
                        vec![Initial::RestoredWindow(Box::new(w))],
                        cx,
                    );
                }
            });
        }
    }

    /// Opt-in startup restore (Decision D3): runs when `open_initial` opened neither CLI requests
    /// nor post-update `update-restore.json` tabs.
    pub(super) fn restore_on_startup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.temporary || app::is_temporary(cx) || !matches!(self.phase, Phase::Ready) {
            return;
        }
        let mode = StartupRestoreMode::from_settings(&self.settings);
        if mode == StartupRestoreMode::Off {
            return;
        }
        let (snap, left_out) = if mode == StartupRestoreMode::LastSession {
            nekoterm_store::default_data_dir()
                .ok()
                .map(|dir| session_restore::read_counted(&dir))
                .unwrap_or_default()
        } else {
            Default::default()
        };
        // Said even when nothing could be restored (every tab unreadable).
        if let Some(msg) = left_out.message() {
            self.toast(ToastLevel::Info, msg, cx);
        }
        let layout_id = startup_layout_id(&self.settings);
        let chosen_layout = layout_id
            .as_deref()
            .and_then(|id| self.layouts.iter().find(|l| l.id == id).cloned());

        match session_restore::decide_startup(
            false,
            false,
            self.temporary,
            mode,
            snap,
            chosen_layout,
        ) {
            StartupAction::AlreadyHandled => {}
            StartupAction::DefaultLocal => {
                if mode == StartupRestoreMode::Layout && layout_id.is_some() {
                    self.toast(
                        ToastLevel::Info,
                        "Saved startup layout no longer exists; opened a local shell instead."
                            .into(),
                        cx,
                    );
                }
            }
            StartupAction::RestoreSession(snapshot) => {
                self.restore_session_snapshot(snapshot, window, cx);
            }
            StartupAction::OpenLayout(layout) => {
                // On startup (Decision D3), never silently substitute empty values into missing
                // required parameters, never auto-connect remotes, and ALWAYS strip both
                // `startup_command` and custom `shell` even if the layout was reviewed.
                let shown_name = crate::ui::display::display_text(&layout.name, 60);
                match prepare_startup_layout(&layout) {
                    Ok(resolved) => {
                        self.launch_layout_tab(&layout.name, &resolved, true, window, cx);
                    }
                    Err(StartupLayoutSkip::MissingRequiredParams) => {
                        self.toast(
                            ToastLevel::Info,
                            format!(
                                "Startup layout \"{shown_name}\" needs parameters; opened a local shell instead."
                            ),
                            cx,
                        );
                    }
                    Err(StartupLayoutSkip::Invalid(e)) => {
                        self.toast(
                            ToastLevel::Info,
                            format!(
                                "Startup layout \"{shown_name}\" could not be opened ({e}); opened a local shell instead."
                            ),
                            cx,
                        );
                    }
                }
            }
        }
    }

    /// True when this window may take part in `session-restore.json`: its profile is persistent
    /// and its startup has finished.
    pub(crate) fn session_save_ready(&self) -> bool {
        !self.temporary && matches!(self.phase, Phase::Ready)
    }

    pub(crate) fn session_window_closing(&self) -> bool {
        self.closing_window
    }

    /// This window's bounded tabs for `session-restore.json`. `None` while the window is closing,
    /// so a closed window drops out of the saved session.
    pub(crate) fn session_window(&self, cx: &gpui::App) -> Option<SessionWindow> {
        if self.closing_window {
            return None;
        }
        let shown = saved_active_tab(self.ws.active, |i| {
            let tab_id = self.ws.tabs.get(i)?.id;
            let (gateway, _) = self.tmux_virtual_tab(tab_id)?;
            self.ws.tab_index_of(gateway)
        });
        let live = self
            .ws
            .tabs
            .iter()
            .enumerate()
            .map(|(i, tab)| session_restore::LiveTab {
                layout: tab_capture_layout(tab),
                title: &tab.title,
                name: tab.name.as_deref(),
                docked_names: self.ws.docked_tab_names(tab),
                pinned: tab.pinned,
                group: tab
                    .group_id
                    .and_then(|gid| self.ws.tab_group(gid))
                    .map(|g| session_restore::RestoredTabGroup {
                        name: g.name.clone(),
                        color_index: g.color_index,
                        collapsed: g.collapsed,
                    }),
                shown: i == shown,
            });
        // Its place is added by the hub, which keeps every window's (`window_hub::session_place`).
        Some(session_restore::capture_window(live, &|id| {
            if self.is_tmux_pane(id) {
                return SessionLeafSource::WhatsNew;
            }
            match self.ws.pane(id) {
                Some(ps) => self.pane_session_source(id, ps, cx),
                None => SessionLeafSource::WhatsNew,
            }
        }))
    }

    /// Schedule a debounced background save of `session-restore.json` when tabs or splits change.
    /// The file holds every open window (`window_hub::session_save_action`).
    pub(crate) fn schedule_session_save(&mut self, cx: &mut Context<Self>) {
        if !self.startup_restored
            || self.temporary
            || app::is_temporary(cx)
            || !matches!(self.phase, Phase::Ready)
            || crate::window_hub::is_quitting(cx)
            || self.closing_window
        {
            return;
        }
        if StartupRestoreMode::from_settings(&self.settings) != StartupRestoreMode::LastSession {
            return;
        }
        self.session_save_gen = session_restore::next_save_gen();
        let save_gen = self.session_save_gen;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SESSION_SAVE_DEBOUNCE).await;
            let still_wanted = this
                .update(cx, |root, cx| {
                    root.session_save_gen == save_gen
                        && !crate::window_hub::is_quitting(cx)
                        && !root.closing_window
                        && !root.temporary
                        && StartupRestoreMode::from_settings(&root.settings)
                            == StartupRestoreMode::LastSession
                })
                .unwrap_or(false);
            if !still_wanted {
                return;
            }
            // Built from all windows, and numbered when built, so the newest snapshot wins.
            let built = cx
                .update(
                    |cx| match crate::window_hub::session_save_action(false, cx) {
                        session_restore::SaveAction::Write(snap) => {
                            Some((snap, session_restore::next_save_gen()))
                        }
                        _ => None,
                    },
                )
                .ok()
                .flatten();
            let Some((snap, snap_gen)) = built else {
                return;
            };
            cx.background_spawn(async move {
                if let Ok(dir) = nekoterm_store::default_data_dir()
                    && let Err(e) = session_restore::sync_file_gen(&dir, Some(&snap), snap_gen)
                {
                    eprintln!("nekoterm: could not save session-restore snapshot: {e}");
                }
            })
            .await;
        })
        .detach();
    }

    /// A keyboard shortcut bound to `Action::OpenLayout { id }`. Mirrors `run_bound_quick_command`:
    /// an imported or hand-edited binding asks once per layout content fingerprint.
    pub(super) fn run_bound_layout(
        &mut self,
        chord: Chord,
        action: Action,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = action.layout_id().map(str::to_string) else {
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
        let pending_key = format!("{} {}", chord.to_string_canonical(), action.text());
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
                svc.store().get_layout(&want).map(|l| {
                    let content = layouts::content_fingerprint(&l.tree);
                    let bound = svc.trust_key().layout_fingerprint(&want, &content);
                    (l, content, bound)
                })
            },
            move |root: &mut Root, res, window, cx| {
                root.shortcut_lookups.remove(&pending_key);
                let (layout, content, bound) = match res {
                    Ok(v) => v,
                    Err(StoreError::NotFound { .. }) => {
                        root.reload_layouts(cx);
                        root.toast(
                            ToastLevel::Info,
                            format!(
                                "\"{}\" was not run: that saved layout no longer exists.",
                                action.text()
                            ),
                            cx,
                        );
                        return;
                    }
                    Err(e) => {
                        root.toast(ToastLevel::Error, app::describe_store_error(&e), cx);
                        return;
                    }
                };
                let rec = binding_trust::record(&chord, &action, &bound);
                if records.contains(&rec) {
                    root.open_layout_value(layout, None, window, cx);
                    return;
                }
                let details = layout_security_details(&layout.tree);
                let danger = layout.tree.needs_review();
                let this = cx.entity();
                let layout_id = layout.id.clone();
                let shown_name = crate::ui::display::display_text(&layout.name, 60);
                let spec = app::ConfirmSpec {
                    title: "Run this keyboard shortcut?".into(),
                    message: format!(
                        "{} is bound to open the saved layout \"{shown_name}\". This binding came from imported or edited settings, not from the Settings dialog. Allow this shortcut?",
                        chord.pretty(),
                    ),
                    confirm_label: "Run and allow".into(),
                    cancel_label: None,
                    danger,
                    starts_on_confirm: false,
                    unattended: true,
                    quiet_period: false,
                    alt: None,
                    details,
                    require_phrase: None,
                    then: std::rc::Rc::new(move |window, cx| {
                        let (rec, layout_id, content, shown_name) = (
                            rec.clone(),
                            layout_id.clone(),
                            content.clone(),
                            shown_name.clone(),
                        );
                        this.update(cx, |r, cx| {
                            let Some(svc) = app::services(cx) else {
                                r.toast(
                                    ToastLevel::Error,
                                    "Storage is not available, so this shortcut was not run."
                                        .into(),
                                    cx,
                                );
                                return;
                            };
                            let check_id = layout_id.clone();
                            let check_fp = content.clone();
                            app::bg_in(
                                window,
                                cx,
                                move || verify_layout_unchanged(svc.store(), &check_id, &check_fp),
                                move |root: &mut Root, res, window, cx| match res {
                                    Ok(fresh) => {
                                        root.remember_binding(rec, cx);
                                        root.open_layout_value(
                                            fresh,
                                            Some(content),
                                            window,
                                            cx,
                                        );
                                    }
                                    Err(LayoutVerifyError::Changed) => {
                                        root.reload_layouts(cx);
                                        root.toast(
                                            ToastLevel::Info,
                                            format!(
                                                "\"{shown_name}\" changed while waiting for confirmation, so it was not opened."
                                            ),
                                            cx,
                                        );
                                    }
                                    Err(LayoutVerifyError::Missing) => {
                                        root.reload_layouts(cx);
                                        root.toast(
                                            ToastLevel::Info,
                                            "That saved layout no longer exists.".into(),
                                            cx,
                                        );
                                    }
                                    Err(LayoutVerifyError::Store(e)) => {
                                        root.toast(
                                            ToastLevel::Error,
                                            app::describe_store_error(&e),
                                            cx,
                                        );
                                    }
                                },
                            );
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
}

fn initial_layout_name_for_tab(
    tab_title: &str,
    tab_name: Option<&str>,
    tree: &LayoutNode,
    stats: layouts_ui::CaptureStats,
) -> String {
    if let Some(n) = tab_name.filter(|n| !n.trim().is_empty()) {
        n.to_string()
    } else if stats.skipped_private > 0 {
        layouts_ui::first_kept_pane_label(tree)
    } else {
        tab_title.to_string()
    }
}

#[derive(Debug, PartialEq, Eq)]
enum StartupLayoutSkip {
    MissingRequiredParams,
    Invalid(layouts::LayoutError),
}

fn prepare_startup_layout(layout: &SavedLayout) -> Result<LayoutNode, StartupLayoutSkip> {
    let params = layouts::extract_layout_params(&layout.tree);
    if params.iter().any(|p| p.default.is_none()) {
        return Err(StartupLayoutSkip::MissingRequiredParams);
    }
    let mut resolved = layouts::resolve_layout_params(&layout.tree, &HashMap::new())
        .map_err(StartupLayoutSkip::Invalid)?;
    strip_unreviewed_commands(&mut resolved);
    Ok(resolved)
}

#[derive(Debug)]
enum LayoutVerifyError {
    Missing,
    Changed,
    Store(StoreError),
}

fn verify_layout_unchanged(
    store: &nekoterm_store::Store,
    id: &str,
    expected_fp: &str,
) -> Result<SavedLayout, LayoutVerifyError> {
    match store.get_layout(id) {
        Ok(l) => {
            if layouts::content_fingerprint(&l.tree) == expected_fp {
                Ok(l)
            } else {
                Err(LayoutVerifyError::Changed)
            }
        }
        Err(StoreError::NotFound { .. }) => Err(LayoutVerifyError::Missing),
        Err(e) => Err(LayoutVerifyError::Store(e)),
    }
}

fn strip_unreviewed_commands(node: &mut LayoutNode) {
    match node {
        LayoutNode::Leaf(t) => {
            if let PaneTemplateKind::Local {
                shell,
                startup_command,
                ..
            } = &mut t.kind
            {
                *shell = None;
                *startup_command = None;
            }
        }
        LayoutNode::Split { children, .. } => {
            for c in children {
                strip_unreviewed_commands(&mut c.node);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_store::layouts::{PaneTemplate, PaneTemplateKind};

    #[test]
    fn startup_open_layout_always_strips_commands_and_custom_shell_and_skips_missing_params() {
        let with_default = SavedLayout {
            id: "l1".into(),
            name: "startup".into(),
            tree: LayoutNode::Leaf(PaneTemplate {
                kind: PaneTemplateKind::Local {
                    shell: Some("/bin/sh".into()),
                    cwd: Some("/tmp".into()),
                    startup_command: Some("rm -rf /tmp/{{subdir=safe}}".into()),
                },
                title: None,
            }),
            updated_at: 1,
            reviewed: true,
        };
        let prepared = prepare_startup_layout(&with_default).unwrap();
        let leaf = prepared.as_leaf().unwrap();
        assert_eq!(leaf.effective_shell(), None);
        assert_eq!(leaf.effective_startup_command(), None);
        assert_eq!(leaf.effective_cwd(), Some("/tmp"));

        let missing_default = SavedLayout {
            id: "l2".into(),
            name: "needs-param".into(),
            tree: LayoutNode::Leaf(PaneTemplate {
                kind: PaneTemplateKind::Local {
                    shell: Some("/bin/sh".into()),
                    cwd: None,
                    startup_command: Some("rm -rf /tmp/{{subdir}}".into()),
                },
                title: None,
            }),
            updated_at: 1,
            reviewed: true,
        };
        assert_eq!(
            prepare_startup_layout(&missing_default),
            Err(StartupLayoutSkip::MissingRequiredParams)
        );
    }

    #[test]
    fn save_tab_as_layout_name_never_leaks_private_origin_tab_title() {
        let tree = LayoutNode::Leaf(PaneTemplate::local(Some("/tmp".into()), None));
        let stats = layouts_ui::CaptureStats {
            kept: 1,
            skipped_private: 1,
            ..Default::default()
        };
        let initial = initial_layout_name_for_tab("secret@internal.corp", None, &tree, stats);
        assert!(
            !initial.contains("secret@internal.corp"),
            "private origin leaked into initial layout name: {initial:?}"
        );
        assert_eq!(initial, "Local");
    }

    #[test]
    fn launch_verification_refuses_when_layout_deleted_or_mutated() {
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let orig = store
            .create_layout(
                "ops",
                LayoutNode::Leaf(PaneTemplate::local(Some("/tmp".into()), None)),
            )
            .unwrap();
        let fp = layouts::content_fingerprint(&orig.tree);
        assert!(verify_layout_unchanged(&store, &orig.id, &fp).is_ok());

        // Mutating the layout in the store causes verification to refuse.
        store
            .update_layout(
                &orig.id,
                "ops",
                LayoutNode::Leaf(PaneTemplate::local(None, Some("id".into()))),
                true,
            )
            .unwrap();
        assert!(matches!(
            verify_layout_unchanged(&store, &orig.id, &fp),
            Err(LayoutVerifyError::Changed)
        ));

        // Deleting the layout causes verification to refuse.
        store.delete_layout(&orig.id).unwrap();
        assert!(matches!(
            verify_layout_unchanged(&store, &orig.id, &fp),
            Err(LayoutVerifyError::Missing)
        ));
    }

    #[test]
    fn saved_active_tab_maps_a_shown_tmux_window_to_its_gateway_tab() {
        // Tabs: 0 plain, 1 gateway, 2 tmux window of that gateway, 3 plain.
        let gw = |i: usize| (i == 2).then_some(1);
        assert_eq!(saved_active_tab(0, gw), 0);
        assert_eq!(saved_active_tab(1, gw), 1);
        assert_eq!(saved_active_tab(2, gw), 1);
        assert_eq!(saved_active_tab(3, gw), 3);
    }

    #[test]
    fn tab_capture_layout_includes_floating_panes_in_mixed_and_floating_only_tabs() {
        let mut ws = crate::ui::panes::Workspace::<u8>::default();
        let p_tiled = PaneId::alloc();
        let p_float = PaneId::alloc();
        let area = Rect::new(0.0, 0.0, 1000.0, 640.0);

        let mixed = ws.push_tab(1, "mixed".into(), p_tiled, 1);
        ws.split_pane(p_tiled, Axis::Horizontal, p_float, 2)
            .unwrap();
        assert!(ws.toggle_float_pane_in(p_float, area).is_some());
        let mixed_layout = tab_capture_layout(&ws.tabs[mixed]).expect("mixed layout");
        assert_eq!(mixed_layout.leaves(), vec![p_tiled, p_float]);

        let pf1 = PaneId::alloc();
        let pf2 = PaneId::alloc();
        let float_only = ws.push_tab(2, "float-only".into(), pf1, 3);
        ws.split_pane(pf1, Axis::Horizontal, pf2, 4).unwrap();
        assert!(ws.toggle_float_pane_in(pf1, area).is_some());
        assert!(ws.toggle_float_pane_in(pf2, area).is_some());
        let float_layout = tab_capture_layout(&ws.tabs[float_only]).expect("float layout");
        let leaves = float_layout.leaves();
        assert_eq!(leaves.len(), 2);
        assert!(leaves.contains(&pf1));
        assert!(leaves.contains(&pf2));
    }
}
