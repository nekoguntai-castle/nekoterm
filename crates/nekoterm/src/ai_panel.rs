//! Right-side AI Assistant collapsible drawer (`Action::ToggleAiAssistant`, default closed).
//!
//! Security posture:
//! * Zero unsolicited network calls: requests run only when the user clicks Send / Ctrl+Enter.
//! * Opt-in terminal context sharing: disabled by default and STRICTLY FORBIDDEN on Private tabs
//!   or while a pane is at a password prompt.
//! * Suggested shell command blocks render with two safe actions:
//!   - "Insert (no Enter)" (pastes without Enter; refuses at prompts/ended panes, asks on Private)
//!   - "Run in terminal..." (ALWAYS opens `ConfirmDialog` with `danger: true`, `DANGER_GRACE`,
//!     Cancel default, and `quick_review::detail_rows`)
//! * External MCP tool calls ALWAYS open `ConfirmDialog` (`danger: true`) before invoking.
//! * Vault API keys use `Store::lease_ai_api_key` (`LockToken` + `Leased`).

use crate::ui::scale::{R_CONTROL, T_BODY, T_CAPTION, T_SMALL};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui::{
    AppContext, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render, ScrollHandle, Styled,
    Subscription, Window, div, px,
};
use nekoterm_core::ai::{
    AiConfig, AiError, AiKeySource, AiProvider, ChatMessage, SuggestedCommand,
    extract_suggested_commands, send_chat, validate_endpoint_url,
};
use nekoterm_core::mcp::{
    MCP_INITIALIZE_TIMEOUT, McpClient, McpExecutionKey, McpResourceInfo, McpServerConfig,
    McpToolInfo,
};
use nekoterm_store::Error as StoreError;
use zeroize::Zeroizing;

use crate::app::{ConfirmSpec, DialogKind, SettingsSection, bg, services};
use crate::binding_trust::DetailLine;
use crate::mcp_modal::load_servers;
use crate::ui::display::display_text;
use crate::ui::flex::LayoutExt;
use crate::ui::palette::{self, hsla};
use crate::ui::scroll::scroll_container;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::toast::ToastLevel;
use crate::ui::widgets::{Btn, checkbox, message};

pub const AI_PROVIDER_KEY: &str = "ui.ai_provider";
pub const AI_ENDPOINT_KEY: &str = "ui.ai_endpoint";
pub const AI_MODEL_KEY: &str = "ui.ai_model";
pub const AI_KEY_SOURCE_KEY: &str = "ui.ai_key_source";
pub const AI_ENV_VAR: &str = nekoterm_core::AI_API_KEY_ENV;

const MAX_CONTEXT_BYTES: usize = 8 * 1024;
const MAX_CHAT_HISTORY: usize = 40;
const PROMPT_PLACEHOLDER: &str = "Ask AI (Ctrl+Enter)...";

#[derive(Clone, Debug, Default)]
pub struct ActivePaneContext {
    pub is_private: bool,
    pub input_hidden: bool,
    pub context_text: Option<String>,
    /// The text was already cut by its source (the screen reader or the last-output capture) to
    /// its own limit, so it counts as cut whatever its length now.
    pub context_pre_cut: bool,
}

#[derive(Clone)]
pub enum AiPanelEvent {
    Close,
    SubmitPrompt,
    InsertCommand(String),
    RunCommand(String),
    OpenSettings(SettingsSection),
    ManageMcp,
    OpenDialog(DialogKind),
    Toast(ToastLevel, String),
}

/// Which provider, endpoint and model a turn was sent to. Turns are only sent again to the
/// same fingerprint (owner decision: after a change, earlier turns stay on screen but are not
/// sent to the new provider). Holds no key material; `Debug` and the label leave out the
/// endpoint, which may carry a token in its query.
#[derive(Clone, PartialEq, Eq)]
struct ProviderFingerprint {
    provider: AiProvider,
    endpoint: String,
    model: String,
}

/// The endpoint as the validator normalises it (scheme case, trailing slash), so `/v1` and `/v1/`
/// are one provider. An invalid URL is compared as trimmed text (sending refuses it anyway).
fn normalized_endpoint(raw: &str) -> String {
    validate_endpoint_url(raw)
        .map(|v| v.base_url)
        .unwrap_or_else(|_| raw.trim().to_string())
}

impl ProviderFingerprint {
    fn new(provider: AiProvider, endpoint: &str, model: &str) -> Self {
        Self {
            provider,
            endpoint: normalized_endpoint(endpoint),
            model: model.trim().to_string(),
        }
    }

    /// Short text for the transcript: provider and model only.
    fn label(&self) -> String {
        if self.model.is_empty() {
            self.provider.label().to_string()
        } else {
            format!(
                "{} / {}",
                self.provider.label(),
                display_text(&self.model, 30)
            )
        }
    }
}

impl std::fmt::Debug for ProviderFingerprint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "ProviderFingerprint({}, {})",
            self.provider.as_str(),
            self.model
        )
    }
}

/// The header's second line: provider, model (when set) and, for a provider that is not Disabled,
/// where requests go.
fn header_subtitle(provider: AiProvider, endpoint: &str, model: &str) -> String {
    if provider == AiProvider::Disabled {
        return "Disabled".to_string();
    }
    let mut out = provider.label().to_string();
    if !model.trim().is_empty() {
        out.push_str(&format!(" • {}", display_text(model.trim(), 30)));
    }
    let origin = endpoint_origin(endpoint);
    if !origin.is_empty() {
        out.push_str(&format!(" • {origin}"));
    }
    out
}

/// Where requests go, safe to show: scheme, host and port of an endpoint the validator accepts.
/// Anything it refuses (a user name or password, a query, a fragment, no host) shows nothing, so
/// text that may carry a token is never displayed; the path is never shown either.
fn endpoint_origin(raw: &str) -> String {
    let Ok(v) = validate_endpoint_url(raw) else {
        return String::new();
    };
    let rest = v.base_url.split_once("://").map_or("", |(_, r)| r);
    let authority = rest.split('/').next().unwrap_or("");
    // The validator misses "user:pa/ss@host" (it sees the authority "user:pa"): a port that is not
    // digits means the text is not a host and port, so it is not shown.
    let port = if authority.starts_with('[') {
        authority.split_once("]:").map(|(_, p)| p)
    } else {
        authority.rsplit_once(':').map(|(_, p)| p)
    };
    let port_ok = port.is_none_or(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    if authority.is_empty() || authority.contains('@') || !port_ok {
        return String::new();
    }
    display_text(&format!("{}://{authority}", v.scheme), 60)
}

/// `label`, with where it is when that is known (`path_differs`: the other side has the same
/// origin and another path, which is said but never printed).
fn label_at(label: String, origin: &str, path_differs: bool) -> String {
    match (origin.is_empty(), path_differs) {
        (true, _) => label,
        (false, false) => format!("{label} at {origin}"),
        (false, true) => format!("{label} at {origin} (different path)"),
    }
}

/// The separator line shown where the provider changes.
fn provider_change_notice(prev: &ProviderFingerprint, next: &ProviderFingerprint) -> String {
    // When only the endpoint differs the two labels read the same, so each side says where it is.
    let (a, b) = if prev.endpoint != next.endpoint {
        let (po, no) = (
            endpoint_origin(&prev.endpoint),
            endpoint_origin(&next.endpoint),
        );
        let same_origin = po == no;
        (
            label_at(prev.label(), &po, same_origin),
            label_at(next.label(), &no, same_origin),
        )
    } else {
        (prev.label(), next.label())
    };
    format!("Earlier messages were with {a}; they are not sent to {b}")
}

/// The user's wish to attach terminal context, kept apart from the private-pane block so that
/// visiting a Private tab does not clear the choice.
#[derive(Clone, Copy, Debug, Default)]
struct AttachChoice {
    wanted: bool,
    pane_private: bool,
}

impl AttachChoice {
    /// Set the active pane's Private state; true when it changed.
    fn set_private(&mut self, private: bool) -> bool {
        let changed = self.pane_private != private;
        self.pane_private = private;
        changed
    }

    fn toggle(&mut self) {
        if !self.pane_private {
            self.wanted = !self.wanted;
        }
    }

    /// What is in force now: wanted and the active pane is not private.
    fn effective(&self) -> bool {
        self.wanted && !self.pane_private
    }
}

/// Send-time decision: the choice, the pane state Root reports now, and a hidden-input prompt.
fn should_attach(wanted: bool, ctx_private: bool, input_hidden: bool) -> bool {
    wanted && !ctx_private && !input_hidden
}

/// What one MCP server is busy with. Listing tools/resources and running a tool or reading a
/// resource are tracked apart per server so one ending never clears another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum McpWork {
    Listing,
    Calling,
    ListingResources,
    ReadingResource,
}

/// The busy MCP servers, one job each (a server never lists and runs at once).
#[derive(Debug, Default)]
struct McpBusy(HashMap<String, McpWork>);

impl McpBusy {
    /// Start `work` on `id`. False (nothing changes) when the server is busy already.
    fn begin(&mut self, id: &str, work: McpWork) -> bool {
        if self.0.contains_key(id) {
            return false;
        }
        self.0.insert(id.to_string(), work);
        true
    }

    /// End `work` on `id`. False when the server was not doing that work.
    fn end(&mut self, id: &str, work: McpWork) -> bool {
        if self.0.get(id) == Some(&work) {
            self.0.remove(id);
            true
        } else {
            false
        }
    }

    fn of(&self, id: &str) -> Option<McpWork> {
        self.0.get(id).copied()
    }

    fn is_busy(&self, id: &str) -> bool {
        self.0.contains_key(id)
    }
}

/// The tools a server listed, tied to the execution config (`command`, `args`, `cwd`, `env`) that
/// listing ran with. When any of those change, the cached tools are dropped until reloaded.
#[derive(Clone, Debug)]
struct LoadedTools {
    exec_key: McpExecutionKey,
    tools: Vec<McpToolInfo>,
}

impl LoadedTools {
    /// Does this listing still describe `srv`'s tools?
    fn is_current(&self, srv: &McpServerConfig) -> bool {
        self.exec_key == srv.execution_fingerprint()
    }
}

/// The resources a server listed, tied to its execution config (`command`, `args`, `cwd`, `env`).
#[derive(Clone, Debug)]
struct LoadedResources {
    exec_key: McpExecutionKey,
    resources: Vec<McpResourceInfo>,
}

impl LoadedResources {
    fn is_current(&self, srv: &McpServerConfig) -> bool {
        self.exec_key == srv.execution_fingerprint()
    }
}

/// The last tool output and where it came from.
#[derive(Clone, Debug)]
struct McpOutput {
    text: String,
    is_error: bool,
    truncated: bool,
    /// "server / tool" as shown to the user (the server's name when the tool ran).
    source: String,
}

impl McpOutput {
    /// The box's title: what produced the output, and that it was cut.
    fn title(&self) -> String {
        if self.truncated {
            format!("MCP output from {} (truncated at 256 KiB)", self.source)
        } else {
            format!("MCP output from {}", self.source)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum McpResultKind {
    Tool,
    ResourceRead,
}

/// Outcome of checking a completed MCP call's `(clear_gen, output_gen)` against the panel's
/// current generations.
#[derive(Clone, Debug, PartialEq, Eq)]
enum McpResultDrop {
    /// Still current: show the output or error.
    Current,
    /// History was cleared while it ran: drop result and show this note.
    Cleared(String),
    /// Superseded by a newer MCP call on another server: drop silently without claiming clear.
    Superseded,
}

fn check_mcp_result_freshness(
    kind: McpResultKind,
    clear_matches: bool,
    output_matches: bool,
) -> McpResultDrop {
    if !clear_matches {
        let what = match kind {
            McpResultKind::Tool => "MCP tool",
            McpResultKind::ResourceRead => "MCP resource read",
        };
        McpResultDrop::Cleared(format!(
            "The {what} finished, but its result was dropped: the history was cleared while it ran."
        ))
    } else if !output_matches {
        McpResultDrop::Superseded
    } else {
        McpResultDrop::Current
    }
}

#[derive(Clone, Debug)]
struct UiChatMessage {
    role: &'static str,
    /// What the transcript shows (may carry a UI suffix; never sent).
    text: String,
    /// The user's own words (user turns) or the reply (assistant turns): the source of the wire text.
    user_text: String,
    /// Whether terminal context was attached when the turn was sent. The screen text itself is
    /// not kept: later requests only carry a marker.
    had_context: bool,
    fingerprint: ProviderFingerprint,
    commands: Vec<SuggestedCommand>,
}

/// Terminal context ready to attach to a turn: at most `MAX_CONTEXT_BYTES`, and whether the
/// start had to be cut off to get there.
#[derive(Clone, Debug, PartialEq, Eq)]
struct AttachedContext {
    text: String,
    cut: bool,
}

/// The screen text as it is attached to a turn; None when there is nothing in it.
fn attach_context(raw: &str, pre_cut: bool) -> Option<AttachedContext> {
    let cut = pre_cut || raw.len() > MAX_CONTEXT_BYTES;
    let text = truncate_utf8(raw, MAX_CONTEXT_BYTES);
    (!text.trim().is_empty()).then_some(AttachedContext { text, cut })
}

/// What the transcript adds to a user turn that carried terminal context: that it was cut, and
/// that only this message carried it (later requests send a note that it was omitted).
fn context_label(cut: bool) -> String {
    if cut {
        format!(
            "(with the last {} KiB of the terminal context, sent with this message only)",
            MAX_CONTEXT_BYTES / 1024
        )
    } else {
        "(with terminal context, sent with this message only)".to_string()
    }
}

impl UiChatMessage {
    fn user(
        user_text: String,
        had_context: bool,
        context_cut: bool,
        fingerprint: ProviderFingerprint,
    ) -> Self {
        let text = if had_context {
            format!("{user_text} {}", context_label(context_cut))
        } else {
            user_text.clone()
        };
        Self {
            role: "user",
            text,
            user_text,
            had_context,
            fingerprint,
            commands: Vec::new(),
        }
    }

    fn assistant(
        reply: String,
        commands: Vec<SuggestedCommand>,
        fingerprint: ProviderFingerprint,
    ) -> Self {
        Self {
            role: "assistant",
            text: reply.clone(),
            user_text: reply,
            had_context: false,
            fingerprint,
            commands,
        }
    }
}

const SYSTEM_PROMPT: &str = "You are a concise terminal assistant inside NekoTerm. Put runnable shell commands in fenced ```sh or ```bash code blocks. Never ask for passwords or secrets.";
const CONTEXT_OMITTED_MARKER: &str = "[terminal context omitted]";

/// Wire text of one user turn. The current turn carries its context in full; an earlier turn
/// carries only a short marker instead of the old screen text (bounded size, and old screen
/// content is not repeated to the provider on every later request). The UI suffix is never used.
fn wire_user_text(user_text: &str, context: Option<&str>, had_context: bool) -> String {
    match (context, had_context) {
        (Some(c), _) => format!(
            "{user_text}

[Terminal context]
```
{c}
```"
        ),
        (None, true) => format!(
            "{user_text}

{CONTEXT_OMITTED_MARKER}"
        ),
        (None, false) => user_text.to_string(),
    }
}

/// The messages for one request: the system prompt, the earlier turns that were sent to this
/// same provider/endpoint/model, then the new user turn.
fn build_wire_messages(
    history: &[UiChatMessage],
    current: &ProviderFingerprint,
    user_text: &str,
    context: Option<&str>,
) -> Vec<ChatMessage> {
    let mut out = vec![ChatMessage::system(SYSTEM_PROMPT)];
    for m in history.iter().filter(|m| &m.fingerprint == current) {
        if m.role == "user" {
            out.push(ChatMessage::user(wire_user_text(
                &m.user_text,
                None,
                m.had_context,
            )));
        } else {
            out.push(ChatMessage::assistant(m.user_text.clone()));
        }
    }
    out.push(ChatMessage::user(wire_user_text(
        user_text,
        context,
        context.is_some(),
    )));
    out
}

/// Everything `execute_send` needs to start a turn: the request messages and the turn to show
/// (stamped with the fingerprint it is sent to).
fn begin_turn(
    history: &[UiChatMessage],
    fingerprint: &ProviderFingerprint,
    user_text: &str,
    context: Option<&AttachedContext>,
) -> (Vec<ChatMessage>, UiChatMessage) {
    let wire = build_wire_messages(
        history,
        fingerprint,
        user_text,
        context.map(|c| c.text.as_str()),
    );
    let turn = UiChatMessage::user(
        user_text.to_string(),
        context.is_some(),
        context.is_some_and(|c| c.cut),
        fingerprint.clone(),
    );
    (wire, turn)
}

/// Commit an answered turn: the reply is stamped with the fingerprint of the turn it answers,
/// not with whatever the settings say when the reply arrives.
fn commit_turn(messages: &mut Vec<UiChatMessage>, turn: UiChatMessage, reply: String) {
    let fingerprint = turn.fingerprint.clone();
    messages.push(turn);
    let commands = extract_suggested_commands(&reply);
    messages.push(UiChatMessage::assistant(reply, commands, fingerprint));
}

#[derive(Clone, Debug)]
struct PendingTurn {
    ui_message: UiChatMessage,
    restore_prompt: String,
}

pub struct AiPanel {
    focus: FocusHandle,
    prompt: Entity<TextField>,
    mcp_args: Entity<TextField>,
    messages: Vec<UiChatMessage>,
    pending_user: Option<PendingTurn>,
    /// Prompts of failed or cancelled turns that could not go back into a field already in use.
    unsent: Vec<String>,
    /// The oldest unsent prompt was dropped at the cap; said under the list.
    unsent_dropped: bool,
    attach: AttachChoice,
    in_flight: Option<(u64, Arc<AtomicBool>)>,
    next_req_id: u64,
    error: Option<String>,
    scroll: ScrollHandle,
    mcp_scroll: ScrollHandle,
    mcp_tools: HashMap<String, LoadedTools>,
    mcp_resources: HashMap<String, LoadedResources>,
    mcp_busy: McpBusy,
    mcp_output: Option<McpOutput>,
    mcp_output_gen: u64,
    clear_gen: u64,
    _subs: Vec<Subscription>,
}

impl EventEmitter<AiPanelEvent> for AiPanel {}

impl Focusable for AiPanel {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

pub fn read_ai_settings(
    s: &nekoterm_store::AppSettings,
) -> (AiProvider, String, String, AiKeySource) {
    let str_key = |k: &str| {
        s.extra
            .get(k)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    let provider = AiProvider::parse(&str_key(AI_PROVIDER_KEY));
    let endpoint = str_key(AI_ENDPOINT_KEY);
    let model = str_key(AI_MODEL_KEY);
    let key_source = AiKeySource::parse(&str_key(AI_KEY_SOURCE_KEY));
    (provider, endpoint, model, key_source)
}

impl AiPanel {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let prompt = cx.new(|cx| {
            TextField::new("ai-prompt", cx)
                .multiline(3)
                .placeholder(PROMPT_PLACEHOLDER)
        });
        let mcp_args = cx.new(|cx| {
            TextField::new("ai-mcp-args", cx)
                .placeholder("MCP tool JSON args")
                .with_text("{}")
        });
        let mut subs = Vec::new();
        subs.push(cx.subscribe_in(
            &prompt,
            window,
            |this, _f, ev: &FieldEvent, _w, cx| match ev {
                FieldEvent::Submit => this.request_send(cx),
                FieldEvent::Cancel => cx.emit(AiPanelEvent::Close),
                FieldEvent::Changed => {}
            },
        ));
        subs.push(
            cx.subscribe_in(&mcp_args, window, |_this, _f, ev: &FieldEvent, _w, cx| {
                if matches!(ev, FieldEvent::Cancel) {
                    cx.emit(AiPanelEvent::Close);
                }
            }),
        );
        subs.push(
            cx.observe_global::<crate::app::SettingsGlobal>(|this: &mut AiPanel, cx| {
                this.prune_mcp_tools(cx);
            }),
        );
        Self {
            focus: cx.focus_handle(),
            prompt,
            mcp_args,
            messages: Vec::new(),
            pending_user: None,
            unsent: Vec::new(),
            unsent_dropped: false,
            attach: AttachChoice::default(),
            in_flight: None,
            next_req_id: 1,
            error: None,
            scroll: ScrollHandle::new(),
            mcp_scroll: ScrollHandle::new(),
            mcp_tools: HashMap::new(),
            mcp_resources: HashMap::new(),
            mcp_busy: McpBusy::default(),
            mcp_output: None,
            mcp_output_gen: 1,
            clear_gen: 1,
            _subs: subs,
        }
    }

    pub fn focus_handles(&self, cx: &gpui::App) -> Vec<FocusHandle> {
        vec![
            self.focus.clone(),
            self.prompt.read(cx).focus_handle(cx),
            self.mcp_args.read(cx).focus_handle(cx),
        ]
    }

    pub fn primary_focus_handle(&self, cx: &gpui::App) -> FocusHandle {
        self.prompt.read(cx).focus_handle(cx)
    }

    fn prune_mcp_tools(&mut self, cx: &mut Context<Self>) {
        let settings = crate::app::settings(cx);
        let enabled: Vec<McpServerConfig> = load_servers(&settings)
            .into_iter()
            .filter(|s| s.may_spawn())
            .collect();
        let before_tools = self.mcp_tools.len();
        let before_res = self.mcp_resources.len();
        // A listing stays only for a server that is still enabled with the same execution config
        // (command, args, cwd, env) it was loaded with.
        self.mcp_tools
            .retain(|id, l| enabled.iter().any(|s| s.id == *id && l.is_current(s)));
        self.mcp_resources
            .retain(|id, l| enabled.iter().any(|s| s.id == *id && l.is_current(s)));
        if self.mcp_tools.len() != before_tools || self.mcp_resources.len() != before_res {
            cx.notify();
        }
    }

    /// Display hint only (disables the checkbox); it never changes the user's choice. The send
    /// path re-checks the private state that Root reports at that moment.
    /// The panel redraws when the state changed.
    pub fn set_pane_private(&mut self, is_private: bool, cx: &mut Context<Self>) {
        if self.attach.set_private(is_private) {
            cx.notify();
        }
    }

    /// The Private state last reported by Root.
    pub fn pane_private(&self) -> bool {
        self.attach.pane_private
    }

    /// The user's choice (checkbox), whatever the active pane is. Privacy is decided by the live
    /// state at send time, not by this.
    pub fn attach_wanted(&self) -> bool {
        self.attach.wanted
    }

    pub fn wants_context(&self) -> bool {
        self.attach.effective()
    }

    fn request_send(&mut self, cx: &mut Context<Self>) {
        if self.in_flight.is_some() {
            return;
        }
        let text = self.prompt.read(cx).text().trim().to_string();
        if text.is_empty() {
            return;
        }
        cx.emit(AiPanelEvent::SubmitPrompt);
    }

    /// Execute sending the current prompt with the `ActivePaneContext` gathered by `Root`.
    pub fn execute_send(&mut self, ctx: ActivePaneContext, cx: &mut Context<Self>) {
        if self.in_flight.is_some() {
            return;
        }
        let user_text = self.prompt.read(cx).text().trim().to_string();
        if user_text.is_empty() {
            return;
        }

        let settings = crate::app::settings(cx);
        let (provider, endpoint, model, key_source) = read_ai_settings(&settings);
        if provider == AiProvider::Disabled {
            self.error = Some("AI assistant is disabled. Configure a provider in Settings.".into());
            cx.notify();
            return;
        }
        if let Err(e) = validate_endpoint_url(&endpoint) {
            self.error = Some(e.to_string());
            cx.notify();
            return;
        }
        if model.trim().is_empty() {
            self.error = Some("Configure an AI model in Settings first.".into());
            cx.notify();
            return;
        }

        let svc = services(cx);
        if key_source == AiKeySource::Vault && svc.is_none() {
            self.error = Some("Store is not available.".into());
            cx.notify();
            return;
        }

        // An unset Env variable is refused here, before the prompt leaves the field.
        if key_source == AiKeySource::Env
            && let Err(SendFailure::MissingKey(msg)) = env_key_material(std::env::var(AI_ENV_VAR))
        {
            self.error = Some(msg);
            cx.notify();
            return;
        }

        // Enforce Private-tab and hidden-input blocks unconditionally at send time.
        let attached = if should_attach(self.attach.wanted, ctx.is_private, ctx.input_hidden) {
            ctx.context_text
                .as_deref()
                .and_then(|t| attach_context(t, ctx.context_pre_cut))
        } else {
            None
        };

        let fingerprint = ProviderFingerprint::new(provider, &endpoint, &model);
        let (wire_messages, ui_message) =
            begin_turn(&self.messages, &fingerprint, &user_text, attached.as_ref());

        self.error = None;
        self.prompt.update(cx, |f, cx| f.clear(cx));
        self.pending_user = Some(PendingTurn {
            ui_message,
            restore_prompt: user_text,
        });

        let req_id = self.next_req_id;
        self.next_req_id += 1;
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = cancel.clone();
        self.in_flight = Some((req_id, cancel));
        cx.notify();

        bg(
            cx,
            move || -> Result<String, SendFailure> {
                let leased_key = match key_source {
                    AiKeySource::None => None,
                    AiKeySource::Env => Some(KeyMaterial::Owned(env_key_material(std::env::var(
                        AI_ENV_VAR,
                    ))?)),
                    AiKeySource::Vault => {
                        let Some(svc) = svc else {
                            return Err(SendFailure::Message("Store is not available.".into()));
                        };
                        let read_lease = || {
                            let secrets = svc.secret_store()?;
                            svc.store().lease_ai_api_key(&*secrets)
                        };
                        let lease_res = match read_lease() {
                            Err(StoreError::BackendChanged) => {
                                svc.forget_secret_store();
                                read_lease()
                            }
                            r => r,
                        };
                        match lease_res {
                            Ok(Some(lease)) => Some(KeyMaterial::Leased(lease)),
                            Ok(None) => {
                                return Err(SendFailure::MissingKey(
                                    "No AI API key is saved in the vault. Save one in Settings > AI assistant.".into(),
                                ));
                            }
                            Err(e)
                                if matches!(
                                    e,
                                    StoreError::VaultLocked
                                        | StoreError::VaultNotInitialised
                                        | StoreError::VaultChanged
                                ) =>
                            {
                                return Err(SendFailure::NeedsUnlock(
                                    crate::app::describe_store_error(&e),
                                ));
                            }
                            Err(e) => {
                                return Err(SendFailure::Message(
                                    crate::app::describe_store_error_for(&svc, &e),
                                ));
                            }
                        }
                    }
                };

                let api_key = match &leased_key {
                    None => None,
                    Some(KeyMaterial::Owned(k)) => Some(k.clone()),
                    Some(KeyMaterial::Leased(lease)) => {
                        let Some(k) = lease.with(|v| v.clone()) else {
                            return Err(SendFailure::NeedsUnlock(
                                "The password vault locked before the request could be sent."
                                    .into(),
                            ));
                        };
                        if k.trim().is_empty() {
                            return Err(SendFailure::MissingKey(
                                "The saved AI API key is empty. Save one in Settings > AI assistant."
                                    .into(),
                            ));
                        }
                        Some(k)
                    }
                };

                let cfg = AiConfig {
                    provider,
                    endpoint,
                    model,
                    api_key,
                };
                send_chat(&cfg, &wire_messages, Some(&cancel_bg)).map_err(SendFailure::Ai)
            },
            move |this, res, cx| {
                this.finish_send(req_id, res, cx);
            },
        );
    }

    fn finish_send(
        &mut self,
        req_id: u64,
        res: Result<String, SendFailure>,
        cx: &mut Context<Self>,
    ) {
        let active = self.in_flight.as_ref().is_some_and(|(id, _)| *id == req_id);
        if !active {
            return;
        }
        self.in_flight = None;
        match res {
            Ok(reply) => {
                if let Some(pending) = self.pending_user.take() {
                    commit_turn(&mut self.messages, pending.ui_message, reply);
                }
                trim_chat_history(&mut self.messages, MAX_CHAT_HISTORY);
                self.error = None;
            }
            Err(SendFailure::Ai(AiError::Cancelled)) => {
                self.restore_pending_turn(cx);
                self.error = Some("Request cancelled.".into());
            }
            Err(SendFailure::Ai(e)) => {
                self.restore_pending_turn(cx);
                self.error = Some(e.to_string());
            }
            Err(SendFailure::NeedsUnlock(msg)) => {
                self.restore_pending_turn(cx);
                self.error = Some(msg);
                cx.emit(AiPanelEvent::OpenDialog(DialogKind::Unlock {
                    reason: "Unlock to read your saved AI API key.".into(),
                }));
            }
            Err(SendFailure::MissingKey(msg)) => {
                self.restore_pending_turn(cx);
                self.error = Some(msg);
            }
            Err(SendFailure::Message(msg)) => {
                self.restore_pending_turn(cx);
                self.error = Some(msg);
            }
        }
        cx.notify();
    }

    fn restore_pending_turn(&mut self, cx: &mut Context<Self>) {
        if let Some(pending) = self.pending_user.take() {
            let field = self.prompt.read(cx).text();
            match park_failed_prompt(field, pending.restore_prompt, &mut self.unsent) {
                Parked::Field(text) => self.prompt.update(cx, |f, cx| f.set_text(&text, cx)),
                Parked::Kept => {}
                Parked::KeptDroppedOldest => self.unsent_dropped = true,
            }
        }
    }

    fn restore_unsent(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.unsent.len() {
            return;
        }
        let text = self.unsent.remove(index);
        let field = self.prompt.read(cx).text();
        let merged = restored_field_text(field, &text);
        self.prompt.update(cx, |f, cx| f.set_text(&merged, cx));
        cx.notify();
    }

    fn cancel_in_flight(&mut self, cx: &mut Context<Self>) {
        if let Some((_, flag)) = self.in_flight.take() {
            flag.store(true, Ordering::SeqCst);
            self.restore_pending_turn(cx);
            self.error = Some("Request cancelled.".into());
            cx.notify();
        }
    }

    fn clear_history(&mut self, cx: &mut Context<Self>) {
        if let Some((_, cancel)) = self.in_flight.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.pending_user = None;
        self.unsent.clear();
        self.unsent_dropped = false;
        self.messages.clear();
        self.error = None;
        self.mcp_output = None;
        self.clear_gen = self.clear_gen.wrapping_add(1);
        self.mcp_output_gen = self.mcp_output_gen.wrapping_add(1);
        cx.notify();
    }

    fn load_mcp_tools(&mut self, cfg: McpServerConfig, cx: &mut Context<Self>) {
        if !cfg.may_spawn() {
            self.error =
                Some("MCP server must be confirmed and enabled in Manage MCP servers.".into());
            cx.notify();
            return;
        }
        if self.mcp_busy.is_busy(&cfg.id) {
            return;
        }
        let id = cfg.id.clone();
        let id_done = id.clone();
        let expected_key = cfg.execution_fingerprint();
        let mgr = crate::window_hub::mcp_clients(cx);
        self.mcp_busy.begin(&id, McpWork::Listing);
        self.error = None;
        cx.notify();

        crate::window_hub::run_mcp_client_bg(
            cx,
            move || -> Result<Vec<McpToolInfo>, String> {
                if let Some(mgr) = mgr {
                    mgr.list_tools(&cfg).map_err(|e| e.to_string())
                } else {
                    let mut client = McpClient::connect_stdio(&cfg, MCP_INITIALIZE_TIMEOUT)
                        .map_err(|e| e.to_string())?;
                    client.list_tools().map_err(|e| e.to_string())
                }
            },
            move |this, res, cx| {
                this.finish_load_mcp_tools(&id_done, &expected_key, res, cx);
            },
        );
    }

    fn finish_load_mcp_tools(
        &mut self,
        id: &str,
        expected_key: &McpExecutionKey,
        res: Result<Vec<McpToolInfo>, String>,
        cx: &mut Context<Self>,
    ) {
        self.mcp_busy.end(id, McpWork::Listing);
        let settings = crate::app::settings(cx);
        let still_valid = load_servers(&settings)
            .into_iter()
            .any(|s| s.id == id && s.may_spawn() && s.execution_fingerprint() == *expected_key);
        if !still_valid {
            self.mcp_tools.remove(id);
            cx.notify();
            return;
        }
        match res {
            Ok(tools) => {
                self.mcp_tools.insert(
                    id.to_string(),
                    LoadedTools {
                        exec_key: expected_key.clone(),
                        tools,
                    },
                );
            }
            Err(err) => {
                self.error = Some(format!("MCP tools error: {err}"));
            }
        }
        cx.notify();
    }

    fn load_mcp_resources(&mut self, cfg: McpServerConfig, cx: &mut Context<Self>) {
        if !cfg.may_spawn() {
            self.error =
                Some("MCP server must be confirmed and enabled in Manage MCP servers.".into());
            cx.notify();
            return;
        }
        if self.mcp_busy.is_busy(&cfg.id) {
            return;
        }
        let id = cfg.id.clone();
        let id_done = id.clone();
        let expected_key = cfg.execution_fingerprint();
        let mgr = crate::window_hub::mcp_clients(cx);
        self.mcp_busy.begin(&id, McpWork::ListingResources);
        self.error = None;
        cx.notify();

        crate::window_hub::run_mcp_client_bg(
            cx,
            move || -> Result<Vec<McpResourceInfo>, String> {
                if let Some(mgr) = mgr {
                    mgr.list_resources(&cfg).map_err(|e| e.to_string())
                } else {
                    let mut client = McpClient::connect_stdio(&cfg, MCP_INITIALIZE_TIMEOUT)
                        .map_err(|e| e.to_string())?;
                    client.list_resources().map_err(|e| e.to_string())
                }
            },
            move |this, res, cx| {
                this.finish_load_mcp_resources(&id_done, &expected_key, res, cx);
            },
        );
    }

    fn finish_load_mcp_resources(
        &mut self,
        id: &str,
        expected_key: &McpExecutionKey,
        res: Result<Vec<McpResourceInfo>, String>,
        cx: &mut Context<Self>,
    ) {
        self.mcp_busy.end(id, McpWork::ListingResources);
        let settings = crate::app::settings(cx);
        let still_valid = load_servers(&settings)
            .into_iter()
            .any(|s| s.id == id && s.may_spawn() && s.execution_fingerprint() == *expected_key);
        if !still_valid {
            self.mcp_resources.remove(id);
            cx.notify();
            return;
        }
        match res {
            Ok(resources) => {
                if resources.is_empty() {
                    self.error = Some("MCP server advertised 0 resources.".into());
                }
                self.mcp_resources.insert(
                    id.to_string(),
                    LoadedResources {
                        exec_key: expected_key.clone(),
                        resources,
                    },
                );
            }
            Err(err) => {
                self.error = Some(format!("MCP resources error: {err}"));
            }
        }
        cx.notify();
    }

    fn confirm_mcp_read_resource(
        &mut self,
        cfg: McpServerConfig,
        resource: McpResourceInfo,
        cx: &mut Context<Self>,
    ) {
        let settings = crate::app::settings(cx);
        let Some(cfg) = load_servers(&settings)
            .into_iter()
            .find(|s| s.id == cfg.id && s.may_spawn())
        else {
            self.mcp_resources.remove(&cfg.id);
            self.error = Some("MCP server must be confirmed and enabled first.".into());
            cx.notify();
            return;
        };
        if self.mcp_busy.is_busy(&cfg.id) {
            return;
        }
        let cmd_line = if cfg.args.is_empty() {
            cfg.command.clone()
        } else {
            format!("{} {}", cfg.command, cfg.args.join(" "))
        };
        let this = cx.entity();
        let resource_uri = resource.uri.clone();
        let resource_name = resource.name.clone();
        let spec = ConfirmSpec {
            title: format!(
                "Read MCP resource \"{}\"?",
                display_text(&resource_name, 50)
            ),
            message: format!(
                "Read resource \"{}\" from MCP server \"{}\"?",
                display_text(&resource_name, 60),
                display_text(&cfg.name, 60),
            ),
            confirm_label: "Read resource".into(),
            cancel_label: None,
            danger: true,
            starts_on_confirm: false,
            unattended: false,
            quiet_period: false,
            alt: None,
            details: vec![
                DetailLine {
                    label: "Server".into(),
                    text: display_text(&cfg.name, 80),
                    danger: false,
                },
                DetailLine {
                    label: "Server command".into(),
                    text: display_text(&cmd_line, 200),
                    danger: true,
                },
                DetailLine {
                    label: "Resource URI".into(),
                    text: display_text(&resource_uri, 240),
                    danger: false,
                },
            ],
            require_phrase: None,
            then: Rc::new(move |_w, cx| {
                let cfg = cfg.clone();
                let resource_uri = resource_uri.clone();
                let resource_name = resource_name.clone();
                this.update(cx, |panel, cx| {
                    panel.invoke_mcp_read_resource(cfg, resource_uri, resource_name, cx);
                });
            }),
        };
        cx.emit(AiPanelEvent::OpenDialog(DialogKind::Confirm(spec)));
    }

    fn invoke_mcp_read_resource(
        &mut self,
        cfg: McpServerConfig,
        uri: String,
        resource_name: String,
        cx: &mut Context<Self>,
    ) {
        let settings = crate::app::settings(cx);
        let Some(current) = load_servers(&settings)
            .into_iter()
            .find(|s| s.id == cfg.id && s.may_spawn())
        else {
            self.mcp_resources.remove(&cfg.id);
            self.error =
                Some("MCP server was disabled or removed before reading the resource.".into());
            cx.notify();
            return;
        };
        if !current.same_execution_config(&cfg) {
            self.error = Some(
                "MCP server configuration changed before reading the resource; confirm again."
                    .into(),
            );
            cx.notify();
            return;
        }
        if self.mcp_busy.is_busy(&current.id) {
            return;
        }
        let id_done = current.id.clone();
        let source = display_text(&format!("{} / {}", current.name, resource_name), 80);
        let mgr = crate::window_hub::mcp_clients(cx);
        self.mcp_busy.begin(&current.id, McpWork::ReadingResource);
        self.mcp_output_gen = self.mcp_output_gen.wrapping_add(1);
        let clear_gen = self.clear_gen;
        let output_gen = self.mcp_output_gen;
        self.error = None;
        cx.notify();

        crate::window_hub::run_mcp_client_bg(
            cx,
            move || -> Result<nekoterm_core::mcp::McpToolResult, String> {
                if let Some(mgr) = mgr {
                    mgr.read_resource(&current, &uri).map_err(|e| e.to_string())
                } else {
                    let mut client = McpClient::connect_stdio(&current, MCP_INITIALIZE_TIMEOUT)
                        .map_err(|e| e.to_string())?;
                    client.read_resource(&uri).map_err(|e| e.to_string())
                }
            },
            move |this, res, cx| {
                this.finish_invoke_mcp_read_resource(
                    &id_done, clear_gen, output_gen, source, res, cx,
                );
            },
        );
    }

    fn finish_invoke_mcp_read_resource(
        &mut self,
        id: &str,
        clear_gen: u64,
        output_gen: u64,
        source: String,
        res: Result<nekoterm_core::mcp::McpToolResult, String>,
        cx: &mut Context<Self>,
    ) {
        self.mcp_busy.end(id, McpWork::ReadingResource);
        match check_mcp_result_freshness(
            McpResultKind::ResourceRead,
            clear_gen == self.clear_gen,
            output_gen == self.mcp_output_gen,
        ) {
            McpResultDrop::Cleared(note) => {
                self.error = Some(note);
                cx.notify();
                return;
            }
            McpResultDrop::Superseded => {
                cx.notify();
                return;
            }
            McpResultDrop::Current => {}
        }
        match res {
            Ok(out) => {
                self.mcp_output = Some(McpOutput {
                    text: out.text,
                    is_error: out.is_error,
                    truncated: out.truncated,
                    source,
                });
            }
            Err(err) => {
                self.error = Some(format!("MCP resource read failed: {err}"));
            }
        }
        cx.notify();
    }

    fn insert_mcp_output_into_chat(&mut self, cx: &mut Context<Self>) {
        let Some(output) = self.mcp_output.clone() else {
            return;
        };
        let existing = self.prompt.read(cx).text().to_string();
        let merged = append_mcp_output_to_composer(&existing, &output);
        self.prompt.update(cx, |f, cx| f.set_text(&merged, cx));
        cx.notify();
    }

    fn confirm_mcp_tool_call(
        &mut self,
        cfg: McpServerConfig,
        tool: McpToolInfo,
        cx: &mut Context<Self>,
    ) {
        let settings = crate::app::settings(cx);
        let Some(cfg) = load_servers(&settings)
            .into_iter()
            .find(|s| s.id == cfg.id && s.may_spawn())
        else {
            self.mcp_tools.remove(&cfg.id);
            self.error = Some("MCP server must be confirmed and enabled first.".into());
            cx.notify();
            return;
        };
        if self.mcp_busy.is_busy(&cfg.id) {
            return;
        }
        let raw_args = self.mcp_args.read(cx).text().trim().to_string();
        let parsed_args: serde_json::Value = if raw_args.is_empty() {
            serde_json::json!({})
        } else {
            match serde_json::from_str::<serde_json::Value>(&raw_args) {
                Ok(v) if v.is_object() => v,
                _ => {
                    self.error = Some("MCP tool arguments must be a JSON object (e.g. {}).".into());
                    cx.notify();
                    return;
                }
            }
        };
        let args_pretty =
            serde_json::to_string_pretty(&parsed_args).unwrap_or_else(|_| "{}".into());
        let cmd_line = if cfg.args.is_empty() {
            cfg.command.clone()
        } else {
            format!("{} {}", cfg.command, cfg.args.join(" "))
        };
        let this = cx.entity();
        let tool_name = tool.name.clone();
        let spec = ConfirmSpec {
            title: format!("Run MCP tool \"{}\"?", display_text(&tool.name, 50)),
            message: format!(
                "Invoke tool \"{}\" on MCP server \"{}\"?",
                display_text(&tool.name, 60),
                display_text(&cfg.name, 60),
            ),
            confirm_label: "Run tool".into(),
            cancel_label: None,
            danger: true,
            starts_on_confirm: false,
            unattended: false,
            quiet_period: false,
            alt: None,
            details: vec![
                DetailLine {
                    label: "Server command".into(),
                    text: display_text(&cmd_line, 200),
                    danger: true,
                },
                DetailLine {
                    label: "Tool".into(),
                    text: display_text(&tool_name, 100),
                    danger: false,
                },
                DetailLine {
                    label: "Arguments".into(),
                    text: display_text(&args_pretty, 300),
                    danger: false,
                },
            ],
            require_phrase: None,
            then: Rc::new(move |_w, cx| {
                let cfg = cfg.clone();
                let tool_name = tool_name.clone();
                let parsed_args = parsed_args.clone();
                this.update(cx, |panel, cx| {
                    panel.invoke_mcp_tool(cfg, tool_name, parsed_args, cx);
                });
            }),
        };
        cx.emit(AiPanelEvent::OpenDialog(DialogKind::Confirm(spec)));
    }

    fn invoke_mcp_tool(
        &mut self,
        cfg: McpServerConfig,
        tool_name: String,
        args: serde_json::Value,
        cx: &mut Context<Self>,
    ) {
        let settings = crate::app::settings(cx);
        let Some(current) = load_servers(&settings)
            .into_iter()
            .find(|s| s.id == cfg.id && s.may_spawn())
        else {
            self.mcp_tools.remove(&cfg.id);
            self.error = Some("MCP server was disabled or removed before the tool ran.".into());
            cx.notify();
            return;
        };
        if !current.same_execution_config(&cfg) {
            self.error =
                Some("MCP server configuration changed before the tool ran; confirm again.".into());
            cx.notify();
            return;
        }
        if self.mcp_busy.is_busy(&current.id) {
            return;
        }
        let id_done = current.id.clone();
        let source = display_text(&format!("{} / {}", current.name, tool_name), 80);
        let mgr = crate::window_hub::mcp_clients(cx);
        self.mcp_busy.begin(&current.id, McpWork::Calling);
        self.mcp_output_gen = self.mcp_output_gen.wrapping_add(1);
        let clear_gen = self.clear_gen;
        let output_gen = self.mcp_output_gen;
        self.error = None;
        cx.notify();

        crate::window_hub::run_mcp_client_bg(
            cx,
            move || -> Result<nekoterm_core::mcp::McpToolResult, String> {
                if let Some(mgr) = mgr {
                    mgr.call_tool(&current, &tool_name, args)
                        .map_err(|e| e.to_string())
                } else {
                    let mut client = McpClient::connect_stdio(&current, MCP_INITIALIZE_TIMEOUT)
                        .map_err(|e| e.to_string())?;
                    client
                        .call_tool(&tool_name, args)
                        .map_err(|e| e.to_string())
                }
            },
            move |this, res, cx| {
                this.finish_invoke_mcp_tool(&id_done, clear_gen, output_gen, source, res, cx);
            },
        );
    }

    fn finish_invoke_mcp_tool(
        &mut self,
        id: &str,
        clear_gen: u64,
        output_gen: u64,
        source: String,
        res: Result<nekoterm_core::mcp::McpToolResult, String>,
        cx: &mut Context<Self>,
    ) {
        self.mcp_busy.end(id, McpWork::Calling);
        match check_mcp_result_freshness(
            McpResultKind::Tool,
            clear_gen == self.clear_gen,
            output_gen == self.mcp_output_gen,
        ) {
            McpResultDrop::Cleared(note) => {
                self.error = Some(note);
                cx.notify();
                return;
            }
            McpResultDrop::Superseded => {
                cx.notify();
                return;
            }
            McpResultDrop::Current => {}
        }
        match res {
            Ok(out) => {
                self.mcp_output = Some(McpOutput {
                    text: out.text,
                    is_error: out.is_error,
                    truncated: out.truncated,
                    source,
                });
            }
            Err(err) => {
                self.error = Some(format!("MCP tool failed: {err}"));
            }
        }
        cx.notify();
    }

    fn on_capture_key(&mut self, ev: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if ev.keystroke.key == "escape"
            && ev.keystroke.modifiers.shift
            && !ev.keystroke.modifiers.control
            && !ev.keystroke.modifiers.alt
        {
            // Keep Shift+Esc from reaching TextField as FieldEvent::Cancel; only plain Esc closes.
            cx.stop_propagation();
        }
    }

    fn on_key(&mut self, ev: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if ev.keystroke.key == "escape"
            && !ev.keystroke.modifiers.control
            && !ev.keystroke.modifiers.alt
            && !ev.keystroke.modifiers.shift
        {
            cx.emit(AiPanelEvent::Close);
            cx.stop_propagation();
        }
    }
}

enum SendFailure {
    Ai(AiError),
    NeedsUnlock(String),
    MissingKey(String),
    Message(String),
}

/// The key an `Env` key source supplies: the trimmed variable, or a refusal naming the variable.
/// An unset, non-Unicode or blank variable must never turn into an unauthenticated request; only
/// `AiKeySource::None` sends without a key.
fn env_key_material(
    raw: Result<String, std::env::VarError>,
) -> Result<Zeroizing<String>, SendFailure> {
    match raw {
        Ok(s) if !s.trim().is_empty() => Ok(Zeroizing::new(s.trim().to_string())),
        Ok(_) => Err(SendFailure::MissingKey(format!(
            "The {AI_ENV_VAR} environment variable is empty. Set it and restart NekoTerm, or pick another key source in Settings."
        ))),
        Err(std::env::VarError::NotUnicode(_)) => Err(SendFailure::MissingKey(format!(
            "The {AI_ENV_VAR} environment variable is not valid text (not Unicode). Fix it and restart NekoTerm, or pick another key source in Settings."
        ))),
        Err(std::env::VarError::NotPresent) => Err(SendFailure::MissingKey(format!(
            "The key source is the {AI_ENV_VAR} environment variable, but it is not set. Set it and restart NekoTerm, or pick another key source in Settings."
        ))),
    }
}

/// How many unsent prompts the panel keeps; the oldest is dropped past this.
const MAX_UNSENT: usize = 5;

/// Where a failed or cancelled turn's prompt went.
#[derive(Debug, PartialEq, Eq)]
enum Parked {
    /// Back into the (empty) field: the text to set.
    Field(String),
    /// Kept in the unsent list.
    Kept,
    /// Kept in the unsent list; the oldest entry was dropped to stay within `MAX_UNSENT`.
    KeptDroppedOldest,
}

/// Where a failed or cancelled turn's prompt goes: back into the field when the field is empty,
/// otherwise kept in `unsent` so typing meanwhile never drops it.
fn park_failed_prompt(field: &str, restore: String, unsent: &mut Vec<String>) -> Parked {
    if field.trim().is_empty() {
        return Parked::Field(restore);
    }
    unsent.push(restore);
    if unsent.len() > MAX_UNSENT {
        unsent.remove(0);
        Parked::KeptDroppedOldest
    } else {
        Parked::Kept
    }
}

/// The field text after restoring an unsent prompt: appended to what is typed, never replacing it.
fn restored_field_text(field: &str, unsent: &str) -> String {
    if field.trim().is_empty() {
        unsent.to_string()
    } else {
        format!("{}\n\n{}", field.trim_end(), unsent)
    }
}

/// Format a sanitized, bounded MCP output snippet and append it to the AI prompt composer
/// without overwriting what the user has already typed.
fn append_mcp_output_to_composer(existing: &str, output: &McpOutput) -> String {
    let clean = nekoterm_core::mcp::strip_ansi_and_sanitize(&output.text);
    let (bounded, cut) = nekoterm_core::mcp::cap_utf8_head(clean.trim(), MAX_CONTEXT_BYTES);
    let source = display_text(&output.source, 80);
    let note = if cut || output.truncated {
        " (truncated)"
    } else {
        ""
    };
    let snippet = format!("[MCP output: {source}{note}]\n```\n{bounded}\n```");
    if existing.trim().is_empty() {
        snippet
    } else {
        format!("{}\n\n{snippet}", existing.trim_end())
    }
}
enum KeyMaterial {
    Owned(Zeroizing<String>),
    Leased(Arc<nekoterm_store::lease::Leased<Zeroizing<String>>>),
}

fn trim_chat_history(messages: &mut Vec<UiChatMessage>, max: usize) {
    if messages.len() > max {
        let drop_n = messages.len() - max;
        messages.drain(0..drop_n);
    }
    while messages.first().is_some_and(|m| m.role != "user") {
        messages.remove(0);
    }
}

/// Sanitize assistant/user chat prose for display: preserves `\n`, normalizes `\r`, turns `\t`
/// into space, and strips control, BiDi, and invisible format characters.
pub(crate) fn sanitize_chat_text(s: &str) -> String {
    let normalized = s.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(normalized.len());
    for c in normalized.chars() {
        if c == '\n' {
            out.push('\n');
        } else if c == '\t' {
            out.push(' ');
        } else if c.is_control() || crate::quick_review::is_invisible(c) {
            continue;
        } else {
            out.push(c);
        }
    }
    out
}

/// Format an extracted shell command preview safely: keeps `\n` and plain `' '`, while writing
/// out tabs, control characters, BiDi overrides, and invisible characters as `⟦U+XXXX⟧`.
pub(crate) fn format_command_preview(cmd: &str) -> String {
    let normalized = cmd.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(normalized.len());
    for c in normalized.chars() {
        if c == '\n' || c == ' ' {
            out.push(c);
        } else if c == '\t' {
            out.push_str("\u{27E6}tab\u{27E7}");
        } else if c.is_control() || crate::quick_review::is_invisible(c) {
            out.push_str(&format!("\u{27E6}U+{:04X}\u{27E7}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

/// Marker put where the start of an over-long terminal context was cut off.
const CONTEXT_CUT_MARKER: &str = "[earlier output omitted]\n";

/// At most `max_bytes` of `s`, counting the marker. What matters in terminal output (the error, the
/// prompt, the last lines) is at the end, so the END is kept and the start is cut, never in the
/// middle of a character.
fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let keep = max_bytes.saturating_sub(CONTEXT_CUT_MARKER.len());
    let mut start = s.len() - keep;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    format!("{CONTEXT_CUT_MARKER}{}", &s[start..])
}

impl Render for AiPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        self.prompt.update(cx, |f, _| f.set_palette(p));
        self.mcp_args.update(cx, |f, _| f.set_palette(p));

        let settings = crate::app::settings(cx);
        let (provider, endpoint, model, _) = read_ai_settings(&settings);
        let current_fp = ProviderFingerprint::new(provider, &endpoint, &model);
        let enabled_servers: Vec<McpServerConfig> = load_servers(&settings)
            .into_iter()
            .filter(|s| s.may_spawn())
            .collect();

        let header = div()
            .flex_none()
            .hbox_center()
            .justify_between()
            .gap(px(6.0))
            .px(px(10.0))
            .py(px(8.0))
            .border_b_1()
            .border_color(hsla(p.border))
            .child(
                div()
                    .vbox()
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(T_BODY))
                            .text_color(hsla(p.text))
                            .child("AI Assistant"),
                    )
                    .child(
                        div()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.text_dim))
                            .truncate()
                            .child(header_subtitle(provider, &endpoint, &model)),
                    ),
            )
            .child(
                div()
                    .hbox()
                    .gap(px(4.0))
                    .child(
                        Btn::ghost("ai-clear", "Clear", &p)
                            .enabled(
                                !self.messages.is_empty()
                                    || self.pending_user.is_some()
                                    || !self.unsent.is_empty()
                                    || self.mcp_output.is_some(),
                            )
                            .on(cx.listener(|this, _e, _w, cx| this.clear_history(cx))),
                    )
                    .child(
                        Btn::ghost("ai-close", "×", &p)
                            .on(cx.listener(|_this, _e, _w, cx| cx.emit(AiPanelEvent::Close))),
                    ),
            );

        let mut history = scroll_container("ai-history", &self.scroll, &p)
            .flex_1()
            .min_h_0()
            .vbox()
            .gap(px(8.0))
            .p(px(10.0));

        if provider == AiProvider::Disabled {
            history = history.child(
                div()
                    .vbox()
                    .gap(px(6.0))
                    .p(px(8.0))
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(hsla(p.border))
                    .bg(hsla(p.input_bg))
                    .child(message(
                        "AI Assistant is disabled by default. Configure a local or HTTPS provider in Settings.",
                        p.text_dim,
                    ))
                    .child(Btn::secondary("ai-open-settings", "Configure in Settings...", &p).on(cx.listener(|_t, _e, _w, cx| {
                            cx.emit(AiPanelEvent::OpenSettings(SettingsSection::Ai))
                        }))),
            );
        }

        if self.messages.is_empty()
            && self.pending_user.is_none()
            && provider != AiProvider::Disabled
        {
            history = history.child(message(
                "Ask a shell or operations question. Suggested commands never run without your confirmation.",
                p.text_dim,
            ));
        }

        let separator = |text: String| {
            div()
                .text_size(px(T_CAPTION))
                .text_color(hsla(p.text_dim))
                .child(sanitize_chat_text(&text))
        };
        let mut prev_fp: Option<&ProviderFingerprint> = None;
        for (mi, msg) in self
            .messages
            .iter()
            .chain(self.pending_user.as_ref().map(|p| &p.ui_message))
            .enumerate()
        {
            if let Some(prev) = prev_fp
                && prev != &msg.fingerprint
            {
                history = history.child(separator(provider_change_notice(prev, &msg.fingerprint)));
            }
            prev_fp = Some(&msg.fingerprint);
            let is_user = msg.role == "user";
            let mut card = div()
                .vbox()
                .gap(px(6.0))
                .p(px(8.0))
                .rounded(px(R_CONTROL))
                .border_1()
                .border_color(hsla(if is_user { p.accent } else { p.border }))
                .bg(hsla(if is_user { p.raised } else { p.input_bg }))
                .child(
                    div()
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(p.text_dim))
                        .child(if is_user { "You" } else { "Assistant" }),
                )
                .child(
                    div()
                        .text_size(px(T_SMALL))
                        .text_color(hsla(p.text))
                        .child(sanitize_chat_text(&msg.text)),
                );

            for (ci, cmd) in msg.commands.iter().enumerate() {
                let cmd_insert = cmd.command.clone();
                let cmd_run = cmd.command.clone();
                card = card.child(
                    div()
                        .vbox()
                        .gap(px(4.0))
                        .p(px(6.0))
                        .rounded(px(R_CONTROL))
                        .border_1()
                        .border_color(hsla(p.border))
                        .bg(hsla(p.panel))
                        .child(
                            div()
                                .text_size(px(T_CAPTION))
                                .text_color(hsla(p.text_dim))
                                .child(format!("Command ({})", display_text(&cmd.language, 24))),
                        )
                        .child(
                            div()
                                .text_size(px(T_SMALL))
                                .text_color(hsla(p.text))
                                .child(format_command_preview(&cmd.command)),
                        )
                        .child(
                            div()
                                .hbox()
                                .gap(px(6.0))
                                .child(
                                    Btn::secondary(
                                        gpui::ElementId::Name(format!("ai-ins-{mi}-{ci}").into()),
                                        "Insert (no Enter)",
                                        &p,
                                    )
                                    .on(cx.listener(
                                        move |_t, _e, _w, cx| {
                                            cx.emit(AiPanelEvent::InsertCommand(cmd_insert.clone()))
                                        },
                                    )),
                                )
                                .child(
                                    Btn::danger(
                                        gpui::ElementId::Name(format!("ai-run-{mi}-{ci}").into()),
                                        "Run in terminal...",
                                        &p,
                                    )
                                    .on(cx.listener(
                                        move |_t, _e, _w, cx| {
                                            cx.emit(AiPanelEvent::RunCommand(cmd_run.clone()))
                                        },
                                    )),
                                ),
                        ),
                );
            }
            history = history.child(card);
        }
        if provider != AiProvider::Disabled
            && let Some(prev) = prev_fp
            && prev != &current_fp
        {
            history = history.child(separator(provider_change_notice(prev, &current_fp)));
        }

        // MCP tools strip inside the panel (bounded height & scrollable so tools never crush chat history).
        let mut mcp_strip = scroll_container("ai-mcp-strip", &self.mcp_scroll, &p)
            .max_h(px(96.0))
            .flex_none()
            .vbox()
            .gap(px(6.0))
            .px(px(10.0))
            .py(px(8.0))
            .border_t_1()
            .border_color(hsla(p.border))
            .child(
                div()
                    .hbox_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.text_dim))
                            .child("MCP Tools (explicit confirmation required)"),
                    )
                    .child(
                        Btn::ghost("ai-mcp-manage", "Manage...", &p)
                            .on(cx.listener(|_t, _e, _w, cx| cx.emit(AiPanelEvent::ManageMcp))),
                    ),
            );

        if enabled_servers.is_empty() {
            mcp_strip = mcp_strip.child(
                div()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child("No enabled MCP servers."),
            );
        } else {
            mcp_strip = mcp_strip.child(self.mcp_args.clone());
            for (si, srv) in enabled_servers.iter().enumerate() {
                let srv_load = srv.clone();
                let srv_res = srv.clone();
                let work = self.mcp_busy.of(&srv.id);
                let loading = work.is_some();
                let srv_row = div()
                    .hbox_center()
                    .justify_between()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.text))
                            .truncate()
                            .child(display_text(&srv.name, 40)),
                    )
                    .child(
                        div()
                            .hbox()
                            .gap(px(4.0))
                            .child(
                                Btn::secondary(
                                    gpui::ElementId::Name(format!("ai-mcp-load-{si}").into()),
                                    match work {
                                        Some(McpWork::Listing) => "Loading...",
                                        Some(McpWork::Calling) => "Running a tool...",
                                        _ => "Load tools",
                                    },
                                    &p,
                                )
                                .enabled(!loading)
                                .on(cx.listener(
                                    move |this, _e, _w, cx| {
                                        this.load_mcp_tools(srv_load.clone(), cx);
                                    },
                                )),
                            )
                            .child(
                                Btn::secondary(
                                    gpui::ElementId::Name(format!("ai-mcp-res-{si}").into()),
                                    match work {
                                        Some(McpWork::ListingResources) => "Loading...",
                                        Some(McpWork::ReadingResource) => "Reading...",
                                        _ => "Resources",
                                    },
                                    &p,
                                )
                                .enabled(!loading)
                                .on(cx.listener(
                                    move |this, _e, _w, cx| {
                                        this.load_mcp_resources(srv_res.clone(), cx);
                                    },
                                )),
                            ),
                    );
                mcp_strip = mcp_strip.child(srv_row);
                if let Some(loaded) = self.mcp_tools.get(&srv.id).filter(|l| l.is_current(srv)) {
                    let mut tools_wrap = div().hbox().flex_wrap().gap(px(4.0));
                    for (ti, tool) in loaded.tools.iter().enumerate() {
                        let srv_call = srv.clone();
                        let tool_call = tool.clone();
                        tools_wrap = tools_wrap.child(
                            Btn::secondary(
                                gpui::ElementId::Name(format!("ai-mcp-tool-{si}-{ti}").into()),
                                display_text(&tool.name, 32),
                                &p,
                            )
                            .enabled(!loading)
                            .on(cx.listener(
                                move |this, _e, _w, cx| {
                                    // Busy or not is decided in the call, as it is at the click.
                                    this.confirm_mcp_tool_call(
                                        srv_call.clone(),
                                        tool_call.clone(),
                                        cx,
                                    );
                                },
                            )),
                        );
                    }
                    mcp_strip = mcp_strip.child(tools_wrap);
                }
                if let Some(loaded) = self
                    .mcp_resources
                    .get(&srv.id)
                    .filter(|l| l.is_current(srv) && !l.resources.is_empty())
                {
                    let mut res_wrap = div().hbox().flex_wrap().gap(px(4.0));
                    for (ri, resource) in loaded.resources.iter().enumerate() {
                        let srv_read = srv.clone();
                        let res_read = resource.clone();
                        res_wrap = res_wrap.child(
                            Btn::secondary(
                                gpui::ElementId::Name(format!("ai-mcp-resource-{si}-{ri}").into()),
                                display_text(&resource.name, 28),
                                &p,
                            )
                            .enabled(!loading)
                            .on(cx.listener(
                                move |this, _e, _w, cx| {
                                    this.confirm_mcp_read_resource(
                                        srv_read.clone(),
                                        res_read.clone(),
                                        cx,
                                    );
                                },
                            )),
                        );
                    }
                    mcp_strip = mcp_strip.child(res_wrap);
                }
            }
        }

        if let Some(output) = &self.mcp_output {
            let (out, is_err) = (&output.text, &output.is_error);
            let copy_text = out.clone();
            mcp_strip = mcp_strip.child(
                div()
                    .vbox()
                    .gap(px(4.0))
                    .p(px(6.0))
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(hsla(if *is_err { p.danger } else { p.border }))
                    .bg(hsla(p.input_bg))
                    .child(
                        div()
                            .hbox()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_size(px(T_CAPTION))
                                    .text_color(hsla(if *is_err { p.danger } else { p.text_dim }))
                                    .child(output.title()),
                            )
                            .child(
                                div()
                                    .hbox()
                                    .gap(px(4.0))
                                    .child(
                                        Btn::ghost("ai-mcp-insert-chat", "Insert into chat", &p)
                                            .on(cx.listener(|this, _e, _w, cx| {
                                                this.insert_mcp_output_into_chat(cx);
                                            })),
                                    )
                                    .child(Btn::ghost("ai-mcp-copy", "Copy", &p).on(cx.listener(
                                        move |_t, _e, _w, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                copy_text.clone(),
                                            ));
                                            cx.emit(AiPanelEvent::Toast(
                                                ToastLevel::Info,
                                                "Copied MCP tool output.".into(),
                                            ));
                                        },
                                    ))),
                            ),
                    )
                    .child(
                        div()
                            .max_h(px(110.0))
                            .overflow_hidden()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.text))
                            .child(display_text(out, 600)),
                    ),
            );
        }

        let ctx_label = if self.attach.pane_private {
            "Attach terminal context (disabled in Private tabs)"
        } else {
            "Attach last command / visible context"
        };

        let mut composer = div()
            .flex_none()
            .vbox()
            .gap(px(6.0))
            .p(px(10.0))
            .border_t_1()
            .border_color(hsla(p.border))
            .child(checkbox(
                "ai-attach-context",
                ctx_label,
                self.wants_context(),
                !self.attach.pane_private,
                &p,
                cx.listener(|this, _e, _w, cx| {
                    if !this.attach.pane_private {
                        this.attach.toggle();
                        cx.notify();
                    }
                }),
            ))
            .child(self.prompt.clone());

        if self.unsent_dropped {
            composer = composer.child(
                div()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child(format!(
                        "Only the last {MAX_UNSENT} unsent prompts are kept; the oldest was dropped."
                    )),
            );
        }
        for (ui, text) in self.unsent.iter().enumerate() {
            composer = composer.child(
                div()
                    .vbox()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.text_dim))
                            .child("Not sent (the field was in use):"),
                    )
                    .child(
                        div()
                            .text_size(px(T_SMALL))
                            .text_color(hsla(p.text))
                            .child(sanitize_chat_text(&display_text(text, 200))),
                    )
                    .child(
                        div()
                            .hbox()
                            .gap(px(6.0))
                            .child(Btn::secondary(("ai-unsent-restore", ui), "Restore", &p).on(
                                cx.listener(move |this, _e, _w, cx| this.restore_unsent(ui, cx)),
                            ))
                            .child(Btn::ghost(("ai-unsent-drop", ui), "Discard", &p).on(
                                cx.listener(move |this, _e, _w, cx| {
                                    if ui < this.unsent.len() {
                                        this.unsent.remove(ui);
                                        cx.notify();
                                    }
                                }),
                            )),
                    ),
            );
        }

        if let Some(err) = &self.error {
            composer = composer.child(
                div()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.danger))
                    .child(crate::ui::display::message_text(err)),
            );
        }

        let sending = self.in_flight.is_some();
        let mut actions_row = div().hbox().justify_end().gap(px(6.0));
        if sending {
            actions_row = actions_row.child(
                Btn::secondary("ai-cancel", "Cancel", &p)
                    .on(cx.listener(|this, _e, _w, cx| this.cancel_in_flight(cx))),
            );
        }
        actions_row = actions_row.child(
            Btn::primary("ai-send", if sending { "Sending..." } else { "Send" }, &p)
                .enabled(!sending)
                .on(cx.listener(|this, _e, _w, cx| this.request_send(cx))),
        );
        composer = composer.child(actions_row);

        div()
            .id("ai-panel")
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::on_capture_key))
            .on_key_down(cx.listener(Self::on_key))
            .vbox()
            .size_full()
            // The chrome step: the right-hand drawer that holds it has no fill of its own, so
            // the panel follows the chrome opacity like the side areas (a window of its own is
            // filled solid underneath).
            .bg(p.chrome(p.panel))
            .border_l_1()
            .border_color(hsla(p.border))
            .text_color(hsla(p.text))
            .child(header)
            .child(history)
            .child(mcp_strip)
            .child(composer)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_context_limit_keeps_the_end_of_the_output() {
        let mut text = "start-of-output\n".to_string();
        text.push_str(&"x".repeat(3 * MAX_CONTEXT_BYTES));
        text.push_str("\nerror: the failure is here\n");
        let cut = truncate_utf8(&text, MAX_CONTEXT_BYTES);
        assert!(cut.len() <= MAX_CONTEXT_BYTES, "{}", cut.len());
        assert!(cut.contains("the failure is here"), "the end is kept");
        assert!(!cut.contains("start-of-output"), "the start is dropped");
        assert!(cut.contains("omitted"), "the cut is marked");
        // A multi-byte character at the cut is not split.
        let wide = "\u{3042}".repeat(MAX_CONTEXT_BYTES);
        assert!(truncate_utf8(&wide, MAX_CONTEXT_BYTES).len() <= MAX_CONTEXT_BYTES);
    }

    use super::*;

    #[test]
    fn env_key_missing_sends_nothing_and_names_the_variable() {
        use std::env::VarError;
        let cases = [
            (Err(VarError::NotPresent), "not set"),
            (Ok(String::new()), "empty"),
            (Ok("  \t ".to_string()), "empty"),
            (
                Err(VarError::NotUnicode(std::ffi::OsString::new())),
                "not valid text",
            ),
        ];
        for (raw, word) in cases {
            match env_key_material(raw) {
                Err(SendFailure::MissingKey(msg)) => {
                    assert!(msg.contains(AI_ENV_VAR), "names the variable: {msg}");
                    assert!(msg.contains("Settings"), "points to Settings: {msg}");
                    assert!(msg.contains(word), "{word}: {msg}");
                }
                _ => panic!("an unset, blank or non-Unicode variable must not send"),
            }
        }
        match env_key_material(Ok("  sk-test \n".into())) {
            Ok(k) => assert_eq!(k.as_str(), "sk-test"),
            Err(_) => panic!("a set variable is the key"),
        }
    }

    #[test]
    fn failed_turn_prompt_survives_new_typing() {
        let mut unsent = Vec::new();
        // The field is empty: the prompt goes back into it.
        assert_eq!(
            park_failed_prompt("  ", "first".into(), &mut unsent),
            Parked::Field("first".to_string())
        );
        assert!(unsent.is_empty());
        // The user typed something meanwhile: the prompt is kept as an unsent item, not dropped.
        assert_eq!(
            park_failed_prompt("new", "second".into(), &mut unsent),
            Parked::Kept
        );
        assert_eq!(unsent, vec!["second".to_string()]);
        // Restoring into a used field appends, so nothing is lost either way.
        assert_eq!(restored_field_text("new", "second"), "new\n\nsecond");
        assert_eq!(restored_field_text("", "second"), "second");
    }

    #[test]
    fn the_unsent_list_is_capped_and_says_the_oldest_went() {
        let mut unsent = Vec::new();
        for i in 0..MAX_UNSENT {
            assert_eq!(
                park_failed_prompt("typing", format!("p{i}"), &mut unsent),
                Parked::Kept
            );
        }
        assert_eq!(
            park_failed_prompt("typing", "newest".into(), &mut unsent),
            Parked::KeptDroppedOldest
        );
        assert_eq!(unsent.len(), MAX_UNSENT);
        assert_eq!(unsent.first().map(String::as_str), Some("p1"));
        assert_eq!(unsent.last().map(String::as_str), Some("newest"));
    }

    pub(super) fn test_msg(role: &'static str, text: impl Into<String>) -> UiChatMessage {
        let text: String = text.into();
        let f = ProviderFingerprint::new(AiProvider::OpenAiCompat, "https://e.example", "m");
        if role == "user" {
            UiChatMessage::user(text, false, false, f)
        } else {
            UiChatMessage::assistant(text, Vec::new(), f)
        }
    }

    fn mcp_server(cmd: &str, args: &[&str]) -> McpServerConfig {
        McpServerConfig {
            id: "s1".into(),
            name: "Local".into(),
            command: cmd.into(),
            args: args.iter().map(|a| a.to_string()).collect(),
            cwd: None,
            env: std::collections::BTreeMap::new(),
            enabled: true,
            confirmed: true,
        }
    }

    /// A tool or resource list belongs to the execution config (`command`, `args`, `cwd`, `env`)
    /// it was loaded with, not to the server's id: after any of them change the old listing is not
    /// offered, and the output box names where its text came from.
    #[test]
    fn a_tool_list_is_not_current_after_the_command_or_arguments_change() {
        let base = mcp_server("cmd1", &["--mcp"]);
        let loaded = LoadedTools {
            exec_key: base.execution_fingerprint(),
            tools: Vec::new(),
        };
        let loaded_res = LoadedResources {
            exec_key: base.execution_fingerprint(),
            resources: Vec::new(),
        };
        assert!(loaded.is_current(&base));
        assert!(loaded_res.is_current(&base));
        assert!(!loaded.is_current(&mcp_server("cmd2", &["--mcp"])));
        assert!(!loaded.is_current(&mcp_server("cmd1", &["--other"])));
        assert!(!loaded.is_current(&mcp_server("cmd1", &[])));

        let mut with_cwd = base.clone();
        with_cwd.cwd = Some("/tmp/other".into());
        assert!(!loaded.is_current(&with_cwd));
        assert!(!loaded_res.is_current(&with_cwd));

        let mut with_env = base.clone();
        with_env.env.insert("FOO".into(), "bar".into());
        assert!(!loaded.is_current(&with_env));
        assert!(!loaded_res.is_current(&with_env));

        let out = McpOutput {
            text: "t".into(),
            is_error: false,
            truncated: true,
            source: "Local / ping".into(),
        };
        let title = out.title();
        assert!(
            title.contains("Local / ping") && title.contains("truncated"),
            "{title}"
        );
        let whole = McpOutput {
            truncated: false,
            ..out
        };
        assert!(whole.title().contains("Local / ping"));
    }

    #[test]
    fn insert_mcp_output_appends_without_clobbering_and_sanitizes() {
        let out = McpOutput {
            text: "\x1b[32mline1\x1b[0m\nline2\u{202E}".into(),
            is_error: false,
            truncated: false,
            source: "Local / status".into(),
        };
        // Empty composer: inserts snippet cleanly without leading blank lines.
        let into_empty = append_mcp_output_to_composer("   ", &out);
        assert!(into_empty.starts_with("[MCP output: Local / status]\n```"));
        assert!(into_empty.contains("line1\nline2"));
        assert!(!into_empty.contains('\x1b'));
        assert!(!into_empty.contains('\u{202E}'));

        // Non-empty composer: preserves existing typed text and appends separated by blank line.
        let into_existing = append_mcp_output_to_composer("Please explain this:", &out);
        assert!(into_existing.starts_with("Please explain this:\n\n[MCP output: Local / status]"));
        assert!(into_existing.contains("line1\nline2"));

        // Oversized output is bounded cleanly and marked truncated.
        let huge = McpOutput {
            text: "z".repeat(MAX_CONTEXT_BYTES + 2048),
            is_error: false,
            truncated: false,
            source: "Local / big".into(),
        };
        let bounded = append_mcp_output_to_composer("", &huge);
        assert!(bounded.contains("(truncated)"), "{bounded}");
        assert!(bounded.len() <= MAX_CONTEXT_BYTES + 128);
    }

    /// Audit 3 P9: listing tools and running a tool are two kinds of busy, tracked apart per
    /// server. One ending never clears the other.
    #[test]
    fn mcp_busy_tracks_list_and_call_apart() {
        let mut b = McpBusy::default();
        assert!(!b.is_busy("s1"));
        assert!(b.begin("s1", McpWork::Listing));
        assert!(!b.begin("s1", McpWork::Calling), "one job per server");
        assert_eq!(b.of("s1"), Some(McpWork::Listing));
        assert!(
            !b.end("s1", McpWork::Calling),
            "a call ending is not the listing"
        );
        assert!(b.is_busy("s1"));
        assert!(b.end("s1", McpWork::Listing));
        assert!(b.begin("s1", McpWork::Calling));
        assert!(b.begin("s2", McpWork::Listing), "servers are independent");
        assert!(b.end("s1", McpWork::Calling));
        assert!(!b.is_busy("s1"));
    }

    #[test]
    fn a_dropped_tool_result_is_noted() {
        assert_eq!(
            check_mcp_result_freshness(McpResultKind::Tool, true, true),
            McpResultDrop::Current
        );
        // Superseded by a newer concurrent server call: dropped silently without claiming clear.
        assert_eq!(
            check_mcp_result_freshness(McpResultKind::Tool, true, false),
            McpResultDrop::Superseded
        );
        assert_eq!(
            check_mcp_result_freshness(McpResultKind::ResourceRead, true, false),
            McpResultDrop::Superseded
        );
        // Cleared history: reports the exact operation kind (tool vs resource read).
        match check_mcp_result_freshness(McpResultKind::Tool, false, false) {
            McpResultDrop::Cleared(n) => {
                assert!(
                    n.contains("MCP tool") && n.contains("history was cleared"),
                    "{n}"
                );
            }
            other => panic!("expected Cleared, got {other:?}"),
        }
        match check_mcp_result_freshness(McpResultKind::ResourceRead, false, false) {
            McpResultDrop::Cleared(n) => {
                assert!(
                    n.contains("MCP resource read") && n.contains("history was cleared"),
                    "{n}"
                );
            }
            other => panic!("expected Cleared, got {other:?}"),
        }
    }

    #[test]
    fn the_private_flag_reports_whether_it_changed() {
        let mut a = AttachChoice::default();
        assert!(!a.set_private(false));
        assert!(a.set_private(true));
        assert!(!a.set_private(true));
    }

    /// Audit 3 P10: Root pushes the Private flag to the panel from one method that runs on state
    /// changes, never from `render`.
    #[test]
    fn root_pushes_the_private_flag_from_its_sync_not_from_render() {
        // Every file of Root: root.rs and root/*.rs.
        let mut files = vec![("root.rs".to_string(), include_str!("root.rs").to_string())];
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/root");
        let mut stack = vec![dir];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).expect("root dir").flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    let text = std::fs::read_to_string(&p).expect("read");
                    files.push((p.display().to_string(), text));
                }
            }
        }
        let calls: usize = files
            .iter()
            .map(|(_, s)| s.matches(".set_pane_private(").count())
            .sum();
        assert_eq!(calls, 1, "one writer of the flag");
        let src = &files[0].1;
        let at = src.find("fn sync_ai_private").expect("sync_ai_private");
        let call = src
            .find(".set_pane_private(")
            .expect("the call is in root.rs");
        assert!(
            call > at && call - at < 600,
            "the one call is inside sync_ai_private"
        );
    }

    fn fp(provider: AiProvider, endpoint: &str, model: &str) -> ProviderFingerprint {
        ProviderFingerprint::new(provider, endpoint, model)
    }

    fn wire_text(m: &ChatMessage) -> String {
        format!("{m:?}")
    }

    #[test]
    fn ai_panel_does_not_resend_history_after_endpoint_change() {
        let old = fp(AiProvider::OpenAiCompat, "https://old.example/v1", "m1");
        let new = fp(AiProvider::OpenAiCompat, "https://new.example/v1", "m1");
        let history = vec![
            UiChatMessage::user("secret question".into(), false, false, old.clone()),
            UiChatMessage::assistant("old answer".into(), Vec::new(), old.clone()),
        ];
        let to_new = build_wire_messages(&history, &new, "next", None);
        let dump: String = to_new.iter().map(wire_text).collect();
        assert!(
            !dump.contains("secret question") && !dump.contains("old answer"),
            "{dump}"
        );
        assert_eq!(to_new.len(), 2, "system prompt and the new turn only");
        // Same fingerprint still sends the history.
        let to_old = build_wire_messages(&history, &old, "next", None);
        assert_eq!(to_old.len(), 4);
        // A model or provider change counts too.
        assert_ne!(
            old,
            fp(AiProvider::OpenAiCompat, "https://old.example/v1", "m2")
        );
        assert_ne!(
            old,
            fp(AiProvider::Anthropic, "https://old.example/v1", "m1")
        );
        let note = provider_change_notice(&old, &new);
        assert!(note.starts_with("Earlier messages were with "));
    }

    /// Only the endpoint changed: the separator names both ends (scheme, host and port only, never
    /// a path, user name or token), and the header shows where requests go.
    #[test]
    fn a_provider_change_line_names_the_endpoint_when_only_the_endpoint_changed() {
        let old = fp(AiProvider::OpenAiCompat, "https://old.example/v1", "m1");
        let new = fp(
            AiProvider::OpenAiCompat,
            "https://new.example:8443/secret/v1",
            "m1",
        );
        let note = provider_change_notice(&old, &new);
        assert!(
            note.contains("old.example") && note.contains("new.example:8443"),
            "{note}"
        );
        assert!(!note.contains("secret"), "no path: {note}");
        // Same endpoint (model changed): the model tells them apart, no endpoint noise.
        let other_model = fp(AiProvider::OpenAiCompat, "https://old.example/v1", "m2");
        assert!(!provider_change_notice(&old, &other_model).contains("old.example"));
        // A bracketed IPv6 loopback with and without a port keeps its origin.
        assert_eq!(endpoint_origin("http://[::1]:8080/v1"), "http://[::1]:8080");
        assert_eq!(endpoint_origin("http://[::1]/v1"), "http://[::1]");
        // Same host, another path: said, not printed.
        let other_path = fp(
            AiProvider::OpenAiCompat,
            "https://old.example/team-b/v1",
            "m1",
        );
        let note = provider_change_notice(&old, &other_path);
        assert!(
            note.contains("(different path)") && !note.contains("team-b"),
            "{note}"
        );
        // The header.
        let h = header_subtitle(
            AiProvider::OpenAiCompat,
            "https://new.example:8443/v1",
            "m1",
        );
        assert!(h.contains("new.example:8443"), "{h}");
        assert_eq!(header_subtitle(AiProvider::Disabled, "", ""), "Disabled");
    }

    /// An endpoint the validator refuses is never shown, whatever it carries.
    #[test]
    fn an_endpoint_with_a_token_in_it_shows_no_origin_and_no_at() {
        for raw in [
            "https://h.example/v1?key=TOKEN",
            "https://h.example/v1#TOKEN",
            "https://user:pa/ss@h.example/v1",
            "https://user:TOKEN@h.example/v1",
            "not a url TOKEN",
        ] {
            assert_eq!(endpoint_origin(raw), "", "{raw}");
            let a = fp(AiProvider::OpenAiCompat, raw, "m");
            let b = fp(AiProvider::OpenAiCompat, "https://ok.example/v1", "m");
            let note = provider_change_notice(&a, &b);
            assert!(!note.contains("TOKEN") && !note.contains("pa/ss"), "{note}");
            assert!(
                note.contains("with OpenAI-compatible / m;"),
                "no \" at \" for an unknown origin: {note}"
            );
            let h = header_subtitle(AiProvider::OpenAiCompat, raw, "m");
            assert!(!h.contains("TOKEN") && !h.contains("pa/ss"), "{h}");
        }
    }

    /// The transcript says when the terminal context was cut to its last 8 KiB, and that it went
    /// with that message only.
    #[test]
    fn a_cut_terminal_context_is_labelled_as_cut_and_as_this_message_only() {
        let f = fp(AiProvider::Anthropic, "https://api.example", "m");
        let big = format!("{}END", "x".repeat(3 * MAX_CONTEXT_BYTES));
        let cut = attach_context(&big, false).expect("context");
        assert!(cut.cut && cut.text.len() <= MAX_CONTEXT_BYTES);
        let (_, turn) = begin_turn(&[], &f, "why", Some(&cut));
        assert!(
            turn.text.contains("last 8 KiB") && turn.text.contains("this message only"),
            "{}",
            turn.text
        );
        // Text its source already cut to exactly the limit is still a cut context.
        let pre = attach_context(&"y".repeat(MAX_CONTEXT_BYTES), true).expect("context");
        assert!(pre.cut, "a source-cut context is labelled as cut");
        // A context that fits says so without the cut claim.
        let whole = attach_context("short", false).expect("context");
        assert!(!whole.cut);
        let (_, turn) = begin_turn(&[], &f, "why", Some(&whole));
        assert!(
            turn.text.contains("this message only") && !turn.text.contains("KiB"),
            "{}",
            turn.text
        );
        // Nothing attached, nothing said; blank screens attach nothing.
        assert!(attach_context("  \n ", false).is_none());
        let (_, turn) = begin_turn(&[], &f, "why", None);
        assert_eq!(turn.text, "why");
    }

    #[test]
    fn ai_panel_history_does_not_send_display_suffix() {
        let f = fp(AiProvider::Anthropic, "https://api.example", "m");
        let (first_wire, turn) = begin_turn(
            &[],
            &f,
            "why",
            attach_context("SCREEN-TEXT", false).as_ref(),
        );
        assert!(wire_text(&first_wire[1]).contains("SCREEN-TEXT"));
        assert!(turn.text.contains("terminal context"));
        assert!(turn.had_context);
        let mut history = Vec::new();
        commit_turn(&mut history, turn, "because".into());
        let (wire, _) = begin_turn(
            &history,
            &f,
            "again",
            attach_context("NEW-SCREEN", false).as_ref(),
        );
        let dump: String = wire.iter().map(wire_text).collect();
        assert!(!dump.contains("terminal context)"), "{dump}");
        assert!(!dump.contains("sent with this message only"), "{dump}");
        assert!(
            !dump.contains("SCREEN-TEXT"),
            "old context is replaced by a marker: {dump}"
        );
        assert!(dump.contains(CONTEXT_OMITTED_MARKER));
        assert!(
            dump.contains("NEW-SCREEN"),
            "the current turn keeps its context"
        );
    }

    #[test]
    fn ai_panel_fingerprint_ignores_trailing_slash_and_scheme_case() {
        let a = fp(AiProvider::OpenAiCompat, "https://api.example/v1", "m");
        assert_eq!(
            a,
            fp(AiProvider::OpenAiCompat, " https://api.example/v1/ ", " m ")
        );
        assert_eq!(
            a,
            fp(AiProvider::OpenAiCompat, "HTTPS://api.example/v1", "m")
        );
        assert_ne!(
            a,
            fp(AiProvider::OpenAiCompat, "https://api.example/v2", "m")
        );
    }

    #[test]
    fn ai_panel_reply_is_stamped_with_the_fingerprint_of_its_turn() {
        let sent_to = fp(AiProvider::OpenAiCompat, "https://old.example", "m1");
        let (_, turn) = begin_turn(&[], &sent_to, "q", None);
        // Settings changed while the request was in flight; the reply still belongs to `sent_to`.
        let mut history = Vec::new();
        commit_turn(&mut history, turn, "a".into());
        assert_eq!(history.len(), 2);
        assert!(history.iter().all(|m| m.fingerprint == sent_to));
        // The request for the new provider sees none of it.
        let now = fp(AiProvider::OpenAiCompat, "https://new.example", "m1");
        let (wire, _) = begin_turn(&history, &now, "q2", None);
        assert_eq!(wire.len(), 2);
    }
    #[test]
    fn ai_panel_attach_choice_survives_private_pane() {
        let mut a = AttachChoice::default();
        a.toggle();
        assert!(a.effective());
        a.set_private(true);
        assert!(!a.effective());
        a.toggle(); // ignored while private
        a.set_private(false);
        assert!(
            a.effective(),
            "the choice comes back after the private pane"
        );
        assert!(!should_attach(true, true, false));
        assert!(!should_attach(true, false, true));
        assert!(should_attach(true, false, false));
        assert!(!should_attach(false, false, false));
    }
    #[test]
    fn sanitize_chat_text_preserves_newlines_and_strips_bidi_and_controls() {
        let raw = "line1\u{202E}evil\nline2\u{200B}\u{2066}\x1b[31m\x07\tcol";
        let clean = sanitize_chat_text(raw);
        assert_eq!(clean, "line1evil\nline2[31m col");
        assert!(!clean.contains('\u{202E}'));
        assert!(!clean.contains('\u{200B}'));
        assert!(!clean.contains('\u{2066}'));
    }

    #[test]
    fn format_command_preview_escapes_bidi_and_invisible_chars_visibly() {
        let raw = "echo \u{202E}txt\tfoo\nrm -rf /tmp/x\u{200B}";
        let preview = format_command_preview(raw);
        assert!(preview.contains("\u{27E6}U+202E\u{27E7}"), "{preview}");
        assert!(preview.contains("\u{27E6}tab\u{27E7}"), "{preview}");
        assert!(preview.contains("\u{27E6}U+200B\u{27E7}"), "{preview}");
        assert!(preview.contains('\n'));
        assert!(!preview.contains('\u{202E}'));
        assert!(!preview.contains('\u{200B}'));
    }

    #[test]
    fn trim_chat_history_keeps_leading_user_turn() {
        let mut msgs = Vec::new();
        for i in 0..40 {
            msgs.push(test_msg(
                if i % 2 == 0 { "user" } else { "assistant" },
                format!("m{i}"),
            ));
        }
        msgs.push(test_msg("user", "new"));
        trim_chat_history(&mut msgs, MAX_CHAT_HISTORY);
        assert_eq!(msgs.first().map(|m| m.role), Some("user"));
        assert_eq!(msgs.last().map(|m| m.text.as_str()), Some("new"));
    }

    #[test]
    fn read_ai_settings_parses_defaults_and_values() {
        let s = nekoterm_store::AppSettings::default();
        let (prov, ep, model, ks) = read_ai_settings(&s);
        assert_eq!(prov, AiProvider::Disabled);
        assert!(ep.is_empty());
        assert!(model.is_empty());
        assert_eq!(ks, AiKeySource::None);
    }

    #[test]
    fn prompt_placeholder_fits_narrow_ai_drawer() {
        // `right_drawer_width` clamps down to 240 px on narrow viewports; subtract the 1 px left
        // border, composer 2*10 px padding, and TextField 2*1 px border + 2*6 px padding = 205 px.
        let min_inner_px = crate::root::right_drawer_width(400.0) - (1.0 + 20.0 + 2.0 + 12.0);
        // Conservative proportional glyph advance at 13 px UI font (~7.5 px/char average).
        let estimated_px = PROMPT_PLACEHOLDER.chars().count() as f32 * 7.5;
        assert!(
            estimated_px <= min_inner_px,
            "placeholder {PROMPT_PLACEHOLDER:?} (~{estimated_px:.1} px) exceeds narrow drawer inner width {min_inner_px:.1} px"
        );
        assert!(PROMPT_PLACEHOLDER.contains("Ctrl+Enter"));
    }
}

#[cfg(all(test, not(windows)))]
mod ui_tests {
    use super::tests::test_msg;
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};
    use std::cell::Cell;
    use std::rc::Rc;

    #[gpui::test]
    fn clear_history_cancels_in_flight_without_error_and_shift_esc_does_not_close(
        cx: &mut TestAppContext,
    ) {
        let closed = Rc::new(Cell::new(0usize));
        let closed_sub = closed.clone();
        let (panel, cx): (Entity<AiPanel>, &mut VisualTestContext) =
            cx.add_window_view(|window, cx| {
                let this = cx.entity();
                cx.subscribe(&this, move |_, _, ev: &AiPanelEvent, _| {
                    if matches!(ev, AiPanelEvent::Close) {
                        closed_sub.set(closed_sub.get() + 1);
                    }
                })
                .detach();
                AiPanel::new(window, cx)
            });
        cx.run_until_parked();

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_check = cancel.clone();
        panel.update(cx, |p, cx| {
            p.messages.push(test_msg("user", "hi"));
            p.in_flight = Some((1, cancel));
            p.error = Some("previous error".into());
            p.clear_history(cx);
        });
        panel.read_with(cx, |p, _| {
            assert!(p.in_flight.is_none());
            assert!(p.messages.is_empty());
            assert!(p.error.is_none());
        });
        assert!(cancel_check.load(Ordering::Relaxed));

        // Focus prompt and verify Shift+Esc does not close while plain Esc does.
        cx.update(|window, app| {
            let h = panel.read(app).primary_focus_handle(app);
            window.focus(&h);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("shift-escape");
        cx.run_until_parked();
        assert_eq!(closed.get(), 0, "Shift+Esc must not close AiPanel");

        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(closed.get(), 1, "plain Esc closes AiPanel");
    }

    #[gpui::test]
    fn a_failed_or_cancelled_turn_keeps_its_prompt_when_the_field_is_in_use(
        cx: &mut TestAppContext,
    ) {
        let (panel, cx): (Entity<AiPanel>, &mut VisualTestContext) =
            cx.add_window_view(AiPanel::new);
        panel.update(cx, |p, cx| {
            let arm = |p: &mut AiPanel, cx: &mut Context<AiPanel>, id: u64| {
                p.prompt.update(cx, |f, cx| f.set_text("new", cx));
                p.pending_user = Some(PendingTurn {
                    ui_message: test_msg("user", "pending question"),
                    restore_prompt: "pending question".into(),
                });
                p.in_flight = Some((id, Arc::new(AtomicBool::new(false))));
            };

            arm(p, cx, 1);
            p.finish_send(1, Err(SendFailure::Message("boom".into())), cx);
            assert_eq!(p.prompt.read(cx).text(), "new");
            assert_eq!(p.unsent, vec!["pending question".to_string()]);

            arm(p, cx, 2);
            p.cancel_in_flight(cx);
            assert_eq!(p.prompt.read(cx).text(), "new");
            assert_eq!(p.unsent.len(), 2);

            p.restore_unsent(0, cx);
            assert_eq!(p.prompt.read(cx).text(), "new\n\npending question");
            assert_eq!(p.unsent.len(), 1);

            p.clear_history(cx);
            assert!(p.unsent.is_empty());
        });
    }
    #[gpui::test]
    fn failed_and_cancelled_turns_restore_prompt_without_committing_or_trimming_history(
        cx: &mut TestAppContext,
    ) {
        let (panel, cx): (Entity<AiPanel>, &mut VisualTestContext) =
            cx.add_window_view(AiPanel::new);

        let full_history: Vec<UiChatMessage> = (0..MAX_CHAT_HISTORY)
            .map(|i| {
                test_msg(
                    if i % 2 == 0 { "user" } else { "assistant" },
                    format!("msg-{i}"),
                )
            })
            .collect();

        panel.update(cx, |p, cx| {
            p.messages = full_history.clone();

            let arm_pending = |p: &mut AiPanel, cx: &mut Context<AiPanel>, id: u64| {
                p.prompt.update(cx, |f, cx| f.clear(cx));
                p.pending_user = Some(PendingTurn {
                    ui_message: test_msg("user", "pending question"),
                    restore_prompt: "pending question".into(),
                });
                p.in_flight = Some((id, Arc::new(AtomicBool::new(false))));
            };

            // 1. Cancel while in flight restores prompt and leaves history untrimmed & alternating.
            arm_pending(p, cx, 10);
            p.cancel_in_flight(cx);
            assert!(p.pending_user.is_none());
            assert_eq!(p.prompt.read(cx).text(), "pending question");
            assert_eq!(p.messages.len(), MAX_CHAT_HISTORY);
            assert_eq!(p.messages.first().map(|m| m.text.as_str()), Some("msg-0"));
            assert_eq!(p.messages.last().map(|m| m.role), Some("assistant"));

            // 2. All SendFailure variants restore prompt without committing or trimming.
            let failures = vec![
                SendFailure::Ai(AiError::Cancelled),
                SendFailure::Ai(AiError::Network("timeout".into())),
                SendFailure::NeedsUnlock("locked".into()),
                SendFailure::MissingKey("missing".into()),
                SendFailure::Message("store err".into()),
            ];
            for (idx, err) in failures.into_iter().enumerate() {
                arm_pending(p, cx, 20 + idx as u64);
                p.finish_send(20 + idx as u64, Err(err), cx);
                assert!(p.pending_user.is_none());
                assert_eq!(p.prompt.read(cx).text(), "pending question");
                assert_eq!(p.messages.len(), MAX_CHAT_HISTORY);
                assert_eq!(p.messages.first().map(|m| m.text.as_str()), Some("msg-0"));
                assert_eq!(p.messages.last().map(|m| m.role), Some("assistant"));
            }

            // 3. Successful turn commits user + assistant and trims to MAX_CHAT_HISTORY starting with "user".
            arm_pending(p, cx, 99);
            p.finish_send(99, Ok("assistant reply".into()), cx);
            assert!(p.pending_user.is_none());
            assert!(p.prompt.read(cx).text().is_empty());
            assert_eq!(p.messages.len(), MAX_CHAT_HISTORY);
            assert_eq!(p.messages.first().map(|m| m.role), Some("user"));
            assert_eq!(p.messages.first().map(|m| m.text.as_str()), Some("msg-2"));
            assert_eq!(
                p.messages
                    .get(MAX_CHAT_HISTORY - 2)
                    .map(|m| m.text.as_str()),
                Some("pending question")
            );
            assert_eq!(
                p.messages.last().map(|m| (m.role, m.text.as_str())),
                Some(("assistant", "assistant reply"))
            );
        });
    }

    #[gpui::test]
    fn load_mcp_tools_revalidates_server_before_inserting_tools_or_error(cx: &mut TestAppContext) {
        let make_settings = |servers: Vec<McpServerConfig>| {
            let mut settings = nekoterm_store::AppSettings::default();
            settings.extra.insert(
                crate::mcp_modal::MCP_SERVERS_KEY.into(),
                serde_json::Value::String(serde_json::to_string(&servers).unwrap()),
            );
            Arc::new(settings)
        };
        let srv = |enabled: bool, cmd: &str| McpServerConfig {
            id: "s1".into(),
            name: "Local".into(),
            command: cmd.into(),
            args: vec!["--mcp".into()],
            cwd: None,
            env: std::collections::BTreeMap::new(),
            enabled,
            confirmed: true,
        };
        let sample_tools = || {
            vec![McpToolInfo {
                name: "ping".into(),
                description: String::new(),
                input_schema: serde_json::json!({}),
            }]
        };
        let key_cmd1 = srv(true, "cmd1").execution_fingerprint();

        let init = make_settings(vec![srv(true, "cmd1")]);
        cx.update(|app| {
            app.set_global(crate::app::SettingsGlobal(init));
        });
        let (panel, visual_cx): (Entity<AiPanel>, &mut VisualTestContext) =
            cx.add_window_view(AiPanel::new);

        // Disabled before completion -> tools and error ignored.
        let disabled = make_settings(vec![srv(false, "cmd1")]);
        visual_cx.update(|_, app| {
            app.set_global(crate::app::SettingsGlobal(disabled));
        });
        panel.update(visual_cx, |p, cx| {
            p.mcp_busy.begin("s1", McpWork::Listing);
            p.finish_load_mcp_tools("s1", &key_cmd1, Ok(sample_tools()), cx);
            assert!(!p.mcp_busy.is_busy("s1"));
            assert!(!p.mcp_tools.contains_key("s1"));
            assert!(p.error.is_none());
        });

        // Command changed before completion -> error ignored too.
        let changed = make_settings(vec![srv(true, "cmd2")]);
        visual_cx.update(|_, app| {
            app.set_global(crate::app::SettingsGlobal(changed));
        });
        panel.update(visual_cx, |p, cx| {
            p.mcp_busy.begin("s1", McpWork::Listing);
            p.finish_load_mcp_tools("s1", &key_cmd1, Err("boom".into()), cx);
            assert!(!p.mcp_busy.is_busy("s1"));
            assert!(!p.mcp_tools.contains_key("s1"));
            assert!(p.error.is_none());
        });

        // Matching server -> tools inserted.
        let matching = make_settings(vec![srv(true, "cmd1")]);
        visual_cx.update(|_, app| {
            app.set_global(crate::app::SettingsGlobal(matching));
        });
        panel.update(visual_cx, |p, cx| {
            p.mcp_busy.begin("s1", McpWork::Listing);
            p.finish_load_mcp_tools("s1", &key_cmd1, Ok(sample_tools()), cx);
            assert_eq!(p.mcp_tools.get("s1").map(|l| l.tools.len()), Some(1));
        });
    }

    #[gpui::test]
    fn invoke_mcp_tool_ignores_stale_output_gen_after_clear_history(cx: &mut TestAppContext) {
        let (panel, cx): (Entity<AiPanel>, &mut VisualTestContext) =
            cx.add_window_view(AiPanel::new);

        panel.update(cx, |p, cx| {
            let stale_clear = p.clear_gen;
            let stale_gen = p.mcp_output_gen;
            p.mcp_busy.begin("s1", McpWork::Calling);
            p.clear_history(cx);
            assert_ne!(p.clear_gen, stale_clear);
            assert_ne!(p.mcp_output_gen, stale_gen);

            // Stale completion after clear_history must not write mcp_output; it sets the dropped-result note instead.
            p.finish_invoke_mcp_tool(
                "s1",
                stale_clear,
                stale_gen,
                "Local / ping".into(),
                Ok(nekoterm_core::mcp::McpToolResult {
                    text: "stale output".into(),
                    is_error: false,
                    truncated: false,
                }),
                cx,
            );
            assert!(!p.mcp_busy.is_busy("s1"));
            assert!(p.mcp_output.is_none());
            assert!(
                p.error
                    .as_deref()
                    .is_some_and(|e| e.contains("MCP tool") && e.contains("history was cleared")),
                "the dropped result is noted"
            );

            // Resource read dropped by clear_history reports "MCP resource read", not "MCP tool".
            p.error = None;
            p.mcp_busy.begin("s1", McpWork::ReadingResource);
            p.finish_invoke_mcp_read_resource(
                "s1",
                stale_clear,
                stale_gen,
                "Local / memo".into(),
                Ok(nekoterm_core::mcp::McpToolResult {
                    text: "stale resource".into(),
                    is_error: false,
                    truncated: false,
                }),
                cx,
            );
            assert!(
                p.error
                    .as_deref()
                    .is_some_and(|e| e.contains("MCP resource read") && e.contains("history was cleared")),
                "resource clear note must name resource read"
            );

            // Current generation updates mcp_output; superseded output_gen (same clear_gen)
            // drops silently without clobbering mcp_output or setting a false "history was cleared" error.
            p.error = None;
            let clear_now = p.clear_gen;
            let gen_now = p.mcp_output_gen;
            p.finish_invoke_mcp_tool(
                "s1",
                clear_now,
                gen_now,
                "Local / ping".into(),
                Ok(nekoterm_core::mcp::McpToolResult {
                    text: "fresh output".into(),
                    is_error: false,
                    truncated: false,
                }),
                cx,
            );
            assert_eq!(
                p.mcp_output.as_ref().map(|o| o.text.as_str()),
                Some("fresh output")
            );
            p.mcp_output_gen += 1;
            p.finish_invoke_mcp_tool(
                "s1",
                clear_now,
                gen_now,
                "Local / ping".into(),
                Err("stale err".into()),
                cx,
            );
            assert!(
                p.error.is_none(),
                "a superseded concurrent call must drop silently without claiming history was cleared"
            );
            assert_eq!(
                p.mcp_output.as_ref().map(|o| o.text.as_str()),
                Some("fresh output")
            );
        });
    }
}
