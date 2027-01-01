//! The flight recorder's side of the root: which pane an event belongs to, the drawer, and what
//! the panel asks for (jump, undo, export, save as a quick command).

use std::collections::HashMap;

use gpui::{ClipboardItem, Context, Entity, Window};

use super::*;
use crate::files::FilesView;
use crate::flight_recorder::{
    ConnectionStamp, ExportContext, FileRecord, FlightHandle, FlightMark, SessionEventKind, now_ms,
};
use crate::flight_recorder_panel::FlightPanelEvent;

pub(super) const QUICK_COMMAND_CHECK: &str = "Check this text for passwords before saving.";

/// The Prod-Locks on when the undo question was asked.
#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct FlightLocks {
    /// The log's own pane is Production.
    pane: bool,
    /// Each locked browser on the connection, and its lock-on period.
    views: Vec<(gpui::EntityId, u64)>,
}

impl FlightLocks {
    fn any(&self) -> bool {
        self.pane || !self.views.is_empty()
    }
}

/// Say how an undo ended in the window that has its pane now (a tab can move while it runs).
fn report_undo(pane: PaneId, result: Result<(), String>, cx: &mut gpui::App) {
    let roots: Vec<Entity<Root>> = crate::window_hub::live_roots(cx)
        .into_iter()
        .filter_map(|(_, _, root)| root.upgrade())
        .collect();
    let root = roots
        .iter()
        .find(|r| r.read(cx).flight_log(pane).is_some())
        .or_else(|| roots.first())
        .cloned();
    if let Some(root) = root {
        root.update(cx, |r, cx| {
            match result {
                Ok(()) => r.toast(ToastLevel::Success, "Undone.".into(), cx),
                Err(why) => r.toast(ToastLevel::Warning, why, cx),
            }
            r.flight_changed(cx);
        });
    }
}

/// What an export or copy of one pane's log needs.
struct Export {
    log: FlightHandle,
    ctx: ExportContext,
}

impl Root {
    /// The log of pane `id`, in the tabs or docked.
    pub(crate) fn flight_log(&self, id: PaneId) -> Option<FlightHandle> {
        self.ws.pane(id).map(|p| p.flight.clone()).or_else(|| {
            self.dock_by_id(id)
                .map(|i| self.docks[i].state.flight.clone())
        })
    }

    fn flight_changed(&mut self, cx: &mut Context<Self>) {
        if self.bottom_drawer == Some(BottomDrawer::Flight) {
            self.flight_panel.update(cx, |_, cx| cx.notify());
        }
    }

    pub(super) fn on_flight_mark(
        &mut self,
        id: PaneId,
        token: u64,
        mark: FlightMark,
        cx: &mut Context<Self>,
    ) {
        if let Some(log) = self.flight_log(id) {
            log.borrow_mut().apply_mark(token, mark, now_ms());
            self.flight_changed(cx);
        }
    }

    /// A file operation of browser `id`. A docked browser's goes to the terminal it showed when
    /// the operation started, in whichever window that is now. Only if that pane is gone does it
    /// go to another terminal of the same host, as private as the browser, else stay with the dock.
    pub(super) fn on_flight_file(&mut self, id: PaneId, r: FileRecord, cx: &mut Context<Self>) {
        let mut target = id;
        if let Some(i) = self.dock_by_id(id) {
            let owner = r.owner;
            if let Some(owner) = owner.filter(|o| self.ws.pane(*o).is_none())
                && let Some((root, log)) = crate::window_hub::live_roots(cx)
                    .into_iter()
                    .filter(|(w, ..)| *w != self.window_id)
                    .filter_map(|(_, _, root)| root.upgrade())
                    .find_map(|root| {
                        let log = root.read(cx).flight_log(owner)?;
                        Some((root, log))
                    })
            {
                log.borrow_mut().record_file(r, now_ms());
                cx.defer(move |cx| root.update(cx, |r, cx| r.flight_changed(cx)));
                return;
            }
            let host = &self.docks[i].host;
            let private = self.docks[i].state.private;
            target = owner
                .filter(|o| self.ws.pane(*o).is_some())
                .or_else(|| {
                    self.ws.panes().find_map(|(pid, p)| match &p.view {
                        Pane::Ssh(v) if p.private == private => {
                            let v = v.read(cx);
                            (!v.is_files() && v.host_key_matches(host)).then_some(pid)
                        }
                        _ => None,
                    })
                })
                .unwrap_or(id);
        }
        if let Some(log) = self.flight_log(target) {
            log.borrow_mut().record_file(r, now_ms());
            self.flight_changed(cx);
        }
    }

    /// The session of pane `id` came up or went down.
    pub(super) fn on_flight_link(&mut self, id: PaneId, up: bool, cx: &mut Context<Self>) {
        if let Some(log) = self.flight_log(id) {
            // Noted while connected: the export comes when the connection may be gone.
            let peer = self.ws.pane(id).and_then(|p| match &p.view {
                Pane::Ssh(v) if up => v.read(cx).flight_peer_ip(),
                _ => None,
            });
            let mut log = log.borrow_mut();
            if let Some(ip) = peer {
                log.note_peer(ip);
            }
            if up {
                log.connected(now_ms());
            } else {
                log.disconnected(now_ms());
            }
            drop(log);
            self.flight_changed(cx);
        }
    }

    pub(super) fn flight_event(
        &mut self,
        id: PaneId,
        what: SessionEventKind,
        detail: &str,
        cx: &mut Context<Self>,
    ) {
        if let Some(log) = self.flight_log(id) {
            log.borrow_mut().record_session(what, detail, now_ms());
            self.flight_changed(cx);
        }
    }

    // ------------------------------------------------------------ drawer

    pub(super) fn toggle_flight_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let open = self.bottom_drawer != Some(BottomDrawer::Flight);
        self.bottom_drawer = open.then_some(BottomDrawer::Flight);
        if open {
            self.sync_flight_target(cx);
            self.intent = Some(Intent::FleetDiff);
        } else if self.any_fleet_diff_has_focus(window, cx) {
            self.intent = Some(Intent::ActivePane);
        }
        self.resize_all(window, cx);
        self.sync_focus(window, cx);
        cx.notify();
    }

    /// Point the panel at the active pane (done before each draw of the drawer).
    pub(super) fn sync_flight_target(&mut self, cx: &mut Context<Self>) {
        let target = self.ws.active_pane().map(|(id, p)| {
            (
                id,
                p.flight.clone(),
                crate::ui::display::display_text(&p.title, 60),
                p.private,
            )
        });
        self.flight_panel.update(cx, |panel, cx| {
            panel.set_target(
                target
                    .as_ref()
                    .map(|(id, log, label, private)| (*id, log, label.clone(), *private)),
                cx,
            )
        });
    }

    fn flight_export(&self, id: PaneId, cx: &gpui::App) -> Option<Export> {
        let p = self.ws.pane(id)?;
        let mut hosts = Vec::new();
        if p.private {
            hosts.push(p.open_label.clone());
            hosts.extend(p.quick_text.clone());
            let (host, user) = self.pane_mcp_host_user(p, cx);
            let host = host.filter(|h| !h.is_empty());
            if let (Some(h), Some(u)) = (&host, user.filter(|u| !u.is_empty())) {
                hosts.push(format!("{u}@{h}"));
            }
            hosts.extend(host);
            if let Pane::Ssh(v) = &p.view {
                hosts.extend(v.read(cx).flight_hosts());
            }
            hosts.extend(p.flight.borrow().peers().iter().cloned());
            // "user@host:port" also carries the bare host.
            let bare: Vec<String> = hosts
                .iter()
                // An IPv6 address has colons of its own.
                .filter(|h| h.parse::<std::net::IpAddr>().is_err())
                .filter_map(|h| {
                    let h = h.rsplit_once('@').map_or(h.as_str(), |(_, h)| h);
                    let h = h.split_once(':').map_or(h, |(h, _)| h);
                    (h.len() > 1).then(|| h.to_string())
                })
                .collect();
            hosts.extend(bare);
        }
        Some(Export {
            log: p.flight.clone(),
            ctx: ExportContext {
                label: p.open_label.clone(),
                private: p.private,
                hosts,
            },
        })
    }

    pub(super) fn on_flight_panel_event(
        &mut self,
        ev: FlightPanelEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match ev {
            FlightPanelEvent::Close => {
                if self.bottom_drawer == Some(BottomDrawer::Flight) {
                    self.toggle_flight_panel(window, cx);
                    self.intent = Some(Intent::ActivePane);
                    self.sync_focus(window, cx);
                }
            }
            FlightPanelEvent::Jump { pane, token, seq } => {
                let jumped = self
                    .ws
                    .pane(pane)
                    .and_then(|p| p.view.terminal(cx))
                    .is_some_and(|t| t.update(cx, |v, cx| v.jump_to_command(token, seq, cx)));
                if !jumped {
                    self.toast(
                        ToastLevel::Info,
                        "That command is no longer in the scrollback.".into(),
                        cx,
                    );
                }
            }
            FlightPanelEvent::Undo { pane, id } => self.flight_undo(pane, id, window, cx),
            FlightPanelEvent::Copy { pane, id } => {
                if let Some(e) = self.flight_export(pane, cx)
                    && let Some(text) = e.log.borrow().event(id).map(|ev| ev.detail())
                {
                    cx.write_to_clipboard(ClipboardItem::new_string(e.ctx.redact(&text)));
                    self.toast(ToastLevel::Info, "Copied.".into(), cx);
                }
            }
            FlightPanelEvent::CopyMarkdown(pane) => {
                if let Some(e) = self.flight_export(pane, cx) {
                    let text = e.log.borrow().markdown(&e.ctx, now_ms());
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    self.toast(ToastLevel::Info, "Copied.".into(), cx);
                }
            }
            FlightPanelEvent::Export(pane) => self.save_flight_markdown(pane, cx),
            FlightPanelEvent::SaveQuick { pane, ids } => {
                self.ask_flight_quick_command(pane, ids, window, cx)
            }
        }
    }

    // ------------------------------------------------------------ exports

    /// The one place the flight recorder writes to disk: to the file the user picks.
    fn save_flight_markdown(&mut self, pane: PaneId, cx: &mut Context<Self>) {
        let Some(e) = self.flight_export(pane, cx) else {
            return;
        };
        let text = e.log.borrow().markdown(&e.ctx, now_ms());
        let name = if e.ctx.private {
            "private-tab".to_string()
        } else {
            crate::output_file::safe_part(&e.ctx.label)
        };
        let (y, m, d) = crate::clock::local_date();
        let suggested = format!("{name}-flight-{y:04}{m:02}{d:02}.md");
        let dir = nekoterm_store::default_export_dir();
        let rx = cx.prompt_for_new_path(&dir, Some(&suggested));
        cx.spawn(async move |this, cx| {
            let path = match rx.await {
                Ok(Ok(Some(path))) => path,
                Ok(Err(e)) => {
                    let _ = this.update(cx, |this, cx| {
                        this.toast(
                            ToastLevel::Error,
                            format!("Could not open save dialog: {e}"),
                            cx,
                        )
                    });
                    return;
                }
                _ => return,
            };
            let to = path.clone();
            let res = cx
                .background_executor()
                .spawn(async move { std::fs::write(&to, text.as_bytes()) })
                .await;
            let _ = this.update(cx, |this, cx| match res {
                Ok(()) => this.toast(ToastLevel::Success, "Saved the postmortem.".into(), cx),
                Err(e) => this.toast(
                    ToastLevel::Error,
                    format!("Could not save the postmortem: {e}"),
                    cx,
                ),
            });
        })
        .detach();
    }

    pub(super) fn ask_flight_quick_command(
        &mut self,
        pane: PaneId,
        ids: Vec<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(e) = self.flight_export(pane, cx) else {
            return;
        };
        let text = match e.log.borrow().runbook(&ids, e.ctx.private) {
            Ok(t) => t,
            Err(why) => {
                self.toast(ToastLevel::Warning, why.into(), cx);
                return;
            }
        };
        let this = cx.weak_entity();
        let label = crate::ui::display::display_text(&e.ctx.label, 60);
        // No scrubber finds every password: the user sees what will be kept.
        let shown = Some(app::ShownText {
            note: QUICK_COMMAND_CHECK,
            text: text.clone(),
        });
        let spec = app::PromptSpec {
            title: "Save as Quick Command".into(),
            label: "Name:".into(),
            initial: format!("Runbook from {label}"),
            confirm_label: "Save".into(),
            allow_empty: false,
            shown,
            then: Rc::new(move |name, window, cx| {
                let text = text.clone();
                let _ = this.update(cx, |r, cx| {
                    r.save_flight_quick_command(name, text, window, cx)
                });
            }),
        };
        self.open_dialog(DialogKind::Prompt(spec), window, cx);
    }

    pub(super) fn save_flight_quick_command(
        &mut self,
        name: String,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = nekoterm_store::quick_commands::QuickCommandInput {
            name: name.trim().to_string(),
            text,
            enter: true,
            description: String::new(),
            folder: String::new(),
            bookmark_id: None,
        };
        let Some(store) = cx.try_global::<Services>().map(|s| s.store().clone()) else {
            return;
        };
        let made = cx.background_spawn(async move {
            store
                .create_quick_command(&input)
                .map(|_| ())
                .map_err(|e| app::describe_store_error(&e))
        });
        cx.spawn_in(window, async move |this, cx| {
            let res = made.await;
            let _ = this.update_in(cx, |r, window, cx| match res {
                Ok(()) => {
                    r.handle_request(AppRequest::QuickCommandsChanged, None, window, cx);
                    r.toast(ToastLevel::Success, "Quick command saved.".into(), cx);
                }
                Err(e) => r.toast(ToastLevel::Error, e, cx),
            });
        })
        .detach();
    }

    // ------------------------------------------------------------ undo

    /// Every browser of this window on the connection `stamp` names, with the host it is for.
    fn flight_views(
        &self,
        stamp: &ConnectionStamp,
        cx: &gpui::App,
    ) -> Vec<(files_toggle::HostKey, Entity<FilesView>)> {
        let tabs = self.ws.panes().filter_map(|(_, p)| match &p.view {
            Pane::Ssh(v) => {
                let v = v.read(cx);
                Some((v.host_key(), v.files_view()?))
            }
            _ => None,
        });
        let docked = self
            .docks
            .iter()
            .filter_map(|d| Some((d.host.clone(), d.state.view.files(cx)?)));
        tabs.chain(docked)
            .filter(|(_, f)| {
                f.read(cx)
                    .flight_identity()
                    .is_some_and(|now| now.same_as(stamp))
            })
            .collect()
    }

    /// The browser an undo runs on: the log pane's own, else one opened for the same host as the
    /// log's pane (the same bookmark), else any on the connection.
    fn flight_files(
        &self,
        pane: PaneId,
        stamp: &ConnectionStamp,
        cx: &gpui::App,
    ) -> Option<Entity<FilesView>> {
        let views = self.flight_views(stamp, cx);
        let host = match self.ws.pane(pane).map(|p| &p.view) {
            Some(Pane::Ssh(v)) => Some(v.read(cx).host_key()),
            _ => self.dock_by_id(pane).map(|i| self.docks[i].host.clone()),
        };
        let own = self.files_of_id(pane, cx);
        views
            .iter()
            .find(|(_, f)| Some(f) == own.as_ref())
            .or_else(|| views.iter().find(|(h, _)| Some(h) == host.as_ref()))
            .or_else(|| views.first())
            .map(|(_, f)| f.clone())
    }

    /// Is the log's own pane (in this window) Production with the lock on?
    fn flight_pane_locked(&self, pane: PaneId, cx: &gpui::App) -> bool {
        if !crate::prod_shield::sftp_lock_enabled(&self.settings) {
            return false;
        }
        self.ws
            .pane(pane)
            .or_else(|| self.dock_by_id(pane).map(|i| &self.docks[i].state))
            .is_some_and(|ps| self.pane_state_env_label(pane, ps, cx).is_production)
    }

    /// Every Prod-Lock that speaks about this undo, in any window.
    fn flight_locks(&self, pane: PaneId, stamp: &ConnectionStamp, cx: &gpui::App) -> FlightLocks {
        let mut locks = FlightLocks::default();
        let mut add = |root: &Root| {
            locks.pane |= root.flight_pane_locked(pane, cx);
            for (_, f) in root.flight_views(stamp, cx) {
                if let Some(period) = f.read(cx).flight_lock_period() {
                    locks.views.push((f.entity_id(), period));
                }
            }
        };
        add(self);
        for (id, _, root) in crate::window_hub::live_roots(cx) {
            if id != self.window_id
                && let Some(root) = root.upgrade()
            {
                add(root.read(cx));
            }
        }
        locks.views.sort();
        locks
    }

    /// Is Watch only on for the pane of this log, or for any pane on the same server?
    fn flight_watched(&self, pane: PaneId, stamp: &ConnectionStamp, cx: &gpui::App) -> bool {
        let on_server = |view: &Pane| match view {
            Pane::Ssh(v) => {
                let v = v.read(cx);
                v.flight_connection_matches(&stamp.connection)
                    || v.files_view().is_some_and(|f| {
                        f.read(cx)
                            .flight_identity()
                            .is_some_and(|now| now.same_as(stamp))
                    })
            }
            _ => false,
        };
        self.ws
            .panes()
            .map(|(id, p)| (id, &p.view))
            .chain(self.docks.iter().map(|d| (d.id, &d.state.view)))
            .any(|(id, view)| view.is_observe(cx) && (id == pane || on_server(view)))
    }

    fn flight_watched_anywhere(
        &self,
        pane: PaneId,
        stamp: &ConnectionStamp,
        cx: &gpui::App,
    ) -> bool {
        self.flight_watched(pane, stamp, cx)
            || crate::window_hub::live_roots(cx)
                .into_iter()
                .filter(|(id, ..)| *id != self.window_id)
                .filter_map(|(_, _, root)| root.upgrade())
                .any(|root| root.read(cx).flight_watched(pane, stamp, cx))
    }

    /// The Undo button: refuse what cannot run, and ask first on a locked Production host.
    pub(super) fn flight_undo(
        &mut self,
        pane: PaneId,
        id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((_, _, stamp)) = self.flight_undo_target(pane, id, cx) else {
            return;
        };
        let locks = self.flight_locks(pane, &stamp, cx);
        if !locks.any() {
            self.run_flight_undo(pane, id, None, cx);
            return;
        }
        let what = self
            .flight_log(pane)
            .and_then(|l| l.borrow().event(id).map(|e| e.summary()))
            .unwrap_or_default();
        let this = cx.weak_entity();
        let spec = app::ConfirmSpec {
            title: "PROD LOCK: Undo this change?".into(),
            message: format!(
                "Production host. This writes to the server to undo: {}",
                crate::ui::display::display_text(&what, 200)
            ),
            confirm_label: "Undo".into(),
            cancel_label: None,
            danger: true,
            starts_on_confirm: false,
            unattended: false,
            quiet_period: true,
            alt: None,
            details: Vec::new(),
            require_phrase: None,
            then: Rc::new(move |_w, cx| {
                let locks = locks.clone();
                let _ = this.update(cx, |r, cx| r.run_flight_undo(pane, id, Some(locks), cx));
            }),
        };
        self.open_dialog(DialogKind::Confirm(spec), window, cx);
    }

    /// Every check an undo passes before it may start, with a toast for the one that failed.
    fn flight_undo_target(
        &mut self,
        pane: PaneId,
        id: u64,
        cx: &mut Context<Self>,
    ) -> Option<(Entity<FilesView>, FlightHandle, ConnectionStamp)> {
        let log = self.flight_log(pane)?;
        let stamp = log.borrow().undo_record(id).map(|r| r.stamp.clone())?;
        if self.flight_watched_anywhere(pane, &stamp, cx) {
            self.toast(
                ToastLevel::Warning,
                crate::watch_only::TRANSFER_BLOCKED.into(),
                cx,
            );
            return None;
        }
        let Some(files) = self.flight_files(pane, &stamp, cx) else {
            self.toast(
                ToastLevel::Warning,
                "Undo needs the Files view open on the same server and connection as the change."
                    .into(),
                cx,
            );
            return None;
        };
        Some((files, log, stamp))
    }

    /// Start the undo, checking everything again (a question may have been open meanwhile).
    /// `confirmed`: the locks the Production question was answered under.
    pub(super) fn run_flight_undo(
        &mut self,
        pane: PaneId,
        id: u64,
        confirmed: Option<FlightLocks>,
        cx: &mut Context<Self>,
    ) {
        let Some((files, log, stamp)) = self.flight_undo_target(pane, id, cx) else {
            return;
        };
        let locks = self.flight_locks(pane, &stamp, cx);
        if locks.any() && confirmed.as_ref() != Some(&locks) {
            self.toast(
                ToastLevel::Warning,
                "Production lock changed; retry the action.".into(),
                cx,
            );
            return;
        }
        // `None`: already running or done.
        let Some(record) = log.borrow_mut().begin_undo(id) else {
            return;
        };
        let period = confirmed.and_then(|_| files.read(cx).flight_lock_period());
        let log_pane = (pane, self.flight_pane_locked(pane, cx));
        let started = files.update(cx, |f, cx| f.flight_undo(record.hook, period, log_pane, cx));
        self.flight_changed(cx);
        match started {
            Err(why) => {
                log.borrow_mut().finish_undo(id, Err(why.clone()), now_ms());
                self.toast(ToastLevel::Warning, why, cx);
                self.flight_changed(cx);
            }
            Ok(job) => {
                let log = Rc::downgrade(&log);
                cx.spawn(async move |_, cx| {
                    let result = job.await;
                    if let Some(log) = log.upgrade() {
                        log.borrow_mut().finish_undo(id, result.clone(), now_ms());
                    }
                    let _ = cx.update(|cx| report_undo(pane, result, cx));
                })
                .detach();
            }
        }
    }

    // ------------------------------------------------------------ port forwards

    /// The change callback of a port forwards dialog, recording what was added and removed.
    pub(super) fn flight_forward_recorder(
        &self,
        view: &Entity<SshView>,
        backend: std::sync::Arc<dyn crate::forwards_ui::ForwardBackend>,
        cx: &mut Context<Self>,
    ) -> impl Fn(&mut gpui::App) + 'static + use<> {
        let pane = self
            .ws
            .panes()
            .map(|(id, p)| (id, &p.view))
            .chain(self.docks.iter().map(|d| (d.id, &d.state.view)))
            .find_map(|(id, v)| matches!(v, Pane::Ssh(v) if v == view).then_some(id));
        let root = cx.weak_entity();
        let lines = |b: &dyn crate::forwards_ui::ForwardBackend| {
            b.forwards()
                .into_iter()
                .map(|f| (f.id, crate::forwards_ui::forward_line(&f.spec)))
                .collect::<HashMap<_, _>>()
        };
        let known = std::cell::RefCell::new(lines(&*backend));
        move |cx: &mut gpui::App| {
            // A lost connection is not the user removing forwards.
            if !backend.is_connected() {
                return;
            }
            let now = lines(&*backend);
            let before = known.replace(now.clone());
            let mut changes = Vec::new();
            for (id, line) in &now {
                if !before.contains_key(id) {
                    changes.push((SessionEventKind::ForwardAdded, line.clone()));
                }
            }
            for (id, line) in &before {
                if !now.contains_key(id) {
                    changes.push((SessionEventKind::ForwardRemoved, line.clone()));
                }
            }
            let Some(pane) = pane else {
                return;
            };
            if changes.is_empty() {
                return;
            }
            let root = root.clone();
            cx.defer(move |cx| {
                let _ = root.update(cx, |r, cx| {
                    for (what, line) in &changes {
                        r.flight_event(pane, *what, line, cx);
                    }
                });
            });
        }
    }
}

/// Watch an MCP action the client was allowed to run on pane `pane_id`: send how it ended. A
/// sender dropped unused (cancelled, connection lost) is recorded as a failure.
pub(crate) fn track_mcp_action(
    pane_id: Option<u64>,
    detail: String,
    cx: &mut gpui::App,
) -> futures::channel::oneshot::Sender<Result<(), String>> {
    let (done, outcome) = futures::channel::oneshot::channel();
    cx.spawn(async move |cx| {
        let outcome = outcome
            .await
            .unwrap_or_else(|_| Err("It did not complete.".into()));
        let _ = cx.update(|cx| record_mcp_action(pane_id, detail, outcome, cx));
    })
    .detach();
    done
}

/// Record a finished MCP action in the timeline of pane `pane_id`, wherever it is now.
fn record_mcp_action(
    pane_id: Option<u64>,
    detail: String,
    outcome: Result<(), String>,
    cx: &mut gpui::App,
) {
    let Some(pane_id) = pane_id else {
        return;
    };
    let (what, detail) = match outcome {
        Ok(()) => (SessionEventKind::McpAction, detail),
        // The reason first: a long command must not cut it off.
        Err(why) => (SessionEventKind::McpFailed, format!("{why}\n{detail}")),
    };
    for (_, _, root) in crate::window_hub::live_roots(cx) {
        let Some(root) = root.upgrade() else {
            continue;
        };
        let found = root.update(cx, |r, cx| {
            let id =
                r.ws.panes()
                    .map(|(id, _)| id)
                    .find(|id| id.raw() == pane_id);
            if let Some(id) = id {
                r.flight_event(id, what, &detail, cx);
            }
            id.is_some()
        });
        if found {
            break;
        }
    }
}

#[cfg(all(test, not(windows)))]
#[path = "flight_tests.rs"]
mod tests;
