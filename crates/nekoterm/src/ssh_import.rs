//! Discovery and import of hosts from SSH config (`~/.ssh/config` / `%USERPROFILE%\.ssh\config`).
//!
//! Pure mapping, deduplication and preview helpers live at the top so they can be
//! unit-tested without a window; [`SshConfigImportDialog`] loads the config and
//! existing bookmarks off the UI thread, lets the user review untrusted text (host
//! names, aliases, `ProxyCommand`, `ProxyJump`, `ForwardX11`), pick a target group,
//! and import the selected hosts as SSH bookmarks without inventing passwords.

use crate::app::{AppRequest, Services, describe_store_error, services};
use crate::ui::display::{display_text, is_hidden_format_char, title_text};
use crate::ui::modal::{ModalKey, dialog_footer, dialog_key, dialog_root, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::scale::{R_CONTROL, T_CAPTION, T_SMALL};
use crate::ui::select::{Select, SelectOption};
use crate::ui::toast::ToastLevel;
use crate::ui::widgets::{ButtonKind, button, checkbox, message};
use gpui::{
    AnyElement, AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, KeyDownEvent, ListAlignment, ListState, ParentElement, Render,
    Styled, Window, div, px,
};
use nekoterm_core::ssh::{HostSummary, SshConfig};
use nekoterm_store::model::{
    Group, InlineHost, JumpHost, Proxy, SshSession, X11Mode, default_auth_order,
};
use nekoterm_store::{Bookmark, BookmarkSummary, Session};
use std::path::PathBuf;

/// Default group name offered when importing hosts from `~/.ssh/config`.
pub const DEFAULT_GROUP_NAME: &str = "SSH Config";

const NEW_GROUP_VALUE: &str = "__new_ssh_config__";
const TOP_LEVEL_VALUE: &str = "";

// ------------------------------------------------------------------ pure helpers

/// Format `user@host:port` for display, sanitizing untrusted strings and omitting `:22`.
pub fn format_endpoint(host: &str, user: Option<&str>, port: u16) -> String {
    let clean_host = display_text(host, 80);
    let clean_user = user.map(|u| display_text(u, 40)).filter(|u| !u.is_empty());
    let base = match clean_user {
        Some(u) => format!("{u}@{clean_host}"),
        None => clean_host,
    };
    if port != 22 && port != 0 {
        format!("{base}:{port}")
    } else {
        base
    }
}

/// Map `ForwardX11` / `ForwardX11Trusted` from `~/.ssh/config` to [`X11Mode`].
pub fn x11_mode_for(h: &HostSummary) -> X11Mode {
    if h.forward_x11 {
        if h.forward_x11_trusted {
            X11Mode::Trusted
        } else {
            X11Mode::Restricted
        }
    } else {
        X11Mode::Off
    }
}

/// Preview line shown for X11 forwarding when enabled.
pub fn x11_preview_line(mode: X11Mode) -> Option<&'static str> {
    match mode {
        X11Mode::Off => None,
        X11Mode::Restricted => Some("X11 forwarding: Restricted (ssh -X)"),
        X11Mode::Trusted => {
            Some("X11 forwarding: Trusted (ssh -Y) \u{2014} asks before first use per host")
        }
    }
}

const MAX_IMPORT_FIELD_BYTES: usize = 4096;

/// Sanitise an untrusted `ProxyCommand` for review without truncating any part of the command.
fn sanitize_proxy_command(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(MAX_IMPORT_FIELD_BYTES));
    let mut pending_space = false;
    for c in s.chars() {
        if is_hidden_format_char(c) {
            continue;
        }
        let is_break = matches!(
            c,
            '\n' | '\r' | '\t' | '\u{0B}' | '\u{0C}' | '\u{85}' | '\u{2028}' | '\u{2029}'
        );
        if is_break || c.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if c.is_control() {
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(c);
    }
    out
}

fn validate_import_field(label: &str, value: &str) -> Result<(), String> {
    if value.len() > MAX_IMPORT_FIELD_BYTES {
        return Err(format!(
            "{label} is too long to import (exceeds {MAX_IMPORT_FIELD_BYTES} bytes)."
        ));
    }
    if value
        .chars()
        .any(|c| c.is_control() || is_hidden_format_char(c))
    {
        return Err(format!(
            "{label} contains control or hidden formatting characters and cannot be imported."
        ));
    }
    Ok(())
}

/// Does an existing bookmark summary already represent this SSH config host entry?
///
/// [`BookmarkSummary`] does not carry `port`, so endpoint matching by `(hostname, username)`
/// only applies when `h.port == 22`. Use [`full_bookmark_matches_host`] when full [`Bookmark`]
/// records are available.
pub fn bookmark_matches_host(b: &BookmarkSummary, h: &HostSummary) -> bool {
    if b.kind != "ssh" {
        return false;
    }
    if b.title.eq_ignore_ascii_case(&h.alias) || b.host.eq_ignore_ascii_case(&h.alias) {
        return true;
    }
    if h.port == 22 && b.host.eq_ignore_ascii_case(&h.hostname) {
        return match h.user.as_deref() {
            Some(u) => b.username.is_empty() || b.username.eq_ignore_ascii_case(u),
            None => true,
        };
    }
    false
}

/// Does an existing full [`Bookmark`] already represent this SSH config host entry?
pub fn full_bookmark_matches_host(b: &Bookmark, h: &HostSummary) -> bool {
    let Session::Ssh(s) = &b.session else {
        return false;
    };
    if b.title.eq_ignore_ascii_case(&h.alias) || s.host.eq_ignore_ascii_case(&h.alias) {
        return true;
    }
    if s.host.eq_ignore_ascii_case(&h.hostname) && s.port == h.port {
        return match h.user.as_deref() {
            Some(u) => s.username.is_empty() || s.username.eq_ignore_ascii_case(u),
            None => true,
        };
    }
    false
}

/// Filter SSH config hosts to those not already saved as SSH bookmarks.
pub fn unbookmarked_hosts(hosts: &[HostSummary], existing: &[BookmarkSummary]) -> Vec<HostSummary> {
    hosts
        .iter()
        .filter(|h| !existing.iter().any(|b| bookmark_matches_host(b, h)))
        .cloned()
        .collect()
}

/// Build an SSH [`Bookmark`] from a discovered [`HostSummary`]. Never stores or invents passwords.
///
/// Validates all imported fields before returning so control characters, hidden bidi/format
/// characters, and oversized strings (> 4 KiB) are rejected. When `h.user` is `None`, falls back
/// to the local OS user name so imported bookmarks validate and connect even if SSH config moves.
pub fn bookmark_from_host(h: &HostSummary, group_id: Option<String>) -> Result<Bookmark, String> {
    if h.alias.len() > MAX_IMPORT_FIELD_BYTES {
        return Err(format!(
            "Host alias is too long to import (exceeds {MAX_IMPORT_FIELD_BYTES} bytes)."
        ));
    }
    let title = title_text(&h.alias, "SSH host");
    let host = if h.hostname.trim().is_empty() {
        h.alias.trim().to_string()
    } else {
        h.hostname.trim().to_string()
    };
    if host.is_empty() {
        return Err("Host name cannot be empty.".into());
    }
    validate_import_field("Host", &host)?;

    let username = h
        .user
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(str::to_string)
        .unwrap_or_else(nekoterm_core::platform::user_name);
    validate_import_field("Username", &username)?;

    let key_path = h
        .identity_files
        .first()
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|s| !s.trim().is_empty());
    if let Some(kp) = &key_path {
        validate_import_field("Identity file path", kp)?;
    }

    let proxy = if let Some(raw) = h.proxy_command.as_deref() {
        if !raw.is_empty() {
            validate_import_field("ProxyCommand", raw)?;
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(Proxy::Command {
                command: trimmed.to_string(),
            })
        }
    } else {
        None
    };

    for (ix, ep) in h.jumps.iter().enumerate() {
        let hop_num = ix + 1;
        validate_import_field(&format!("ProxyJump hop #{hop_num} host"), &ep.host)?;
        validate_import_field(&format!("ProxyJump hop #{hop_num} username"), &ep.user)?;
        if let Some(kp) = ep
            .identity_files
            .first()
            .map(|p| p.to_string_lossy().into_owned())
            .filter(|s| !s.trim().is_empty())
        {
            validate_import_field(&format!("ProxyJump hop #{hop_num} key path"), &kp)?;
        }
    }

    // Jump hops apply when no ProxyCommand overrides the path.
    let jump_chain = if proxy.is_none() {
        h.jumps
            .iter()
            .map(|ep| {
                JumpHost::Inline(InlineHost {
                    id: nekoterm_store::util::new_id(),
                    host: ep.host.clone(),
                    port: ep.port,
                    username: ep.user.clone(),
                    auth_order: default_auth_order(),
                    key_path: ep
                        .identity_files
                        .first()
                        .map(|p| p.to_string_lossy().into_owned())
                        .filter(|s| !s.trim().is_empty()),
                    use_agent: true,
                    extra: Default::default(),
                })
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut b = Bookmark::new(
        title,
        Session::Ssh(SshSession {
            host,
            port: h.port,
            username,
            key_path,
            jump_chain,
            proxy,
            x11: x11_mode_for(h),
            ..SshSession::default()
        }),
    );
    b.group_id = group_id;
    Ok(b)
}

/// One row of the SSH config import preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportCandidate {
    pub host: HostSummary,
    pub sanitized_alias: String,
    pub sanitized_endpoint: String,
    pub sanitized_default_user: Option<String>,
    pub sanitized_identity: Option<String>,
    pub sanitized_proxy_jump: Option<String>,
    pub sanitized_proxy_command: Option<String>,
    pub x11_mode: X11Mode,
    pub already_exists: bool,
    pub selected: bool,
}

fn build_candidates_with(
    hosts: &[HostSummary],
    matches_existing: &dyn Fn(&HostSummary) -> bool,
    preselect: Option<&str>,
) -> Vec<ImportCandidate> {
    let fallback_user = display_text(&nekoterm_core::platform::user_name(), 40);
    hosts
        .iter()
        .map(|h| {
            let already_exists = matches_existing(h);
            let sanitized_alias = title_text(&h.alias, "(unnamed)");
            let sanitized_endpoint = format_endpoint(&h.hostname, h.user.as_deref(), h.port);
            let sanitized_default_user = h
                .user
                .as_deref()
                .map(str::trim)
                .filter(|u| !u.is_empty())
                .is_none()
                .then(|| fallback_user.clone())
                .filter(|s| !s.is_empty());
            let sanitized_identity = h
                .identity_files
                .first()
                .map(|p| display_text(&p.to_string_lossy(), 80))
                .filter(|s| !s.is_empty());
            let sanitized_proxy_jump = h
                .proxy_jump
                .as_deref()
                .map(|s| display_text(s, 80))
                .filter(|s| !s.is_empty());
            let sanitized_proxy_command = h
                .proxy_command
                .as_deref()
                .map(sanitize_proxy_command)
                .filter(|s| !s.is_empty());
            let x11_mode = x11_mode_for(h);
            let selected = match preselect {
                Some(alias) => h.alias == alias,
                None => !already_exists,
            };
            ImportCandidate {
                host: h.clone(),
                sanitized_alias,
                sanitized_endpoint,
                sanitized_default_user,
                sanitized_identity,
                sanitized_proxy_jump,
                sanitized_proxy_command,
                x11_mode,
                already_exists,
                selected,
            }
        })
        .collect()
}

/// Build preview candidates from discovered hosts and existing bookmark summaries.
/// New hosts start selected; hosts matching an existing bookmark start unselected.
#[cfg(test)]
pub fn build_candidates(
    hosts: &[HostSummary],
    existing: &[BookmarkSummary],
) -> Vec<ImportCandidate> {
    build_candidates_with(
        hosts,
        &|h| existing.iter().any(|b| bookmark_matches_host(b, h)),
        None,
    )
}

/// Build preview candidates from discovered hosts and full existing bookmarks, optionally
/// pre-selecting only `preselect`.
pub fn build_candidates_from_bookmarks(
    hosts: &[HostSummary],
    existing: &[Bookmark],
    preselect: Option<&str>,
) -> Vec<ImportCandidate> {
    build_candidates_with(
        hosts,
        &|h| existing.iter().any(|b| full_bookmark_matches_host(b, h)),
        preselect,
    )
}

/// Does any selected candidate run a local `ProxyCommand`?
pub fn has_proxy_command_selected(candidates: &[ImportCandidate]) -> bool {
    candidates.iter().any(|c| {
        c.selected
            && c.host
                .proxy_command
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetGroup {
    TopLevel,
    Existing(String),
    NamedOrNew(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportOutcome {
    pub imported: usize,
    pub skipped: usize,
    pub group_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportError {
    pub message: String,
    pub imported: usize,
}

/// BLOCKING: import `selected` hosts into the store under `target`.
///
/// Validates every selected host before touching the store so a validation error leaves no partial
/// bookmarks or newly created group. Re-reads existing bookmarks to skip hosts bookmarked
/// concurrently since the preview loaded.
pub fn execute_import(
    svc: &Services,
    selected: &[HostSummary],
    target: &TargetGroup,
) -> Result<ImportOutcome, ImportError> {
    if selected.is_empty() {
        return Ok(ImportOutcome {
            imported: 0,
            skipped: 0,
            group_name: None,
        });
    }
    let mut validated: Vec<(HostSummary, Bookmark)> = Vec::with_capacity(selected.len());
    for h in selected {
        let bm = bookmark_from_host(h, None).map_err(|message| ImportError {
            message,
            imported: 0,
        })?;
        validated.push((h.clone(), bm));
    }

    let store = svc.store();
    let existing = store.list_bookmarks().map_err(|e| ImportError {
        message: describe_store_error(&e),
        imported: 0,
    })?;

    let mut pending: Vec<Bookmark> = Vec::new();
    let mut skipped = 0usize;
    for (h, bm) in validated {
        if existing.iter().any(|b| full_bookmark_matches_host(b, &h)) {
            skipped += 1;
        } else {
            pending.push(bm);
        }
    }
    if pending.is_empty() {
        return Ok(ImportOutcome {
            imported: 0,
            skipped,
            group_name: None,
        });
    }

    // One transaction for the whole import: a failure part way leaves no bookmark and no new
    // group behind.
    let fail = |e: nekoterm_store::Error| ImportError {
        message: describe_store_error(&e),
        imported: 0,
    };
    let (group_name, imported) = match target {
        TargetGroup::TopLevel => {
            let made = store.bulk_create(pending).map_err(fail)?;
            (None, made.len())
        }
        TargetGroup::Existing(id) => {
            let name = store
                .list_groups()
                .ok()
                .and_then(|gs| gs.into_iter().find(|g| g.id == *id).map(|g| g.name));
            for bm in &mut pending {
                bm.group_id = Some(id.clone());
            }
            let made = store.bulk_create(pending).map_err(fail)?;
            (name, made.len())
        }
        TargetGroup::NamedOrNew(name) => {
            let groups = store.list_groups().map_err(fail)?;
            if let Some(existing_group) = groups
                .into_iter()
                .find(|g| g.parent_id.is_none() && g.name == *name)
            {
                for bm in &mut pending {
                    bm.group_id = Some(existing_group.id.clone());
                }
                let made = store.bulk_create(pending).map_err(fail)?;
                (Some(existing_group.name), made.len())
            } else {
                let (created, made) = store
                    .bulk_create_in_new_group(name, pending)
                    .map_err(fail)?;
                (Some(created.name), made.len())
            }
        }
    };
    Ok(ImportOutcome {
        imported,
        skipped,
        group_name,
    })
}

struct PreviewData {
    path: PathBuf,
    candidates: Vec<ImportCandidate>,
    groups: Vec<Group>,
    warnings: Vec<String>,
}

fn load_preview_data(svc: &Services, preselect: Option<&str>) -> Result<PreviewData, String> {
    let path = SshConfig::default_path();
    let cfg = SshConfig::load_default_cached().map_err(|e| e.to_string())?;
    let (hosts, raw_warnings) = cfg.list_hosts_with_warnings();
    let existing = svc
        .store()
        .list_bookmarks()
        .map_err(|e| describe_store_error(&e))?;
    let groups = svc
        .store()
        .list_groups()
        .map_err(|e| describe_store_error(&e))?;
    let candidates = build_candidates_from_bookmarks(&hosts, &existing, preselect);
    let warnings = raw_warnings
        .into_iter()
        .map(|w| display_text(&w, 160))
        .collect();
    Ok(PreviewData {
        path,
        candidates,
        groups,
        warnings,
    })
}

fn group_options(groups: &[Group]) -> (Vec<SelectOption>, String) {
    let existing_default = groups
        .iter()
        .find(|g| g.parent_id.is_none() && g.name == DEFAULT_GROUP_NAME);
    let mut opts = Vec::new();
    let initial = if let Some(g) = existing_default {
        g.id.clone()
    } else {
        opts.push(SelectOption::new(
            NEW_GROUP_VALUE,
            format!("{DEFAULT_GROUP_NAME} (new group)"),
        ));
        NEW_GROUP_VALUE.to_string()
    };
    opts.push(SelectOption::new(TOP_LEVEL_VALUE, "(top level)"));
    for g in groups {
        opts.push(SelectOption::new(g.id.clone(), display_text(&g.name, 60)));
    }
    (opts, initial)
}

// ------------------------------------------------------------------ dialog

#[derive(Clone, Copy, PartialEq, Eq)]
enum LoadState {
    Loading,
    Ready,
    Importing,
}

pub struct SshConfigImportDialog {
    focus: FocusHandle,
    preselect: Option<String>,
    config_path: PathBuf,
    candidates: Vec<ImportCandidate>,
    candidates_gen: u64,
    candidates_sig: (usize, usize),
    synced_gen: u64,
    warnings: Vec<String>,
    group_select: Entity<Select>,
    load_state: LoadState,
    confirmed_proxy: bool,
    error: Option<String>,
    list_state: ListState,
}

impl EventEmitter<AppRequest> for SshConfigImportDialog {}

impl Focusable for SshConfigImportDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl SshConfigImportDialog {
    pub fn new(preselect: Option<String>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let p = palette::current(cx);
        let group_select = cx.new(|cx| {
            let mut s = Select::new(
                vec![
                    SelectOption::new(NEW_GROUP_VALUE, format!("{DEFAULT_GROUP_NAME} (new group)")),
                    SelectOption::new(TOP_LEVEL_VALUE, "(top level)"),
                ],
                Some(NEW_GROUP_VALUE.to_string()),
                p,
                cx,
            );
            s.set_width(px(280.0));
            s.set_disabled(true, cx);
            s
        });
        let mut dlg = Self {
            focus: cx.focus_handle(),
            preselect,
            config_path: SshConfig::default_path(),
            candidates: Vec::new(),
            candidates_gen: 0,
            candidates_sig: (0, 0),
            synced_gen: 0,
            warnings: Vec::new(),
            group_select,
            load_state: LoadState::Loading,
            confirmed_proxy: false,
            error: None,
            list_state: ListState::new(0, ListAlignment::Top, px(200.0)),
        };
        dlg.reload(window, cx);
        dlg
    }

    fn sync_list_state(&mut self) {
        let sig = (self.candidates.as_ptr() as usize, self.candidates.len());
        if self.synced_gen != self.candidates_gen
            || self.candidates_sig != sig
            || self.list_state.item_count() != self.candidates.len()
        {
            self.synced_gen = self.candidates_gen;
            self.candidates_sig = sig;
            self.list_state.reset(self.candidates.len());
        }
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reload_inner(true, window, cx);
    }

    fn reload_inner(&mut self, clear_error: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(svc) = services(cx) else {
            self.load_state = LoadState::Ready;
            self.group_select
                .update(cx, |s, cx| s.set_disabled(false, cx));
            if clear_error {
                self.error = Some("The data store is not open.".into());
            }
            return;
        };
        self.load_state = LoadState::Loading;
        self.group_select
            .update(cx, |s, cx| s.set_disabled(true, cx));
        if clear_error {
            self.error = None;
        }
        let preselect = self.preselect.clone();
        crate::app::bg_in(
            window,
            cx,
            move || load_preview_data(&svc, preselect.as_deref()),
            |this, res, _w, cx| {
                this.load_state = LoadState::Ready;
                this.group_select
                    .update(cx, |s, cx| s.set_disabled(false, cx));
                match res {
                    Ok(data) => {
                        this.config_path = data.path;
                        this.candidates = data.candidates;
                        this.candidates_gen = this.candidates_gen.wrapping_add(1);
                        this.sync_list_state();
                        this.warnings = data.warnings;
                        this.confirmed_proxy = false;
                        let (opts, initial) = group_options(&data.groups);
                        this.group_select.update(cx, |s, cx| {
                            s.set_options(opts, cx);
                            s.set_selected(Some(&initial), cx);
                        });
                    }
                    Err(e) => {
                        this.error = Some(display_text(&e, 200));
                    }
                }
                cx.notify();
            },
        );
    }

    fn selected_hosts(&self) -> Vec<HostSummary> {
        self.candidates
            .iter()
            .filter(|c| c.selected)
            .map(|c| c.host.clone())
            .collect()
    }

    fn target_group(&self, cx: &gpui::App) -> TargetGroup {
        match self.group_select.read(cx).selected() {
            Some(NEW_GROUP_VALUE) => TargetGroup::NamedOrNew(DEFAULT_GROUP_NAME.into()),
            Some("") | None => TargetGroup::TopLevel,
            Some(id) => TargetGroup::Existing(id.to_string()),
        }
    }

    fn start_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.load_state != LoadState::Ready {
            return;
        }
        let selected = self.selected_hosts();
        if selected.is_empty() {
            return;
        }
        if has_proxy_command_selected(&self.candidates) && !self.confirmed_proxy {
            return;
        }
        let Some(svc) = services(cx) else {
            self.error = Some("The data store is not open.".into());
            cx.notify();
            return;
        };
        let target = self.target_group(cx);
        self.load_state = LoadState::Importing;
        self.group_select
            .update(cx, |s, cx| s.set_disabled(true, cx));
        self.error = None;
        crate::app::bg_in(
            window,
            cx,
            move || execute_import(&svc, &selected, &target),
            |this, res, window, cx| {
                this.load_state = LoadState::Ready;
                this.group_select
                    .update(cx, |s, cx| s.set_disabled(false, cx));
                match res {
                    Ok(out) => {
                        if out.imported > 0 {
                            cx.emit(AppRequest::BookmarksChanged);
                        }
                        let (level, msg) = if out.imported == 0 && out.skipped > 0 {
                            (
                                ToastLevel::Info,
                                format!(
                                    "Skipped {} host(s) that were already bookmarked.",
                                    out.skipped
                                ),
                            )
                        } else {
                            let skip_note = if out.skipped > 0 {
                                format!(" ({} already bookmarked, skipped)", out.skipped)
                            } else {
                                String::new()
                            };
                            let text = match out.group_name {
                                Some(g) => format!(
                                    "Imported {} host(s) from SSH config into \"{g}\"{skip_note}.",
                                    out.imported
                                ),
                                None => {
                                    format!(
                                        "Imported {} host(s) from SSH config{skip_note}.",
                                        out.imported
                                    )
                                }
                            };
                            (ToastLevel::Success, text)
                        };
                        cx.emit(AppRequest::Toast(level, msg));
                        cx.emit(AppRequest::CloseDialog);
                    }
                    Err(err) => {
                        this.error = Some(display_text(&err.message, 200));
                        if err.imported > 0 {
                            cx.emit(AppRequest::BookmarksChanged);
                            this.preselect = None;
                            this.reload_inner(false, window, cx);
                        }
                    }
                }
                cx.notify();
            },
        );
        cx.notify();
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            if self.load_state != LoadState::Importing {
                cx.emit(AppRequest::CloseDialog);
            }
            cx.stop_propagation();
        }
    }

    fn render_candidate_row(
        &self,
        ix: usize,
        busy: bool,
        p: &palette::Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(c) = self.candidates.get(ix) else {
            return div().into_any_element();
        };
        let mut details = div().pl(px(24.0)).flex().flex_col().gap(px(2.0)).child(
            div()
                .text_size(px(T_SMALL))
                .text_color(hsla(p.text_dim))
                .child(c.sanitized_endpoint.clone()),
        );
        if let Some(default_user) = &c.sanitized_default_user {
            details = details.child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child(format!("User: {default_user} (local user default)")),
            );
        }
        if let Some(id_file) = &c.sanitized_identity {
            details = details.child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child(format!("Key: {id_file}")),
            );
        }
        if let Some(x11_line) = x11_preview_line(c.x11_mode) {
            let color = if c.x11_mode == X11Mode::Trusted {
                p.warn
            } else {
                p.accent_fg
            };
            details = details.child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(color))
                    .child(x11_line),
            );
        }
        if let Some(jump) = &c.sanitized_proxy_jump {
            details = details.child(
                div()
                    .w_full()
                    .min_w_0()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.warn))
                    .child(format!("ProxyJump: {jump}")),
            );
        }
        if c.host
            .proxy_command
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        {
            let text = match &c.sanitized_proxy_command {
                Some(cmd) => format!("Warning: runs local ProxyCommand: {cmd}"),
                None => "Warning: ProxyCommand contains invalid/hidden control characters and cannot be imported".to_string(),
            };
            details = details.child(
                div()
                    .w_full()
                    .min_w_0()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.danger))
                    .child(text),
            );
        }
        let mut top_row = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(checkbox(
                ("ssh-import-chk", ix),
                c.sanitized_alias.clone(),
                c.selected,
                !busy,
                p,
                cx.listener(move |this, _e, _w, cx| {
                    if let Some(item) = this.candidates.get_mut(ix) {
                        item.selected = !item.selected;
                        this.confirmed_proxy = false;
                        cx.notify();
                    }
                }),
            ));
        if c.already_exists {
            top_row = top_row.child(
                div()
                    .flex_none()
                    .px(px(5.0))
                    .py(px(1.0))
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(hsla(p.border))
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child("Already bookmarked"),
            );
        }
        div()
            .pb(px(6.0))
            .pr(px(crate::ui::list::SCROLLBAR_GUTTER))
            .child(
                div()
                    .p(px(6.0))
                    .rounded(px(R_CONTROL))
                    .bg(hsla(p.panel))
                    .border_1()
                    .border_color(hsla(p.border))
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .child(top_row)
                    .child(details),
            )
            .into_any_element()
    }
}

impl Render for SshConfigImportDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        let busy = self.load_state != LoadState::Ready;
        let importing = self.load_state == LoadState::Importing;
        self.sync_list_state();
        self.group_select.update(cx, |s, cx| {
            s.set_palette(p);
            if s.is_disabled() != busy {
                s.set_disabled(busy, cx);
            }
        });
        let selected_count = self.candidates.iter().filter(|c| c.selected).count();
        let needs_proxy_confirm = has_proxy_command_selected(&self.candidates);
        let can_import =
            !busy && selected_count > 0 && (!needs_proxy_confirm || self.confirmed_proxy);

        let mut col = div().flex().flex_col().w_full().gap(px(8.0));
        col = col.child(
            div()
                .text_size(px(T_SMALL))
                .text_color(hsla(p.text_dim))
                .child(format!(
                    "Source: {} (passwords are never read or created)",
                    display_text(&self.config_path.display().to_string(), 100)
                )),
        );

        col = col.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(div().text_size(px(T_SMALL)).child("Target group"))
                        .child(self.group_select.clone()),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(6.0))
                        .child(button(
                            "ssh-sel-new",
                            "Select new",
                            ButtonKind::Secondary,
                            !busy && !self.candidates.is_empty(),
                            &p,
                            cx.listener(|this, _e, _w, cx| {
                                for c in &mut this.candidates {
                                    c.selected = !c.already_exists;
                                }
                                this.confirmed_proxy = false;
                                cx.notify();
                            }),
                        ))
                        .child(button(
                            "ssh-sel-all",
                            "All",
                            ButtonKind::Secondary,
                            !busy && !self.candidates.is_empty(),
                            &p,
                            cx.listener(|this, _e, _w, cx| {
                                for c in &mut this.candidates {
                                    c.selected = true;
                                }
                                this.confirmed_proxy = false;
                                cx.notify();
                            }),
                        ))
                        .child(button(
                            "ssh-sel-none",
                            "None",
                            ButtonKind::Secondary,
                            !busy && !self.candidates.is_empty(),
                            &p,
                            cx.listener(|this, _e, _w, cx| {
                                for c in &mut this.candidates {
                                    c.selected = false;
                                }
                                this.confirmed_proxy = false;
                                cx.notify();
                            }),
                        )),
                ),
        );

        if let Some(e) = &self.error {
            col = col.child(message(e.clone(), p.danger));
        }
        if !self.warnings.is_empty() {
            let mut wbox = div()
                .p(px(8.0))
                .border_1()
                .border_color(hsla(p.warn))
                .rounded(px(R_CONTROL))
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    div()
                        .text_size(px(T_SMALL))
                        .text_color(hsla(p.warn))
                        .child("Config notes"),
                );
            for w in self.warnings.iter().take(10) {
                wbox = wbox.child(div().text_size(px(T_SMALL)).child(format!("\u{2022} {w}")));
            }
            col = col.child(wbox);
        }

        let list_h = (f32::from(window.viewport_size().height) * 0.92 - 340.0).max(160.0);
        let body: AnyElement = match self.load_state {
            LoadState::Loading => div()
                .py(px(16.0))
                .text_color(hsla(p.text_dim))
                .child("Reading SSH config...")
                .into_any_element(),
            _ if self.candidates.is_empty() => div()
                .py(px(16.0))
                .text_color(hsla(p.text_dim))
                .child("No concrete Host entries found in SSH config.")
                .into_any_element(),
            _ => {
                let this = cx.entity();
                div()
                    .id("ssh-import-list")
                    .relative()
                    .w_full()
                    .h(px(list_h))
                    .flex_shrink()
                    .min_h(px(120.0))
                    .border_1()
                    .border_color(hsla(p.border))
                    .rounded(px(R_CONTROL))
                    .p(px(6.0))
                    .child(
                        gpui::list(self.list_state.clone(), move |ix, _w, cx| {
                            this.update(cx, |d, cx| d.render_candidate_row(ix, busy, &p, cx))
                        })
                        .size_full(),
                    )
                    .child(crate::ui::list::list_thumb_overlay(
                        self.list_state.clone(),
                        p,
                    ))
                    .into_any_element()
            }
        };
        col = col.child(body);

        if needs_proxy_confirm {
            col = col.child(
                div()
                    .p(px(8.0))
                    .border_1()
                    .border_color(hsla(p.danger))
                    .rounded(px(R_CONTROL))
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_size(px(T_SMALL))
                            .text_color(hsla(p.danger))
                            .child("Selected hosts include a ProxyCommand that runs a local command when connecting. Review the command lines above before importing."),
                    )
                    .child(
                        checkbox(
                            "ssh-import-confirm-proxy",
                            "I have reviewed the ProxyCommand lines and want to import them",
                            self.confirmed_proxy,
                            !busy,
                            &p,
                            cx.listener(|this, _e, _w, cx| {
                                this.confirmed_proxy = !this.confirmed_proxy;
                                cx.notify();
                            }),
                        )
                        .debug_selector(|| "ssh-import-confirm-proxy".to_string()),
                    ),
            );
        }

        let import_label = if selected_count == 1 {
            "Import 1 host".to_string()
        } else {
            format!("Import {selected_count} hosts")
        };
        let footer = dialog_footer()
            .child(
                button(
                    "ssh-import-go",
                    import_label,
                    ButtonKind::Primary,
                    can_import,
                    &p,
                    cx.listener(|this, _e, window, cx| this.start_import(window, cx)),
                )
                .debug_selector(|| "ssh-import-go".to_string()),
            )
            .child(
                button(
                    "ssh-import-close",
                    "Close",
                    ButtonKind::Secondary,
                    !importing,
                    &p,
                    cx.listener(|this, _e, _w, cx| {
                        if this.load_state != LoadState::Importing {
                            cx.emit(AppRequest::CloseDialog);
                        }
                    }),
                )
                .debug_selector(|| "ssh-import-close".to_string()),
            )
            .into_any_element();

        dialog_root(
            "ssh-config-import-dialog",
            &self.focus,
            cx.listener(Self::on_key),
        )
        .child(modal_frame(
            &p,
            window,
            "Import from SSH config",
            700.0,
            col.into_any_element(),
            Some(footer),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_core::ssh::Endpoint;
    use nekoterm_store::Store;

    fn summary(alias: &str, hostname: &str, user: Option<&str>, port: u16) -> HostSummary {
        HostSummary {
            alias: alias.into(),
            hostname: hostname.into(),
            user: user.map(str::to_string),
            port,
            identity_files: Vec::new(),
            proxy_jump: None,
            proxy_command: None,
            jumps: Vec::new(),
            forward_x11: false,
            forward_x11_trusted: false,
            source: PathBuf::from("config"),
            line: 1,
        }
    }

    fn bm_sum(id: &str, title: &str, kind: &str, host: &str, user: &str) -> BookmarkSummary {
        BookmarkSummary {
            id: id.into(),
            title: title.into(),
            group_id: None,
            kind: kind.into(),
            host: host.into(),
            username: user.into(),
            tags: Vec::new(),
            color: None,
            env_label: None,
            profile_id: None,
            sort_order: 0,
            last_used_at: None,
            use_count: 0,
        }
    }

    #[test]
    fn preview_sanitizes_untrusted_text_and_shows_x11_and_proxy_warnings() {
        let mut h1 = summary(
            "prod\u{202E}box\n",
            "10.0.0.5\x1b[31m",
            Some("deploy"),
            2222,
        );
        h1.identity_files = vec![PathBuf::from("/home/owner/.ssh/id_ed25519")];
        h1.proxy_jump = Some("bastion\nnode".into());
        h1.forward_x11 = true;
        h1.forward_x11_trusted = true;

        let mut h2 = summary("tun", "internal.example", None, 22);
        h2.proxy_command = Some("nc %h %p\x07".into());
        h2.forward_x11 = true;

        let mut h3 = summary("already", "10.0.0.9", Some("ops"), 22);
        h3.forward_x11 = false;

        let existing = vec![bm_sum("1", "already", "ssh", "10.0.0.9", "ops")];
        let cands = build_candidates(&[h1, h2, h3], &existing);

        assert_eq!(cands.len(), 3);
        assert!(!cands[0].sanitized_alias.contains('\u{202E}'));
        assert!(!cands[0].sanitized_alias.contains('\n'));
        assert!(!cands[0].sanitized_endpoint.contains('\x1b'));
        assert_eq!(cands[0].sanitized_endpoint, "deploy@10.0.0.5[31m:2222");
        assert_eq!(cands[0].x11_mode, X11Mode::Trusted);
        assert!(
            x11_preview_line(cands[0].x11_mode).is_some_and(|l| l.contains("Trusted (ssh -Y)"))
        );
        assert_eq!(
            cands[0].sanitized_proxy_jump.as_deref(),
            Some("bastion node")
        );
        assert!(cands[0].selected);
        assert!(!cands[0].already_exists);

        assert_eq!(cands[1].sanitized_endpoint, "internal.example");
        assert_eq!(cands[1].x11_mode, X11Mode::Restricted);
        assert!(
            x11_preview_line(cands[1].x11_mode).is_some_and(|l| l.contains("Restricted (ssh -X)"))
        );
        assert_eq!(
            cands[1].sanitized_proxy_command.as_deref(),
            Some("nc %h %p")
        );
        assert!(has_proxy_command_selected(&cands));

        assert!(cands[2].already_exists);
        assert!(!cands[2].selected);
    }

    #[test]
    fn bookmark_mapping_copies_x11_identity_proxy_command_and_jumps() {
        let mut h = summary("app", "10.1.2.3", Some("alice"), 2222);
        h.identity_files = vec![PathBuf::from("/keys/app")];
        h.forward_x11 = true;
        h.forward_x11_trusted = false;
        let mut hop = Endpoint::new("10.0.0.1", 2200, "bastion");
        hop.identity_files = vec![PathBuf::from("/keys/bastion")];
        h.jumps = vec![hop];

        let bm = bookmark_from_host(&h, Some("grp-1".into())).expect("valid host");
        assert_eq!(bm.title, "app");
        assert_eq!(bm.group_id.as_deref(), Some("grp-1"));
        let Session::Ssh(ssh) = &bm.session else {
            panic!("expected SSH session");
        };
        assert_eq!(ssh.host, "10.1.2.3");
        assert_eq!(ssh.port, 2222);
        assert_eq!(ssh.username, "alice");
        assert_eq!(ssh.key_path.as_deref(), Some("/keys/app"));
        assert_eq!(ssh.x11, X11Mode::Restricted);
        assert_eq!(ssh.jump_chain.len(), 1);
        let JumpHost::Inline(inline) = &ssh.jump_chain[0] else {
            panic!("expected inline jump");
        };
        assert_eq!(inline.host, "10.0.0.1");
        assert_eq!(inline.port, 2200);
        assert_eq!(inline.username, "bastion");
        assert_eq!(inline.key_path.as_deref(), Some("/keys/bastion"));

        // ProxyCommand + Trusted X11
        let mut h2 = summary("tun", "tun.example", None, 22);
        h2.proxy_command = Some("nc -X 5 %h %p".into());
        h2.forward_x11 = true;
        h2.forward_x11_trusted = true;
        let bm2 = bookmark_from_host(&h2, None).expect("valid host");
        let Session::Ssh(ssh2) = &bm2.session else {
            panic!("expected SSH session");
        };
        assert_eq!(ssh2.x11, X11Mode::Trusted);
        assert_eq!(
            ssh2.proxy,
            Some(Proxy::Command {
                command: "nc -X 5 %h %p".into()
            })
        );
    }

    #[test]
    fn unbookmarked_hosts_filters_saved_bookmarks_by_alias_and_endpoint() {
        let hosts = vec![
            summary("web", "10.0.0.1", Some("alice"), 22),
            summary("web-root", "10.0.0.1", Some("root"), 22),
            summary("db", "10.0.0.2", Some("pg"), 5432),
            summary("local-only", "127.0.0.1", None, 22),
        ];
        let existing = vec![
            bm_sum("1", "Production Web", "ssh", "10.0.0.1", "alice"),
            bm_sum("2", "db", "ssh", "other.example", "pg"),
            bm_sum("3", "local-only", "local", "", ""),
        ];
        let remaining: Vec<String> = unbookmarked_hosts(&hosts, &existing)
            .into_iter()
            .map(|h| h.alias)
            .collect();
        // web matches 10.0.0.1+alice; db matches title "db"; web-root has different user; local-only is local bookmark not ssh.
        assert_eq!(remaining, vec!["web-root", "local-only"]);
    }

    #[test]
    fn execute_import_creates_group_once_and_saves_bookmarks() {
        let svc = Services::new(Store::open_in_memory().expect("store"));
        let mut h1 = summary("box1", "10.0.0.1", Some("u1"), 22);
        h1.forward_x11 = true;
        let h2 = summary("box2", "10.0.0.2", Some("u2"), 2222);

        let out = execute_import(
            &svc,
            &[h1.clone()],
            &TargetGroup::NamedOrNew(DEFAULT_GROUP_NAME.into()),
        )
        .expect("first import");
        assert_eq!(out.imported, 1);
        assert_eq!(out.group_name.as_deref(), Some(DEFAULT_GROUP_NAME));

        // Second import reuses the existing "SSH Config" group instead of creating a duplicate.
        let out2 = execute_import(
            &svc,
            &[h2],
            &TargetGroup::NamedOrNew(DEFAULT_GROUP_NAME.into()),
        )
        .expect("second import");
        assert_eq!(out2.imported, 1);

        let groups = svc.store().list_groups().expect("groups");
        assert_eq!(
            groups
                .iter()
                .filter(|g| g.name == DEFAULT_GROUP_NAME)
                .count(),
            1
        );
        assert_eq!(svc.store().count_bookmarks().expect("count"), 2);
    }

    #[test]
    fn proxy_command_longer_than_120_chars_is_not_truncated_in_review_preview() {
        let long_cmd = format!(
            "ssh -W %h:%p -o StrictHostKeyChecking=yes -o UserKnownHostsFile=/dev/null {} --tail-marker",
            "x".repeat(120)
        );
        assert!(long_cmd.len() > 160);
        let mut h = summary("long-proxy", "10.2.3.4", Some("ops"), 22);
        h.proxy_command = Some(long_cmd.clone());

        let cands = build_candidates(&[h], &[]);
        assert_eq!(cands.len(), 1);
        let preview = cands[0]
            .sanitized_proxy_command
            .as_deref()
            .expect("proxy command preview");
        assert!(!preview.contains('\u{2026}'));
        assert_eq!(preview, long_cmd);
        assert!(preview.ends_with("--tail-marker"));
    }

    #[test]
    fn control_or_bidi_only_proxy_command_cannot_bypass_confirmation_or_save() {
        let mut h_bidi = summary("evil-bidi", "10.0.0.8", Some("ops"), 22);
        h_bidi.proxy_command = Some("\u{202E}\u{200B}\x07".into());

        let cands = build_candidates(&[h_bidi.clone()], &[]);
        assert!(cands[0].sanitized_proxy_command.is_none());
        assert!(
            has_proxy_command_selected(&cands),
            "raw control/bidi-only ProxyCommand must still require confirmation"
        );
        assert!(bookmark_from_host(&h_bidi, None).is_err());

        let svc = Services::new(Store::open_in_memory().expect("store"));
        assert!(execute_import(&svc, &[h_bidi], &TargetGroup::TopLevel).is_err());
        assert_eq!(svc.store().count_bookmarks().expect("count"), 0);

        // Control/hidden chars and oversized (>4 KiB) values rejected across all fields.
        let mut h_ctrl_key = summary("bad-key", "10.0.0.9", Some("ops"), 22);
        h_ctrl_key.identity_files = vec![PathBuf::from("/keys/\u{202E}id_rsa")];
        assert!(bookmark_from_host(&h_ctrl_key, None).is_err());

        let mut h_ctrl_user = summary("bad-user", "10.0.0.9", Some("ops\x1b"), 22);
        h_ctrl_user.proxy_command = None;
        assert!(bookmark_from_host(&h_ctrl_user, None).is_err());

        let mut h_bad_hop = summary("bad-hop", "10.0.0.9", Some("ops"), 22);
        h_bad_hop.jumps = vec![Endpoint::new("10.0.0.1", 22, "bastion\x07")];
        assert!(bookmark_from_host(&h_bad_hop, None).is_err());

        let mut h_oversized = summary("huge", "10.0.0.9", Some("ops"), 22);
        h_oversized.proxy_command = Some("a".repeat(MAX_IMPORT_FIELD_BYTES + 1));
        assert!(bookmark_from_host(&h_oversized, None).is_err());
    }

    #[test]
    fn imported_host_without_user_validates_in_editor_and_plans_without_ssh_config() {
        let cfg = SshConfig::parse(
            "Host plain\n  HostName 10.0.1.5\n",
            std::path::Path::new("config"),
            std::path::Path::new("."),
        );
        let hosts = cfg.list_hosts();
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].user, None);

        let bm = bookmark_from_host(&hosts[0], None).expect("bookmark_from_host");
        let Session::Ssh(s) = &bm.session else {
            panic!("expected SSH session");
        };
        assert!(!s.username.is_empty());

        let m = crate::editor::form::FormModel::from_bookmark(&bm);
        let errs = crate::editor::form::validate_form(&m);
        assert!(
            errs.is_empty(),
            "expected no validation errors, got {errs:?}"
        );

        let defaults = crate::connect::mapping::PlanDefaults {
            config: None,
            ..crate::connect::mapping::PlanDefaults::default()
        };
        let plan = crate::connect::mapping::plan_from_bookmark(&bm, &|_| None, &defaults);
        assert!(plan.is_ok(), "plan_from_bookmark failed: {plan:?}");
    }

    #[test]
    fn execute_import_validates_all_before_writing_so_failure_leaves_no_partial_duplicates() {
        let svc = Services::new(Store::open_in_memory().expect("store"));
        let good1 = summary("good1", "10.1.0.1", Some("alice"), 22);
        let good2 = summary("good2", "10.1.0.2", Some("bob"), 2222);
        let mut bad = summary("bad", "10.1.0.3", Some("ops"), 22);
        bad.proxy_command = Some("nc %h %p\x07".into());

        let err = execute_import(
            &svc,
            &[good1.clone(), bad],
            &TargetGroup::NamedOrNew(DEFAULT_GROUP_NAME.into()),
        )
        .expect_err("batch with invalid entry must fail before writing");
        assert_eq!(err.imported, 0);
        assert_eq!(svc.store().count_bookmarks().expect("count"), 0);
        assert!(
            svc.store().list_groups().expect("groups").is_empty(),
            "no group should be created on pre-write validation failure"
        );

        // Concurrent duplicate detection skips already-saved hosts without creating duplicates.
        let out1 = execute_import(&svc, std::slice::from_ref(&good1), &TargetGroup::TopLevel)
            .expect("first");
        assert_eq!(out1.imported, 1);
        assert_eq!(out1.skipped, 0);

        let out2 = execute_import(&svc, &[good1, good2], &TargetGroup::TopLevel).expect("second");
        assert_eq!(out2.imported, 1);
        assert_eq!(out2.skipped, 1);
        assert_eq!(svc.store().count_bookmarks().expect("count"), 2);
    }

    #[test]
    fn bookmark_matching_distinguishes_ports_when_full_bookmarks_are_available() {
        let mut h2200 = summary("app-2200", "10.0.0.1", Some("alice"), 2200);
        let bm = bookmark_from_host(&h2200, None).expect("bm");

        let h22 = summary("app-22", "10.0.0.1", Some("alice"), 22);
        h2200.alias = "app-2200-alias2".into();

        let cands = build_candidates_from_bookmarks(&[h22.clone(), h2200.clone()], &[bm], None);
        assert!(!cands[0].already_exists, "port 22 != port 2200");
        assert!(cands[0].selected);
        assert!(cands[1].already_exists, "port 2200 == port 2200");
        assert!(!cands[1].selected);

        // Preselect selects only the matching alias.
        let pre = build_candidates_from_bookmarks(&[h22, h2200], &[], Some("app-2200-alias2"));
        assert!(!pre[0].selected);
        assert!(pre[1].selected);

        // Summary-only matching only matches by (host, user) when h.port == 22.
        let sum = bm_sum("1", "other", "ssh", "10.0.0.1", "alice");
        assert!(!bookmark_matches_host(
            &sum,
            &summary("app-2222", "10.0.0.1", Some("alice"), 2222)
        ));
        assert!(bookmark_matches_host(
            &sum,
            &summary("app-22", "10.0.0.1", Some("alice"), 22)
        ));
    }
}

#[cfg(all(test, not(windows)))]
mod gpui_tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext, size};

    #[gpui::test]
    fn ssh_config_import_dialog_renders_preview_and_requires_proxy_confirmation(
        cx: &mut TestAppContext,
    ) {
        let h = HostSummary {
            alias: "tun".into(),
            hostname: "10.0.0.5".into(),
            user: Some("ops".into()),
            port: 2222,
            identity_files: vec![],
            proxy_jump: None,
            proxy_command: Some("nc %h %p".into()),
            jumps: vec![],
            forward_x11: true,
            forward_x11_trusted: false,
            source: PathBuf::from("config"),
            line: 1,
        };
        let mut h2 = h.clone();
        h2.alias = "plain".into();
        h2.proxy_command = None;
        let candidates = build_candidates(&[h, h2], &[]);

        let (dlg, vcx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            let mut d = SshConfigImportDialog::new(None, window, cx);
            d.load_state = LoadState::Ready;
            d.candidates = candidates.clone();
            d
        });

        vcx.simulate_resize(size(gpui::px(800.0), gpui::px(640.0)));
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();

        // Import button exists and ProxyCommand confirmation checkbox is rendered when a ProxyCommand host is selected.
        assert!(vcx.debug_bounds("ssh-import-go").is_some());
        let confirm_bounds = vcx
            .debug_bounds("ssh-import-confirm-proxy")
            .expect("ProxyCommand confirmation checkbox rendered");
        assert!(!dlg.read_with(vcx, |d, _| d.confirmed_proxy));

        vcx.simulate_mouse_move(confirm_bounds.center(), None, gpui::Modifiers::default());
        vcx.simulate_mouse_down(
            confirm_bounds.center(),
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        vcx.simulate_mouse_up(
            confirm_bounds.center(),
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        vcx.run_until_parked();
        assert!(dlg.read_with(vcx, |d, _| d.confirmed_proxy));
    }

    #[gpui::test]
    fn dialog_ignores_escape_and_disables_close_while_importing(cx: &mut TestAppContext) {
        let closed = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let closed_cb = closed.clone();

        let (dlg, vcx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            let mut d = SshConfigImportDialog::new(None, window, cx);
            d.load_state = LoadState::Importing;
            d
        });

        vcx.update(|_w, cx| {
            cx.subscribe(&dlg, move |_d, req: &AppRequest, _cx| {
                if matches!(req, AppRequest::CloseDialog) {
                    closed_cb.set(closed_cb.get() + 1);
                }
            })
            .detach();
        });

        vcx.simulate_resize(size(gpui::px(800.0), gpui::px(640.0)));
        vcx.run_until_parked();
        vcx.update(|w, cx| {
            let f = dlg.read(cx).focus_handle(cx);
            w.focus(&f);
            w.refresh();
        });
        vcx.run_until_parked();

        // Escape must be ignored while Importing.
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert_eq!(closed.get(), 0);

        // Clicking Close while disabled during Importing must not close.
        let close_bounds = vcx
            .debug_bounds("ssh-import-close")
            .expect("Close button rendered");
        vcx.simulate_mouse_move(close_bounds.center(), None, gpui::Modifiers::default());
        vcx.simulate_mouse_down(
            close_bounds.center(),
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        vcx.simulate_mouse_up(
            close_bounds.center(),
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        vcx.run_until_parked();
        assert_eq!(closed.get(), 0);

        // Once Ready, Escape closes the dialog.
        dlg.update(vcx, |d, cx| {
            d.load_state = LoadState::Ready;
            cx.notify();
        });
        vcx.run_until_parked();
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert_eq!(closed.get(), 1);
    }
}
