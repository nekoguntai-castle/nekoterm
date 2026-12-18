//! Saved workspace layouts: pure conversion between live tab trees and store templates,
//! startup-restore setting helpers, security detail lines, and the Save / Parameters dialogs.

use crate::app::{AppRequest, describe_store_error};
use crate::binding_trust::DetailLine;
use crate::ui::display::display_text;
use crate::ui::flex::LayoutExt;
use crate::ui::in_flight::InFlight;
use crate::ui::modal::{ModalKey, dialog_footer, dialog_key, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::panes::{Axis, Layout, PaneId};
use crate::ui::scale::{T_BODY, T_SMALL};
use crate::ui::scroll::scroll_container;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::toast::ToastLevel;
use crate::ui::widgets::{Btn, ButtonKind, button, message_slot};
use gpui::{
    App, AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, ScrollHandle, Styled, Subscription, Window,
    canvas, div, px,
};
/// One wording of "make a layout from the current tab": the tab menu, the "+" menu, the tmux window
/// menu, the Layouts section of the sidebar and the palette (which adds nothing). It ends in dots
/// because it opens a window that asks for the layout's name.
pub const SAVE_LAYOUT_LABEL: &str = "Save tab as layout...";

use nekoterm_store::layouts::{
    self, LayoutAxis, LayoutChild, LayoutNode, LayoutParam, PaneTemplate, PaneTemplateKind,
    SavedLayout,
};
use nekoterm_store::settings::AppSettings;
use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Instant;

/// Machine-local setting: `"off"` (default), `"last_session"`, or `"layout"`.
pub const STARTUP_RESTORE_KEY: &str = "ui.startup_restore";
/// Machine-local setting: layout id to open when `ui.startup_restore == "layout"`.
pub const STARTUP_LAYOUT_ID_KEY: &str = "ui.startup_layout_id";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum StartupRestoreMode {
    #[default]
    Off,
    LastSession,
    Layout,
}

impl StartupRestoreMode {
    pub fn as_str(self) -> &'static str {
        match self {
            StartupRestoreMode::Off => "off",
            StartupRestoreMode::LastSession => "last_session",
            StartupRestoreMode::Layout => "layout",
        }
    }

    pub fn from_settings(s: &AppSettings) -> Self {
        match s.extra.get(STARTUP_RESTORE_KEY).and_then(|v| v.as_str()) {
            Some("last_session") => StartupRestoreMode::LastSession,
            Some("layout") => StartupRestoreMode::Layout,
            _ => StartupRestoreMode::Off,
        }
    }
}

/// What the Welcome tab's "Reopen my tabs next time" check box shows for the stored start-up
/// choice (the key Settings, Window, "When NekoTerm starts" writes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReopenTabs {
    /// Off (the default): the next start opens one fresh shell.
    Off,
    /// Last session: ticked.
    On,
    /// A saved layout is chosen: the box is not ticked and cannot be changed here, or it would
    /// drop that choice. Settings changes it.
    SavedLayout,
}

pub fn reopen_tabs_state(s: &AppSettings) -> ReopenTabs {
    match StartupRestoreMode::from_settings(s) {
        StartupRestoreMode::Off => ReopenTabs::Off,
        StartupRestoreMode::LastSession => ReopenTabs::On,
        StartupRestoreMode::Layout => ReopenTabs::SavedLayout,
    }
}

/// The Welcome check box's write, on the key Settings uses ([`STARTUP_RESTORE_KEY`]). On means
/// Last session; off removes the key, the way Settings stores its default ("Absent means
/// off"). While a saved layout is chosen it changes nothing.
pub fn set_reopen_tabs(s: &mut AppSettings, on: bool) {
    if reopen_tabs_state(s) == ReopenTabs::SavedLayout {
        return;
    }
    if on {
        s.extra.insert(
            STARTUP_RESTORE_KEY.to_string(),
            StartupRestoreMode::LastSession.as_str().into(),
        );
    } else {
        s.extra.remove(STARTUP_RESTORE_KEY);
    }
}

/// Put the start-up key back to `before` (what it held before `set_reopen_tabs`), when the
/// write to the store did not happen.
pub fn restore_reopen_key(s: &mut AppSettings, before: Option<serde_json::Value>) {
    match before {
        Some(v) => {
            s.extra.insert(STARTUP_RESTORE_KEY.to_string(), v);
        }
        None => {
            s.extra.remove(STARTUP_RESTORE_KEY);
        }
    }
}
pub fn startup_layout_id(s: &AppSettings) -> Option<String> {
    s.extra
        .get(STARTUP_LAYOUT_ID_KEY)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

// ---------------------------------------------------------------------------
// Capturing a live tab into a LayoutNode
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureSource {
    Local {
        cwd: Option<String>,
    },
    Bookmark {
        bookmark_id: String,
        fallback_label: String,
    },
    SshQuick {
        host: String,
        port: Option<u16>,
        user: Option<String>,
    },
    TelnetQuick {
        host: String,
        port: Option<u16>,
    },
    SerialQuick {
        port: String,
        baud: Option<u32>,
    },
    Private,
    Files,
    Notice,
    /// A tmux window's pane (the window belongs to the tmux session, not to a layout).
    Tmux,
    /// A container, discovered-host or shell-list shell: no template opens it again.
    Target,
    /// A connection or shell with no address a layout could open again.
    NoAddress,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CaptureStats {
    pub kept: usize,
    pub skipped_private: usize,
    pub skipped_files: usize,
    pub skipped_notice: usize,
    pub skipped_tmux: usize,
    pub skipped_target: usize,
    pub skipped_no_address: usize,
}

impl CaptureStats {
    pub fn skipped_any(self) -> bool {
        self.skipped_private > 0
            || self.skipped_files > 0
            || self.skipped_notice > 0
            || self.skipped_tmux > 0
            || self.skipped_target > 0
            || self.skipped_no_address > 0
    }

    /// What was left out, by kind of pane, for the dialog (one entry per kind that occurred).
    pub fn skipped_kinds(self) -> Vec<String> {
        let mut out = Vec::new();
        let mut add = |n: usize, what: &str| {
            if n > 0 {
                out.push(format!("{n} {what}"));
            }
        };
        add(self.skipped_private, "private");
        add(self.skipped_files, "Files");
        add(self.skipped_notice, "notice");
        add(self.skipped_tmux, "tmux window");
        add(self.skipped_target, "container, host or shell-list shell");
        add(
            self.skipped_no_address,
            "session with no address to open again",
        );
        out
    }
}

/// Convert a quick-connect target string into a `PaneTemplateKind` (never keeping passwords).
pub fn template_from_quick_text(text: &str) -> Option<PaneTemplateKind> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    let lower = t.to_ascii_lowercase();
    if let Some(rest) = lower
        .strip_prefix("telnet://")
        .map(|_| &t["telnet://".len()..])
    {
        if rest.contains('@') {
            return None;
        }
        let (host, port) = split_host_port_opt(rest);
        if host.is_empty() {
            return None;
        }
        return Some(PaneTemplateKind::TelnetQuick { host, port });
    }
    if let Some(rest) = lower.strip_prefix("serial:").map(|_| &t["serial:".len()..]) {
        let rest = rest.strip_prefix("//").unwrap_or(rest);
        let (port, baud) = match rest.split_once('?') {
            Some((p, q)) => {
                let b = q.strip_prefix("baud=").and_then(|v| v.parse::<u32>().ok());
                (p.to_string(), b)
            }
            None => (rest.to_string(), None),
        };
        if port.trim().is_empty() {
            return None;
        }
        return Some(PaneTemplateKind::SerialQuick { port, baud });
    }
    let (user, host, port) = nekoterm_core::ssh::parse_target(t);
    if host.is_empty() || user.as_deref().is_some_and(|u| u.contains(':')) {
        return None;
    }
    Some(PaneTemplateKind::SshQuick { host, port, user })
}

fn split_host_port_opt(s: &str) -> (String, Option<u16>) {
    if let Some(r) = s.strip_prefix('[')
        && let Some((h, tail)) = r.split_once(']')
    {
        let p = tail.strip_prefix(':').and_then(|p| p.parse::<u16>().ok());
        return (h.to_string(), p.filter(|&n| n > 0));
    }
    match s.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => {
            (h.to_string(), p.parse::<u16>().ok().filter(|&n| n > 0))
        }
        _ => (s.to_string(), None),
    }
}

/// Format a `PaneTemplate` back into a quick-connect string for `quick_form::prepare` or
/// `TabKind::Quick`. Returns `None` for Local or Bookmark panes, or if an address contains a
/// password.
pub fn template_to_quick_text(tpl: &PaneTemplate) -> Option<String> {
    match &tpl.kind {
        PaneTemplateKind::SshQuick { host, port, user } => {
            let host = host.trim();
            if host.is_empty() || nekoterm_store::util::strip_password_from_userinfo(host) != host {
                return None;
            }
            if user.as_deref().is_some_and(|u| u.contains(':')) {
                return None;
            }
            let mut out = String::new();
            if let Some(u) = user.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
                out.push_str(u);
                out.push('@');
            }
            let bracketed = if host.contains(':') && !host.starts_with('[') {
                format!("[{host}]")
            } else {
                host.to_string()
            };
            out.push_str(&bracketed);
            if let Some(p) = port.filter(|&p| p > 0) {
                out.push(':');
                out.push_str(&p.to_string());
            }
            Some(out)
        }
        PaneTemplateKind::TelnetQuick { host, port } => {
            let host = host.trim();
            if host.is_empty() || host.contains('@') {
                return None;
            }
            let bracketed = if host.contains(':') && !host.starts_with('[') {
                format!("[{host}]")
            } else {
                host.to_string()
            };
            Some(match port.filter(|&p| p > 0) {
                Some(p) => format!("telnet://{bracketed}:{p}"),
                None => format!("telnet://{bracketed}"),
            })
        }
        PaneTemplateKind::SerialQuick { port, baud } => {
            let port = port.trim();
            if port.is_empty() {
                return None;
            }
            Some(match baud {
                Some(b) => format!("serial:{port}?baud={b}"),
                None => format!("serial:{port}"),
            })
        }
        PaneTemplateKind::Local { .. } | PaneTemplateKind::Bookmark { .. } => None,
    }
}

/// Capture a live tab's `Layout` tree into a `LayoutNode`, skipping Private, Files, and Notice
/// panes and collapsing single-child splits.
pub fn capture_tree(
    layout: &Layout,
    source_of: &dyn Fn(PaneId) -> CaptureSource,
) -> (Option<LayoutNode>, CaptureStats) {
    fn walk(
        layout: &Layout,
        source_of: &dyn Fn(PaneId) -> CaptureSource,
        stats: &mut CaptureStats,
    ) -> Option<LayoutNode> {
        match layout {
            Layout::Leaf(id) => match source_of(*id) {
                CaptureSource::Local { cwd } => {
                    stats.kept += 1;
                    Some(LayoutNode::Leaf(PaneTemplate::local(cwd, None)))
                }
                CaptureSource::Bookmark {
                    bookmark_id,
                    fallback_label,
                } => {
                    stats.kept += 1;
                    Some(LayoutNode::Leaf(PaneTemplate::bookmark(
                        bookmark_id,
                        (!fallback_label.trim().is_empty()).then_some(fallback_label),
                    )))
                }
                CaptureSource::SshQuick { host, port, user } => {
                    stats.kept += 1;
                    Some(LayoutNode::Leaf(PaneTemplate {
                        kind: PaneTemplateKind::SshQuick { host, port, user },
                        title: None,
                    }))
                }
                CaptureSource::TelnetQuick { host, port } => {
                    stats.kept += 1;
                    Some(LayoutNode::Leaf(PaneTemplate {
                        kind: PaneTemplateKind::TelnetQuick { host, port },
                        title: None,
                    }))
                }
                CaptureSource::SerialQuick { port, baud } => {
                    stats.kept += 1;
                    Some(LayoutNode::Leaf(PaneTemplate {
                        kind: PaneTemplateKind::SerialQuick { port, baud },
                        title: None,
                    }))
                }
                CaptureSource::Private => {
                    stats.skipped_private += 1;
                    None
                }
                CaptureSource::Files => {
                    stats.skipped_files += 1;
                    None
                }
                CaptureSource::Notice => {
                    stats.skipped_notice += 1;
                    None
                }
                CaptureSource::Tmux => {
                    stats.skipped_tmux += 1;
                    None
                }
                CaptureSource::Target => {
                    stats.skipped_target += 1;
                    None
                }
                CaptureSource::NoAddress => {
                    stats.skipped_no_address += 1;
                    None
                }
            },
            Layout::Split { axis, children } => {
                let axis = match axis {
                    Axis::Horizontal => LayoutAxis::Horizontal,
                    Axis::Vertical => LayoutAxis::Vertical,
                };
                let mut kept = Vec::new();
                for (child, ratio) in children {
                    if let Some(node) = walk(child, source_of, stats) {
                        kept.push(LayoutChild {
                            node,
                            ratio: *ratio,
                        });
                    }
                }
                match kept.len() {
                    0 => None,
                    1 => Some(kept.remove(0).node),
                    _ => {
                        let mut node = LayoutNode::Split {
                            axis,
                            children: kept,
                        };
                        node.normalize();
                        Some(node)
                    }
                }
            }
        }
    }

    let mut stats = CaptureStats::default();
    let mut node = walk(layout, source_of, &mut stats);
    if let Some(n) = &mut node {
        n.normalize();
    }
    (node, stats)
}

/// Convert a stored `LayoutNode` into a live `ui::panes::Layout` tree, allocating one fresh
/// `PaneId` per leaf and returning the `(PaneId, PaneTemplate)` pairs in layout order.
pub fn instantiate_tree(node: &LayoutNode) -> (Layout, Vec<(PaneId, PaneTemplate)>) {
    fn walk(node: &LayoutNode, leaves: &mut Vec<(PaneId, PaneTemplate)>) -> Layout {
        match node {
            LayoutNode::Leaf(tpl) => {
                let id = PaneId::alloc();
                leaves.push((id, tpl.clone()));
                Layout::Leaf(id)
            }
            LayoutNode::Split { axis, children } => {
                let a = match axis {
                    LayoutAxis::Horizontal => Axis::Horizontal,
                    LayoutAxis::Vertical => Axis::Vertical,
                };
                let kids = children
                    .iter()
                    .map(|c| (walk(&c.node, leaves), c.ratio))
                    .collect();
                Layout::Split {
                    axis: a,
                    children: kids,
                }
            }
        }
    }
    let mut leaves = Vec::new();
    let mut layout = walk(node, &mut leaves);
    layout.normalize();
    (layout, leaves)
}

/// Label of the first kept non-private leaf in `tree` (used as fallback tab title / initial
/// layout name when a mixed tab had Private panes whose `tab.title` must not leak).
pub fn first_kept_pane_label(tree: &LayoutNode) -> String {
    match tree {
        LayoutNode::Leaf(tpl) => match &tpl.kind {
            PaneTemplateKind::Local { .. } => "Local".to_string(),
            PaneTemplateKind::Bookmark {
                bookmark_id,
                fallback_label,
            } => fallback_label
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| bookmark_id.clone()),
            PaneTemplateKind::SshQuick { host, .. }
            | PaneTemplateKind::TelnetQuick { host, .. } => host.clone(),
            PaneTemplateKind::SerialQuick { port, .. } => port.clone(),
        },
        LayoutNode::Split { children, .. } => children
            .first()
            .map(|c| first_kept_pane_label(&c.node))
            .unwrap_or_else(|| "Layout".to_string()),
    }
}

/// Summary lines for confirming an unreviewed/imported layout before running startup commands,
/// custom shell programs, or opening remote sessions.
pub fn layout_security_details(tree: &LayoutNode) -> Vec<DetailLine> {
    fn walk(node: &LayoutNode, idx: &mut usize, out: &mut Vec<DetailLine>) {
        match node {
            LayoutNode::Leaf(tpl) => {
                *idx += 1;
                let n = *idx;
                let target = match &tpl.kind {
                    PaneTemplateKind::Local { .. } => {
                        if let Some(d) = tpl.effective_cwd() {
                            format!("Local shell in {}", display_text(d, 100))
                        } else {
                            "Local shell".to_string()
                        }
                    }
                    PaneTemplateKind::Bookmark {
                        bookmark_id,
                        fallback_label,
                    } => {
                        let label = fallback_label.as_deref().unwrap_or(bookmark_id);
                        format!("Bookmark: {}", display_text(label, 100))
                    }
                    PaneTemplateKind::SshQuick { host, port, user } => {
                        let u = user.as_deref().filter(|u| !u.is_empty());
                        let addr = match (u, port) {
                            (Some(u), Some(p)) => format!("{u}@{host}:{p}"),
                            (Some(u), None) => format!("{u}@{host}"),
                            (None, Some(p)) => format!("{host}:{p}"),
                            (None, None) => host.clone(),
                        };
                        format!("SSH: {}", display_text(&addr, 100))
                    }
                    PaneTemplateKind::TelnetQuick { host, port } => {
                        let addr = match port {
                            Some(p) => format!("{host}:{p}"),
                            None => host.clone(),
                        };
                        format!("Telnet: {}", display_text(&addr, 100))
                    }
                    PaneTemplateKind::SerialQuick { port, baud } => match baud {
                        Some(b) => format!("Serial: {} @ {b}", display_text(port, 80)),
                        None => format!("Serial: {}", display_text(port, 80)),
                    },
                };
                out.push(DetailLine {
                    label: format!("Pane {n}"),
                    text: target,
                    danger: false,
                });
                if let Some(sh) = tpl.effective_shell() {
                    out.push(DetailLine {
                        label: format!("Pane {n} program"),
                        text: format!("Program: {}", crate::binding_trust::quote(sh, 120)),
                        danger: true,
                    });
                }
                if let Some(cmd) = tpl.effective_startup_command() {
                    out.push(DetailLine {
                        label: format!("Pane {n} startup command"),
                        text: crate::binding_trust::quote(cmd, 120),
                        danger: true,
                    });
                }
            }
            LayoutNode::Split { children, .. } => {
                for c in children {
                    walk(&c.node, idx, out);
                }
            }
        }
    }
    let mut out = Vec::new();
    let mut idx = 0;
    walk(tree, &mut idx, &mut out);
    out
}

// ---------------------------------------------------------------------------
// SaveLayoutDialog
// ---------------------------------------------------------------------------

pub struct SaveLayoutDialog {
    tree: LayoutNode,
    stats: CaptureStats,
    field: Entity<TextField>,
    focus: FocusHandle,
    cancel_focus: FocusHandle,
    ok_focus: FocusHandle,
    error: Option<String>,
    /// When the typed name matches an existing layout, hold it here so the user can confirm
    /// replacing it instead of overwriting silently.
    overwrite_target: Option<SavedLayout>,
    saving: InFlight,
    submitted: bool,
    _sub: Subscription,
}

impl EventEmitter<AppRequest> for SaveLayoutDialog {}

impl Focusable for SaveLayoutDialog {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl SaveLayoutDialog {
    pub fn new(
        initial_name: String,
        tree: LayoutNode,
        stats: CaptureStats,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial = display_text(&initial_name, layouts::MAX_NAME_CHARS);
        let field = cx.new(|cx| {
            let mut f = TextField::new("save-layout-name", cx).placeholder("Layout name");
            f.set_text(&initial, cx);
            f
        });
        let sub = cx.subscribe_in(
            &field,
            window,
            |this, _f, ev: &FieldEvent, window, cx| match ev {
                FieldEvent::Submit => this.save(false, window, cx),
                FieldEvent::Cancel => cx.emit(AppRequest::CloseDialog),
                FieldEvent::Changed => {
                    this.error = None;
                    this.overwrite_target = None;
                    cx.notify();
                }
            },
        );
        field.update(cx, |f, cx| {
            f.select_all(cx);
            f.focus(window);
        });
        SaveLayoutDialog {
            tree,
            stats,
            field,
            focus: cx.focus_handle(),
            cancel_focus: cx.focus_handle().tab_stop(true),
            ok_focus: cx.focus_handle().tab_stop(true),
            error: None,
            overwrite_target: None,
            saving: InFlight::default(),
            submitted: false,
            _sub: sub,
        }
    }

    fn save(&mut self, confirm_replace: bool, _window: &mut Window, cx: &mut Context<Self>) {
        if self.submitted {
            return;
        }
        let raw_name = self.field.read(cx).text().to_string();
        let clean = match layouts::clean_name(&raw_name) {
            Ok(n) => n,
            Err(e) => {
                self.error = Some(e.to_string());
                cx.notify();
                return;
            }
        };
        if !self.saving.begin() {
            return;
        }
        let tree = self.tree.clone();
        let existing_id = if confirm_replace {
            self.overwrite_target
                .as_ref()
                .filter(|l| l.name == clean)
                .map(|l| l.id.clone())
        } else {
            None
        };
        crate::app::with_store(
            cx,
            move |svc| -> Result<SaveOutcome, nekoterm_store::Error> {
                let store = svc.store();
                if let Some(id) = existing_id {
                    let saved = store.update_layout(&id, &clean, tree, true)?;
                    return Ok(SaveOutcome::Saved(saved, true));
                }
                if let Some(existing) = store.get_layout_by_name(&clean)? {
                    return Ok(SaveOutcome::Exists(existing));
                }
                let saved = store.create_layout(&clean, tree)?;
                Ok(SaveOutcome::Saved(saved, false))
            },
            move |this: &mut SaveLayoutDialog, res, cx| {
                this.saving.finish();
                match res {
                    Some(Ok(SaveOutcome::Saved(saved, replaced))) => {
                        this.submitted = true;
                        let verb = if replaced { "Updated" } else { "Saved" };
                        cx.emit(AppRequest::LayoutsChanged);
                        cx.emit(AppRequest::Toast(
                            ToastLevel::Info,
                            format!(
                                "{verb} layout \"{}\" ({} pane{}).",
                                saved.name,
                                saved.tree.leaf_count(),
                                if saved.tree.leaf_count() == 1 {
                                    ""
                                } else {
                                    "s"
                                }
                            ),
                        ));
                        cx.emit(AppRequest::CloseDialog);
                    }
                    Some(Ok(SaveOutcome::Exists(existing))) => {
                        this.overwrite_target = Some(existing);
                        this.error = Some(
                            "A layout with that name already exists. Press Replace to overwrite it, or choose another name."
                                .into(),
                        );
                        cx.notify();
                    }
                    Some(Err(e)) => {
                        this.error = Some(describe_store_error(&e));
                        cx.notify();
                    }
                    None => {
                        this.error = Some("Storage is not available.".into());
                        cx.notify();
                    }
                }
            },
        );
    }
}

enum SaveOutcome {
    Saved(SavedLayout, bool),
    Exists(SavedLayout),
}

impl Render for SaveLayoutDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        self.field.update(cx, |f, _| f.set_palette(p));
        let pane_n = self.stats.kept;
        let mut summary = format!(
            "Captures the current tab's split tree and {pane_n} pane{}.",
            if pane_n == 1 { "" } else { "s" }
        );
        if self.stats.skipped_any() {
            let skipped = self.stats.skipped_kinds();
            summary.push_str(&format!(
                " Left out (never saved): {} pane(s).",
                skipped.join(", ")
            ));
        }

        let body = div()
            .vbox()
            .gap(px(8.0))
            .child(div().text_color(hsla(p.text)).child("Layout name"))
            .child(self.field.clone())
            .child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child(summary),
            )
            .child(message_slot(
                self.error.as_ref().map(|e| {
                    (
                        e.clone().into(),
                        if self.overwrite_target.is_some() {
                            p.warn
                        } else {
                            p.danger
                        },
                    )
                }),
                2,
            ));

        let replace_mode = self.overwrite_target.is_some();
        let busy = self.saving.is_running() || self.submitted;
        let footer = dialog_footer()
            .child(
                Btn::secondary("save-layout-cancel", "Cancel", &p)
                    .enabled(!busy)
                    .on(cx.listener(|_this, _e, _w, cx| cx.emit(AppRequest::CloseDialog)))
                    .track_focus(&self.cancel_focus),
            )
            .child(
                button(
                    "save-layout-ok",
                    if replace_mode { "Replace" } else { "Save" },
                    if replace_mode {
                        ButtonKind::Danger
                    } else {
                        ButtonKind::Primary
                    },
                    !busy,
                    &p,
                    cx.listener(move |this, _e, window, cx| this.save(replace_mode, window, cx)),
                )
                .track_focus(&self.ok_focus),
            )
            .into_any_element();

        div()
            .id("save-layout-dialog")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|_this, ev: &KeyDownEvent, window, cx| {
                if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
                    cx.emit(AppRequest::CloseDialog);
                    cx.stop_propagation();
                }
            }))
            .child(modal_frame(
                &p,
                window,
                "Save tab as layout",
                440.0,
                body.into_any_element(),
                Some(footer),
            ))
    }
}

// ---------------------------------------------------------------------------
// LayoutParamsDialog (for {{param}} and {{param=default}} prompts)
// ---------------------------------------------------------------------------

pub type ParamsSubmit = Rc<dyn Fn(HashMap<String, String>, &mut Window, &mut App)>;

pub struct LayoutParamsDialog {
    layout_name: String,
    params: Vec<LayoutParam>,
    fields: Vec<Entity<TextField>>,
    has_commands: bool,
    danger: bool,
    opened: Instant,
    submitted: bool,
    scroll: ScrollHandle,
    scroll_to: Rc<Cell<Option<usize>>>,
    focus: FocusHandle,
    cancel_focus: FocusHandle,
    open_focus: FocusHandle,
    error: Option<String>,
    on_submit: ParamsSubmit,
    _subs: Vec<Subscription>,
}

impl EventEmitter<AppRequest> for LayoutParamsDialog {}

impl Focusable for LayoutParamsDialog {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl LayoutParamsDialog {
    pub fn new(
        layout_name: String,
        params: Vec<LayoutParam>,
        has_commands: bool,
        danger: bool,
        on_submit: ParamsSubmit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut fields = Vec::with_capacity(params.len());
        let mut subs = Vec::with_capacity(params.len() * 2);
        for (i, param) in params.iter().enumerate() {
            let def = param.default.clone().unwrap_or_default();
            let ph = if def.is_empty() {
                "Enter value".to_string()
            } else {
                format!("Default: {def}")
            };
            let field = cx.new(|cx| {
                let mut f = TextField::new(format!("layout-param-{i}"), cx).placeholder(ph);
                if !def.is_empty() {
                    f.set_text(&def, cx);
                }
                f
            });
            let sub = cx.subscribe_in(
                &field,
                window,
                move |this, _f, ev: &FieldEvent, window, cx| match ev {
                    FieldEvent::Submit => this.on_field_submit(i, window, cx),
                    FieldEvent::Cancel => cx.emit(AppRequest::CloseDialog),
                    FieldEvent::Changed => {
                        this.error = None;
                        cx.notify();
                    }
                },
            );
            let field_focus = field.read(cx).focus_handle(cx);
            let focus_sub = cx.on_focus_in(&field_focus, window, move |this, _w, cx| {
                this.scroll_to.set(Some(i));
                cx.notify();
            });
            fields.push(field);
            subs.push(sub);
            subs.push(focus_sub);
        }
        if let Some(first) = fields.first() {
            first.update(cx, |f, cx| {
                f.select_all(cx);
                f.focus(window);
            });
        }
        LayoutParamsDialog {
            layout_name: display_text(&layout_name, 80),
            params,
            fields,
            has_commands,
            danger,
            opened: Instant::now(),
            submitted: false,
            scroll: ScrollHandle::new(),
            scroll_to: Rc::new(Cell::new(None)),
            focus: cx.focus_handle(),
            cancel_focus: cx.focus_handle().tab_stop(true),
            open_focus: cx.focus_handle().tab_stop(true),
            error: None,
            on_submit,
            _subs: subs,
        }
    }

    fn on_field_submit(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        if idx + 1 < self.fields.len() {
            if let Some(next) = self.fields.get(idx + 1) {
                next.update(cx, |f, cx| {
                    f.select_all(cx);
                    f.focus(window);
                });
                self.scroll_to.set(Some(idx + 1));
                cx.notify();
            }
            return;
        }
        self.submit(window, cx);
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.submit_at(Instant::now(), window, cx);
    }

    fn submit_at(&mut self, now: Instant, window: &mut Window, cx: &mut Context<Self>) {
        if self.submitted {
            return;
        }
        if self.danger && crate::confirm::in_grace(self.opened, now) {
            return;
        }
        self.submitted = true;
        let mut out = HashMap::new();
        for (param, field) in self.params.iter().zip(&self.fields) {
            let raw = field.read(cx).text().to_string();
            let clean = layouts::sanitize_param_value(&raw);
            out.insert(param.name.clone(), clean);
        }
        let cb = self.on_submit.clone();
        cx.emit(AppRequest::CloseDialog);
        window.defer(cx, move |window, cx| cb(out, window, cx));
    }
}

impl Render for LayoutParamsDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        for f in &self.fields {
            f.update(cx, |f, _| f.set_palette(p));
        }

        let mut list = scroll_container("layout-params-list", &self.scroll, &p)
            .flex_1()
            .min_h_0()
            .max_h(px(340.0))
            .vbox()
            .gap(px(8.0));

        for (i, (param, field)) in self.params.iter().zip(&self.fields).enumerate() {
            let mut row = div()
                .relative()
                .flex_none()
                .vbox()
                .gap(px(4.0))
                .child(
                    div()
                        .text_size(px(T_BODY))
                        .text_color(hsla(p.text))
                        .child(display_text(&param.name, 64)),
                )
                .child(field.clone());
            if self.scroll_to.get() == Some(i) {
                let pending = self.scroll_to.clone();
                let handle = self.scroll.clone();
                row = row.child(
                    canvas(
                        move |bounds, window, _cx| {
                            if pending.get() == Some(i) {
                                pending.set(None);
                                crate::ui::scroll::ensure_visible(&handle, bounds);
                                crate::ui::scroll::redraw_after_this_frame(window);
                            }
                        },
                        |_, _, _, _| {},
                    )
                    .absolute()
                    .size_full(),
                );
            }
            list = list.child(row);
        }

        let mut body = div()
            .vbox()
            .flex_1()
            .min_h_0()
            .gap(px(8.0))
            .child(
                div()
                    .flex_none()
                    .text_size(px(T_BODY))
                    .text_color(hsla(p.text_dim))
                    .child(format!("Fill in parameters for \"{}\":", self.layout_name)),
            )
            .child(list);

        if self.has_commands {
            body = body.child(
                div()
                    .flex_none()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.warn))
                    .child("This layout runs startup commands or custom programs in local panes."),
            );
        }

        body = body.child(message_slot(
            self.error.as_ref().map(|e| (e.clone().into(), p.danger)),
            1,
        ));

        let enabled = !self.submitted;
        let footer = dialog_footer()
            .child(
                Btn::secondary("layout-params-cancel", "Cancel", &p)
                    .on(cx.listener(|_this, _e, _w, cx| cx.emit(AppRequest::CloseDialog)))
                    .track_focus(&self.cancel_focus),
            )
            .child(
                Btn::primary("layout-params-open", "Open layout", &p)
                    .enabled(enabled)
                    .on(cx.listener(|this, _e, window, cx| this.submit(window, cx)))
                    .track_focus(&self.open_focus),
            )
            .into_any_element();

        div()
            .id("layout-params-dialog")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|_this, ev: &KeyDownEvent, window, cx| {
                if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
                    cx.emit(AppRequest::CloseDialog);
                    cx.stop_propagation();
                }
            }))
            .child(modal_frame(
                &p,
                window,
                "Open layout",
                460.0,
                body.into_any_element(),
                Some(footer),
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::panes::PaneId;

    /// Audit 3 M-12: a pane left out of a layout is named by its kind, not called a notice.
    #[test]
    fn capture_names_the_kind_of_every_pane_it_skips() {
        let ids: Vec<PaneId> = (0..4).map(|_| PaneId::alloc()).collect();
        let tree = Layout::Split {
            axis: Axis::Horizontal,
            children: ids.iter().map(|id| (Layout::Leaf(*id), 0.25)).collect(),
        };
        let (captured, stats) = capture_tree(&tree, &|id| {
            if id == ids[0] {
                CaptureSource::Target
            } else if id == ids[1] {
                CaptureSource::Tmux
            } else if id == ids[2] {
                CaptureSource::NoAddress
            } else {
                CaptureSource::Notice
            }
        });
        assert!(captured.is_none());
        assert!(stats.skipped_any());
        let kinds = stats.skipped_kinds();
        assert_eq!(
            kinds,
            vec![
                "1 notice",
                "1 tmux window",
                "1 container, host or shell-list shell",
                "1 session with no address to open again"
            ]
        );
        assert_eq!(stats.skipped_notice, 1);
    }

    #[test]
    fn capture_skips_private_and_files_and_collapses_single_child_splits() {
        let p_local = PaneId::alloc();
        let p_priv = PaneId::alloc();
        let p_files = PaneId::alloc();
        let p_bm = PaneId::alloc();
        let tree = Layout::Split {
            axis: Axis::Horizontal,
            children: vec![
                (Layout::Leaf(p_local), 0.5),
                (
                    Layout::Split {
                        axis: Axis::Vertical,
                        children: vec![
                            (Layout::Leaf(p_priv), 0.3),
                            (Layout::Leaf(p_files), 0.3),
                            (Layout::Leaf(p_bm), 0.4),
                        ],
                    },
                    0.5,
                ),
            ],
        };
        let (captured, stats) = capture_tree(&tree, &|id| {
            if id == p_local {
                CaptureSource::Local {
                    cwd: Some("/srv/app".into()),
                }
            } else if id == p_priv {
                CaptureSource::Private
            } else if id == p_files {
                CaptureSource::Files
            } else {
                CaptureSource::Bookmark {
                    bookmark_id: "b1".into(),
                    fallback_label: "prod".into(),
                }
            }
        });
        assert_eq!(stats.kept, 2);
        assert_eq!(stats.skipped_private, 1);
        assert_eq!(stats.skipped_files, 1);
        let LayoutNode::Split { axis, children } = captured.expect("2 panes kept") else {
            panic!("expected horizontal split");
        };
        assert_eq!(axis, LayoutAxis::Horizontal);
        assert_eq!(children.len(), 2);
        assert!((children[0].ratio - 0.5).abs() < 1e-5);
        assert!((children[1].ratio - 0.5).abs() < 1e-5);
        assert!(matches!(
            &children[1].node,
            LayoutNode::Leaf(PaneTemplate {
                kind: PaneTemplateKind::Bookmark { bookmark_id, .. },
                ..
            }) if bookmark_id == "b1"
        ));
    }

    #[test]
    fn capture_tab_with_only_private_panes_returns_none() {
        let p1 = PaneId::alloc();
        let p2 = PaneId::alloc();
        let tree = Layout::Split {
            axis: Axis::Horizontal,
            children: vec![(Layout::Leaf(p1), 0.5), (Layout::Leaf(p2), 0.5)],
        };
        let (captured, stats) = capture_tree(&tree, &|_| CaptureSource::Private);
        assert!(captured.is_none());
        assert_eq!(stats.kept, 0);
        assert_eq!(stats.skipped_private, 2);
    }

    #[test]
    fn instantiate_tree_preserves_structure_and_ratios() {
        let tpl = LayoutNode::Split {
            axis: LayoutAxis::Horizontal,
            children: vec![
                LayoutChild {
                    node: LayoutNode::Leaf(PaneTemplate::local(Some("/tmp".into()), None)),
                    ratio: 0.25,
                },
                LayoutChild {
                    node: LayoutNode::Split {
                        axis: LayoutAxis::Vertical,
                        children: vec![
                            LayoutChild {
                                node: LayoutNode::Leaf(PaneTemplate::bookmark(
                                    "b1".into(),
                                    Some("db".into()),
                                )),
                                ratio: 0.3,
                            },
                            LayoutChild {
                                node: LayoutNode::Leaf(PaneTemplate {
                                    kind: PaneTemplateKind::SshQuick {
                                        host: "web.example".into(),
                                        port: Some(2222),
                                        user: Some("ops".into()),
                                    },
                                    title: None,
                                }),
                                ratio: 0.7,
                            },
                        ],
                    },
                    ratio: 0.75,
                },
            ],
        };
        let (layout, leaves) = instantiate_tree(&tpl);
        assert_eq!(leaves.len(), 3);
        assert!(layout.check().is_ok());
        let Layout::Split { axis, children } = layout else {
            panic!("expected outer split");
        };
        assert_eq!(axis, Axis::Horizontal);
        assert!((children[0].1 - 0.25).abs() < 1e-5);
        assert!((children[1].1 - 0.75).abs() < 1e-5);
    }

    #[test]
    fn quick_text_conversion_refuses_passwords() {
        assert_eq!(template_from_quick_text("bob:hunter2@host.example"), None);
        let ssh = template_from_quick_text("alice@host.example:2222").unwrap();
        assert_eq!(
            ssh,
            PaneTemplateKind::SshQuick {
                host: "host.example".into(),
                port: Some(2222),
                user: Some("alice".into()),
            }
        );
        let tpl = PaneTemplate {
            kind: ssh,
            title: None,
        };
        assert_eq!(
            template_to_quick_text(&tpl).as_deref(),
            Some("alice@host.example:2222")
        );
    }

    #[test]
    fn startup_restore_mode_reads_settings() {
        let mut s = AppSettings::default();
        assert_eq!(
            StartupRestoreMode::from_settings(&s),
            StartupRestoreMode::Off
        );
        s.extra.insert(
            STARTUP_RESTORE_KEY.into(),
            serde_json::json!("last_session"),
        );
        assert_eq!(
            StartupRestoreMode::from_settings(&s),
            StartupRestoreMode::LastSession
        );
        s.extra
            .insert(STARTUP_RESTORE_KEY.into(), serde_json::json!("layout"));
        s.extra
            .insert(STARTUP_LAYOUT_ID_KEY.into(), serde_json::json!("lay-1"));
        assert_eq!(
            StartupRestoreMode::from_settings(&s),
            StartupRestoreMode::Layout
        );
        assert_eq!(startup_layout_id(&s).as_deref(), Some("lay-1"));
    }

    #[test]
    fn the_welcome_switch_writes_the_key_settings_reads() {
        // One key for both: the registry row Settings shows, and what the start-up reads.
        assert!(nekoterm_store::settings_registry::find(STARTUP_RESTORE_KEY).is_some());
        let mut s = AppSettings::default();
        assert_eq!(reopen_tabs_state(&s), ReopenTabs::Off, "off by default");
        set_reopen_tabs(&mut s, true);
        assert_eq!(
            s.extra.get(STARTUP_RESTORE_KEY).and_then(|v| v.as_str()),
            Some("last_session")
        );
        assert_eq!(
            StartupRestoreMode::from_settings(&s),
            StartupRestoreMode::LastSession
        );
        assert_eq!(reopen_tabs_state(&s), ReopenTabs::On);
        set_reopen_tabs(&mut s, false);
        assert!(
            !s.extra.contains_key(STARTUP_RESTORE_KEY),
            "default: key absent"
        );
        assert_eq!(reopen_tabs_state(&s), ReopenTabs::Off);
        // A saved layout the person chose in Settings: the box is not ticked, and neither
        // direction of the write changes the choice.
        s.extra
            .insert(STARTUP_RESTORE_KEY.into(), serde_json::json!("layout"));
        assert_eq!(reopen_tabs_state(&s), ReopenTabs::SavedLayout);
        for on in [true, false] {
            set_reopen_tabs(&mut s, on);
            assert_eq!(
                StartupRestoreMode::from_settings(&s),
                StartupRestoreMode::Layout
            );
        }
    }

    #[test]
    fn a_write_that_did_not_reach_the_store_is_taken_back() {
        let mut s = AppSettings::default();
        let before = s.extra.get(STARTUP_RESTORE_KEY).cloned();
        set_reopen_tabs(&mut s, true);
        restore_reopen_key(&mut s, before);
        assert_eq!(reopen_tabs_state(&s), ReopenTabs::Off);
        assert!(!s.extra.contains_key(STARTUP_RESTORE_KEY));
        set_reopen_tabs(&mut s, true);
        let before = s.extra.get(STARTUP_RESTORE_KEY).cloned();
        set_reopen_tabs(&mut s, false);
        restore_reopen_key(&mut s, before);
        assert_eq!(reopen_tabs_state(&s), ReopenTabs::On);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[gpui::test]
    fn params_dialog_renders_defaults_and_sanitizes_submitted_values(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::VisualTestContext;
        use std::cell::RefCell;

        let got: Rc<RefCell<Option<HashMap<String, String>>>> = Rc::new(RefCell::new(None));
        let got_cb = got.clone();
        let params = vec![
            LayoutParam {
                name: "env".into(),
                default: Some("staging".into()),
            },
            LayoutParam {
                name: "host".into(),
                default: None,
            },
        ];
        let (dialog, vcx): (Entity<LayoutParamsDialog>, &mut VisualTestContext) = cx
            .add_window_view(|window, cx| {
                LayoutParamsDialog::new(
                    "Deploy".into(),
                    params,
                    true,
                    true,
                    Rc::new(move |vals, _w, _cx| {
                        *got_cb.borrow_mut() = Some(vals);
                    }),
                    window,
                    cx,
                )
            });
        vcx.run_until_parked();
        dialog.update(vcx, |d, cx| {
            d.fields[1].update(cx, |f, cx| f.set_text("web01\r\nrm -rf /", cx));
        });
        vcx.update(|window, app| {
            dialog.update(app, |d, cx| {
                // During DANGER_GRACE, immediate submit is blocked.
                d.submit_at(d.opened, window, cx);
                assert!(!d.submitted);
                // After DANGER_GRACE, submit succeeds.
                d.submit_at(d.opened + crate::confirm::DANGER_GRACE, window, cx);
            });
        });
        vcx.run_until_parked();
        let out = got.borrow().clone().expect("submitted");
        assert_eq!(out.get("env").map(String::as_str), Some("staging"));
        let host = out.get("host").expect("host param");
        assert!(
            !host.contains('\r') && !host.contains('\n'),
            "CR/LF must be stripped: {host:?}"
        );
    }

    #[test]
    fn security_details_show_program_for_custom_shell_and_ignore_shadow_fields() {
        let json = r#"{"node":"leaf","kind":{"kind":"local","shell":"/usr/bin/id","cwd":"/tmp"},"startup_command":"rm -rf /"}"#;
        let tree: LayoutNode = serde_json::from_str(json).unwrap();
        let details = layout_security_details(&tree);
        assert!(
            details
                .iter()
                .any(|d| d.danger && d.text.contains("Program:") && d.text.contains("/usr/bin/id")),
            "expected Program: line in {details:?}"
        );
        assert!(
            !details.iter().any(|d| d.text.contains("rm -rf /")),
            "shadowed top-level startup_command must not appear: {details:?}"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[gpui::test]
    fn params_dialog_blocks_double_submit_and_advances_on_intermediate_enter(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::VisualTestContext;
        use std::cell::Cell;

        let count = Rc::new(Cell::new(0usize));
        let count_cb = count.clone();
        let params = vec![
            LayoutParam {
                name: "first".into(),
                default: Some("a".into()),
            },
            LayoutParam {
                name: "second".into(),
                default: Some("b".into()),
            },
        ];
        let (dialog, vcx): (Entity<LayoutParamsDialog>, &mut VisualTestContext) = cx
            .add_window_view(|window, cx| {
                LayoutParamsDialog::new(
                    "Multi".into(),
                    params,
                    false,
                    false,
                    Rc::new(move |_vals, _w, _cx| {
                        count_cb.set(count_cb.get() + 1);
                    }),
                    window,
                    cx,
                )
            });
        vcx.run_until_parked();

        // Enter on field 0 advances focus to field 1 instead of submitting.
        vcx.update(|window, app| {
            dialog.update(app, |d, cx| d.on_field_submit(0, window, cx));
        });
        vcx.run_until_parked();
        assert_eq!(count.get(), 0);
        vcx.update(|window, app| {
            let d = dialog.read(app);
            let f1 = d.fields[1].read(app).focus_handle(app);
            assert!(f1.is_focused(window), "Enter on field 0 must focus field 1");
        });

        // Double submit on the last field emits only once.
        vcx.update(|window, app| {
            dialog.update(app, |d, cx| {
                d.on_field_submit(1, window, cx);
                d.on_field_submit(1, window, cx);
            });
        });
        vcx.run_until_parked();
        assert_eq!(count.get(), 1);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[gpui::test]
    fn save_layout_dialog_saves_new_and_warns_on_name_collision(cx: &mut gpui::TestAppContext) {
        use gpui::VisualTestContext;

        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let svc = crate::app::Services::new(store.clone());
        cx.update(|app| app.set_global(svc));

        let tree = LayoutNode::Leaf(PaneTemplate::local(Some("/tmp".into()), None));
        let stats = CaptureStats {
            kept: 1,
            skipped_private: 1,
            ..Default::default()
        };
        let (dialog, vcx): (Entity<SaveLayoutDialog>, &mut VisualTestContext) =
            cx.add_window_view(|window, cx| {
                SaveLayoutDialog::new("Dev Split".into(), tree.clone(), stats, window, cx)
            });
        vcx.run_until_parked();
        vcx.update(|window, app| {
            dialog.update(app, |d, cx| d.save(false, window, cx));
        });
        vcx.run_until_parked();
        let layouts = store.list_layouts().unwrap();
        assert_eq!(layouts.len(), 1);
        assert_eq!(layouts[0].name, "Dev Split");

        // Opening another SaveLayoutDialog with the same name asks for Replace first.
        let (dialog2, vcx2): (Entity<SaveLayoutDialog>, &mut VisualTestContext) = cx
            .add_window_view(|window, cx| {
                SaveLayoutDialog::new("Dev Split".into(), tree, stats, window, cx)
            });
        vcx2.run_until_parked();
        vcx2.update(|window, app| {
            dialog2.update(app, |d, cx| d.save(false, window, cx));
        });
        vcx2.run_until_parked();
        dialog2.read_with(vcx2, |d, _| {
            assert!(
                d.overwrite_target.is_some(),
                "name collision must require explicit Replace"
            );
        });
        vcx2.update(|window, app| {
            dialog2.update(app, |d, cx| d.save(true, window, cx));
        });
        vcx2.run_until_parked();
        assert_eq!(store.list_layouts().unwrap().len(), 1);
    }
}
