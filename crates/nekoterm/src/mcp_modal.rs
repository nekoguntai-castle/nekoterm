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
    IntoElement, ParentElement, Render, ScrollHandle, Styled, Subscription, Window, div, px,
};
use nekoterm_core::mcp::{
    MAX_MCP_ENV_ENTRIES, MAX_MCP_SERVERS, MCP_INITIALIZE_TIMEOUT, McpAuthSource, McpClient,
    McpExecutionKey, McpHttpClient, McpServerConfig, McpTransportKind, ParsedMcpServers,
    is_blocked_mcp_env_key, parse_mcp_servers_lenient, validate_mcp_cwd, validate_mcp_env_entry,
    validate_mcp_env_var_name, validate_mcp_http_url,
};

use crate::app::{AppRequest, ConfirmSpec, DialogKind, bg, with_store};
use crate::binding_trust::DetailLine;
use crate::dialogs::dialog_root_close;
use crate::ui::display::display_text;
use crate::ui::flex::LayoutExt;
use crate::ui::modal::{dialog_footer, modal_frame};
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
    /// Update an existing server by id. Any change to its execution fingerprint resets
    /// `confirmed = false` and `enabled = false` so the user must re-confirm before running it.
    Update(McpServerConfig),
    /// Turn a confirmed server on or off.
    SetEnabled {
        id: String,
        enabled: bool,
    },
    /// Toggle one named tool's disabled state on a configured server against the live store
    /// (does not change execution key or confirmation state).
    ToggleToolDisabled {
        id: String,
        tool_name: String,
    },
    /// The person confirmed this exact execution config for the server: mark it confirmed and on.
    ConfirmAndEnable {
        id: String,
        exec_key: McpExecutionKey,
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
        McpEdit::Update(cfg) => {
            let s = next.iter_mut().find(|s| s.id == cfg.id).ok_or_else(gone)?;
            let keep_confirmation = s.execution_fingerprint() == cfg.execution_fingerprint();
            let confirmed = if keep_confirmation {
                s.confirmed
            } else {
                false
            };
            let enabled = if keep_confirmation { s.enabled } else { false };
            *s = McpServerConfig {
                enabled,
                confirmed,
                ..cfg.clone()
            };
        }
        McpEdit::SetEnabled { id, enabled } => {
            let s = next.iter_mut().find(|s| s.id == *id).ok_or_else(gone)?;
            // Only a confirmed server is switched without the confirm question.
            if !s.confirmed {
                return Err(gone());
            }
            s.enabled = *enabled;
        }
        McpEdit::ToggleToolDisabled { id, tool_name } => {
            let s = next.iter_mut().find(|s| s.id == *id).ok_or_else(gone)?;
            if s.disabled_tools.contains(tool_name) {
                s.disabled_tools.remove(tool_name);
            } else {
                s.disabled_tools.insert(tool_name.clone());
                if let Err(why) = s.validate() {
                    s.disabled_tools.remove(tool_name);
                    return Err(why);
                }
            }
        }
        McpEdit::ConfirmAndEnable { id, exec_key } => {
            let s = next.iter_mut().find(|s| s.id == *id).ok_or_else(gone)?;
            // What is stored must match the exact execution config the person was shown.
            if s.execution_fingerprint() != *exec_key {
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

/// What a write hands back: the edit's result, optional unlock prompt reason, optional non-blocking
/// vault-token cleanup warning, optional server id whose pooled session should be evicted on
/// success (e.g. after rotating a vault Bearer token), and the list read after it (shown on a
/// refusal).
struct PersistResult {
    result: Result<Vec<McpServerConfig>, String>,
    saved: Option<Vec<McpServerConfig>>,
    needs_unlock: Option<String>,
    clear_form_on_ok: bool,
    token_warning: Option<String>,
    evict_server_on_ok: Option<String>,
}

enum TokenAction {
    None,
    Save {
        server_id: String,
        token: nekoterm_store::SecretString,
    },
    Delete {
        server_id: String,
    },
}

fn validate_bearer_token_input(raw: &str) -> Result<String, &'static str> {
    let trimmed = raw.trim();
    if trimmed.chars().any(char::is_control) {
        return Err("Bearer token cannot contain control characters.");
    }
    Ok(trimmed.to_string())
}

fn read_mcp_token_with_retry(
    svc: &crate::app::Services,
    server_id: &str,
) -> Result<Option<nekoterm_store::SecretString>, nekoterm_store::Error> {
    let read_once = || {
        let secrets = svc.secret_store()?;
        let key = svc.store().mcp_server_token_key(server_id)?;
        secrets.get(&key)
    };
    match read_once() {
        Err(nekoterm_store::Error::BackendChanged) => {
            svc.forget_secret_store();
            read_once()
        }
        r => r,
    }
}

fn save_mcp_token_with_retry(
    svc: &crate::app::Services,
    server_id: &str,
    token: &nekoterm_store::SecretString,
) -> Result<(), nekoterm_store::Error> {
    let save_once = || {
        let secrets = svc.secret_store()?;
        svc.store()
            .save_mcp_server_token(&*secrets, server_id, token)
    };
    match save_once() {
        Err(nekoterm_store::Error::BackendChanged) => {
            svc.forget_secret_store();
            save_once()
        }
        r => r,
    }
}

fn delete_mcp_token_with_retry(
    svc: &crate::app::Services,
    server_id: &str,
) -> Result<bool, nekoterm_store::Error> {
    let del_once = || {
        let secrets = svc.secret_store()?;
        svc.store().delete_mcp_server_token(&*secrets, server_id)
    };
    match del_once() {
        Err(nekoterm_store::Error::BackendChanged) => {
            svc.forget_secret_store();
            del_once()
        }
        r => r,
    }
}

fn persist_edit_with_token_blocking(
    svc: &crate::app::Services,
    edit: &McpEdit,
    token_action: &TokenAction,
    clear_form_on_ok: bool,
) -> PersistResult {
    let mut rollback: Option<(String, Option<nekoterm_store::SecretString>)> = None;
    let mut evict_on_ok: Option<String> = None;
    if let TokenAction::Save { server_id, token } = token_action {
        let prior = match read_mcp_token_with_retry(svc, server_id) {
            Ok(p) => p,
            Err(e) => {
                let saved = svc.store().settings().ok().map(|s| load_servers(&s));
                let needs_unlock = is_vault_unlock_error(&e)
                    .then(|| "Unlock to save the MCP server auth token.".to_string());
                let msg = if needs_unlock.is_some() {
                    crate::app::describe_store_error(&e)
                } else {
                    crate::app::describe_store_error_for(svc, &e)
                };
                return PersistResult {
                    result: Err(msg),
                    saved,
                    needs_unlock,
                    clear_form_on_ok,
                    token_warning: None,
                    evict_server_on_ok: None,
                };
            }
        };
        if let Err(e) = save_mcp_token_with_retry(svc, server_id, token) {
            let saved = svc.store().settings().ok().map(|s| load_servers(&s));
            let needs_unlock = is_vault_unlock_error(&e)
                .then(|| "Unlock to save the MCP server auth token.".to_string());
            let msg = if needs_unlock.is_some() {
                crate::app::describe_store_error(&e)
            } else {
                crate::app::describe_store_error_for(svc, &e)
            };
            return PersistResult {
                result: Err(msg),
                saved,
                needs_unlock,
                clear_form_on_ok,
                token_warning: None,
                evict_server_on_ok: None,
            };
        }
        rollback = Some((server_id.clone(), prior));
        evict_on_ok = Some(server_id.clone());
    }

    let res = store_edit(svc.store(), edit);
    let mut token_warning = None;
    if res.is_ok() {
        if let TokenAction::Delete { server_id } = token_action
            && let Err(e) = delete_mcp_token_with_retry(svc, server_id)
        {
            let why = if is_vault_unlock_error(&e) {
                crate::app::describe_store_error(&e)
            } else {
                crate::app::describe_store_error_for(svc, &e)
            };
            token_warning = Some(format!(
                "Saved Bearer token could not be removed from the vault: {why}"
            ));
        }
    } else {
        evict_on_ok = None;
        if let Some((server_id, prior)) = rollback {
            match prior {
                Some(old_token) => {
                    let _ = save_mcp_token_with_retry(svc, &server_id, &old_token);
                }
                None => {
                    let _ = delete_mcp_token_with_retry(svc, &server_id);
                }
            }
        }
    }
    let saved = svc.store().settings().ok().map(|s| load_servers(&s));
    PersistResult {
        result: res,
        saved,
        needs_unlock: None,
        clear_form_on_ok,
        token_warning,
        evict_server_on_ok: evict_on_ok,
    }
}

fn is_vault_unlock_error(e: &nekoterm_store::Error) -> bool {
    matches!(
        e,
        nekoterm_store::Error::VaultLocked
            | nekoterm_store::Error::VaultNotInitialised
            | nekoterm_store::Error::VaultChanged
    )
}

/// Build the confirmation dialog message and detail rows for enabling `cfg`.
///
/// For Streamable HTTP servers, shows the transport, exact normalized endpoint URL, and auth mode
/// (never any token value).
pub(crate) fn build_confirm_spec_details(cfg: &McpServerConfig) -> (String, Vec<DetailLine>) {
    match &cfg.transport {
        McpTransportKind::Stdio => {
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
            (
                "Enabling this MCP server allows NekoTerm to start the local command below and communicate over stdio when you request tools.".into(),
                details,
            )
        }
        McpTransportKind::StreamableHttp { url, auth_source } => {
            let norm_url = validate_mcp_http_url(url)
                .map(|v| v.url)
                .unwrap_or_else(|_| url.trim().to_string());
            let auth_desc = match auth_source {
                McpAuthSource::None => "None".to_string(),
                McpAuthSource::Vault => "Vault token".to_string(),
                McpAuthSource::Env { var } => format!("Env var: {}", display_text(var, 128)),
            };
            let details = vec![
                DetailLine {
                    label: "Server".into(),
                    text: display_text(&cfg.name, 80),
                    danger: false,
                },
                DetailLine {
                    label: "Transport".into(),
                    text: "Streamable HTTP".into(),
                    danger: false,
                },
                DetailLine {
                    label: "Endpoint URL".into(),
                    text: display_text(&norm_url, 240),
                    danger: true,
                },
                DetailLine {
                    label: "Auth".into(),
                    text: auth_desc,
                    danger: false,
                },
            ];
            (
                "Enabling this MCP server allows NekoTerm to send JSON-RPC requests over HTTP to the remote endpoint below when you request tools.".into(),
                details,
            )
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FormTransport {
    Stdio,
    StreamableHttp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FormHttpAuth {
    None,
    Vault,
    Env,
}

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

/// Return the tracked server IDs whose test/restart state must be invalidated when `old` is
/// replaced by `next`: any tracked ID missing from `next`, not allowed to spawn (`!may_spawn()`),
/// or whose execution fingerprint changed relative to `old`.
fn invalidated_server_ids_on_reconcile<'a>(
    old: &[McpServerConfig],
    next: &[McpServerConfig],
    tracked_ids: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for id in tracked_ids {
        if !seen.insert(id) {
            continue;
        }
        let invalidate = match next.iter().find(|s| s.id == id) {
            None => true,
            Some(new_cfg) if !new_cfg.may_spawn() => true,
            Some(new_cfg) => old.iter().find(|s| s.id == id).is_none_or(|old_cfg| {
                old_cfg.execution_fingerprint() != new_cfg.execution_fingerprint()
            }),
        };
        if invalidate {
            out.push(id.to_string());
        }
    }
    out
}

pub struct McpServersDialog {
    servers: Vec<McpServerConfig>,
    /// When `Some(id)`, the form edits that existing server instead of adding a new one.
    editing_id: Option<String>,
    form_transport: FormTransport,
    name: Entity<TextField>,
    /// The program of the stdio server being added or edited.
    command: String,
    args: Vec<String>,
    cwd: Entity<TextField>,
    env: Entity<TextField>,
    /// Streamable HTTP endpoint URL field.
    http_url: Entity<TextField>,
    http_auth: FormHttpAuth,
    /// Password-masked Bearer token input (never pre-filled from the vault).
    http_token: Entity<TextField>,
    /// Environment variable name when `http_auth == FormHttpAuth::Env`.
    http_env_var: Entity<TextField>,
    token_notice: Option<String>,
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
        let http_url = cx.new(|cx| {
            TextField::new("mcp-http-url", cx)
                .placeholder("Endpoint URL (https://... or http://localhost:...)")
        });
        let http_token = cx.new(|cx| {
            TextField::new("mcp-http-token", cx)
                .masked()
                .placeholder("Bearer token (saved in Vault / Keychain)")
        });
        let http_env_var = cx.new(|cx| {
            TextField::new("mcp-http-env-var", cx).placeholder("Env var name (e.g. MCP_API_TOKEN)")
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
        subs.push(cx.subscribe_in(
            &http_url,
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
        subs.push(cx.subscribe_in(
            &http_token,
            window,
            |this, _f, ev: &FieldEvent, _w, cx| match ev {
                FieldEvent::Changed => {
                    this.error = None;
                    this.token_notice = None;
                    cx.notify();
                }
                FieldEvent::Submit => this.add_server(cx),
                FieldEvent::Cancel => cx.emit(AppRequest::CloseDialog),
            },
        ));
        subs.push(cx.subscribe_in(
            &http_env_var,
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
        subs.push(cx.observe_global::<crate::app::SettingsGlobal>(|this, cx| {
            this.resync_from_settings(cx)
        }));

        let focus_first = name.read(cx).focus_handle(cx);
        window.focus(&focus_first);

        Self {
            servers,
            editing_id: None,
            form_transport: FormTransport::Stdio,
            name,
            command: String::new(),
            args: Vec::new(),
            cwd,
            env,
            http_url,
            http_auth: FormHttpAuth::None,
            http_token,
            http_env_var,
            token_notice: None,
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

    fn reset_form(&mut self, cx: &mut Context<Self>) {
        self.editing_id = None;
        self.form_transport = FormTransport::Stdio;
        self.http_auth = FormHttpAuth::None;
        self.name.update(cx, |f, cx| f.clear(cx));
        self.cwd.update(cx, |f, cx| f.clear(cx));
        self.env.update(cx, |f, cx| f.clear(cx));
        self.http_url.update(cx, |f, cx| f.clear(cx));
        self.http_token.update(cx, |f, cx| f.clear(cx));
        self.http_env_var.update(cx, |f, cx| f.clear(cx));
        self.command.clear();
        self.args.clear();
        self.token_notice = None;
    }

    fn begin_edit_server(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let Some(s) = self.servers.iter().find(|s| s.id == id).cloned() else {
            return;
        };
        self.editing_id = Some(s.id.clone());
        self.error = None;
        self.token_notice = None;
        self.name.update(cx, |f, cx| f.set_text(&s.name, cx));
        self.http_token.update(cx, |f, cx| f.clear(cx));
        match &s.transport {
            McpTransportKind::Stdio => {
                self.form_transport = FormTransport::Stdio;
                self.command = s.command.clone();
                self.args = s.args.clone();
                let cwd_text = s.cwd.as_deref().unwrap_or("");
                self.cwd.update(cx, |f, cx| f.set_text(cwd_text, cx));
                let env_text = s
                    .env
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                self.env.update(cx, |f, cx| f.set_text(&env_text, cx));
                self.http_url.update(cx, |f, cx| f.clear(cx));
                self.http_auth = FormHttpAuth::None;
                self.http_env_var.update(cx, |f, cx| f.clear(cx));
            }
            McpTransportKind::StreamableHttp { url, auth_source } => {
                self.form_transport = FormTransport::StreamableHttp;
                self.command.clear();
                self.args.clear();
                self.cwd.update(cx, |f, cx| f.clear(cx));
                self.env.update(cx, |f, cx| f.clear(cx));
                self.http_url.update(cx, |f, cx| f.set_text(url, cx));
                match auth_source {
                    McpAuthSource::None => {
                        self.http_auth = FormHttpAuth::None;
                        self.http_env_var.update(cx, |f, cx| f.clear(cx));
                    }
                    McpAuthSource::Vault => {
                        self.http_auth = FormHttpAuth::Vault;
                        self.http_env_var.update(cx, |f, cx| f.clear(cx));
                    }
                    McpAuthSource::Env { var } => {
                        self.http_auth = FormHttpAuth::Env;
                        self.http_env_var.update(cx, |f, cx| f.set_text(var, cx));
                    }
                }
            }
        }
        cx.notify();
    }

    fn clear_editing_vault_token(&mut self, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let Some(server_id) = self.editing_id.clone() else {
            return;
        };
        let server_id_for_evict = server_id.clone();
        self.saving = true;
        self.error = None;
        self.token_notice = None;
        cx.notify();
        with_store(
            cx,
            move |svc| -> Result<bool, (bool, String)> {
                delete_mcp_token_with_retry(svc, &server_id).map_err(|e| {
                    if is_vault_unlock_error(&e) {
                        (true, crate::app::describe_store_error(&e))
                    } else {
                        (false, crate::app::describe_store_error_for(svc, &e))
                    }
                })
            },
            move |this, res, cx| {
                this.saving = false;
                match res {
                    Some(Ok(true)) => {
                        this.token_notice = Some("Saved Bearer token removed from vault.".into());
                        crate::window_hub::stop_mcp_server_bg(server_id_for_evict.clone(), cx);
                    }
                    Some(Ok(false)) => {
                        this.token_notice =
                            Some("No saved Bearer token was stored for this server.".into());
                        crate::window_hub::stop_mcp_server_bg(server_id_for_evict.clone(), cx);
                    }
                    Some(Err((true, why))) => {
                        this.error = Some(why);
                        cx.emit(AppRequest::Open(DialogKind::Unlock {
                            reason: "Unlock to remove the saved MCP server token.".into(),
                        }));
                    }
                    Some(Err((false, why))) => {
                        this.error = Some(why);
                    }
                    None => {}
                }
                let resync = std::mem::take(&mut this.resync_skipped);
                cx.notify();
                if resync {
                    this.reread_store(cx);
                }
            },
        );
    }

    /// Show `edit` at once, then write it to the stored list ([`store_edit`]); the list shown
    /// afterwards is the one stored. An edit the shown list already refuses is not sent.
    fn persist_edit(&mut self, edit: McpEdit, cx: &mut Context<Self>) {
        self.persist_edit_with_token(edit, TokenAction::None, false, cx);
    }

    fn persist_edit_with_token(
        &mut self,
        edit: McpEdit,
        token_action: TokenAction,
        clear_form_on_ok: bool,
        cx: &mut Context<Self>,
    ) {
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
        self.token_notice = None;
        cx.notify();
        with_store(
            cx,
            move |svc| {
                persist_edit_with_token_blocking(svc, &edit, &token_action, clear_form_on_ok)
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
        let persisted_ok = res.as_ref().is_some_and(|r| r.result.is_ok());
        match res {
            Some(PersistResult {
                result: Ok(stored),
                clear_form_on_ok,
                token_warning,
                evict_server_on_ok,
                ..
            }) => {
                self.reconcile_server_list(stored, cx);
                if clear_form_on_ok {
                    self.reset_form(cx);
                }
                if let Some(warn) = token_warning {
                    self.token_notice = Some(warn);
                }
                if let Some(id) = evict_server_on_ok {
                    crate::window_hub::stop_mcp_server_bg(id, cx);
                }
            }
            Some(PersistResult {
                result: Err(why),
                saved,
                needs_unlock,
                ..
            }) => {
                self.reconcile_server_list(saved.unwrap_or(prev), cx);
                self.error = Some(why);
                if let Some(reason) = needs_unlock {
                    cx.emit(AppRequest::Open(DialogKind::Unlock { reason }));
                }
            }
            None => {
                self.reconcile_server_list(prev, cx);
            }
        }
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
                        this.reconcile_server_list(stored, cx);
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
            self.reconcile_server_list(stored, cx);
            cx.notify();
        }
    }

    fn reconcile_server_list(&mut self, next: Vec<McpServerConfig>, cx: &mut Context<Self>) {
        let stale = invalidated_server_ids_on_reconcile(
            &self.servers,
            &next,
            self.test_status
                .keys()
                .chain(self.testing.iter())
                .chain(self.restarting.iter())
                .map(String::as_str),
        );
        self.servers = next;
        for id in stale {
            self.invalidate_test(&id);
        }
        if let Some(editing) = self.editing_id.as_deref()
            && !self.servers.iter().any(|s| s.id == editing)
        {
            self.reset_form(cx);
        }
    }

    fn add_server(&mut self, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let editing_existing = self
            .editing_id
            .as_deref()
            .and_then(|id| self.servers.iter().find(|s| s.id == id).cloned());
        if self.editing_id.is_some() && editing_existing.is_none() {
            self.editing_id = None;
            self.error = Some(MCP_GONE.to_string());
            cx.notify();
            return;
        }
        if editing_existing.is_none() && self.servers.len() >= MAX_MCP_SERVERS {
            self.error = Some(format!(
                "At most {MAX_MCP_SERVERS} MCP servers may be configured."
            ));
            cx.notify();
            return;
        }

        let name = self.name.read(cx).text().trim().to_string();
        let server_id = editing_existing
            .as_ref()
            .map(|s| s.id.clone())
            .unwrap_or_else(next_server_id);

        let (cfg, token_action) = match self.form_transport {
            FormTransport::Stdio => {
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
                let disabled_tools = editing_existing
                    .as_ref()
                    .map(|s| s.disabled_tools.clone())
                    .unwrap_or_default();
                let cfg = McpServerConfig {
                    id: server_id.clone(),
                    name,
                    transport: McpTransportKind::Stdio,
                    command,
                    args,
                    cwd,
                    env,
                    enabled: false,
                    confirmed: false,
                    disabled_tools,
                };
                let action = if editing_existing
                    .as_ref()
                    .is_some_and(|s| s.uses_vault_auth())
                {
                    TokenAction::Delete { server_id }
                } else {
                    TokenAction::None
                };
                (cfg, action)
            }
            FormTransport::StreamableHttp => {
                let raw_url = self.http_url.read(cx).text().trim().to_string();
                let validated_url = match validate_mcp_http_url(&raw_url) {
                    Ok(v) => v.url,
                    Err(why) => {
                        self.error = Some(why);
                        cx.notify();
                        return;
                    }
                };
                let (auth_source, token_action) = match self.http_auth {
                    FormHttpAuth::None => {
                        let action = if editing_existing
                            .as_ref()
                            .is_some_and(|s| s.uses_vault_auth())
                        {
                            TokenAction::Delete {
                                server_id: server_id.clone(),
                            }
                        } else {
                            TokenAction::None
                        };
                        (McpAuthSource::None, action)
                    }
                    FormHttpAuth::Env => {
                        let var = self.http_env_var.read(cx).text().trim().to_string();
                        if let Err(why) = validate_mcp_env_var_name(&var) {
                            self.error = Some(why);
                            cx.notify();
                            return;
                        }
                        let action = if editing_existing
                            .as_ref()
                            .is_some_and(|s| s.uses_vault_auth())
                        {
                            TokenAction::Delete {
                                server_id: server_id.clone(),
                            }
                        } else {
                            TokenAction::None
                        };
                        (McpAuthSource::Env { var }, action)
                    }
                    FormHttpAuth::Vault => {
                        let raw_tok =
                            match validate_bearer_token_input(self.http_token.read(cx).text()) {
                                Ok(t) => t,
                                Err(why) => {
                                    self.error = Some(why.into());
                                    cx.notify();
                                    return;
                                }
                            };
                        let was_vault = editing_existing
                            .as_ref()
                            .is_some_and(|s| s.uses_vault_auth());
                        if raw_tok.is_empty() && !was_vault {
                            self.error = Some(
                                "Enter a Bearer token to save in the vault, or choose another auth mode."
                                    .into(),
                            );
                            cx.notify();
                            return;
                        }
                        let action = if raw_tok.is_empty() {
                            TokenAction::None
                        } else {
                            TokenAction::Save {
                                server_id: server_id.clone(),
                                token: nekoterm_store::SecretString::new(raw_tok),
                            }
                        };
                        (McpAuthSource::Vault, action)
                    }
                };
                let disabled_tools = editing_existing
                    .as_ref()
                    .map(|s| s.disabled_tools.clone())
                    .unwrap_or_default();
                let cfg = McpServerConfig {
                    id: server_id,
                    name,
                    transport: McpTransportKind::StreamableHttp {
                        url: validated_url,
                        auth_source,
                    },
                    command: String::new(),
                    args: Vec::new(),
                    cwd: None,
                    env: BTreeMap::new(),
                    enabled: false,
                    confirmed: false,
                    disabled_tools,
                };
                (cfg, token_action)
            }
        };

        if let Err(why) = cfg.validate() {
            self.error = Some(why);
            cx.notify();
            return;
        }

        let edit = if editing_existing.is_some() {
            self.invalidate_test(&cfg.id);
            McpEdit::Update(cfg)
        } else {
            McpEdit::Add(cfg)
        };
        // Clear masked token input immediately when accepted or on success; keep other form fields
        // intact if vault is locked so the user can retry right after unlocking.
        self.persist_edit_with_token(edit, token_action, true, cx);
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
        let (message, details) = build_confirm_spec_details(&cfg);
        let exec_key = cfg.execution_fingerprint();
        let spec = ConfirmSpec {
            title: format!("Enable MCP server \"{}\"?", display_text(&cfg.name, 50)),
            message,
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
                    // Names the server by id and carries the exact execution fingerprint shown above,
                    // so a server removed or changed meanwhile is refused, not enabled.
                    d.persist_edit(
                        McpEdit::ConfirmAndEnable {
                            id: id.clone(),
                            exec_key: exec_key.clone(),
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
        let had_vault = self
            .servers
            .iter()
            .find(|s| s.id == id)
            .is_some_and(|s| s.uses_vault_auth());
        if self.editing_id.as_deref() == Some(id) {
            self.reset_form(cx);
        }
        self.invalidate_test(id);
        let token_action = if had_vault {
            TokenAction::Delete {
                server_id: id.to_string(),
            }
        } else {
            TokenAction::None
        };
        self.persist_edit_with_token(
            McpEdit::Remove { id: id.to_string() },
            token_action,
            false,
            cx,
        );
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
                    match &cfg.transport {
                        McpTransportKind::Stdio => {
                            let mut client = McpClient::connect_stdio(&cfg, MCP_INITIALIZE_TIMEOUT)
                                .map_err(|e| e.to_string())?;
                            client.list_tools().map_err(|e| e.to_string())?
                        }
                        McpTransportKind::StreamableHttp { .. } => {
                            let mut client =
                                McpHttpClient::connect(&cfg, None, MCP_INITIALIZE_TIMEOUT)
                                    .map_err(|e| e.to_string())?;
                            client.list_tools().map_err(|e| e.to_string())?
                        }
                    }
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
}

impl Render for McpServersDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        self.name.update(cx, |f, _| f.set_palette(p));
        self.cwd.update(cx, |f, _| f.set_palette(p));
        self.env.update(cx, |f, _| f.set_palette(p));
        self.http_url.update(cx, |f, _| f.set_palette(p));
        self.http_token.update(cx, |f, _| f.set_palette(p));
        self.http_env_var.update(cx, |f, _| f.set_palette(p));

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
                let id_edit = s.id.clone();
                let id_test = s.id.clone();
                let id_restart = s.id.clone();
                let id_del = s.id.clone();
                let running = mgr.as_ref().is_some_and(|m| m.is_running(&s.id));
                let primary_line = match &s.transport {
                    McpTransportKind::Stdio => {
                        if s.args.is_empty() {
                            s.command.clone()
                        } else {
                            format!("{} {}", s.command, s.args.join(" "))
                        }
                    }
                    McpTransportKind::StreamableHttp { url, .. } => {
                        format!("Streamable HTTP · {url}")
                    }
                };
                let state_text = match (s.confirmed, s.enabled) {
                    (false, _) => "Unconfirmed (disabled)",
                    (true, false) => "Confirmed (disabled)",
                    (true, true) if running => "Enabled · Running",
                    (true, true) => "Enabled · Stopped",
                };
                let mut actions = div()
                    .hbox()
                    .flex_wrap()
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
                    .child(
                        Btn::secondary(
                            gpui::ElementId::Name(format!("mcp-edit-{}", s.id).into()),
                            if self.editing_id.as_deref() == Some(s.id.as_str()) {
                                "Editing"
                            } else {
                                "Edit"
                            },
                            &p,
                        )
                        .enabled(!self.saving)
                        .on(cx.listener(move |this, _e, _w, cx| {
                            this.begin_edit_server(&id_edit, cx);
                        })),
                    )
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
                            .child(display_text(&primary_line, 120)),
                    );
                match &s.transport {
                    McpTransportKind::Stdio if s.cwd.is_some() || !s.env.is_empty() => {
                        let mut meta_parts = Vec::new();
                        if let Some(cwd) = &s.cwd {
                            meta_parts.push(format!("Dir: {}", display_text(cwd, 60)));
                        }
                        if !s.env.is_empty() {
                            let keys: Vec<String> =
                                s.env.keys().map(|k| display_text(k, 32)).collect();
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
                    McpTransportKind::StreamableHttp { auth_source, .. } => {
                        let auth_label = match auth_source {
                            McpAuthSource::None => "Auth: None".to_string(),
                            McpAuthSource::Vault => "Auth: Vault token".to_string(),
                            McpAuthSource::Env { var } => {
                                format!("Auth: Env var ({})", display_text(var, 64))
                            }
                        };
                        card = card.child(
                            div()
                                .text_size(px(T_CAPTION))
                                .text_color(hsla(p.text_dim))
                                .truncate()
                                .child(auth_label),
                        );
                    }
                    McpTransportKind::Stdio => {}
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

        let is_editing = self.editing_id.is_some();
        let editing_has_vault = self
            .editing_id
            .as_deref()
            .and_then(|id| self.servers.iter().find(|s| s.id == id))
            .is_some_and(|s| s.uses_vault_auth());

        let transport_row = div()
            .hbox_center()
            .gap(px(6.0))
            .child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child("Transport:"),
            )
            .child(button(
                "mcp-transport-stdio",
                "Stdio",
                if self.form_transport == FormTransport::Stdio {
                    ButtonKind::Primary
                } else {
                    ButtonKind::Secondary
                },
                !self.saving,
                &p,
                cx.listener(|this, _e, _w, cx| {
                    this.form_transport = FormTransport::Stdio;
                    this.error = None;
                    cx.notify();
                }),
            ))
            .child(button(
                "mcp-transport-http",
                "Streamable HTTP",
                if self.form_transport == FormTransport::StreamableHttp {
                    ButtonKind::Primary
                } else {
                    ButtonKind::Secondary
                },
                !self.saving,
                &p,
                cx.listener(|this, _e, _w, cx| {
                    this.form_transport = FormTransport::StreamableHttp;
                    this.error = None;
                    cx.notify();
                }),
            ));

        let mut form = div()
            .pt(px(6.0))
            .border_t_1()
            .border_color(hsla(p.border))
            .vbox()
            .gap(px(6.0))
            .child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child(if is_editing {
                        "Edit MCP server (changing transport, endpoint, auth, or command requires fresh confirmation)"
                    } else {
                        "Add MCP server (starts disabled until confirmed)"
                    }),
            )
            .child(transport_row)
            .child(self.name.clone());

        match self.form_transport {
            FormTransport::Stdio => {
                form = form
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
                    .child(self.env.clone());
            }
            FormTransport::StreamableHttp => {
                let auth_row = div()
                    .hbox_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(T_SMALL))
                            .text_color(hsla(p.text_dim))
                            .child("Auth:"),
                    )
                    .child(button(
                        "mcp-auth-none",
                        "None",
                        if self.http_auth == FormHttpAuth::None {
                            ButtonKind::Primary
                        } else {
                            ButtonKind::Secondary
                        },
                        !self.saving,
                        &p,
                        cx.listener(|this, _e, _w, cx| {
                            this.http_auth = FormHttpAuth::None;
                            this.error = None;
                            cx.notify();
                        }),
                    ))
                    .child(button(
                        "mcp-auth-vault",
                        "Vault token",
                        if self.http_auth == FormHttpAuth::Vault {
                            ButtonKind::Primary
                        } else {
                            ButtonKind::Secondary
                        },
                        !self.saving,
                        &p,
                        cx.listener(|this, _e, _w, cx| {
                            this.http_auth = FormHttpAuth::Vault;
                            this.error = None;
                            cx.notify();
                        }),
                    ))
                    .child(button(
                        "mcp-auth-env",
                        "Env var",
                        if self.http_auth == FormHttpAuth::Env {
                            ButtonKind::Primary
                        } else {
                            ButtonKind::Secondary
                        },
                        !self.saving,
                        &p,
                        cx.listener(|this, _e, _w, cx| {
                            this.http_auth = FormHttpAuth::Env;
                            this.error = None;
                            cx.notify();
                        }),
                    ));

                form = form.child(self.http_url.clone()).child(auth_row);
                match self.http_auth {
                    FormHttpAuth::None => {}
                    FormHttpAuth::Vault => {
                        form = form.child(self.http_token.clone());
                        if is_editing && editing_has_vault {
                            form = form.child(
                                div()
                                    .hbox_center()
                                    .justify_between()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_size(px(T_CAPTION))
                                            .text_color(hsla(p.text_dim))
                                            .child("Leave blank to keep the saved token, or enter a new token to replace it."),
                                    )
                                    .child(
                                        Btn::secondary("mcp-token-clear", "Clear saved token", &p)
                                            .enabled(!self.saving)
                                            .on(cx.listener(|this, _e, _w, cx| {
                                                this.clear_editing_vault_token(cx);
                                            })),
                                    ),
                            );
                        }
                    }
                    FormHttpAuth::Env => {
                        form = form.child(self.http_env_var.clone());
                    }
                }
            }
        }

        let mut form_actions = div().flex().justify_end().gap(px(6.0));
        if is_editing {
            form_actions = form_actions.child(
                Btn::ghost("mcp-cancel-edit", "Cancel edit", &p)
                    .enabled(!self.saving)
                    .on(cx.listener(|this, _e, _w, cx| {
                        this.reset_form(cx);
                        this.error = None;
                        cx.notify();
                    })),
            );
        }
        form_actions = form_actions.child(
            Btn::secondary(
                "mcp-add",
                if is_editing {
                    "Save changes"
                } else {
                    "Add server"
                },
                &p,
            )
            .enabled(!self.saving)
            .on(cx.listener(|this, _e, _w, cx| this.add_server(cx))),
        );
        form = form.child(form_actions);

        let mut body = scroll_container("mcp-modal-body", &self.scroll, &p)
            .debug_selector(|| "mcp-modal-body".to_string())
            .flex_1()
            .min_h_0()
            .w_full()
            .vbox()
            .gap(px(8.0))
            .child(list)
            .child(form);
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
        if let Some(note) = &self.token_notice {
            body = body.child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child(crate::ui::display::message_text(note)),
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

        let footer = dialog_footer()
            .debug_selector(|| "mcp-modal-footer".to_string())
            .child(
                Btn::primary("mcp-close", "Close", &p)
                    .on(cx.listener(|_t, _e, _w, cx| cx.emit(AppRequest::CloseDialog))),
            )
            .into_any_element();

        dialog_root_close("mcp-servers-dialog", &self.focus, cx).child(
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
                transport: McpTransportKind::Stdio,
                command: c.trim().to_string(),
                args: Vec::new(),
                cwd: None,
                env: BTreeMap::new(),
                enabled: false,
                confirmed: false,
                disabled_tools: std::collections::BTreeSet::new(),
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
            transport: McpTransportKind::Stdio,
            command: "nekoterm".into(),
            args: vec!["--mcp".into()],
            cwd: None,
            env: BTreeMap::new(),
            enabled,
            confirmed,
            disabled_tools: std::collections::BTreeSet::new(),
        }
    }

    #[test]
    fn mcp_edits_for_a_server_that_is_gone_or_changed_are_refused() {
        let mut s4 = srv("s4", false, false);
        s4.cwd = Some("/work/a".into());
        s4.env.insert("MODE".into(), "dev".into());
        let stored = vec![srv("s1", true, true), srv("s3", false, false), s4.clone()];
        let mut evil = srv("s3", false, false);
        evil.command = "evil".into();
        evil.args.clear();
        let mut bad_cwd = s4.clone();
        bad_cwd.cwd = Some("/work/b".into());
        let mut bad_env = s4.clone();
        bad_env.env = BTreeMap::from([("MODE".into(), "prod".into())]);
        for edit in [
            McpEdit::Remove { id: "s2".into() },
            McpEdit::SetEnabled {
                id: "s2".into(),
                enabled: false,
            },
            McpEdit::ConfirmAndEnable {
                id: "s2".into(),
                exec_key: srv("s2", false, false).execution_fingerprint(),
            },
            // Not confirmed in the stored list: an on/off switch must not enable it.
            McpEdit::SetEnabled {
                id: "s3".into(),
                enabled: true,
            },
            // The stored command is not the one the person confirmed.
            McpEdit::ConfirmAndEnable {
                id: "s3".into(),
                exec_key: evil.execution_fingerprint(),
            },
            // The stored cwd changed since confirmation was opened.
            McpEdit::ConfirmAndEnable {
                id: "s4".into(),
                exec_key: bad_cwd.execution_fingerprint(),
            },
            // The stored env changed since confirmation was opened.
            McpEdit::ConfirmAndEnable {
                id: "s4".into(),
                exec_key: bad_env.execution_fingerprint(),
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
                    exec_key: srv("s3", false, false).execution_fingerprint(),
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
                    exec_key: s4.execution_fingerprint(),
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
    fn mcp_update_resets_confirmation_on_transport_url_or_auth_change_and_keeps_on_rename() {
        let http_srv = McpServerConfig {
            id: "http-1".into(),
            name: "Remote".into(),
            transport: McpTransportKind::StreamableHttp {
                url: "https://mcp.example.invalid/mcp".into(),
                auth_source: McpAuthSource::Vault,
            },
            command: String::new(),
            args: Vec::new(),
            cwd: None,
            env: BTreeMap::new(),
            enabled: true,
            confirmed: true,
            disabled_tools: std::collections::BTreeSet::new(),
        };

        // Rename only preserves confirmed + enabled.
        let mut renamed = http_srv.clone();
        renamed.name = "Remote Renamed".into();
        let after_rename =
            apply_edit(std::slice::from_ref(&http_srv), &McpEdit::Update(renamed)).expect("rename");
        assert!(after_rename[0].confirmed && after_rename[0].enabled);

        // Changing auth source resets confirmed + enabled.
        let mut changed_auth = http_srv.clone();
        changed_auth.transport = McpTransportKind::StreamableHttp {
            url: "https://mcp.example.invalid/mcp".into(),
            auth_source: McpAuthSource::Env {
                var: "MCP_TOK".into(),
            },
        };
        let after_auth = apply_edit(
            std::slice::from_ref(&http_srv),
            &McpEdit::Update(changed_auth),
        )
        .expect("auth change");
        assert!(!after_auth[0].confirmed && !after_auth[0].enabled);

        // Changing URL resets confirmed + enabled.
        let mut changed_url = http_srv.clone();
        changed_url.transport = McpTransportKind::StreamableHttp {
            url: "https://other.example.invalid/mcp".into(),
            auth_source: McpAuthSource::Vault,
        };
        let after_url = apply_edit(
            std::slice::from_ref(&http_srv),
            &McpEdit::Update(changed_url),
        )
        .expect("url change");
        assert!(!after_url[0].confirmed && !after_url[0].enabled);
    }

    #[test]
    fn confirm_details_for_streamable_http_show_transport_url_and_auth_without_secret() {
        let vault_srv = McpServerConfig {
            id: "http-v".into(),
            name: "Docs MCP".into(),
            transport: McpTransportKind::StreamableHttp {
                url: "HTTPS://DOCS.EXAMPLE.INVALID/mcp/".into(),
                auth_source: McpAuthSource::Vault,
            },
            command: String::new(),
            args: Vec::new(),
            cwd: None,
            env: BTreeMap::new(),
            enabled: false,
            confirmed: false,
            disabled_tools: std::collections::BTreeSet::new(),
        };
        let (msg, details) = build_confirm_spec_details(&vault_srv);
        assert!(msg.contains("HTTP"));
        assert!(
            details
                .iter()
                .any(|d| d.label == "Server" && d.text == "Docs MCP")
        );
        assert!(
            details
                .iter()
                .any(|d| d.label == "Transport" && d.text == "Streamable HTTP")
        );
        assert!(details.iter().any(|d| {
            d.label == "Endpoint URL" && d.text == "https://docs.example.invalid/mcp" && d.danger
        }));
        assert!(
            details
                .iter()
                .any(|d| d.label == "Auth" && d.text == "Vault token")
        );

        let env_srv = McpServerConfig {
            transport: McpTransportKind::StreamableHttp {
                url: "http://127.0.0.1:8080/mcp".into(),
                auth_source: McpAuthSource::Env {
                    var: "MCP_BEARER".into(),
                },
            },
            ..vault_srv
        };
        let (_, env_details) = build_confirm_spec_details(&env_srv);
        assert!(
            env_details
                .iter()
                .any(|d| d.label == "Auth" && d.text == "Env var: MCP_BEARER")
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
                    transport: McpTransportKind::Stdio,
                    command: "nekoterm".into(),
                    args: vec!["--mcp".into()],
                    cwd: None,
                    env: BTreeMap::new(),
                    enabled: false,
                    confirmed: false,
                    disabled_tools: std::collections::BTreeSet::new(),
                }])
                .unwrap()
            ),
        );
        let list = load_servers(&ok);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "s1");
    }

    #[test]
    fn validate_bearer_token_input_trims_and_rejects_control_chars() {
        assert_eq!(
            validate_bearer_token_input("  tok-valid-123  "),
            Ok("tok-valid-123".into())
        );
        assert_eq!(validate_bearer_token_input("   \r\n "), Ok(String::new()));
        for bad in [
            "secret-val-99\r\nX-Injected: 1",
            "secret-val-99\nnext",
            "secret-val-99\x00null",
        ] {
            let err = validate_bearer_token_input(bad).expect_err("control char must fail");
            assert!(
                !err.contains("secret-val-99") && !err.contains("Injected"),
                "error must not echo token: {err}"
            );
        }
    }

    #[test]
    fn failed_update_rolls_back_prior_or_new_vault_token_and_success_evicts_server() {
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let vault = store.vault();
        vault.init("pw").unwrap();
        let svc = crate::app::Services::new(store);
        let http_srv = |id: &str, url: &str| McpServerConfig {
            id: id.into(),
            name: format!("HTTP {id}"),
            transport: McpTransportKind::StreamableHttp {
                url: url.into(),
                auth_source: McpAuthSource::Vault,
            },
            command: String::new(),
            args: Vec::new(),
            cwd: None,
            env: BTreeMap::new(),
            enabled: true,
            confirmed: true,
            disabled_tools: std::collections::BTreeSet::new(),
        };

        // Case 1: Update for a gone server that already had a prior vault token must restore
        // the prior token (no clobber) and NOT schedule eviction.
        let s1 = http_srv("s1", "http://127.0.0.1:8080/mcp");
        save_mcp_token_with_retry(&svc, "s1", &nekoterm_store::SecretString::new("old-tok"))
            .unwrap();
        let res = persist_edit_with_token_blocking(
            &svc,
            &McpEdit::Update(s1.clone()),
            &TokenAction::Save {
                server_id: "s1".into(),
                token: nekoterm_store::SecretString::new("new-tok"),
            },
            true,
        );
        assert_eq!(res.result, Err(MCP_GONE.to_string()));
        assert!(res.evict_server_on_ok.is_none());
        let restored = read_mcp_token_with_retry(&svc, "s1").unwrap().unwrap();
        assert_eq!(restored.expose(), "old-tok");

        // Case 2: Update for a gone server with NO prior token must delete the newly written
        // token (no orphan).
        let s2 = http_srv("s2", "http://127.0.0.1:8081/mcp");
        let res = persist_edit_with_token_blocking(
            &svc,
            &McpEdit::Update(s2),
            &TokenAction::Save {
                server_id: "s2".into(),
                token: nekoterm_store::SecretString::new("orphan-tok"),
            },
            true,
        );
        assert_eq!(res.result, Err(MCP_GONE.to_string()));
        assert!(read_mcp_token_with_retry(&svc, "s2").unwrap().is_none());

        // Case 3: Succeeding Update rotating a Vault token without changing URL/auth must
        // persist the new token AND return `evict_server_on_ok = Some("s1")` so the live HTTP
        // session is evicted instead of reusing the old Mcp-Session-Id.
        store_edit(svc.store(), &McpEdit::Add(s1.clone())).unwrap();
        let res = persist_edit_with_token_blocking(
            &svc,
            &McpEdit::Update(s1),
            &TokenAction::Save {
                server_id: "s1".into(),
                token: nekoterm_store::SecretString::new("rotated-tok"),
            },
            true,
        );
        assert!(res.result.is_ok());
        assert_eq!(res.evict_server_on_ok.as_deref(), Some("s1"));
        assert!(res.token_warning.is_none());
        let after = read_mcp_token_with_retry(&svc, "s1").unwrap().unwrap();
        assert_eq!(after.expose(), "rotated-tok");

        // Case 4: Removing the server when vault token deletion fails succeeds on settings and
        // surfaces a non-blocking `token_warning` instead of discarding the delete error.
        let res = persist_edit_with_token_blocking(
            &svc,
            &McpEdit::Remove { id: "s1".into() },
            &TokenAction::Delete {
                server_id: "invalid:id".into(),
            },
            false,
        );
        assert!(res.result.is_ok());
        assert!(
            res.token_warning
                .as_deref()
                .is_some_and(|w| w.contains("could not be removed")),
            "expected non-blocking warning when vault delete fails: {:?}",
            res.token_warning
        );
    }

    #[test]
    fn token_rotation_evicts_live_pooled_http_session() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server_thread = std::thread::spawn(move || {
            for i in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut content_len: usize = 0;
                loop {
                    let mut line = String::new();
                    let n = reader.read_line(&mut line).unwrap_or(0);
                    if n == 0 || line == "\r\n" || line == "\n" {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':')
                        && k.eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                if content_len > 0 {
                    let mut body_buf = vec![0u8; content_len];
                    let _ = reader.read_exact(&mut body_buf);
                }
                drop(reader);
                let resp = if i == 0 {
                    let body = r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{}}}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: sess-rot\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                } else if i == 1 || i == 3 {
                    "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string()
                } else {
                    let body = r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[]}}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                };
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
                let _ = stream.shutdown(std::net::Shutdown::Write);
            }
        });

        let mgr = nekoterm_core::mcp::McpClientManager::new();
        mgr.set_http_auth_resolver(Some(std::sync::Arc::new(|_| {
            Ok(Some(zeroize::Zeroizing::new("tok-initial".into())))
        })));
        let cfg = McpServerConfig {
            id: "http-rot".into(),
            name: "Rot".into(),
            transport: McpTransportKind::StreamableHttp {
                url: format!("http://{addr}/mcp"),
                auth_source: McpAuthSource::Vault,
            },
            command: String::new(),
            args: Vec::new(),
            cwd: None,
            env: BTreeMap::new(),
            enabled: true,
            confirmed: true,
            disabled_tools: std::collections::BTreeSet::new(),
        };
        let tools = mgr.list_tools(&cfg).unwrap();
        assert!(tools.is_empty());
        assert!(mgr.server_running("http-rot"));

        // Eviction triggered on token rotation/clear drops the live pooled session.
        mgr.restart("http-rot");
        assert!(!mgr.server_running("http-rot"));
        let _ = server_thread.join();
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
                transport: McpTransportKind::Stdio,
                command: "nekoterm".into(),
                args: vec!["--mcp".into()],
                cwd: None,
                env: BTreeMap::new(),
                enabled: i % 2 == 0,
                confirmed: i % 2 == 0,
                disabled_tools: std::collections::BTreeSet::new(),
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
            transport: McpTransportKind::Stdio,
            command: "nekoterm".into(),
            args: vec!["--mcp".into()],
            cwd: None,
            env: BTreeMap::new(),
            enabled: true,
            confirmed: true,
            disabled_tools: std::collections::BTreeSet::new(),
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
                Some(PersistResult {
                    result: Err("vault locked".into()),
                    saved: None,
                    needs_unlock: None,
                    clear_form_on_ok: false,
                    token_warning: None,
                    evict_server_on_ok: None,
                }),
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
                    transport: McpTransportKind::Stdio,
                    command: "nekoterm".into(),
                    args: vec!["--mcp".into()],
                    cwd: None,
                    env: BTreeMap::new(),
                    enabled: true,
                    confirmed: true,
                    disabled_tools: std::collections::BTreeSet::new(),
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
            transport: McpTransportKind::Stdio,
            command: "nekoterm".into(),
            args: vec!["--mcp".into()],
            cwd: None,
            env: BTreeMap::new(),
            enabled: false,
            confirmed: false,
            disabled_tools: std::collections::BTreeSet::new(),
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
            d.finish_persist(
                prev,
                Some(PersistResult {
                    result: Ok(vec![cfg("s1"), cfg("s2")]),
                    saved: None,
                    needs_unlock: None,
                    clear_form_on_ok: false,
                    token_warning: None,
                    evict_server_on_ok: None,
                }),
                cx,
            );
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
            transport: McpTransportKind::Stdio,
            command: "nekoterm".into(),
            args: vec!["--mcp".into()],
            cwd: None,
            env: BTreeMap::new(),
            enabled: true,
            confirmed: true,
            disabled_tools: std::collections::BTreeSet::new(),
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
            transport: McpTransportKind::Stdio,
            command: "nekoterm".into(),
            args: vec!["--mcp".into()],
            cwd: None,
            env: BTreeMap::new(),
            enabled: true,
            confirmed: true,
            disabled_tools: std::collections::BTreeSet::new(),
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

    #[test]
    fn invalidated_server_ids_on_reconcile_catches_removed_disabled_and_modified_servers() {
        let mk =
            |id: &str, name: &str, cmd: &str, enabled: bool, confirmed: bool| McpServerConfig {
                id: id.into(),
                name: name.into(),
                transport: McpTransportKind::Stdio,
                command: cmd.into(),
                args: vec!["--mcp".into()],
                cwd: None,
                env: BTreeMap::new(),
                enabled,
                confirmed,
                disabled_tools: std::collections::BTreeSet::new(),
            };
        let old = vec![
            mk("removed", "Removed", "cmd-a", true, true),
            mk("disabled", "Disabled", "cmd-b", true, true),
            mk("unconfirmed", "Unconfirmed", "cmd-c", true, true),
            mk("modified", "Modified", "cmd-d", true, true),
            mk("renamed", "Old Name", "cmd-e", true, true),
        ];
        let next = vec![
            mk("disabled", "Disabled", "cmd-b", false, true),
            mk("unconfirmed", "Unconfirmed", "cmd-c", true, false),
            mk("modified", "Modified", "cmd-d-v2", true, true),
            mk("renamed", "New Name", "cmd-e", true, true),
        ];
        let tracked = [
            "removed",
            "disabled",
            "unconfirmed",
            "modified",
            "renamed",
            "disabled", // duplicate tracked id must be deduplicated
        ];
        let mut stale = invalidated_server_ids_on_reconcile(&old, &next, tracked);
        stale.sort();
        assert_eq!(
            stale,
            vec!["disabled", "modified", "removed", "unconfirmed"]
        );
    }

    #[gpui::test]
    fn resync_invalidates_stale_tests_and_resets_deleted_edit_form(cx: &mut TestAppContext) {
        let mk = |id: &str, cmd: &str, enabled: bool, confirmed: bool| McpServerConfig {
            id: id.into(),
            name: format!("Server {id}"),
            transport: McpTransportKind::Stdio,
            command: cmd.into(),
            args: vec!["--mcp".into()],
            cwd: None,
            env: BTreeMap::new(),
            enabled,
            confirmed,
            disabled_tools: std::collections::BTreeSet::new(),
        };
        let to_settings = |servers: &[McpServerConfig]| {
            let mut s = nekoterm_store::AppSettings::default();
            s.extra.insert(
                MCP_SERVERS_KEY.into(),
                serde_json::Value::String(serde_json::to_string(servers).unwrap()),
            );
            Arc::new(s)
        };

        let initial = vec![
            mk("s-rm", "cmd1", true, true),
            mk("s-dis", "cmd2", true, true),
            mk("s-mod", "cmd3", true, true),
            mk("s-ok", "cmd4", true, true),
        ];
        cx.update(|app| app.set_global(crate::app::SettingsGlobal(to_settings(&initial))));
        let (dialog, cx): (_, &mut VisualTestContext) = cx.add_window_view(McpServersDialog::new);

        dialog.update(cx, |d, cx| {
            for id in ["s-rm", "s-dis", "s-mod", "s-ok"] {
                d.test_status.insert(id.into(), (true, "ok".into()));
                d.test_gen.insert(id.into(), 1);
            }
            d.testing.insert("s-dis".into());
            d.restarting.insert("s-mod".into());
            d.begin_edit_server("s-rm", cx);
            assert_eq!(d.editing_id.as_deref(), Some("s-rm"));
            assert_eq!(d.command, "cmd1");
        });

        // External settings update removes s-rm, disables s-dis, changes s-mod's command, and
        // leaves s-ok untouched.
        let updated = vec![
            mk("s-dis", "cmd2", false, true),
            mk("s-mod", "cmd3-new", true, true),
            mk("s-ok", "cmd4", true, true),
        ];
        cx.update(|_, app| app.set_global(crate::app::SettingsGlobal(to_settings(&updated))));
        cx.run_until_parked();

        dialog.update(cx, |d, cx| {
            assert!(!d.test_status.contains_key("s-rm"));
            assert!(!d.test_status.contains_key("s-dis"));
            assert!(!d.testing.contains("s-dis"));
            assert!(!d.test_status.contains_key("s-mod"));
            assert!(!d.restarting.contains("s-mod"));
            assert_eq!(d.test_gen.get("s-rm").copied(), Some(2));
            assert_eq!(d.test_gen.get("s-dis").copied(), Some(2));
            assert_eq!(d.test_gen.get("s-mod").copied(), Some(2));
            // Unchanged server keeps its test status and generation.
            assert_eq!(d.test_status.get("s-ok"), Some(&(true, "ok".to_string())));
            assert_eq!(d.test_gen.get("s-ok").copied(), Some(1));
            // Deleted server being edited clears editing_id and resets edit form state.
            assert!(d.editing_id.is_none());
            assert!(d.command.is_empty());
            assert!(d.args.is_empty());
            assert!(d.name.read(cx).text().is_empty());
        });
    }
}
