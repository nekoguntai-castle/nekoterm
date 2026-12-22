//! MCP Servers management dialog (`Action::ManageMcpServers` or Settings -> General -> MCP servers).
//!
//! Security invariants:
//! * `ui.mcp_servers` is machine-local (never exported/imported).
//! * Newly added or unconfirmed servers start `enabled: false, confirmed: false`.
//! * Confirming & enabling an external stdio MCP server ALWAYS goes through `DialogKind::Confirm`
//!   (`danger: true`, `DANGER_GRACE`, Cancel default) displaying the exact command and arguments.

use crate::ui::scale::{R_CONTROL, T_BODY, T_CAPTION, T_SMALL};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

use gpui::{
    AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, ScrollHandle, Styled, Subscription, Window,
    div, px,
};
use nekoterm_core::mcp::{
    MAX_MCP_ENV_ENTRIES, MAX_MCP_SERVERS, MCP_INITIALIZE_TIMEOUT, McpClient, McpServerConfig,
    ParsedMcpServers, is_blocked_mcp_env_key, parse_mcp_servers_lenient, validate_mcp_cwd,
    validate_mcp_env_entry,
};

use crate::app::{AppRequest, ConfirmSpec, DialogKind, bg, with_store};
use crate::binding_trust::DetailLine;
use crate::ui::display::display_text;
use crate::ui::flex::LayoutExt;
use crate::ui::modal::{ModalKey, dialog_key, dialog_root, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::scroll::scroll_container;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{Btn, ButtonKind, button, message};

pub const MCP_SERVERS_KEY: &str = "ui.mcp_servers";

fn raw_servers(s: &nekoterm_store::AppSettings) -> &str {
    s.extra
        .get(MCP_SERVERS_KEY)
        .and_then(|v| v.as_str())
        .unwrap_or("[]")
}

/// Read and validate configured MCP servers from `AppSettings`. An entry that is not usable is
/// left out of the result (and named by [`mcp_problems`]); it does not hide the others.
pub fn load_servers(s: &nekoterm_store::AppSettings) -> Vec<McpServerConfig> {
    parse_mcp_servers_lenient(raw_servers(s))
        .map(|p| p.servers)
        .unwrap_or_default()
}

/// Why the stored list cannot be used in full (one line each); empty when all of it is fine.
pub fn mcp_problems(s: &nekoterm_store::AppSettings) -> Vec<String> {
    match parse_mcp_servers_lenient(raw_servers(s)) {
        Ok(p) => p
            .invalid
            .into_iter()
            .map(|(_, why)| format!("Left out, not usable: {why}"))
            .collect(),
        Err(why) => vec![format!(
            "The saved MCP server list cannot be read ({why}). It is left as it is; no server runs and nothing here is saved until it is fixed."
        )],
    }
}

/// A stored entry that cannot be used: its text as stored (what a removal names it by) and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidEntry {
    pub raw: String,
    pub why: String,
}

/// The stored entries that cannot be used, so the dialog can show and remove them.
pub fn mcp_invalid_entries(s: &nekoterm_store::AppSettings) -> Vec<InvalidEntry> {
    parse_mcp_servers_lenient(raw_servers(s))
        .map(|p| {
            p.invalid
                .into_iter()
                .map(|(v, why)| InvalidEntry {
                    raw: v.to_string(),
                    why,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// One change the dialog makes to the stored server list. A server is named by its id, never by
/// its place in a list, and the change is applied to the list as stored when it is written.
#[derive(Clone, Debug, PartialEq)]
pub enum McpEdit {
    Add(McpServerConfig),
    /// Turn a confirmed server on or off.
    SetEnabled {
        id: String,
        enabled: bool,
    },
    /// The person confirmed this exact execution config for the server: mark it confirmed and on.
    ConfirmAndEnable {
        id: String,
        command: String,
        args: Vec<String>,
        cwd: Option<String>,
        env: BTreeMap<String, String>,
    },
    Remove {
        id: String,
    },
    /// Delete an entry that cannot be used, named by its text as stored.
    RemoveInvalid {
        raw: String,
    },
}

/// The notice for an Add whose id is already in the stored list.
pub const MCP_DUPLICATE_ID: &str =
    "A server with this id is already saved. Nothing was added; try again.";

/// The notice for an edit to a server that is no longer in the stored list.
pub const MCP_GONE: &str = "That MCP server was removed or changed elsewhere while this dialog was open. Nothing was changed; the list now shows what is saved.";

/// `edit` applied to `current` (the stored list). An edit for an id that is not there, or whose
/// stored state no longer matches what the edit assumes, is refused with a notice.
pub fn apply_edit(
    current: &[McpServerConfig],
    edit: &McpEdit,
) -> Result<Vec<McpServerConfig>, String> {
    apply_edit_reserving(current, 0, edit)
}

/// As [`apply_edit`], with `reserved` places of the server limit taken by stored entries that
/// cannot be used (they are kept, so they count).
fn apply_edit_reserving(
    current: &[McpServerConfig],
    reserved: usize,
    edit: &McpEdit,
) -> Result<Vec<McpServerConfig>, String> {
    let gone = || MCP_GONE.to_string();
    let mut next = current.to_vec();
    match edit {
        McpEdit::Add(cfg) => {
            if next.iter().any(|s| s.id == cfg.id) {
                return Err(MCP_DUPLICATE_ID.to_string());
            }
            if next.len() + reserved >= MAX_MCP_SERVERS {
                return Err(format!(
                    "At most {MAX_MCP_SERVERS} MCP servers may be configured."
                ));
            }
            // A new server always starts unconfirmed and off: only ConfirmAndEnable turns it on.
            next.push(McpServerConfig {
                enabled: false,
                confirmed: false,
                ..cfg.clone()
            });
        }
        McpEdit::SetEnabled { id, enabled } => {
            let s = next.iter_mut().find(|s| s.id == *id).ok_or_else(gone)?;
            // Only a confirmed server is switched without the confirm question.
            if !s.confirmed {
                return Err(gone());
            }
            s.enabled = *enabled;
        }
        McpEdit::ConfirmAndEnable {
            id,
            command,
            args,
            cwd,
            env,
        } => {
            let s = next.iter_mut().find(|s| s.id == *id).ok_or_else(gone)?;
            // What is stored must match the exact execution config the person was shown.
            if s.command != *command || s.args != *args || s.cwd != *cwd || s.env != *env {
                return Err(gone());
            }
            s.confirmed = true;
            s.enabled = true;
        }
        McpEdit::RemoveInvalid { .. } => {}
        McpEdit::Remove { id } => {
            let before = next.len();
            next.retain(|s| s.id != *id);
            if next.len() == before {
                return Err(gone());
            }
        }
    }
    Ok(next)
}

/// Apply `edit` to the stored list inside one settings write (so a change made elsewhere since
/// the dialog opened is kept), and return the list now stored. `Err` is a refusal or a store
/// error; nothing is written then.
pub fn store_edit(
    store: &nekoterm_store::Store,
    edit: &McpEdit,
) -> Result<Vec<McpServerConfig>, String> {
    let mut out = Err(MCP_GONE.to_string());
    store
        .update_settings(|s| {
            // Entries that are not usable stay in the stored text as they were written; a list
            // that cannot be read at all is never written over.
            let ParsedMcpServers { servers, invalid } =
                match parse_mcp_servers_lenient(raw_servers(s)) {
                    Ok(p) => p,
                    Err(why) => {
                        out = Err(format!(
                            "The saved MCP server list cannot be read ({why}). Nothing was changed."
                        ));
                        return;
                    }
                };
            let mut invalid = invalid;
            if let McpEdit::RemoveInvalid { raw } = edit {
                let before = invalid.len();
                invalid.retain(|(v, _)| {
                    let text = v.to_string();
                    text != *raw
                });
                if invalid.len() == before {
                    out = Err(MCP_GONE.to_string());
                    return;
                }
            }
            out = apply_edit_reserving(&servers, invalid.len(), edit);
            if let Ok(next) = &out {
                let mut all: Vec<serde_json::Value> = next
                    .iter()
                    .filter_map(|s| serde_json::to_value(s).ok())
                    .collect();
                all.extend(invalid.into_iter().map(|(v, _)| v));
                if all.is_empty() {
                    s.extra.remove(MCP_SERVERS_KEY);
                } else {
                    s.extra.insert(
                        MCP_SERVERS_KEY.into(),
                        serde_json::Value::Array(all).to_string().into(),
                    );
                }
            }
        })
        .map_err(|e| crate::app::describe_store_error(&e))?;
    out
}

/// What a write hands back: the edit's result, and the list read after it (shown on a refusal).
type PersistResult = (
    Result<Vec<McpServerConfig>, String>,
    Option<Vec<McpServerConfig>>,
);

fn next_server_id() -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("mcp-{nanos:x}-{seq:x}")
}

/// The longest program the server list accepts, in bytes (`McpServerConfig::validate`).
const MAX_COMMAND_BYTES: usize = 1024;

/// Why `text` cannot be the program of an MCP server, as `McpServerConfig::validate` decides.
pub fn command_problem(text: &str) -> Result<(), String> {
    let t = text.trim();
    if t.is_empty() {
        return Err("Enter the program to start, or choose one with Browse.".into());
    }
    if t.chars().any(char::is_control) {
        return Err(
            "The program cannot contain a line break, a tab or another control character.".into(),
        );
    }
    if t.len() > MAX_COMMAND_BYTES {
        return Err(format!(
            "The program can be at most {MAX_COMMAND_BYTES} bytes."
        ));
    }
    Ok(())
}

/// Parse non-secret `KEY=VALUE` lines from the MCP add form into a validated map.
pub fn parse_env_lines(raw: &str) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    let mut seen_lower = HashSet::new();
    for (idx, line) in raw.lines().enumerate() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.trim().is_empty() {
            continue;
        }
        let Some((raw_key, value)) = line.split_once('=') else {
            return Err(format!(
                "Environment line {} must be in KEY=VALUE format.",
                idx + 1
            ));
        };
        let key = raw_key.trim();
        validate_mcp_env_entry(key, value)?;
        let lower = key.to_ascii_lowercase();
        if !seen_lower.insert(lower) {
            return Err(format!(
                "Duplicate environment variable '{key}' (names are compared case-insensitively)."
            ));
        }
        if out.len() >= MAX_MCP_ENV_ENTRIES {
            return Err(format!(
                "At most {MAX_MCP_ENV_ENTRIES} MCP environment variables may be configured."
            ));
        }
        out.insert(key.to_string(), value.to_string());
    }
    Ok(out)
}

/// The program as the add form shows it on one line.
fn command_summary(command: &str) -> String {
    if command.trim().is_empty() {
        "none yet".to_string()
    } else {
        display_text(command, 60)
    }
}

pub struct McpServersDialog {
    servers: Vec<McpServerConfig>,
    name: Entity<TextField>,
    /// The program of the server being added (chosen with Browse or typed in its own window).
    command: String,
    args: Vec<String>,
    cwd: Entity<TextField>,
    env: Entity<TextField>,
    error: Option<String>,
    saving: bool,
    /// A settings change arrived while saving; the store is read again when the write ends.
    resync_skipped: bool,
    testing: HashSet<String>,
    restarting: HashSet<String>,
    test_gen: HashMap<String, u64>,
    test_status: HashMap<String, (bool, String)>,
    focus: FocusHandle,
    scroll: ScrollHandle,
    _subs: Vec<Subscription>,
}

impl EventEmitter<AppRequest> for McpServersDialog {}

impl Focusable for McpServersDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl McpServersDialog {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let settings = crate::app::settings(cx);
        let servers = load_servers(&settings);
        let name =
            cx.new(|cx| TextField::new("mcp-name", cx).placeholder("Name (e.g. local-tools)"));
        let cwd =
            cx.new(|cx| TextField::new("mcp-cwd", cx).placeholder("Working directory (optional)"));
        let env = cx.new(|cx| {
            TextField::new("mcp-env", cx)
                .multiline(2)
                .placeholder("Environment: KEY=VALUE per line (non-secret, optional)")
        });

        let mut subs = Vec::new();
        subs.push(cx.subscribe_in(
            &name,
            window,
            |this, _f, ev: &FieldEvent, _w, cx| match ev {
                FieldEvent::Changed => {
                    this.error = None;
                    cx.notify();
                }
                FieldEvent::Submit => this.add_server(cx),
                FieldEvent::Cancel => cx.emit(AppRequest::CloseDialog),
            },
        ));
        subs.push(
            cx.subscribe_in(&cwd, window, |this, _f, ev: &FieldEvent, _w, cx| match ev {
                FieldEvent::Changed => {
                    this.error = None;
                    cx.notify();
                }
                FieldEvent::Submit => this.add_server(cx),
                FieldEvent::Cancel => cx.emit(AppRequest::CloseDialog),
            }),
        );
        subs.push(
            cx.subscribe_in(&env, window, |this, _f, ev: &FieldEvent, _w, cx| match ev {
                FieldEvent::Changed => {
                    this.error = None;
                    cx.notify();
                }
                FieldEvent::Submit => {}
                FieldEvent::Cancel => cx.emit(AppRequest::CloseDialog),
            }),
        );
        subs.push(cx.observe_global::<crate::app::SettingsGlobal>(|this, cx| {
            this.resync_from_settings(cx)
        }));

        let focus_first = name.read(cx).focus_handle(cx);
        window.focus(&focus_first);

        Self {
            servers,
            name,
            command: String::new(),
            args: Vec::new(),
            cwd,
            env,
            error: None,
            saving: false,
            resync_skipped: false,
            testing: HashSet::new(),
            restarting: HashSet::new(),
            test_gen: HashMap::new(),
            test_status: HashMap::new(),
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            _subs: subs,
        }
    }

    /// Show `edit` at once, then write it to the stored list ([`store_edit`]); the list shown
    /// afterwards is the one stored. An edit the shown list already refuses is not sent.
    fn persist_edit(&mut self, edit: McpEdit, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let next = match apply_edit(&self.servers, &edit) {
            Ok(next) => next,
            Err(why) => {
                self.error = Some(why);
                cx.notify();
                return;
            }
        };
        let prev = std::mem::replace(&mut self.servers, next);
        self.saving = true;
        self.error = None;
        cx.notify();
        with_store(
            cx,
            move |svc| {
                let res = store_edit(svc.store(), &edit);
                let saved = svc.store().settings().ok().map(|s| load_servers(&s));
                (res, saved)
            },
            move |this, res, cx| this.finish_persist(prev, res, cx),
        );
    }

    fn finish_persist(
        &mut self,
        prev: Vec<McpServerConfig>,
        res: Option<PersistResult>,
        cx: &mut Context<Self>,
    ) {
        self.saving = false;
        let persisted_ok = matches!(res, Some((Ok(_), _)));
        match res {
            Some((Ok(stored), _)) => {
                self.servers = stored;
            }
            Some((Err(why), saved)) => {
                self.servers = saved.unwrap_or(prev);
                self.error = Some(why);
            }
            None => {
                self.servers = prev;
            }
        }
        self.forget_tests_of_missing_servers();
        let resync = std::mem::take(&mut self.resync_skipped);
        if persisted_ok && !resync {
            crate::window_hub::reconcile_mcp_clients_with(self.servers.clone(), cx);
        }
        cx.notify();
        if resync {
            self.reread_store(cx);
        }
    }

    /// Show the list as stored now (after a settings change skipped during a write).
    fn reread_store(&mut self, cx: &mut Context<Self>) {
        with_store(
            cx,
            |svc| svc.store().settings().ok().map(|s| load_servers(&s)),
            |this, res, cx| {
                if this.saving {
                    // A newer write is in flight; it ends with its own read if needed.
                    this.resync_skipped = true;
                    return;
                }
                match res {
                    Some(Some(stored)) if stored != this.servers => {
                        this.servers = stored;
                        this.forget_tests_of_missing_servers();
                        cx.notify();
                    }
                    _ => {}
                }
            },
        );
    }

    /// The stored list changed (this dialog's write or another window's): show it.
    fn resync_from_settings(&mut self, cx: &mut Context<Self>) {
        if self.saving {
            // The write in flight returns the list as it stood at that write, which may be older
            // than this change: `finish_persist` reads the store again.
            self.resync_skipped = true;
            return;
        }
        let stored = load_servers(&crate::app::settings(cx));
        if stored != self.servers {
            self.servers = stored;
            self.forget_tests_of_missing_servers();
            cx.notify();
        }
    }

    fn forget_tests_of_missing_servers(&mut self) {
        let gone: Vec<String> = self
            .test_status
            .keys()
            .chain(self.testing.iter())
            .chain(self.restarting.iter())
            .filter(|id| !self.servers.iter().any(|s| s.id == **id))
            .cloned()
            .collect();
        for id in gone {
            self.invalidate_test(&id);
        }
    }

    fn add_server(&mut self, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        if self.servers.len() >= MAX_MCP_SERVERS {
            self.error = Some(format!(
                "At most {MAX_MCP_SERVERS} MCP servers may be configured."
            ));
            cx.notify();
            return;
        }
        let name = self.name.read(cx).text().trim().to_string();
        let command = self.command.trim().to_string();
        let args = self.args.clone();
        let raw_cwd = self.cwd.read(cx).text();
        let cwd = if raw_cwd.is_empty()
            || (raw_cwd.trim().is_empty() && !raw_cwd.chars().any(char::is_control))
        {
            None
        } else {
            if let Err(why) = validate_mcp_cwd(raw_cwd) {
                self.error = Some(why);
                cx.notify();
                return;
            }
            Some(raw_cwd.trim().to_string())
        };
        let env = match parse_env_lines(self.env.read(cx).text()) {
            Ok(m) => m,
            Err(why) => {
                self.error = Some(why);
                cx.notify();
                return;
            }
        };
        let cfg = McpServerConfig {
            id: next_server_id(),
            name,
            command,
            args,
            cwd,
            env,
            enabled: false,
            confirmed: false,
        };
        if let Err(why) = cfg.validate() {
            self.error = Some(why);
            cx.notify();
            return;
        }
        self.name.update(cx, |f, cx| f.clear(cx));
        self.cwd.update(cx, |f, cx| f.clear(cx));
        self.env.update(cx, |f, cx| f.clear(cx));
        self.command.clear();
        self.args.clear();
        self.persist_edit(McpEdit::Add(cfg), cx);
    }

    /// The program: chosen from the system picker, as the field cannot be trusted to hold a path.
    fn browse_command(&mut self, cx: &mut Context<Self>) {
        crate::path_pick::browse_path(
            cx,
            true,
            false,
            "Choose the MCP server program",
            |this: &mut Self, path, cx| {
                let s = path.to_string_lossy().to_string();
                this.command = s;
                this.error = None;
                cx.notify();
            },
            |this: &mut Self, why, cx| {
                this.error = Some(why);
                cx.notify();
            },
        );
    }

    /// The program typed by name (a bare name such as `npx` is looked up on the path), in its own
    /// window.
    fn edit_command(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        crate::text_edit::open_text_editor(
            crate::text_edit::TextEditSpec {
                title: "MCP server program".into(),
                hint: "The program to start: a name that is found on the path (for example npx), or a full path (Browse... chooses one).".into(),
                placeholder: "for example npx".into(),
                initial: self.command.clone(),
                rows: 1,
                max_chars: MAX_COMMAND_BYTES,
                parts: Vec::new(),
                validate: command_problem,
                preview: None,
            },
            |this: &mut Self, text, cx| {
                this.command = text.trim().to_string();
                this.error = None;
                cx.notify();
            },
            window,
            cx,
        );
    }

    fn edit_args(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        crate::list_edit::open_list_editor(
            crate::list_edit::ListEditSpec {
                title: "MCP server arguments".into(),
                hint: "One argument per row, in the order the server is started with.".into(),
                placeholder: "an argument, for example --mcp".into(),
                add_label: "Add an argument".into(),
                items: self.args.clone(),
                rules: crate::settings_ui::MCP_ARGS_RULES,
                preview: None,
            },
            |this: &mut Self, items, cx| {
                this.args = items;
                this.error = None;
                cx.notify();
            },
            window,
            cx,
        );
    }

    fn invalidate_test(&mut self, id: &str) {
        self.testing.remove(id);
        self.restarting.remove(id);
        self.test_status.remove(id);
        let generation = self.test_gen.entry(id.to_string()).or_insert(0);
        *generation = generation.wrapping_add(1);
    }

    fn is_server_busy(&self, id: &str) -> bool {
        self.testing.contains(id) || self.restarting.contains(id)
    }

    fn confirm_and_enable(&mut self, id: String, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let Some(cfg) = self.servers.iter().find(|s| s.id == id).cloned() else {
            return;
        };
        if cfg.confirmed {
            let enabled = !cfg.enabled;
            if !enabled {
                self.invalidate_test(&id);
            }
            self.persist_edit(McpEdit::SetEnabled { id, enabled }, cx);
            return;
        }
        let this = cx.entity();
        let cmd_line = if cfg.args.is_empty() {
            cfg.command.clone()
        } else {
            format!("{} {}", cfg.command, cfg.args.join(" "))
        };
        let mut details = vec![
            DetailLine {
                label: "Server".into(),
                text: display_text(&cfg.name, 80),
                danger: false,
            },
            DetailLine {
                label: "Command".into(),
                text: display_text(&cmd_line, 240),
                danger: true,
            },
        ];
        if let Some(cwd) = &cfg.cwd {
            details.push(DetailLine {
                label: "Working dir".into(),
                text: display_text(cwd, 240),
                danger: false,
            });
        }
        if !cfg.env.is_empty() {
            let env_summary = cfg
                .env
                .iter()
                .filter(|(k, _)| !is_blocked_mcp_env_key(k))
                .map(|(k, v)| format!("{}={}", display_text(k, 64), display_text(v, 80)))
                .collect::<Vec<_>>()
                .join(", ");
            if !env_summary.is_empty() {
                details.push(DetailLine {
                    label: "Environment".into(),
                    text: display_text(&env_summary, 240),
                    danger: false,
                });
            }
        }
        let spec = ConfirmSpec {
            title: format!("Enable MCP server \"{}\"?", display_text(&cfg.name, 50)),
            message: "Enabling this MCP server allows NekoTerm to start the local command below and communicate over stdio when you request tools.".into(),
            confirm_label: "Confirm & Enable".into(),
            cancel_label: None,
            danger: true,
            starts_on_confirm: false,
            unattended: false,
            quiet_period: false,
            alt: None,
            details,
            require_phrase: None,
            then: Rc::new(move |_w, cx| {
                this.update(cx, |d, cx| {
                    if d.saving {
                        return;
                    }
                    // Names the server by id and carries the exact execution config shown above,
                    // so a server removed or changed meanwhile is refused, not enabled.
                    d.persist_edit(
                        McpEdit::ConfirmAndEnable {
                            id: id.clone(),
                            command: cfg.command.clone(),
                            args: cfg.args.clone(),
                            cwd: cfg.cwd.clone(),
                            env: cfg.env.clone(),
                        },
                        cx,
                    );
                });
            }),
        };
        cx.emit(AppRequest::Open(DialogKind::Confirm(spec)));
    }

    fn remove_server(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        self.invalidate_test(id);
        self.persist_edit(McpEdit::Remove { id: id.to_string() }, cx);
    }

    /// Delete an unusable entry from the stored list.
    fn remove_invalid(&mut self, raw: String, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        self.persist_edit(McpEdit::RemoveInvalid { raw }, cx);
    }

    fn test_server(&mut self, id: String, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let Some(cfg) = self.servers.iter().find(|s| s.id == id).cloned() else {
            return;
        };
        if !cfg.may_spawn() {
            self.test_status.insert(
                id,
                (false, "Server must be confirmed and enabled first.".into()),
            );
            cx.notify();
            return;
        }
        if self.is_server_busy(&id) {
            return;
        }
        let generation = {
            let entry = self.test_gen.entry(id.clone()).or_insert(0);
            *entry = entry.wrapping_add(1);
            *entry
        };
        self.testing.insert(id.clone());
        self.test_status
            .insert(id.clone(), (true, "Listing tools (5s timeout)...".into()));
        cx.notify();

        let id_done = id;
        let mgr = crate::window_hub::mcp_clients(cx);
        crate::window_hub::run_mcp_client_bg(
            cx,
            move || -> Result<Vec<String>, String> {
                let tools = if let Some(mgr) = mgr {
                    mgr.list_tools(&cfg).map_err(|e| e.to_string())?
                } else {
                    let mut client = McpClient::connect_stdio(&cfg, MCP_INITIALIZE_TIMEOUT)
                        .map_err(|e| e.to_string())?;
                    client.list_tools().map_err(|e| e.to_string())?
                };
                Ok(tools.into_iter().map(|t| t.name).collect())
            },
            move |this, res, cx| {
                this.finish_test(&id_done, generation, res, cx);
            },
        );
    }

    fn restart_server(&mut self, id: String, cx: &mut Context<Self>) {
        if self.saving || self.is_server_busy(&id) {
            return;
        }
        if !self.servers.iter().any(|s| s.id == id && s.may_spawn()) {
            return;
        }
        let Some(mgr) = crate::window_hub::mcp_clients(cx) else {
            return;
        };
        let generation = {
            let entry = self.test_gen.entry(id.clone()).or_insert(0);
            *entry = entry.wrapping_add(1);
            *entry
        };
        self.restarting.insert(id.clone());
        self.test_status
            .insert(id.clone(), (true, "Stopping server...".into()));
        cx.notify();

        let id_bg = id.clone();
        let id_done = id;
        bg(
            cx,
            move || {
                mgr.restart(&id_bg);
            },
            move |this, (), cx| {
                this.finish_restart(&id_done, generation, cx);
            },
        );
    }

    fn finish_restart(&mut self, id: &str, generation: u64, cx: &mut Context<Self>) {
        if self.test_gen.get(id).copied() != Some(generation) {
            return;
        }
        self.restarting.remove(id);
        if !self.servers.iter().any(|s| s.id == id && s.may_spawn()) {
            self.test_status.remove(id);
            cx.notify();
            return;
        }
        self.test_status.insert(
            id.to_string(),
            (
                true,
                "Server stopped; it will start fresh on next use.".into(),
            ),
        );
        cx.notify();
    }

    fn finish_test(
        &mut self,
        id: &str,
        generation: u64,
        res: Result<Vec<String>, String>,
        cx: &mut Context<Self>,
    ) {
        if self.test_gen.get(id).copied() != Some(generation) {
            return;
        }
        self.testing.remove(id);
        if !self.servers.iter().any(|s| s.id == id && s.may_spawn()) {
            self.test_status.remove(id);
            cx.notify();
            return;
        }
        match res {
            Ok(names) => {
                let summary = if names.is_empty() {
                    "Connected (0 tools advertised)".into()
                } else {
                    format!("{} tool(s): {}", names.len(), names.join(", "))
                };
                self.test_status.insert(id.to_string(), (true, summary));
            }
            Err(err) => {
                self.test_status.insert(id.to_string(), (false, err));
            }
        }
        cx.notify();
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            cx.emit(AppRequest::CloseDialog);
            cx.stop_propagation();
        }
    }
}

impl Render for McpServersDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        self.name.update(cx, |f, _| f.set_palette(p));
        self.cwd.update(cx, |f, _| f.set_palette(p));
        self.env.update(cx, |f, _| f.set_palette(p));

        let mgr = crate::window_hub::mcp_clients(cx);
        let mut list = div().vbox().gap(px(6.0));
        if self.servers.is_empty() {
            list = list.child(message(
                "No MCP servers configured. Added servers remain disabled until confirmed.",
                p.text_dim,
            ));
        } else {
            for s in self.servers.iter() {
                let id_toggle = s.id.clone();
                let id_test = s.id.clone();
                let id_restart = s.id.clone();
                let id_del = s.id.clone();
                let running = mgr.as_ref().is_some_and(|m| m.is_running(&s.id));
                let cmd_line = if s.args.is_empty() {
                    s.command.clone()
                } else {
                    format!("{} {}", s.command, s.args.join(" "))
                };
                let state_text = match (s.confirmed, s.enabled) {
                    (false, _) => "Unconfirmed (disabled)",
                    (true, false) => "Confirmed (disabled)",
                    (true, true) if running => "Enabled · Running",
                    (true, true) => "Enabled · Stopped",
                };
                let mut actions = div()
                    .hbox()
                    .gap(px(6.0))
                    .child(button(
                        gpui::ElementId::Name(format!("mcp-toggle-{}", s.id).into()),
                        if !s.confirmed {
                            "Confirm & Enable"
                        } else if s.enabled {
                            "Disable"
                        } else {
                            "Enable"
                        },
                        if s.enabled {
                            ButtonKind::Secondary
                        } else {
                            ButtonKind::Primary
                        },
                        !self.saving,
                        &p,
                        cx.listener(move |this, _e, _w, cx| {
                            this.confirm_and_enable(id_toggle.clone(), cx)
                        }),
                    ))
                    .child({
                        let can_test = !self.saving && s.may_spawn() && !self.is_server_busy(&s.id);
                        Btn::secondary(
                            gpui::ElementId::Name(format!("mcp-test-{}", s.id).into()),
                            if self.testing.contains(&s.id) {
                                "Testing..."
                            } else {
                                "Test tools"
                            },
                            &p,
                        )
                        .enabled(can_test)
                        .on(cx.listener(move |this, _e, _w, cx| {
                            if can_test {
                                this.test_server(id_test.clone(), cx);
                            }
                        }))
                    });
                if s.may_spawn() && (running || self.restarting.contains(&s.id)) {
                    let is_restarting = self.restarting.contains(&s.id);
                    let can_restart = !self.saving && !self.is_server_busy(&s.id);
                    actions = actions.child(
                        Btn::secondary(
                            gpui::ElementId::Name(format!("mcp-restart-{}", s.id).into()),
                            if is_restarting {
                                "Restarting..."
                            } else {
                                "Restart"
                            },
                            &p,
                        )
                        .enabled(can_restart)
                        .on(cx.listener(move |this, _e, _w, cx| {
                            if can_restart {
                                this.restart_server(id_restart.clone(), cx);
                            }
                        })),
                    );
                }
                actions = actions.child(
                    Btn::danger(
                        gpui::ElementId::Name(format!("mcp-del-{}", s.id).into()),
                        "Remove",
                        &p,
                    )
                    .enabled(!self.saving)
                    .on(cx.listener(move |this, _e, _w, cx| this.remove_server(&id_del, cx))),
                );

                let mut card = div()
                    .vbox()
                    .gap(px(4.0))
                    .p(px(8.0))
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(hsla(p.border))
                    .bg(hsla(p.input_bg))
                    .child(
                        div()
                            .hbox_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(T_BODY))
                                    .text_color(hsla(p.text))
                                    .truncate()
                                    .child(display_text(&s.name, 60)),
                            )
                            .child(
                                div()
                                    .text_size(px(T_CAPTION))
                                    .text_color(hsla(if s.may_spawn() {
                                        p.accent_fg
                                    } else {
                                        p.text_dim
                                    }))
                                    .child(state_text),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.text_dim))
                            .truncate()
                            .child(display_text(&cmd_line, 120)),
                    );
                if s.cwd.is_some() || !s.env.is_empty() {
                    let mut meta_parts = Vec::new();
                    if let Some(cwd) = &s.cwd {
                        meta_parts.push(format!("Dir: {}", display_text(cwd, 60)));
                    }
                    if !s.env.is_empty() {
                        let keys: Vec<String> = s.env.keys().map(|k| display_text(k, 32)).collect();
                        meta_parts.push(format!("Env: {}", display_text(&keys.join(", "), 60)));
                    }
                    card = card.child(
                        div()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.text_dim))
                            .truncate()
                            .child(meta_parts.join(" · ")),
                    );
                }
                card = card.child(actions);
                if let Some((ok, status)) = self.test_status.get(&s.id) {
                    card = card.child(
                        div()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(if *ok { p.text_dim } else { p.danger }))
                            .child(display_text(status, 240)),
                    );
                }
                list = list.child(card);
            }
        }

        let mut body = scroll_container("mcp-modal-body", &self.scroll, &p)
            .debug_selector(|| "mcp-modal-body".to_string())
            .flex_1()
            .min_h_0()
            .w_full()
            .vbox()
            .gap(px(8.0))
            .child(list)
            .child(
                div()
                    .pt(px(6.0))
                    .border_t_1()
                    .border_color(hsla(p.border))
                    .vbox()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(T_SMALL))
                            .text_color(hsla(p.text_dim))
                            .child("Add stdio MCP server (starts disabled until confirmed)"),
                    )
                    .child(self.name.clone())
                    .child(
                        div()
                            .hbox_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(px(T_SMALL))
                                    .text_color(hsla(p.text_dim))
                                    .child(format!("Program: {}", command_summary(&self.command))),
                            )
                            .child(
                                Btn::secondary("mcp-browse", "Browse...", &p)
                                    .on(cx.listener(|this, _e, _w, cx| this.browse_command(cx))),
                            )
                            .child(
                                Btn::secondary("mcp-command-edit", "Edit...", &p)
                                    .on(cx.listener(|this, _e, w, cx| this.edit_command(w, cx))),
                            ),
                    )
                    .child(
                        div()
                            .hbox_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(px(T_SMALL))
                                    .text_color(hsla(p.text_dim))
                                    .child(format!(
                                        "Arguments: {}",
                                        crate::list_edit::summary(
                                            &self.args,
                                            crate::list_edit::ARGUMENTS,
                                            48
                                        )
                                    )),
                            )
                            .child(
                                Btn::secondary("mcp-args-edit", "Edit...", &p)
                                    .on(cx.listener(|this, _e, w, cx| this.edit_args(w, cx))),
                            ),
                    )
                    .child(self.cwd.clone())
                    .child(self.env.clone())
                    .child(
                        div().flex().justify_end().child(
                            Btn::secondary("mcp-add", "Add server", &p)
                                .enabled(!self.saving)
                                .on(cx.listener(|this, _e, _w, cx| this.add_server(cx))),
                        ),
                    ),
            );
        let stored = crate::app::settings(cx);
        let invalid = mcp_invalid_entries(&stored);
        if invalid.is_empty() {
            // The list as a whole cannot be read (or is fine): nothing to remove one by one.
            for problem in mcp_problems(&stored) {
                body = body.child(
                    div()
                        .text_size(px(T_SMALL))
                        .text_color(hsla(p.danger))
                        .child(crate::ui::display::message_text(&problem)),
                );
            }
        }
        for (i, entry) in invalid.into_iter().enumerate() {
            let raw = entry.raw.clone();
            body =
                body.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex_1()
                                .text_size(px(T_SMALL))
                                .text_color(hsla(p.danger))
                                .child(crate::ui::display::message_text(&format!(
                                    "Left out, not usable: {}",
                                    entry.why
                                ))),
                        )
                        .child(
                            Btn::danger(
                                gpui::ElementId::Name(format!("mcp-del-invalid-{i}").into()),
                                "Remove",
                                &p,
                            )
                            .enabled(!self.saving)
                            .on(cx.listener(
                                move |this, _e, _w, cx| this.remove_invalid(raw.clone(), cx),
                            )),
                        ),
                );
        }
        if let Some(err) = &self.error {
            body = body.child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.danger))
                    .child(crate::ui::display::message_text(err)),
            );
        }

        let footer = div()
            .debug_selector(|| "mcp-modal-footer".to_string())
            .flex()
            .gap(px(8.0))
            .child(
                Btn::primary("mcp-close", "Close", &p)
                    .on(cx.listener(|_t, _e, _w, cx| cx.emit(AppRequest::CloseDialog))),
            )
            .into_any_element();

        dialog_root("mcp-servers-dialog", &self.focus, cx.listener(Self::on_key)).child(
            modal_frame(
                &p,
                window,
                "MCP Servers",
                600.0,
                body.into_any_element(),
                Some(footer),
            )
            .debug_selector(|| "mcp-modal-frame".to_string()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The program window refuses what `McpServerConfig::validate` refuses.
    #[test]
    fn the_program_window_matches_the_servers_own_validation() {
        let cases = [
            "npx",
            "  npx  ",
            "",
            "   ",
            "a\nb",
            "tab\there",
            &"x".repeat(1024),
            &"x".repeat(1025),
            &"\u{e9}".repeat(512),
            &"\u{e9}".repeat(513),
        ];
        for c in cases {
            let cfg = McpServerConfig {
                id: "s".into(),
                name: "n".into(),
                command: c.trim().to_string(),
                args: Vec::new(),
                cwd: None,
                env: BTreeMap::new(),
                enabled: false,
                confirmed: false,
            };
            assert_eq!(
                command_problem(c).is_ok(),
                cfg.validate().is_ok(),
                "{:?}",
                c.chars().take(12).collect::<String>()
            );
        }
    }

    #[test]
    fn the_program_shows_on_one_line() {
        assert_eq!(command_summary(""), "none yet");
        assert_eq!(command_summary("npx"), "npx");
    }

    fn srv(id: &str, confirmed: bool, enabled: bool) -> McpServerConfig {
        McpServerConfig {
            id: id.into(),
            name: format!("Server {id}"),
            command: "nekoterm".into(),
            args: vec!["--mcp".into()],
            cwd: None,
            env: BTreeMap::new(),
            enabled,
            confirmed,
        }
    }

    #[test]
    fn mcp_edits_for_a_server_that_is_gone_or_changed_are_refused() {
        let mut s4 = srv("s4", false, false);
        s4.cwd = Some("/work/a".into());
        s4.env.insert("MODE".into(), "dev".into());
        let stored = vec![srv("s1", true, true), srv("s3", false, false), s4.clone()];
        for edit in [
            McpEdit::Remove { id: "s2".into() },
            McpEdit::SetEnabled {
                id: "s2".into(),
                enabled: false,
            },
            McpEdit::ConfirmAndEnable {
                id: "s2".into(),
                command: "nekoterm".into(),
                args: vec!["--mcp".into()],
                cwd: None,
                env: BTreeMap::new(),
            },
            // Not confirmed in the stored list: an on/off switch must not enable it.
            McpEdit::SetEnabled {
                id: "s3".into(),
                enabled: true,
            },
            // The stored command is not the one the person confirmed.
            McpEdit::ConfirmAndEnable {
                id: "s3".into(),
                command: "evil".into(),
                args: vec![],
                cwd: None,
                env: BTreeMap::new(),
            },
            // The stored cwd changed since confirmation was opened.
            McpEdit::ConfirmAndEnable {
                id: "s4".into(),
                command: "nekoterm".into(),
                args: vec!["--mcp".into()],
                cwd: Some("/work/b".into()),
                env: s4.env.clone(),
            },
            // The stored env changed since confirmation was opened.
            McpEdit::ConfirmAndEnable {
                id: "s4".into(),
                command: "nekoterm".into(),
                args: vec!["--mcp".into()],
                cwd: s4.cwd.clone(),
                env: BTreeMap::from([("MODE".into(), "prod".into())]),
            },
        ] {
            assert_eq!(
                apply_edit(&stored, &edit),
                Err(MCP_GONE.to_string()),
                "{edit:?}"
            );
        }
        // An edit to a server that is there touches only that server.
        assert_eq!(
            apply_edit(&stored, &McpEdit::Remove { id: "s3".into() }),
            Ok(vec![srv("s1", true, true), s4.clone()])
        );
        assert_eq!(
            apply_edit(
                &stored,
                &McpEdit::ConfirmAndEnable {
                    id: "s3".into(),
                    command: "nekoterm".into(),
                    args: vec!["--mcp".into()],
                    cwd: None,
                    env: BTreeMap::new(),
                }
            ),
            Ok(vec![
                srv("s1", true, true),
                srv("s3", true, true),
                s4.clone()
            ])
        );
        // Exact cwd + env match succeeds.
        let mut s4_enabled = s4.clone();
        s4_enabled.confirmed = true;
        s4_enabled.enabled = true;
        assert_eq!(
            apply_edit(
                &stored,
                &McpEdit::ConfirmAndEnable {
                    id: "s4".into(),
                    command: "nekoterm".into(),
                    args: vec!["--mcp".into()],
                    cwd: s4.cwd.clone(),
                    env: s4.env.clone(),
                }
            ),
            Ok(vec![
                srv("s1", true, true),
                srv("s3", false, false),
                s4_enabled
            ])
        );
    }

    #[test]
    fn parse_env_lines_validates_format_duplicates_and_secret_vars() {
        let ok = parse_env_lines("\n  FOO=bar=baz\r\n_NUM2=42\n   \n").unwrap();
        assert_eq!(ok.get("FOO").map(String::as_str), Some("bar=baz"));
        assert_eq!(ok.get("_NUM2").map(String::as_str), Some("42"));
        assert!(parse_env_lines("   \n\n").unwrap().is_empty());

        // Missing '='
        assert!(parse_env_lines("NO_EQUALS").is_err());
        // Duplicate key (exact and case-insensitive)
        assert!(parse_env_lines("A=1\nA=2").is_err());
        assert!(parse_env_lines("FOO=1\nfoo=2").is_err());
        assert!(parse_env_lines("Path=a\nPATH=b").is_err());
        // Secret env var refused case-insensitively
        assert!(parse_env_lines("NEKOTERM_AI_API_KEY=sk-1").is_err());
        assert!(parse_env_lines("nekoterm_ai_api_key=sk-1").is_err());
        // Bad key characters / control chars in value
        assert!(parse_env_lines("BAD-KEY=1").is_err());
        assert!(parse_env_lines("OK=val\x00ue").is_err());
    }

    #[test]
    fn load_servers_reads_legacy_json_without_cwd_or_env() {
        let mut s = nekoterm_store::AppSettings::default();
        s.extra.insert(
            MCP_SERVERS_KEY.into(),
            serde_json::Value::String(
                r#"[{"id":"legacy-1","name":"Legacy","command":"nekoterm","args":["--mcp"],"enabled":true,"confirmed":true}]"#
                    .into(),
            ),
        );
        let list = load_servers(&s);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "legacy-1");
        assert_eq!(list[0].cwd, None);
        assert!(list[0].env.is_empty());
        assert!(list[0].may_spawn());
    }

    #[test]
    fn mcp_add_stores_a_new_server_unconfirmed_and_off_and_names_a_duplicate_id() {
        // A config that arrives already confirmed and on is still stored unconfirmed and off.
        assert_eq!(
            apply_edit(&[], &McpEdit::Add(srv("s1", true, true))),
            Ok(vec![srv("s1", false, false)])
        );
        // A duplicate id has its own message, not "removed or changed elsewhere".
        let dup = apply_edit(
            &[srv("s1", false, false)],
            &McpEdit::Add(srv("s1", false, false)),
        );
        assert_eq!(dup, Err(MCP_DUPLICATE_ID.to_string()));
        assert_ne!(MCP_DUPLICATE_ID, MCP_GONE);
    }

    fn put_raw(store: &nekoterm_store::Store, raw: &str) {
        store
            .update_settings(|s| {
                s.extra.insert(MCP_SERVERS_KEY.into(), raw.into());
            })
            .unwrap();
    }

    fn raw_list() -> String {
        let good = serde_json::to_value(srv("s1", true, true)).unwrap();
        let mut bad = serde_json::to_value(srv("s2", true, true)).unwrap();
        bad["command"] = "".into();
        serde_json::Value::Array(vec![good, bad]).to_string()
    }

    #[test]
    fn one_invalid_entry_does_not_hide_the_valid_ones() {
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        put_raw(&store, &raw_list());
        let s = store.settings().unwrap();
        assert_eq!(load_servers(&s), vec![srv("s1", true, true)]);
        let problems = mcp_problems(&s);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("s2"), "{problems:?}");
    }

    #[test]
    fn kept_invalid_entries_count_against_the_server_limit() {
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        // 15 usable entries and one unusable: the list is full.
        let mut list: Vec<serde_json::Value> = (0..MAX_MCP_SERVERS - 1)
            .map(|i| serde_json::to_value(srv(&format!("v{i}"), false, false)).unwrap())
            .collect();
        let mut bad = serde_json::to_value(srv("bad", true, true)).unwrap();
        bad["command"] = "".into();
        list.push(bad);
        put_raw(&store, &serde_json::Value::Array(list).to_string());
        assert!(store_edit(&store, &McpEdit::Add(srv("extra", false, false))).is_err());
        // The stored list is still readable: nothing went over the limit.
        assert_eq!(
            load_servers(&store.settings().unwrap()).len(),
            MAX_MCP_SERVERS - 1
        );
    }

    #[test]
    fn an_unusable_entry_can_be_removed() {
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        put_raw(&store, &raw_list());
        let s = store.settings().unwrap();
        let raw = {
            let v: serde_json::Value = serde_json::from_str(raw_servers(&s)).unwrap();
            v[1].to_string()
        };
        store_edit(&store, &McpEdit::RemoveInvalid { raw: raw.clone() }).unwrap();
        let s = store.settings().unwrap();
        assert!(mcp_problems(&s).is_empty(), "{:?}", mcp_problems(&s));
        assert_eq!(load_servers(&s), vec![srv("s1", true, true)]);
        // Removing it twice is refused like any edit of something that is gone.
        assert_eq!(
            store_edit(&store, &McpEdit::RemoveInvalid { raw }),
            Err(MCP_GONE.to_string())
        );
    }

    #[test]
    fn a_save_keeps_the_invalid_entry_and_a_failed_parse_is_never_overwritten() {
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        put_raw(&store, &raw_list());
        store_edit(&store, &McpEdit::Add(srv("s3", false, false))).unwrap();
        let raw = store.settings().unwrap().extra[MCP_SERVERS_KEY]
            .as_str()
            .unwrap()
            .to_string();
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let ids: Vec<&str> = v
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_str().unwrap())
            .collect();
        assert!(
            ids.contains(&"s1") && ids.contains(&"s2") && ids.contains(&"s3"),
            "{ids:?}"
        );

        // A stored value that is not a list at all: refuse the edit, leave the text as it is.
        put_raw(&store, "{not json");
        assert!(store_edit(&store, &McpEdit::Add(srv("s4", false, false))).is_err());
        assert_eq!(
            store.settings().unwrap().extra[MCP_SERVERS_KEY].as_str(),
            Some("{not json")
        );
    }

    #[test]
    fn mcp_store_edit_keeps_changes_made_elsewhere_and_refuses_gone_ids() {
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        // This dialog opened when the list was s1, s2; another window then removed s2 and added s3.
        store_edit(&store, &McpEdit::Add(srv("s1", true, true))).unwrap();
        store_edit(&store, &McpEdit::Add(srv("s3", false, false))).unwrap();
        let read = || load_servers(&store.settings().unwrap());

        // Removing s1 keeps s3 (the old dialog wrote back its own snapshot: s2 again, s3 lost).
        let now = store_edit(&store, &McpEdit::Remove { id: "s1".into() }).unwrap();
        assert_eq!(now, vec![srv("s3", false, false)]);
        assert_eq!(read(), now);

        // Turning off s2, which is gone, is refused and writes nothing.
        assert_eq!(
            store_edit(
                &store,
                &McpEdit::SetEnabled {
                    id: "s2".into(),
                    enabled: false
                }
            ),
            Err(MCP_GONE.to_string())
        );
        assert_eq!(read(), vec![srv("s3", false, false)]);
    }

    #[test]
    fn next_server_ids_are_unique_across_rapid_calls() {
        let mut ids = std::collections::HashSet::new();
        for _ in 0..32 {
            assert!(ids.insert(next_server_id()));
        }
    }

    #[test]
    fn load_servers_rejects_corrupt_or_missing_and_parses_valid() {
        let empty = nekoterm_store::AppSettings::default();
        assert!(load_servers(&empty).is_empty());

        let mut bad = nekoterm_store::AppSettings::default();
        bad.extra
            .insert(MCP_SERVERS_KEY.into(), serde_json::json!("{not json"));
        assert!(load_servers(&bad).is_empty());

        let mut ok = nekoterm_store::AppSettings::default();
        ok.extra.insert(
            MCP_SERVERS_KEY.into(),
            serde_json::json!(
                serde_json::to_string(&vec![McpServerConfig {
                    id: "s1".into(),
                    name: "Local".into(),
                    command: "nekoterm".into(),
                    args: vec!["--mcp".into()],
                    cwd: None,
                    env: BTreeMap::new(),
                    enabled: false,
                    confirmed: false,
                }])
                .unwrap()
            ),
        );
        let list = load_servers(&ok);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "s1");
    }
}

#[cfg(all(test, not(windows)))]
mod layout_tests {
    use super::*;
    use crate::ui::modal::backdrop;
    use gpui::{TestAppContext, VisualTestContext, size};
    use std::sync::Arc;

    struct Host {
        dialog: Entity<McpServersDialog>,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .relative()
                .child(backdrop(self.dialog.clone(), 0))
        }
    }

    #[gpui::test]
    fn mcp_servers_dialog_fits_640x480_with_five_servers_without_clipping_footer(
        cx: &mut TestAppContext,
    ) {
        let servers: Vec<McpServerConfig> = (1..=5)
            .map(|i| McpServerConfig {
                id: format!("srv-{i}"),
                name: format!("Server {i}"),
                command: "nekoterm".into(),
                args: vec!["--mcp".into()],
                cwd: None,
                env: BTreeMap::new(),
                enabled: i % 2 == 0,
                confirmed: i % 2 == 0,
            })
            .collect();
        let mut settings = nekoterm_store::AppSettings::default();
        settings.extra.insert(
            MCP_SERVERS_KEY.into(),
            serde_json::Value::String(serde_json::to_string(&servers).unwrap()),
        );
        cx.update(|app| {
            app.set_global(crate::app::SettingsGlobal(Arc::new(settings)));
        });

        let (_host, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            let dialog = cx.new(|cx| McpServersDialog::new(window, cx));
            Host { dialog }
        });
        cx.simulate_resize(size(px(640.0), px(480.0)));
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        let frame = cx.debug_bounds("mcp-modal-frame").expect("frame laid out");
        let body = cx.debug_bounds("mcp-modal-body").expect("body laid out");
        let footer = cx
            .debug_bounds("mcp-modal-footer")
            .expect("footer laid out");

        assert!(
            frame.right() <= px(640.5) && frame.left() >= px(-0.5),
            "modal overflowed horizontally: {frame:?}"
        );
        assert!(
            frame.bottom() <= px(480.5) && frame.top() >= px(-0.5),
            "modal overflowed vertically: {frame:?}"
        );
        assert!(
            footer.bottom() <= frame.bottom() + px(0.5),
            "footer clipped below modal frame: footer={footer:?}, frame={frame:?}"
        );
        assert!(
            footer.size.height >= px(24.0),
            "footer squeezed: {footer:?}"
        );
        assert!(
            body.bottom() <= footer.top() + px(12.5),
            "body overlapped footer: body={body:?}, footer={footer:?}"
        );
    }

    #[gpui::test]
    fn persist_servers_guards_concurrent_mutations_and_rolls_back_on_error_or_none(
        cx: &mut TestAppContext,
    ) {
        let (dialog, cx): (_, &mut VisualTestContext) = cx.add_window_view(McpServersDialog::new);
        let initial = vec![McpServerConfig {
            id: "s1".into(),
            name: "Local".into(),
            command: "nekoterm".into(),
            args: vec!["--mcp".into()],
            cwd: None,
            env: BTreeMap::new(),
            enabled: true,
            confirmed: true,
        }];
        dialog.update(cx, |d, cx| {
            d.servers = initial.clone();
            d.saving = true;
            d.name.update(cx, |f, cx| f.set_text("Extra", cx));
            d.command = "echo".into();

            // Concurrent mutations and tool tests while saving == true must be ignored.
            d.add_server(cx);
            d.confirm_and_enable("s1".into(), cx);
            d.remove_server("s1", cx);
            d.test_server("s1".into(), cx);
            assert_eq!(d.servers, initial);
            assert!(!d.testing.contains("s1"));
            assert!(!d.test_status.contains_key("s1"));

            // Simulate Err persist: rolls back and sets error.
            let optimistic = vec![];
            d.servers = optimistic;
            d.finish_persist(
                initial.clone(),
                Some((Err("vault locked".into()), None)),
                cx,
            );
            assert!(!d.saving);
            assert_eq!(d.servers, initial);
            assert_eq!(d.error.as_deref(), Some("vault locked"));

            // Simulate None (no store service): rolls back silently.
            d.saving = true;
            d.error = None;
            d.servers = vec![];
            d.finish_persist(initial.clone(), None, cx);
            assert!(!d.saving);
            assert_eq!(d.servers, initial);
            assert!(d.error.is_none());
        });
    }

    #[gpui::test]
    fn dialog_follows_the_stored_list_and_refuses_edits_to_gone_servers(cx: &mut TestAppContext) {
        let list = |ids: &[&str]| -> nekoterm_store::AppSettings {
            let servers: Vec<McpServerConfig> = ids
                .iter()
                .map(|id| McpServerConfig {
                    id: (*id).into(),
                    name: format!("Server {id}"),
                    command: "nekoterm".into(),
                    args: vec!["--mcp".into()],
                    cwd: None,
                    env: BTreeMap::new(),
                    enabled: true,
                    confirmed: true,
                })
                .collect();
            let mut s = nekoterm_store::AppSettings::default();
            s.extra.insert(
                MCP_SERVERS_KEY.into(),
                serde_json::Value::String(serde_json::to_string(&servers).unwrap()),
            );
            s
        };
        cx.update(|app| app.set_global(crate::app::SettingsGlobal(Arc::new(list(&["s1"])))));
        let (dialog, cx): (_, &mut VisualTestContext) = cx.add_window_view(McpServersDialog::new);
        // Another window removed s1 and added s2: the open dialog shows that.
        cx.update(|_, app| app.set_global(crate::app::SettingsGlobal(Arc::new(list(&["s2"])))));
        cx.run_until_parked();
        dialog.update(cx, |d, cx| {
            assert_eq!(
                d.servers.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
                ["s2"]
            );
            // A click that still names s1 changes nothing and says why.
            d.confirm_and_enable("s1".into(), cx);
            d.remove_server("s1", cx);
            assert_eq!(d.error.as_deref(), Some(MCP_GONE));
            assert!(!d.saving);
            assert_eq!(d.servers.len(), 1);
        });
    }

    #[gpui::test]
    fn a_settings_change_during_a_write_is_read_from_the_store_after_it(cx: &mut TestAppContext) {
        let cfg = |id: &str| McpServerConfig {
            id: id.into(),
            name: format!("Server {id}"),
            command: "nekoterm".into(),
            args: vec!["--mcp".into()],
            cwd: None,
            env: BTreeMap::new(),
            enabled: false,
            confirmed: false,
        };
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        store_edit(&store, &McpEdit::Add(cfg("s1"))).unwrap();
        store_edit(&store, &McpEdit::Add(cfg("s2"))).unwrap();
        let svc = crate::app::Services::new(store);
        let settings = svc.store().settings().unwrap();
        cx.update(|app| {
            app.set_global(svc.clone());
            app.set_global(crate::app::SettingsGlobal(Arc::new(settings)));
        });
        let (dialog, cx): (_, &mut VisualTestContext) = cx.add_window_view(McpServersDialog::new);

        // This dialog's write is in flight; another window removes s2 meanwhile.
        dialog.update(cx, |d, _| d.saving = true);
        store_edit(svc.store(), &McpEdit::Remove { id: "s2".into() }).unwrap();
        let after = svc.store().settings().unwrap();
        cx.update(|_, app| app.set_global(crate::app::SettingsGlobal(Arc::new(after))));
        cx.run_until_parked();

        // Our write returns the list as it stood at our write (s2 still there).
        dialog.update(cx, |d, cx| {
            let prev = d.servers.clone();
            d.finish_persist(prev, Some((Ok(vec![cfg("s1"), cfg("s2")]), None)), cx);
        });
        cx.run_until_parked();
        dialog.update(cx, |d, _| {
            assert_eq!(
                d.servers.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
                ["s1"],
                "the change skipped while saving must be read back"
            );
        });
    }

    #[gpui::test]
    fn test_server_ignores_stale_generations_and_removed_or_disabled_servers(
        cx: &mut TestAppContext,
    ) {
        let (dialog, cx): (_, &mut VisualTestContext) = cx.add_window_view(McpServersDialog::new);
        let srv = McpServerConfig {
            id: "s1".into(),
            name: "Local".into(),
            command: "nekoterm".into(),
            args: vec!["--mcp".into()],
            cwd: None,
            env: BTreeMap::new(),
            enabled: true,
            confirmed: true,
        };
        dialog.update(cx, |d, cx| {
            d.servers = vec![srv.clone()];
            d.testing.insert("s1".into());
            d.test_gen.insert("s1".into(), 2);

            // While testing, a second test_server call is ignored without bumping generation.
            d.test_server("s1".into(), cx);
            assert_eq!(d.test_gen.get("s1").copied(), Some(2));

            // Stale generation completion is ignored.
            d.finish_test("s1", 1, Ok(vec!["stale_tool".into()]), cx);
            assert!(d.testing.contains("s1"));
            assert!(!d.test_status.contains_key("s1"));

            // Matching generation updates test_status and clears testing.
            d.finish_test("s1", 2, Ok(vec!["real_tool".into()]), cx);
            assert!(!d.testing.contains("s1"));
            assert_eq!(
                d.test_status.get("s1"),
                Some(&(true, "1 tool(s): real_tool".to_string()))
            );

            // Disabled server ignores late completion and clears status.
            d.servers[0].enabled = false;
            d.testing.insert("s1".into());
            d.test_gen.insert("s1".into(), 3);
            d.finish_test("s1", 3, Ok(vec!["ghost".into()]), cx);
            assert!(!d.testing.contains("s1"));
            assert!(!d.test_status.contains_key("s1"));

            // Removed server ignores late completion and does not resurrect status.
            d.servers.clear();
            d.testing.insert("s1".into());
            d.test_gen.insert("s1".into(), 4);
            d.finish_test("s1", 4, Err("late err".into()), cx);
            assert!(!d.testing.contains("s1"));
            assert!(!d.test_status.contains_key("s1"));
        });
    }

    #[gpui::test]
    fn restart_server_guards_concurrent_test_double_restart_and_stale_generations(
        cx: &mut TestAppContext,
    ) {
        cx.update(|app| {
            crate::window_hub::ensure_runtime(app);
        });
        let (dialog, cx): (_, &mut VisualTestContext) = cx.add_window_view(McpServersDialog::new);
        let srv = McpServerConfig {
            id: "s1".into(),
            name: "Local".into(),
            command: "nekoterm".into(),
            args: vec!["--mcp".into()],
            cwd: None,
            env: BTreeMap::new(),
            enabled: true,
            confirmed: true,
        };
        dialog.update(cx, |d, cx| {
            d.servers = vec![srv.clone()];
            d.restarting.insert("s1".into());
            d.test_gen.insert("s1".into(), 5);

            // While restarting, both test_server and a second restart_server are refused.
            d.test_server("s1".into(), cx);
            d.restart_server("s1".into(), cx);
            assert!(!d.testing.contains("s1"));
            assert_eq!(d.test_gen.get("s1").copied(), Some(5));

            // Stale restart completion is ignored.
            d.finish_restart("s1", 4, cx);
            assert!(d.restarting.contains("s1"));
            assert!(!d.test_status.contains_key("s1"));

            // Matching generation completes cleanly.
            d.finish_restart("s1", 5, cx);
            assert!(!d.restarting.contains("s1"));
            assert!(
                d.test_status
                    .get("s1")
                    .is_some_and(|(ok, msg)| *ok && msg.contains("start fresh"))
            );

            // Disabled server clears status on late restart completion and cannot start a restart.
            d.servers[0].enabled = false;
            d.restart_server("s1".into(), cx);
            assert!(!d.restarting.contains("s1"));
            d.restarting.insert("s1".into());
            d.test_gen.insert("s1".into(), 6);
            d.finish_restart("s1", 6, cx);
            assert!(!d.restarting.contains("s1"));
            assert!(!d.test_status.contains_key("s1"));
        });
    }
}
