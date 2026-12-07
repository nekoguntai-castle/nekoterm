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

use std::collections::{HashMap, HashSet};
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
use nekoterm_core::mcp::{MCP_LIST_TOOLS_TIMEOUT, McpClient, McpServerConfig, McpToolInfo};
use nekoterm_store::Error as StoreError;
use zeroize::Zeroizing;

use crate::app::{ConfirmSpec, DialogKind, SettingsSection, bg, services};
use crate::binding_trust::DetailLine;
use crate::mcp_modal::load_servers;
use crate::ui::display::display_text;
use crate::ui::palette::{self, hsla};
use crate::ui::scroll::scroll_container;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::toast::ToastLevel;
use crate::ui::widgets::{ButtonKind, button, checkbox, message};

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

#[derive(Clone, Debug)]
struct UiChatMessage {
    role: &'static str,
    text: String,
    commands: Vec<SuggestedCommand>,
}

pub struct AiPanel {
    focus: FocusHandle,
    prompt: Entity<TextField>,
    mcp_args: Entity<TextField>,
    messages: Vec<UiChatMessage>,
    attach_context: bool,
    pane_is_private: bool,
    in_flight: Option<(u64, Arc<AtomicBool>)>,
    next_req_id: u64,
    error: Option<String>,
    scroll: ScrollHandle,
    mcp_scroll: ScrollHandle,
    mcp_tools: HashMap<String, Vec<McpToolInfo>>,
    mcp_loading: HashSet<String>,
    mcp_output: Option<(String, bool, bool)>,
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
            attach_context: false,
            pane_is_private: false,
            in_flight: None,
            next_req_id: 1,
            error: None,
            scroll: ScrollHandle::new(),
            mcp_scroll: ScrollHandle::new(),
            mcp_tools: HashMap::new(),
            mcp_loading: HashSet::new(),
            mcp_output: None,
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
        let enabled_ids: HashSet<String> = load_servers(&settings)
            .into_iter()
            .filter(|s| s.may_spawn())
            .map(|s| s.id)
            .collect();
        let before = self.mcp_tools.len();
        self.mcp_tools.retain(|id, _| enabled_ids.contains(id));
        if self.mcp_tools.len() != before {
            cx.notify();
        }
    }

    pub fn set_pane_private(&mut self, is_private: bool) {
        self.pane_is_private = is_private;
        if is_private {
            self.attach_context = false;
        }
    }

    pub fn wants_context(&self) -> bool {
        self.attach_context && !self.pane_is_private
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

        // Enforce Private-tab and hidden-input blocks unconditionally at send time.
        let attached = if !ctx.is_private && !ctx.input_hidden && self.attach_context {
            ctx.context_text
                .map(|t| truncate_utf8(&t, MAX_CONTEXT_BYTES))
                .filter(|t| !t.trim().is_empty())
        } else {
            None
        };

        let wire_user = match attached {
            Some(ref c) => format!("{user_text}\n\n[Terminal context]\n```\n{c}\n```"),
            None => user_text.clone(),
        };

        let restore_prompt = user_text.clone();
        self.error = None;
        self.prompt.update(cx, |f, cx| f.clear(cx));
        self.messages.push(UiChatMessage {
            role: "user",
            text: if attached.is_some() {
                format!("{user_text} (with terminal context)")
            } else {
                user_text
            },
            commands: Vec::new(),
        });
        trim_chat_history(&mut self.messages, MAX_CHAT_HISTORY);

        let mut wire_messages = vec![ChatMessage::system(
            "You are a concise terminal assistant inside NekoTerm. Put runnable shell commands in fenced ```sh or ```bash code blocks. Never ask for passwords or secrets.",
        )];
        for m in &self.messages {
            if m.role == "user" {
                wire_messages.push(ChatMessage::user(m.text.clone()));
            } else {
                wire_messages.push(ChatMessage::assistant(m.text.clone()));
            }
        }
        // Replace the last user message with the context-enriched wire text.
        if let Some(last) = wire_messages.last_mut() {
            last.content = wire_user;
        }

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
                    AiKeySource::Env => std::env::var(AI_ENV_VAR)
                        .ok()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .map(Zeroizing::new)
                        .map(KeyMaterial::Owned),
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
                                    "No AI API key is saved in the vault. Save one in Settings -> General.".into(),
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
                let active = this.in_flight.as_ref().is_some_and(|(id, _)| *id == req_id);
                if !active {
                    return;
                }
                this.in_flight = None;
                match res {
                    Ok(reply) => {
                        let commands = extract_suggested_commands(&reply);
                        this.messages.push(UiChatMessage {
                            role: "assistant",
                            text: reply,
                            commands,
                        });
                        this.error = None;
                    }
                    Err(SendFailure::Ai(AiError::Cancelled)) => {
                        this.error = Some("Request cancelled.".into());
                    }
                    Err(SendFailure::Ai(e)) => {
                        this.error = Some(e.to_string());
                    }
                    Err(SendFailure::NeedsUnlock(msg)) => {
                        this.restore_failed_turn(&restore_prompt, cx);
                        this.error = Some(msg.clone());
                        cx.emit(AiPanelEvent::OpenDialog(DialogKind::Unlock {
                            reason: "Unlock to read your saved AI API key.".into(),
                        }));
                    }
                    Err(SendFailure::MissingKey(msg)) => {
                        this.restore_failed_turn(&restore_prompt, cx);
                        this.error = Some(msg);
                    }
                    Err(SendFailure::Message(msg)) => {
                        this.error = Some(msg);
                    }
                }
                cx.notify();
            },
        );
    }

    fn restore_failed_turn(&mut self, prompt_text: &str, cx: &mut Context<Self>) {
        if self.messages.last().is_some_and(|m| m.role == "user") {
            self.messages.pop();
        }
        if self.prompt.read(cx).text().trim().is_empty() {
            self.prompt.update(cx, |f, cx| f.set_text(prompt_text, cx));
        }
    }

    fn cancel_in_flight(&mut self, cx: &mut Context<Self>) {
        if let Some((_, flag)) = self.in_flight.take() {
            flag.store(true, Ordering::SeqCst);
            self.error = Some("Request cancelled.".into());
            cx.notify();
        }
    }

    fn clear_history(&mut self, cx: &mut Context<Self>) {
        if let Some((_, cancel)) = self.in_flight.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.messages.clear();
        self.error = None;
        self.mcp_output = None;
        cx.notify();
    }

    fn load_mcp_tools(&mut self, cfg: McpServerConfig, cx: &mut Context<Self>) {
        if !cfg.may_spawn() {
            self.error =
                Some("MCP server must be confirmed and enabled in Manage MCP servers.".into());
            cx.notify();
            return;
        }
        if self.mcp_loading.contains(&cfg.id) {
            return;
        }
        let id = cfg.id.clone();
        let id_done = id.clone();
        self.mcp_loading.insert(id.clone());
        self.error = None;
        cx.notify();

        bg(
            cx,
            move || -> Result<Vec<McpToolInfo>, String> {
                let mut client = McpClient::connect_stdio(&cfg, MCP_LIST_TOOLS_TIMEOUT)
                    .map_err(|e| e.to_string())?;
                client.list_tools().map_err(|e| e.to_string())
            },
            move |this, res, cx| {
                this.mcp_loading.remove(&id_done);
                match res {
                    Ok(tools) => {
                        this.mcp_tools.insert(id, tools);
                    }
                    Err(err) => {
                        this.error = Some(format!("MCP tools error: {err}"));
                    }
                }
                cx.notify();
            },
        );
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
        if self.mcp_loading.contains(&cfg.id) {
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
        if current.command != cfg.command || current.args != cfg.args {
            self.error =
                Some("MCP server configuration changed before the tool ran; confirm again.".into());
            cx.notify();
            return;
        }
        if self.mcp_loading.contains(&current.id) {
            return;
        }
        let id_done = current.id.clone();
        self.mcp_loading.insert(current.id.clone());
        self.error = None;
        cx.notify();

        bg(
            cx,
            move || -> Result<nekoterm_core::mcp::McpToolResult, String> {
                let mut client = McpClient::connect_stdio(&current, MCP_LIST_TOOLS_TIMEOUT)
                    .map_err(|e| e.to_string())?;
                client
                    .call_tool(&tool_name, args)
                    .map_err(|e| e.to_string())
            },
            move |this, res, cx| {
                this.mcp_loading.remove(&id_done);
                match res {
                    Ok(out) => {
                        this.mcp_output = Some((out.text, out.is_error, out.truncated));
                    }
                    Err(err) => {
                        this.error = Some(format!("MCP tool failed: {err}"));
                    }
                }
                cx.notify();
            },
        );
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

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    s[..end].to_string()
}

impl Render for AiPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        self.prompt.update(cx, |f, _| f.set_palette(p));
        self.mcp_args.update(cx, |f, _| f.set_palette(p));

        let settings = crate::app::settings(cx);
        let (provider, _endpoint, model, _) = read_ai_settings(&settings);
        let enabled_servers: Vec<McpServerConfig> = load_servers(&settings)
            .into_iter()
            .filter(|s| s.may_spawn())
            .collect();

        let header = div()
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .px(px(10.0))
            .py(px(8.0))
            .border_b_1()
            .border_color(hsla(p.border))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(hsla(p.text))
                            .child("AI Assistant"),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(hsla(p.text_dim))
                            .truncate()
                            .child(if provider == AiProvider::Disabled {
                                "Disabled".to_string()
                            } else if model.trim().is_empty() {
                                provider.label().to_string()
                            } else {
                                format!("{} • {}", provider.label(), display_text(&model, 30))
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(4.0))
                    .child(button(
                        "ai-clear",
                        "Clear",
                        ButtonKind::Ghost,
                        !self.messages.is_empty() || self.mcp_output.is_some(),
                        &p,
                        cx.listener(|this, _e, _w, cx| this.clear_history(cx)),
                    ))
                    .child(button(
                        "ai-close",
                        "×",
                        ButtonKind::Ghost,
                        true,
                        &p,
                        cx.listener(|_this, _e, _w, cx| cx.emit(AiPanelEvent::Close)),
                    )),
            );

        let mut history = scroll_container("ai-history", &self.scroll, &p)
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .p(px(10.0));

        if provider == AiProvider::Disabled {
            history = history.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .p(px(8.0))
                    .rounded(px(4.0))
                    .border_1()
                    .border_color(hsla(p.border))
                    .bg(hsla(p.input_bg))
                    .child(message(
                        "AI Assistant is disabled by default. Configure a local or HTTPS provider in Settings.",
                        p.text_dim,
                    ))
                    .child(button(
                        "ai-open-settings",
                        "Configure in Settings...",
                        ButtonKind::Secondary,
                        true,
                        &p,
                        cx.listener(|_t, _e, _w, cx| {
                            cx.emit(AiPanelEvent::OpenSettings(SettingsSection::Ai))
                        }),
                    )),
            );
        }

        if self.messages.is_empty() && provider != AiProvider::Disabled {
            history = history.child(message(
                "Ask a shell or operations question. Suggested commands never run without your confirmation.",
                p.text_dim,
            ));
        }

        for (mi, msg) in self.messages.iter().enumerate() {
            let is_user = msg.role == "user";
            let mut card = div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .p(px(8.0))
                .rounded(px(4.0))
                .border_1()
                .border_color(hsla(if is_user { p.accent } else { p.border }))
                .bg(hsla(if is_user { p.raised } else { p.input_bg }))
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(hsla(p.text_dim))
                        .child(if is_user { "You" } else { "Assistant" }),
                )
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(hsla(p.text))
                        .child(sanitize_chat_text(&msg.text)),
                );

            for (ci, cmd) in msg.commands.iter().enumerate() {
                let cmd_insert = cmd.command.clone();
                let cmd_run = cmd.command.clone();
                card = card.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .p(px(6.0))
                        .rounded(px(4.0))
                        .border_1()
                        .border_color(hsla(p.border))
                        .bg(hsla(p.panel))
                        .child(
                            div()
                                .text_size(px(10.0))
                                .text_color(hsla(p.text_dim))
                                .child(format!("Command ({})", display_text(&cmd.language, 24))),
                        )
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(hsla(p.text))
                                .child(format_command_preview(&cmd.command)),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap(px(6.0))
                                .child(button(
                                    gpui::ElementId::Name(format!("ai-ins-{mi}-{ci}").into()),
                                    "Insert (no Enter)",
                                    ButtonKind::Secondary,
                                    true,
                                    &p,
                                    cx.listener(move |_t, _e, _w, cx| {
                                        cx.emit(AiPanelEvent::InsertCommand(cmd_insert.clone()))
                                    }),
                                ))
                                .child(button(
                                    gpui::ElementId::Name(format!("ai-run-{mi}-{ci}").into()),
                                    "Run in terminal...",
                                    ButtonKind::Danger,
                                    true,
                                    &p,
                                    cx.listener(move |_t, _e, _w, cx| {
                                        cx.emit(AiPanelEvent::RunCommand(cmd_run.clone()))
                                    }),
                                )),
                        ),
                );
            }
            history = history.child(card);
        }

        // MCP tools strip inside the panel (bounded height & scrollable so tools never crush chat history).
        let mut mcp_strip = scroll_container("ai-mcp-strip", &self.mcp_scroll, &p)
            .max_h(px(96.0))
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .px(px(10.0))
            .py(px(8.0))
            .border_t_1()
            .border_color(hsla(p.border))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(hsla(p.text_dim))
                            .child("MCP Tools (explicit confirmation required)"),
                    )
                    .child(button(
                        "ai-mcp-manage",
                        "Manage...",
                        ButtonKind::Ghost,
                        true,
                        &p,
                        cx.listener(|_t, _e, _w, cx| cx.emit(AiPanelEvent::ManageMcp)),
                    )),
            );

        if enabled_servers.is_empty() {
            mcp_strip = mcp_strip.child(
                div()
                    .text_size(px(11.0))
                    .text_color(hsla(p.text_dim))
                    .child("No enabled MCP servers."),
            );
        } else {
            mcp_strip = mcp_strip.child(self.mcp_args.clone());
            for (si, srv) in enabled_servers.iter().enumerate() {
                let srv_load = srv.clone();
                let loading = self.mcp_loading.contains(&srv.id);
                let srv_row = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(hsla(p.text))
                            .truncate()
                            .child(display_text(&srv.name, 40)),
                    )
                    .child(button(
                        gpui::ElementId::Name(format!("ai-mcp-load-{si}").into()),
                        if loading { "Loading..." } else { "Load tools" },
                        ButtonKind::Secondary,
                        !loading,
                        &p,
                        cx.listener(move |this, _e, _w, cx| {
                            this.load_mcp_tools(srv_load.clone(), cx);
                        }),
                    ));
                mcp_strip = mcp_strip.child(srv_row);
                if let Some(tools) = self.mcp_tools.get(&srv.id) {
                    let mut tools_wrap = div().flex().flex_row().flex_wrap().gap(px(4.0));
                    for (ti, tool) in tools.iter().enumerate() {
                        let srv_call = srv.clone();
                        let tool_call = tool.clone();
                        tools_wrap = tools_wrap.child(button(
                            gpui::ElementId::Name(format!("ai-mcp-tool-{si}-{ti}").into()),
                            display_text(&tool.name, 32),
                            ButtonKind::Secondary,
                            !loading,
                            &p,
                            cx.listener(move |this, _e, _w, cx| {
                                if !loading {
                                    this.confirm_mcp_tool_call(
                                        srv_call.clone(),
                                        tool_call.clone(),
                                        cx,
                                    );
                                }
                            }),
                        ));
                    }
                    mcp_strip = mcp_strip.child(tools_wrap);
                }
            }
        }

        if let Some((out, is_err, truncated)) = &self.mcp_output {
            let copy_text = out.clone();
            mcp_strip = mcp_strip.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .p(px(6.0))
                    .rounded(px(4.0))
                    .border_1()
                    .border_color(hsla(if *is_err { p.danger } else { p.border }))
                    .bg(hsla(p.input_bg))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(hsla(if *is_err { p.danger } else { p.text_dim }))
                                    .child(if *truncated {
                                        "MCP output (truncated at 256 KiB)"
                                    } else {
                                        "MCP output"
                                    }),
                            )
                            .child(button(
                                "ai-mcp-copy",
                                "Copy",
                                ButtonKind::Ghost,
                                true,
                                &p,
                                cx.listener(move |_t, _e, _w, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        copy_text.clone(),
                                    ));
                                    cx.emit(AiPanelEvent::Toast(
                                        ToastLevel::Info,
                                        "Copied MCP tool output.".into(),
                                    ));
                                }),
                            )),
                    )
                    .child(
                        div()
                            .max_h(px(110.0))
                            .overflow_hidden()
                            .text_size(px(11.0))
                            .text_color(hsla(p.text))
                            .child(display_text(out, 600)),
                    ),
            );
        }

        let ctx_label = if self.pane_is_private {
            "Attach terminal context (disabled in Private tabs)"
        } else {
            "Attach last command / visible context"
        };

        let mut composer = div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .p(px(10.0))
            .border_t_1()
            .border_color(hsla(p.border))
            .child(checkbox(
                "ai-attach-context",
                ctx_label,
                self.wants_context(),
                !self.pane_is_private,
                &p,
                cx.listener(|this, _e, _w, cx| {
                    if !this.pane_is_private {
                        this.attach_context = !this.attach_context;
                        cx.notify();
                    }
                }),
            ))
            .child(self.prompt.clone());

        if let Some(err) = &self.error {
            composer = composer.child(
                div()
                    .text_size(px(11.0))
                    .text_color(hsla(p.danger))
                    .child(crate::ui::display::message_text(err)),
            );
        }

        let sending = self.in_flight.is_some();
        let mut actions_row = div().flex().flex_row().justify_end().gap(px(6.0));
        if sending {
            actions_row = actions_row.child(button(
                "ai-cancel",
                "Cancel",
                ButtonKind::Secondary,
                true,
                &p,
                cx.listener(|this, _e, _w, cx| this.cancel_in_flight(cx)),
            ));
        }
        actions_row = actions_row.child(button(
            "ai-send",
            if sending { "Sending..." } else { "Send" },
            ButtonKind::Primary,
            !sending,
            &p,
            cx.listener(|this, _e, _w, cx| this.request_send(cx)),
        ));
        composer = composer.child(actions_row);

        div()
            .id("ai-panel")
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::on_capture_key))
            .on_key_down(cx.listener(Self::on_key))
            .flex()
            .flex_col()
            .size_full()
            .bg(hsla(p.panel))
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
    use super::*;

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
            msgs.push(UiChatMessage {
                role: if i % 2 == 0 { "user" } else { "assistant" },
                text: format!("m{i}"),
                commands: Vec::new(),
            });
        }
        msgs.push(UiChatMessage {
            role: "user",
            text: "new".into(),
            commands: Vec::new(),
        });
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
            p.messages.push(UiChatMessage {
                role: "user",
                text: "hi".into(),
                commands: Vec::new(),
            });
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
}
