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

use crate::ai_markdown::{CodeBlockCallbacks, MdBlock, parse_markdown, render_markdown_blocks};
use crate::ui::list::{SCROLLBAR_GUTTER, list_thumb_overlay, sync_list_state_keys};
use crate::ui::scale::{R_CONTROL, T_BODY, T_CAPTION, T_SMALL};
use futures::StreamExt;
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, AppContext, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, KeyDownEvent, ListAlignment, ListOffset, ListState,
    ParentElement, Render, ScrollHandle, Styled, Subscription, Window, div, list, px,
};
use nekoterm_core::ai::{
    AiConfig, AiError, AiKeySource, AiMessage, AiProvider, AiReply, AiToolCall, AiToolDef,
    AiToolResult, ChatMessage, MAX_AI_TOOLS, MAX_TOOL_RESULT_BYTES, MAX_TOOL_ROUNDS,
    SuggestedCommand, cap_tool_result_content, extract_suggested_commands, scrub_secrets,
    send_chat_stream, send_chat_with_tools_stream, validate_endpoint_url,
};
use nekoterm_core::mcp::{
    MCP_INITIALIZE_TIMEOUT, McpClient, McpExecutionKey, McpHttpClient, McpPromptArg, McpPromptInfo,
    McpResourceInfo, McpServerConfig, McpToolInfo, McpTransportKind, validate_mcp_http_url,
};
use nekoterm_store::{AiThread, Error as StoreError, NewAiMessage, StoredAiMessage};
use zeroize::Zeroizing;

use crate::app::{ConfirmSpec, DialogKind, SettingsSection, bg, services, with_store};
use crate::binding_trust::DetailLine;
use crate::mcp_modal::{McpEdit, load_servers, store_edit};
use crate::ui::display::display_text;
use crate::ui::flex::LayoutExt;
use crate::ui::palette::{self, hsla};
use crate::ui::scroll::scroll_container;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::toast::ToastLevel;
use crate::ui::widgets::{Btn, card_box, checkbox, close_icon_btn, message, panel_header_bar};

pub const AI_PROVIDER_KEY: &str = "ui.ai_provider";
pub const AI_ENDPOINT_KEY: &str = "ui.ai_endpoint";
pub const AI_MODEL_KEY: &str = "ui.ai_model";
pub const AI_KEY_SOURCE_KEY: &str = "ui.ai_key_source";
pub const AI_ENV_VAR: &str = nekoterm_core::AI_API_KEY_ENV;

pub(crate) const MAX_CONTEXT_BYTES: usize = 8 * 1024;
const MAX_CHAT_HISTORY: usize = 40;
const MAX_FORM_FIELDS: usize = 24;
const PROMPT_PLACEHOLDER: &str = "Ask AI (Ctrl+Enter)...";

// ---------------------------------------------------------------------------
// E2E test-hooks instrumentation (compiled out completely in normal/release builds)
// ---------------------------------------------------------------------------

#[cfg(feature = "test-hooks")]
mod e2e_hooks {
    use super::*;
    use std::sync::{Mutex, OnceLock};

    type BtnProbeMap = HashMap<String, (i32, i32, bool)>;

    static LAST_BTNS: OnceLock<Mutex<BtnProbeMap>> = OnceLock::new();

    pub(super) fn clean_token(raw: &str) -> String {
        raw.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    }

    pub(super) fn reset_btns(ids: &[&str]) {
        if let Some(map) = LAST_BTNS.get()
            && let Ok(mut guard) = map.lock()
        {
            for id in ids {
                guard.remove(*id);
            }
        }
    }

    pub(super) fn reset_btn_prefix(prefix: &str) {
        if let Some(map) = LAST_BTNS.get()
            && let Ok(mut guard) = map.lock()
        {
            guard.retain(|k, _| !k.starts_with(prefix));
        }
    }

    pub(super) fn record_btn(id: &str, bounds: gpui::Bounds<gpui::Pixels>, visible: bool) {
        let w = f32::from(bounds.size.width);
        let h = f32::from(bounds.size.height);
        if !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0 {
            return;
        }
        let cx = (f32::from(bounds.origin.x) + w * 0.5).round() as i32;
        let cy = (f32::from(bounds.origin.y) + h * 0.5).round() as i32;
        let clean_id = clean_token(id);
        let map = LAST_BTNS.get_or_init(|| Mutex::new(HashMap::new()));
        if let Ok(mut guard) = map.lock()
            && guard.get(&clean_id) != Some(&(cx, cy, visible))
        {
            guard.insert(clean_id.clone(), (cx, cy, visible));
            let vis = u8::from(visible);
            eprintln!("E2E_EVENT ai_btn id={clean_id} x={cx} y={cy} vis={vis}");
        }
    }

    pub(super) enum ProbeViewport {
        Scroll(ScrollHandle),
        List(ListState),
    }

    impl ProbeViewport {
        fn bounds(&self) -> gpui::Bounds<gpui::Pixels> {
            match self {
                Self::Scroll(h) => h.bounds(),
                Self::List(l) => l.viewport_bounds(),
            }
        }
    }

    pub(super) fn btn_probe(id: String, viewport: Option<ProbeViewport>) -> gpui::Canvas<()> {
        gpui::canvas(
            |_, _, _| {},
            move |bounds, _, _, _| {
                let visible = match &viewport {
                    Some(v) => {
                        let vb = v.bounds();
                        let c = bounds.center();
                        vb.size.width > px(0.0)
                            && vb.size.height > px(0.0)
                            && c.x >= vb.left() + px(2.0)
                            && c.x <= vb.right() - px(2.0)
                            && c.y >= vb.top() + px(2.0)
                            && c.y <= vb.bottom() - px(2.0)
                    }
                    None => true,
                };
                record_btn(&id, bounds, visible);
            },
        )
        .absolute()
        .inset_0()
    }

    pub(super) fn viewport_probe(id: &'static str, viewport: ProbeViewport) -> gpui::Canvas<()> {
        gpui::canvas(
            |_, _, _| {},
            move |_, _, _, _| {
                let b = viewport.bounds();
                if b.size.width > px(0.0) && b.size.height > px(0.0) {
                    record_btn(id, b, true);
                }
            },
        )
        .absolute()
        .size_0()
    }
}

#[cfg(feature = "test-hooks")]
fn with_e2e_probe<E: Styled + ParentElement>(
    el: E,
    scroll: Option<&ScrollHandle>,
    id: impl FnOnce() -> String,
) -> E {
    el.relative().child(e2e_hooks::btn_probe(
        id(),
        scroll.cloned().map(e2e_hooks::ProbeViewport::Scroll),
    ))
}

#[cfg(not(feature = "test-hooks"))]
#[inline(always)]
fn with_e2e_probe<E>(el: E, _scroll: Option<&ScrollHandle>, _id: impl FnOnce() -> String) -> E {
    el
}

#[cfg(feature = "test-hooks")]
fn with_e2e_list_probe<E: Styled + ParentElement>(
    el: E,
    list_state: &ListState,
    id: impl FnOnce() -> String,
) -> E {
    el.relative().child(e2e_hooks::btn_probe(
        id(),
        Some(e2e_hooks::ProbeViewport::List(list_state.clone())),
    ))
}

#[cfg(not(feature = "test-hooks"))]
#[inline(always)]
fn with_e2e_list_probe<E>(el: E, _list_state: &ListState, _id: impl FnOnce() -> String) -> E {
    el
}

#[cfg(feature = "test-hooks")]
fn with_e2e_field_probe(
    field: Entity<TextField>,
    scroll: Option<&ScrollHandle>,
    id: impl FnOnce() -> String,
) -> gpui::Div {
    div()
        .relative()
        .w_full()
        .child(field)
        .child(e2e_hooks::btn_probe(
            id(),
            scroll.cloned().map(e2e_hooks::ProbeViewport::Scroll),
        ))
}

#[cfg(not(feature = "test-hooks"))]
#[inline(always)]
fn with_e2e_field_probe(
    field: Entity<TextField>,
    _scroll: Option<&ScrollHandle>,
    _id: impl FnOnce() -> String,
) -> Entity<TextField> {
    field
}

// ---------------------------------------------------------------------------
// Schema-driven manual MCP tool argument form (pure, UI-free logic)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
enum ToolArgFieldKind {
    String,
    Integer,
    Number,
    Boolean,
    Enum(Vec<String>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ToolArgFieldSpec {
    name: String,
    kind: ToolArgFieldKind,
    required: bool,
    description: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ToolArgFormSpec {
    Supported { fields: Vec<ToolArgFieldSpec> },
    Unsupported { reason: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ToolArgValue {
    Text(String),
    Bool(Option<bool>),
    Enum(Option<String>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToolArgsMode {
    Form,
    RawJson,
}

fn has_schema_combinator(obj: &serde_json::Map<String, serde_json::Value>) -> bool {
    ["anyOf", "oneOf", "allOf", "not", "$ref"]
        .iter()
        .any(|k| obj.contains_key(*k))
}

/// Parse an MCP tool's `inputSchema` into a flat form specification when supported, or return
/// `ToolArgFormSpec::Unsupported` with a concise reason so the UI falls back to Raw JSON mode.
fn parse_tool_arg_form_spec(schema: &serde_json::Value) -> ToolArgFormSpec {
    let Some(obj) = schema.as_object() else {
        return ToolArgFormSpec::Unsupported {
            reason: "Schema is not a JSON object; using Raw JSON.".into(),
        };
    };
    if obj.is_empty() {
        return ToolArgFormSpec::Supported { fields: Vec::new() };
    }
    if has_schema_combinator(obj) {
        return ToolArgFormSpec::Unsupported {
            reason: "Schema uses complex combinators; edit arguments in Raw JSON.".into(),
        };
    }
    if let Some(ty) = obj.get("type")
        && ty.as_str() != Some("object")
    {
        return ToolArgFormSpec::Unsupported {
            reason: "Root schema is not a JSON object; edit arguments in Raw JSON.".into(),
        };
    }

    let mut required_set: HashSet<String> = HashSet::new();
    if let Some(req_val) = obj.get("required") {
        let Some(req_arr) = req_val.as_array() else {
            return ToolArgFormSpec::Unsupported {
                reason: "Schema required list is invalid; edit arguments in Raw JSON.".into(),
            };
        };
        for item in req_arr {
            let Some(s) = item.as_str() else {
                return ToolArgFormSpec::Unsupported {
                    reason: "Schema required list is invalid; edit arguments in Raw JSON.".into(),
                };
            };
            required_set.insert(s.to_string());
        }
    }

    let Some(props_val) = obj.get("properties") else {
        if !required_set.is_empty() {
            return ToolArgFormSpec::Unsupported {
                reason:
                    "Schema requires fields not declared in properties; edit arguments in Raw JSON."
                        .into(),
            };
        }
        if obj.get("type").and_then(serde_json::Value::as_str) == Some("object") {
            return ToolArgFormSpec::Supported { fields: Vec::new() };
        }
        return ToolArgFormSpec::Unsupported {
            reason: "Schema has no object properties; edit arguments in Raw JSON.".into(),
        };
    };
    if props_val.is_null() {
        if !required_set.is_empty() {
            return ToolArgFormSpec::Unsupported {
                reason:
                    "Schema requires fields not declared in properties; edit arguments in Raw JSON."
                        .into(),
            };
        }
        return ToolArgFormSpec::Supported { fields: Vec::new() };
    }
    let Some(props) = props_val.as_object() else {
        return ToolArgFormSpec::Unsupported {
            reason: "Schema properties must be an object; edit arguments in Raw JSON.".into(),
        };
    };
    if props.len() > MAX_FORM_FIELDS {
        return ToolArgFormSpec::Unsupported {
            reason: format!(
                "Schema has {} fields (max {MAX_FORM_FIELDS} in Form mode); using Raw JSON.",
                props.len()
            ),
        };
    }
    if required_set.iter().any(|k| !props.contains_key(k)) {
        return ToolArgFormSpec::Unsupported {
            reason:
                "Schema requires fields not declared in properties; edit arguments in Raw JSON."
                    .into(),
        };
    }

    let mut fields = Vec::with_capacity(props.len());
    for (name, prop_val) in props {
        let Some(prop_obj) = prop_val.as_object() else {
            return ToolArgFormSpec::Unsupported {
                reason: format!(
                    "Field '{}' has a non-object schema; using Raw JSON.",
                    display_text(name, 40)
                ),
            };
        };
        if has_schema_combinator(prop_obj) {
            return ToolArgFormSpec::Unsupported {
                reason: format!(
                    "Field '{}' uses schema combinators; using Raw JSON.",
                    display_text(name, 40)
                ),
            };
        }
        let kind = if let Some(enum_val) = prop_obj.get("enum") {
            let Some(arr) = enum_val.as_array() else {
                return ToolArgFormSpec::Unsupported {
                    reason: format!(
                        "Field '{}' has an invalid enum schema; using Raw JSON.",
                        display_text(name, 40)
                    ),
                };
            };
            if arr.is_empty() || arr.len() > 32 {
                return ToolArgFormSpec::Unsupported {
                    reason: format!(
                        "Field '{}' enum cannot be shown as buttons; using Raw JSON.",
                        display_text(name, 40)
                    ),
                };
            }
            let mut opts = Vec::with_capacity(arr.len());
            for v in arr {
                let Some(s) = v.as_str() else {
                    return ToolArgFormSpec::Unsupported {
                        reason: format!(
                            "Field '{}' has a non-string enum option; using Raw JSON.",
                            display_text(name, 40)
                        ),
                    };
                };
                if !opts.iter().any(|existing| existing == s) {
                    opts.push(s.to_string());
                }
            }
            ToolArgFieldKind::Enum(opts)
        } else {
            match prop_obj.get("type").and_then(serde_json::Value::as_str) {
                Some("string") => ToolArgFieldKind::String,
                Some("integer") => ToolArgFieldKind::Integer,
                Some("number") => ToolArgFieldKind::Number,
                Some("boolean") => ToolArgFieldKind::Boolean,
                Some("object") | Some("array") => {
                    return ToolArgFormSpec::Unsupported {
                        reason: format!(
                            "Field '{}' is nested ({}); edit arguments in Raw JSON.",
                            display_text(name, 40),
                            prop_obj
                                .get("type")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("complex")
                        ),
                    };
                }
                _ => {
                    return ToolArgFormSpec::Unsupported {
                        reason: format!(
                            "Field '{}' uses an unsupported schema type; using Raw JSON.",
                            display_text(name, 40)
                        ),
                    };
                }
            }
        };

        let description = prop_obj
            .get("description")
            .and_then(serde_json::Value::as_str)
            .map(|s| display_text(s, 120))
            .filter(|s| !s.is_empty());

        fields.push(ToolArgFieldSpec {
            name: name.clone(),
            kind,
            required: required_set.contains(name),
            description,
        });
    }

    ToolArgFormSpec::Supported { fields }
}

fn default_form_values(fields: &[ToolArgFieldSpec]) -> HashMap<String, ToolArgValue> {
    let mut out = HashMap::with_capacity(fields.len());
    for f in fields {
        let v = match &f.kind {
            ToolArgFieldKind::String | ToolArgFieldKind::Integer | ToolArgFieldKind::Number => {
                ToolArgValue::Text(String::new())
            }
            ToolArgFieldKind::Boolean => ToolArgValue::Bool(None),
            ToolArgFieldKind::Enum(_) => ToolArgValue::Enum(None),
        };
        out.insert(f.name.clone(), v);
    }
    out
}

/// Validate form values and construct the exact JSON object for `tools/call`.
///
/// Blank optional fields are omitted unless explicitly set. When `enforce_required` is `false`
/// (used when exporting Form -> Raw JSON), missing required fields are omitted rather than
/// blocking the switch.
fn build_args_from_form_inner(
    fields: &[ToolArgFieldSpec],
    values: &HashMap<String, ToolArgValue>,
    enforce_required: bool,
) -> Result<serde_json::Value, HashMap<String, String>> {
    let mut map = serde_json::Map::new();
    let mut errors = HashMap::new();

    for f in fields {
        match &f.kind {
            ToolArgFieldKind::String => {
                let raw = match values.get(&f.name) {
                    Some(ToolArgValue::Text(s)) => s.as_str(),
                    _ => "",
                };
                if raw.is_empty() {
                    if enforce_required && f.required {
                        errors.insert(f.name.clone(), "Required.".into());
                    }
                } else {
                    map.insert(f.name.clone(), serde_json::Value::String(raw.to_string()));
                }
            }
            ToolArgFieldKind::Integer => {
                let raw = match values.get(&f.name) {
                    Some(ToolArgValue::Text(s)) => s.trim(),
                    _ => "",
                };
                if raw.is_empty() {
                    if enforce_required && f.required {
                        errors.insert(f.name.clone(), "Required.".into());
                    }
                } else if let Ok(n) = raw.parse::<i64>() {
                    map.insert(f.name.clone(), serde_json::Value::Number(n.into()));
                } else if let Ok(u) = raw.parse::<u64>() {
                    map.insert(f.name.clone(), serde_json::Value::Number(u.into()));
                } else {
                    errors.insert(f.name.clone(), "Must be a whole integer.".into());
                }
            }
            ToolArgFieldKind::Number => {
                let raw = match values.get(&f.name) {
                    Some(ToolArgValue::Text(s)) => s.trim(),
                    _ => "",
                };
                if raw.is_empty() {
                    if enforce_required && f.required {
                        errors.insert(f.name.clone(), "Required.".into());
                    }
                } else {
                    match raw.parse::<f64>() {
                        Ok(n) if n.is_finite() => {
                            if let Some(num) = serde_json::Number::from_f64(n) {
                                map.insert(f.name.clone(), serde_json::Value::Number(num));
                            } else {
                                errors.insert(f.name.clone(), "Must be a finite number.".into());
                            }
                        }
                        _ => {
                            errors.insert(f.name.clone(), "Must be a finite number.".into());
                        }
                    }
                }
            }
            ToolArgFieldKind::Boolean => match values.get(&f.name) {
                Some(ToolArgValue::Bool(Some(b))) => {
                    map.insert(f.name.clone(), serde_json::Value::Bool(*b));
                }
                _ => {
                    if enforce_required && f.required {
                        errors.insert(f.name.clone(), "Required.".into());
                    }
                }
            },
            ToolArgFieldKind::Enum(options) => match values.get(&f.name) {
                Some(ToolArgValue::Enum(Some(selected))) => {
                    if options.iter().any(|o| o == selected) {
                        map.insert(f.name.clone(), serde_json::Value::String(selected.clone()));
                    } else {
                        errors.insert(f.name.clone(), "Must match an allowed option.".into());
                    }
                }
                _ => {
                    if enforce_required && f.required {
                        errors.insert(f.name.clone(), "Required.".into());
                    }
                }
            },
        }
    }

    if errors.is_empty() {
        Ok(serde_json::Value::Object(map))
    } else {
        Err(errors)
    }
}

fn build_args_from_form(
    fields: &[ToolArgFieldSpec],
    values: &HashMap<String, ToolArgValue>,
) -> Result<serde_json::Value, HashMap<String, String>> {
    build_args_from_form_inner(fields, values, true)
}

fn export_form_to_raw_json(
    fields: &[ToolArgFieldSpec],
    values: &HashMap<String, ToolArgValue>,
) -> Result<String, HashMap<String, String>> {
    let val = build_args_from_form_inner(fields, values, false)?;
    Ok(serde_json::to_string_pretty(&val).unwrap_or_else(|_| "{}".into()))
}

/// Parse raw JSON text into form field values when switching Raw JSON -> Form.
/// Refuses invalid JSON, non-objects, unknown keys, or mismatched field types without losing the
/// caller's raw text.
fn parse_raw_json_into_form(
    raw: &str,
    fields: &[ToolArgFieldSpec],
) -> Result<HashMap<String, ToolArgValue>, String> {
    let trimmed = raw.trim();
    let parsed = if trimmed.is_empty() {
        serde_json::json!({})
    } else {
        serde_json::from_str::<serde_json::Value>(trimmed)
            .map_err(|_| "Raw arguments are not valid JSON.".to_string())?
    };
    let Some(map) = parsed.as_object() else {
        return Err("Raw arguments must be a JSON object (e.g. {}).".into());
    };

    let known: HashSet<&str> = fields.iter().map(|f| f.name.as_str()).collect();
    for k in map.keys() {
        if !known.contains(k.as_str()) {
            return Err(format!(
                "Key '{}' is not in this tool's form schema; stay in Raw JSON mode.",
                display_text(k, 40)
            ));
        }
    }

    let mut out = HashMap::with_capacity(fields.len());
    for f in fields {
        let Some(val) = map.get(&f.name).filter(|v| !v.is_null()) else {
            let empty = match &f.kind {
                ToolArgFieldKind::String | ToolArgFieldKind::Integer | ToolArgFieldKind::Number => {
                    ToolArgValue::Text(String::new())
                }
                ToolArgFieldKind::Boolean => ToolArgValue::Bool(None),
                ToolArgFieldKind::Enum(_) => ToolArgValue::Enum(None),
            };
            out.insert(f.name.clone(), empty);
            continue;
        };
        let converted = match &f.kind {
            ToolArgFieldKind::String => {
                let Some(s) = val.as_str() else {
                    return Err(format!(
                        "Field '{}' must be a string in JSON.",
                        display_text(&f.name, 40)
                    ));
                };
                ToolArgValue::Text(s.to_string())
            }
            ToolArgFieldKind::Integer => {
                if let Some(n) = val.as_i64() {
                    ToolArgValue::Text(n.to_string())
                } else if let Some(u) = val.as_u64() {
                    ToolArgValue::Text(u.to_string())
                } else {
                    return Err(format!(
                        "Field '{}' must be an integer in JSON.",
                        display_text(&f.name, 40)
                    ));
                }
            }
            ToolArgFieldKind::Number => {
                if val.as_f64().is_some_and(f64::is_finite) {
                    ToolArgValue::Text(val.to_string())
                } else {
                    return Err(format!(
                        "Field '{}' must be a number in JSON.",
                        display_text(&f.name, 40)
                    ));
                }
            }
            ToolArgFieldKind::Boolean => {
                let Some(b) = val.as_bool() else {
                    return Err(format!(
                        "Field '{}' must be a boolean in JSON.",
                        display_text(&f.name, 40)
                    ));
                };
                ToolArgValue::Bool(Some(b))
            }
            ToolArgFieldKind::Enum(options) => {
                let Some(s) = val.as_str() else {
                    return Err(format!(
                        "Field '{}' must be a string option in JSON.",
                        display_text(&f.name, 40)
                    ));
                };
                if !options.iter().any(|o| o == s) {
                    return Err(format!(
                        "Field '{}' value '{}' is not one of the allowed options.",
                        display_text(&f.name, 40),
                        display_text(s, 40)
                    ));
                }
                ToolArgValue::Enum(Some(s.to_string()))
            }
        };
        out.insert(f.name.clone(), converted);
    }

    Ok(out)
}

#[derive(Debug, PartialEq, Eq)]
enum ManualToolSyncAction {
    Keep,
    Clear,
    Rebuild,
}

fn manual_tool_sync_action(
    selected_server_id: &str,
    selected_tool_name: &str,
    selected_schema: &serde_json::Value,
    refreshed_server_id: &str,
    server_still_valid: bool,
    refreshed_tools: Option<&[McpToolInfo]>,
) -> ManualToolSyncAction {
    if selected_server_id != refreshed_server_id {
        return ManualToolSyncAction::Keep;
    }
    if !server_still_valid {
        return ManualToolSyncAction::Clear;
    }
    let Some(tools) = refreshed_tools else {
        return ManualToolSyncAction::Keep;
    };
    match tools.iter().find(|t| t.name == selected_tool_name) {
        None => ManualToolSyncAction::Clear,
        Some(t) if t.input_schema != *selected_schema => ManualToolSyncAction::Rebuild,
        Some(_) => ManualToolSyncAction::Keep,
    }
}

/// UI state for the manually selected external MCP tool runner inside [`AiPanel`].
struct ManualToolRunner {
    server_id: String,
    tool_name: String,
    exec_key: McpExecutionKey,
    input_schema: serde_json::Value,
    spec: ToolArgFormSpec,
    mode: ToolArgsMode,
    text_fields: HashMap<String, Entity<TextField>>,
    bool_values: HashMap<String, Option<bool>>,
    enum_values: HashMap<String, Option<String>>,
    field_errors: HashMap<String, String>,
    mode_error: Option<String>,
    _subs: Vec<Subscription>,
}

impl ManualToolRunner {
    fn collect_values(&self, cx: &gpui::App) -> HashMap<String, ToolArgValue> {
        let mut out = HashMap::new();
        let ToolArgFormSpec::Supported { fields } = &self.spec else {
            return out;
        };
        for f in fields {
            let v = match &f.kind {
                ToolArgFieldKind::String | ToolArgFieldKind::Integer | ToolArgFieldKind::Number => {
                    let text = self
                        .text_fields
                        .get(&f.name)
                        .map(|e| e.read(cx).text().to_string())
                        .unwrap_or_default();
                    ToolArgValue::Text(text)
                }
                ToolArgFieldKind::Boolean => {
                    ToolArgValue::Bool(self.bool_values.get(&f.name).copied().flatten())
                }
                ToolArgFieldKind::Enum(_) => {
                    ToolArgValue::Enum(self.enum_values.get(&f.name).cloned().flatten())
                }
            };
            out.insert(f.name.clone(), v);
        }
        out
    }

    fn apply_values(&mut self, values: HashMap<String, ToolArgValue>, cx: &mut gpui::App) {
        for (name, val) in values {
            match val {
                ToolArgValue::Text(s) => {
                    if let Some(field) = self.text_fields.get(&name) {
                        field.update(cx, |f, cx| f.set_text(&s, cx));
                    }
                }
                ToolArgValue::Bool(b) => {
                    self.bool_values.insert(name, b);
                }
                ToolArgValue::Enum(e) => {
                    self.enum_values.insert(name, e);
                }
            }
        }
    }
}

fn server_target_detail_line(cfg: &McpServerConfig) -> DetailLine {
    match &cfg.transport {
        McpTransportKind::Stdio => {
            let cmd_line = if cfg.args.is_empty() {
                cfg.command.clone()
            } else {
                format!("{} {}", cfg.command, cfg.args.join(" "))
            };
            DetailLine {
                label: "Server command".into(),
                text: display_text(&cmd_line, 200),
                danger: true,
            }
        }
        McpTransportKind::StreamableHttp { url, .. } => {
            let norm = validate_mcp_http_url(url)
                .map(|v| v.url)
                .unwrap_or_else(|_| url.trim().to_string());
            DetailLine {
                label: "Endpoint URL".into(),
                text: display_text(&norm, 200),
                danger: true,
            }
        }
    }
}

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
    ListingPrompts,
    GettingPrompt,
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

/// The prompts a server listed, tied to its execution config.
#[derive(Clone, Debug)]
struct LoadedPrompts {
    exec_key: McpExecutionKey,
    prompts: Vec<McpPromptInfo>,
}

impl LoadedPrompts {
    fn is_current(&self, srv: &McpServerConfig) -> bool {
        self.exec_key == srv.execution_fingerprint()
    }
}

/// Interactive runner for one selected MCP server prompt (`prompts/get`).
struct ManualPromptRunner {
    server_id: String,
    prompt_name: String,
    description: Option<String>,
    exec_key: McpExecutionKey,
    args: Vec<McpPromptArg>,
    text_fields: HashMap<String, Entity<TextField>>,
    field_errors: HashMap<String, String>,
    _subs: Vec<Subscription>,
}

/// The last tool output and where it came from.
#[derive(Clone, Debug)]
struct McpOutput {
    text: String,
    /// Pre-sanitized preview (<= 600 chars) shown in the MCP output box.
    display_preview: String,
    is_error: bool,
    truncated: bool,
    /// "server / tool" as shown to the user (the server's name when the tool ran).
    source: String,
}

impl McpOutput {
    fn new(text: String, is_error: bool, truncated: bool, source: String) -> Self {
        let display_preview = display_text(&text, 600);
        Self {
            text,
            display_preview,
            is_error,
            truncated,
            source,
        }
    }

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
    PromptGet,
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

fn mcp_server_matches_fingerprint(
    servers: &[McpServerConfig],
    id: &str,
    expected_key: &McpExecutionKey,
) -> bool {
    servers
        .iter()
        .any(|s| s.id == id && s.may_spawn() && s.execution_fingerprint() == *expected_key)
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
            McpResultKind::PromptGet => "MCP prompt",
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

static NEXT_UI_MSG_ID: AtomicU64 = AtomicU64::new(1);

fn next_ui_msg_id() -> u64 {
    NEXT_UI_MSG_ID.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Debug)]
struct UiCommandDisplay {
    header: String,
    preview: String,
}

fn build_command_displays(commands: &[SuggestedCommand]) -> Vec<UiCommandDisplay> {
    commands
        .iter()
        .map(|cmd| UiCommandDisplay {
            header: format!("Command ({})", display_text(&cmd.language, 24)),
            preview: format_command_preview(&cmd.command),
        })
        .collect()
}

fn format_tool_call_args_preview(call: &AiToolCall) -> String {
    let args_pretty =
        serde_json::to_string_pretty(&call.arguments).unwrap_or_else(|_| "{}".to_string());
    cap_preview_chars(&sanitize_chat_text(&args_pretty), 1200)
}

#[derive(Clone, Debug)]
struct UiToolResult {
    result: AiToolResult,
    #[cfg(all(test, not(windows)))]
    declined: bool,
    expanded: bool,
    /// Pre-formatted, sanitized header title.
    display_title: String,
    /// Whether sanitized content exceeds the collapsed 240-char preview.
    is_long: bool,
    /// Pre-sanitized collapsed preview (<= 240 chars).
    preview_collapsed: String,
    /// Pre-sanitized expanded preview (<= 4096 chars).
    preview_expanded: String,
}

#[derive(Clone, Debug)]
struct UiChatMessage {
    id: u64,
    role: &'static str,
    /// Pre-sanitized transcript text shown in the UI (may carry a UI suffix; never sent).
    text: String,
    /// The user's own words (user turns) or the reply (assistant turns): the source of the wire text.
    user_text: String,
    /// Whether terminal context was attached when the turn was sent. The screen text itself is
    /// not kept: later requests only carry a marker.
    had_context: bool,
    fingerprint: ProviderFingerprint,
    commands: Vec<SuggestedCommand>,
    /// Pre-formatted command headers and previews parallel to `commands`.
    command_displays: Vec<UiCommandDisplay>,
    /// Pre-parsed lightweight Markdown blocks (non-empty for assistant turns with text).
    blocks: Vec<MdBlock>,
    tool_calls: Vec<AiToolCall>,
    /// Pre-formatted "Requested tools: ..." label when `tool_calls` is non-empty.
    requested_tools_label: Option<String>,
    tool_result: Option<UiToolResult>,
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
        let raw_text = if had_context {
            format!("{user_text} {}", context_label(context_cut))
        } else {
            user_text.clone()
        };
        let text = sanitize_chat_text(&raw_text);
        Self {
            id: next_ui_msg_id(),
            role: "user",
            text,
            user_text,
            had_context,
            fingerprint,
            commands: Vec::new(),
            command_displays: Vec::new(),
            blocks: Vec::new(),
            tool_calls: Vec::new(),
            requested_tools_label: None,
            tool_result: None,
        }
    }

    fn assistant(
        reply: String,
        commands: Vec<SuggestedCommand>,
        fingerprint: ProviderFingerprint,
    ) -> Self {
        let text = sanitize_chat_text(&reply);
        let command_displays = build_command_displays(&commands);
        let blocks = if reply.is_empty() {
            Vec::new()
        } else {
            parse_markdown(&reply)
        };
        Self {
            id: next_ui_msg_id(),
            role: "assistant",
            text,
            user_text: reply,
            had_context: false,
            fingerprint,
            commands,
            command_displays,
            blocks,
            tool_calls: Vec::new(),
            requested_tools_label: None,
            tool_result: None,
        }
    }

    fn assistant_tool_calls(
        reply: String,
        tool_calls: Vec<AiToolCall>,
        fingerprint: ProviderFingerprint,
    ) -> Self {
        let commands = if reply.is_empty() {
            Vec::new()
        } else {
            extract_suggested_commands(&reply)
        };
        let text = sanitize_chat_text(&reply);
        let command_displays = build_command_displays(&commands);
        let blocks = if reply.is_empty() {
            Vec::new()
        } else {
            parse_markdown(&reply)
        };
        let requested_tools_label = (!tool_calls.is_empty()).then(|| {
            let names: Vec<String> = tool_calls
                .iter()
                .map(|tc| display_text(&tc.name, 64))
                .collect();
            format!("Requested tools: {}", names.join(", "))
        });
        Self {
            id: next_ui_msg_id(),
            role: "assistant",
            text,
            user_text: reply,
            had_context: false,
            fingerprint,
            commands,
            command_displays,
            blocks,
            tool_calls,
            requested_tools_label,
            tool_result: None,
        }
    }

    fn tool_result(
        result: AiToolResult,
        source: String,
        display_name: String,
        declined: bool,
        fingerprint: ProviderFingerprint,
    ) -> Self {
        let status_suffix = if declined {
            " (declined)"
        } else if result.is_error {
            " (error)"
        } else {
            ""
        };
        let display_title = format!(
            "Tool result • {} • {}{}",
            display_text(&source, 50),
            display_text(&display_name, 60),
            status_suffix
        );
        let raw_clean = sanitize_chat_text(&result.content);
        let is_long = raw_clean.chars().count() > 240;
        let preview_collapsed = display_text(&raw_clean, 240);
        let preview_expanded = cap_preview_chars(&raw_clean, 4096);
        Self {
            id: next_ui_msg_id(),
            role: "tool",
            text: raw_clean,
            user_text: String::new(),
            had_context: false,
            fingerprint,
            commands: Vec::new(),
            command_displays: Vec::new(),
            blocks: Vec::new(),
            tool_calls: Vec::new(),
            requested_tools_label: None,
            tool_result: Some(UiToolResult {
                result,
                #[cfg(all(test, not(windows)))]
                declined,
                expanded: false,
                display_title,
                is_long,
                preview_collapsed,
                preview_expanded,
            }),
        }
    }
}

const SYSTEM_PROMPT: &str = "You are a concise terminal assistant inside NekoTerm. Put runnable shell commands in fenced ```sh or ```bash code blocks. Never ask for passwords or secrets.";
const SYSTEM_PROMPT_WITH_TOOLS: &str = "You are a concise terminal assistant inside NekoTerm. Put runnable shell commands in fenced ```sh or ```bash code blocks. Never ask for passwords or secrets. You may call the provided read-only NekoTerm or MCP tools when helpful; every tool call requires explicit user approval.";
const CONTEXT_OMITTED_MARKER: &str = "[terminal context omitted]";
const MAX_WIRE_TOOL_NAME_LEN: usize = 64;
const BUILTIN_SOURCE_LABEL: &str = "Built-in NekoTerm";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BuiltinToolKind {
    ListBookmarks,
    SearchBookmarks,
    ListPanes,
    ReadPaneOutput,
    ReadLastCommand,
}

impl BuiltinToolKind {
    fn is_pane_tool(self) -> bool {
        matches!(
            self,
            BuiltinToolKind::ListPanes
                | BuiltinToolKind::ReadPaneOutput
                | BuiltinToolKind::ReadLastCommand
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ToolTarget {
    Builtin(BuiltinToolKind),
    ExternalMcp {
        server_id: String,
        server_name: String,
        exec_key: Box<McpExecutionKey>,
        original_tool_name: String,
    },
}

#[derive(Clone, Debug)]
struct RegisteredTool {
    wire_name: String,
    display_source: String,
    display_name: String,
    target: ToolTarget,
    def: AiToolDef,
}

/// Deterministic, collision-free tool registry offered to the AI provider for a turn.
#[derive(Clone, Debug, Default)]
struct ToolRegistry {
    tools: Vec<RegisteredTool>,
    by_wire_name: HashMap<String, usize>,
}

fn sanitize_wire_tool_name(prefix: &str, raw_name: &str, used: &mut HashSet<String>) -> String {
    let mut sanitized: String = raw_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        sanitized.push_str("tool");
    }
    let max_base = MAX_WIRE_TOOL_NAME_LEN.saturating_sub(prefix.len());
    let base: String = sanitized.chars().take(max_base).collect();
    let candidate = format!("{prefix}{base}");
    if !candidate.is_empty() && used.insert(candidate.clone()) {
        return candidate;
    }
    for suffix_num in 2usize.. {
        let suffix = format!("_{suffix_num}");
        let max_b = MAX_WIRE_TOOL_NAME_LEN
            .saturating_sub(prefix.len())
            .saturating_sub(suffix.len());
        let short_base: String = sanitized.chars().take(max_b).collect();
        let next = format!("{prefix}{short_base}{suffix}");
        if used.insert(next.clone()) {
            return next;
        }
    }
    unreachable!("suffix counter always finds a unique name")
}

fn builtin_tool_entries(include_pane_tools: bool) -> Vec<RegisteredTool> {
    let mut out = vec![
        RegisteredTool {
            wire_name: "nekoterm__list_bookmarks".into(),
            display_source: BUILTIN_SOURCE_LABEL.into(),
            display_name: "list_bookmarks".into(),
            target: ToolTarget::Builtin(BuiltinToolKind::ListBookmarks),
            def: AiToolDef {
                name: "nekoterm__list_bookmarks".into(),
                description:
                    "List saved NekoTerm connection bookmarks (read-only metadata; secrets and keys are omitted)."
                        .into(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
            },
        },
        RegisteredTool {
            wire_name: "nekoterm__search_bookmarks".into(),
            display_source: BUILTIN_SOURCE_LABEL.into(),
            display_name: "search_bookmarks".into(),
            target: ToolTarget::Builtin(BuiltinToolKind::SearchBookmarks),
            def: AiToolDef {
                name: "nekoterm__search_bookmarks".into(),
                description:
                    "Search saved NekoTerm bookmarks by title, host, user, group, or tag (read-only metadata; zero secrets)."
                        .into(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "Search query text"
                        }
                    },
                    "required": ["query"],
                    "additionalProperties": false
                }),
            },
        },
    ];
    if include_pane_tools {
        out.push(RegisteredTool {
            wire_name: "nekoterm__list_panes".into(),
            display_source: BUILTIN_SOURCE_LABEL.into(),
            display_name: "list_panes".into(),
            target: ToolTarget::Builtin(BuiltinToolKind::ListPanes),
            def: AiToolDef {
                name: "nekoterm__list_panes".into(),
                description:
                    "List open non-Private terminal panes across running NekoTerm windows.".into(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
            },
        });
        out.push(RegisteredTool {
            wire_name: "nekoterm__read_pane_output".into(),
            display_source: BUILTIN_SOURCE_LABEL.into(),
            display_name: "read_pane_output".into(),
            target: ToolTarget::Builtin(BuiltinToolKind::ReadPaneOutput),
            def: AiToolDef {
                name: "nekoterm__read_pane_output".into(),
                description:
                    "Read bounded recent scrollback and visible screen output from a non-Private terminal pane (refused when input is hidden)."
                        .into(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "pane_id": {
                            "type": "integer",
                            "minimum": 1,
                            "description": "Pane identifier returned by nekoterm__list_panes"
                        },
                        "max_lines": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 5000,
                            "description": "Maximum number of lines to return (default 200)"
                        },
                        "max_bytes": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 262144,
                            "description": "Maximum UTF-8 bytes to return"
                        },
                        "raw_ansi": {
                            "type": "boolean",
                            "description": "Reserved compatibility flag; output always strips control and BiDi formatting characters."
                        }
                    },
                    "required": ["pane_id"],
                    "additionalProperties": false
                }),
            },
        });
        out.push(RegisteredTool {
            wire_name: "nekoterm__read_last_command".into(),
            display_source: BUILTIN_SOURCE_LABEL.into(),
            display_name: "read_last_command".into(),
            target: ToolTarget::Builtin(BuiltinToolKind::ReadLastCommand),
            def: AiToolDef {
                name: "nekoterm__read_last_command".into(),
                description:
                    "Read the last finished command's output and exit code captured by OSC 133 shell integration from a non-Private pane."
                        .into(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "pane_id": {
                            "type": "integer",
                            "minimum": 1,
                            "description": "Pane identifier returned by nekoterm__list_panes"
                        },
                        "max_bytes": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 262144,
                            "description": "Maximum UTF-8 bytes to return"
                        },
                        "raw_ansi": {
                            "type": "boolean",
                            "description": "Reserved compatibility flag; output always strips control and BiDi formatting characters."
                        }
                    },
                    "required": ["pane_id"],
                    "additionalProperties": false
                }),
            },
        });
    }
    out
}

impl ToolRegistry {
    fn build(
        pane_private: bool,
        servers: &[McpServerConfig],
        loaded_tools: &HashMap<String, LoadedTools>,
    ) -> Self {
        let mut reg = Self::default();
        let mut used = HashSet::new();

        for entry in builtin_tool_entries(!pane_private) {
            if reg.tools.len() >= MAX_AI_TOOLS {
                break;
            }
            used.insert(entry.wire_name.clone());
            let idx = reg.tools.len();
            reg.by_wire_name.insert(entry.wire_name.clone(), idx);
            reg.tools.push(entry);
        }

        for (server_idx, srv) in servers.iter().filter(|s| s.may_spawn()).enumerate() {
            if reg.tools.len() >= MAX_AI_TOOLS {
                break;
            }
            let Some(loaded) = loaded_tools.get(&srv.id).filter(|l| l.is_current(srv)) else {
                continue;
            };
            let prefix = format!("mcp__{server_idx}__");
            let source = format!("MCP server: {}", display_text(&srv.name, 60));
            let exec_key = srv.execution_fingerprint();
            for tool in &loaded.tools {
                if reg.tools.len() >= MAX_AI_TOOLS {
                    break;
                }
                if srv.is_tool_disabled(&tool.name) {
                    continue;
                }
                let wire_name = sanitize_wire_tool_name(&prefix, &tool.name, &mut used);
                let idx = reg.tools.len();
                let def = AiToolDef {
                    name: wire_name.clone(),
                    description: tool.description.clone(),
                    input_schema: tool.input_schema.clone(),
                };
                reg.by_wire_name.insert(wire_name.clone(), idx);
                reg.tools.push(RegisteredTool {
                    wire_name,
                    display_source: source.clone(),
                    display_name: display_text(&tool.name, 80),
                    target: ToolTarget::ExternalMcp {
                        server_id: srv.id.clone(),
                        server_name: srv.name.clone(),
                        exec_key: Box::new(exec_key.clone()),
                        original_tool_name: tool.name.clone(),
                    },
                    def,
                });
            }
        }
        reg
    }

    fn defs(&self) -> Vec<AiToolDef> {
        self.tools.iter().map(|t| t.def.clone()).collect()
    }

    fn lookup(&self, wire_name: &str) -> Option<&RegisteredTool> {
        self.by_wire_name
            .get(wire_name)
            .and_then(|&idx| self.tools.get(idx))
    }

    fn len(&self) -> usize {
        self.tools.len()
    }
}

fn parse_optional_positive_usize_arg(
    args: &serde_json::Value,
    key: &str,
) -> Result<Option<usize>, String> {
    let Some(v) = args.get(key) else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let Some(n) = v.as_u64() else {
        return Err(format!("'{key}' must be a positive integer"));
    };
    if n == 0 {
        return Err(format!("'{key}' must be at least 1"));
    }
    let parsed = usize::try_from(n).map_err(|_| format!("'{key}' is out of range"))?;
    Ok(Some(parsed))
}

fn parse_optional_bool_arg(args: &serde_json::Value, key: &str) -> Result<bool, String> {
    let Some(v) = args.get(key) else {
        return Ok(false);
    };
    if v.is_null() {
        return Ok(false);
    }
    v.as_bool()
        .ok_or_else(|| format!("'{key}' must be a boolean"))
}

fn parse_required_pane_id_arg(args: &serde_json::Value) -> Result<u64, String> {
    let Some(pane_id) = args.get("pane_id").and_then(serde_json::Value::as_u64) else {
        return Err("Missing required positive integer 'pane_id' argument".into());
    };
    if pane_id == 0 {
        return Err("'pane_id' must be at least 1".into());
    }
    Ok(pane_id)
}

fn parse_search_bookmarks_query(args: &serde_json::Value) -> Result<String, String> {
    let Some(q) = args.get("query").and_then(serde_json::Value::as_str) else {
        return Err("search_bookmarks requires a string 'query' argument".into());
    };
    if q.len() > 512 {
        return Err("'query' exceeds 512 byte limit".into());
    }
    Ok(q.to_string())
}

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

/// The messages for one plain (non-tool) request: the system prompt, the earlier user and text
/// assistant turns that were sent to this same provider/endpoint/model, then the new user turn.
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
        } else if m.role == "assistant" && !m.user_text.is_empty() {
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

/// Build structured [`AiMessage`] history for a tool-calling request (both Round 0 and follow-up
/// rounds). Filters strictly to `current` fingerprint and guarantees:
/// * No cross-provider tool history is ever sent.
/// * No orphaned `ToolResult` without its immediately preceding matching `Assistant { tool_calls }`
///   can ever be emitted.
/// * Incomplete/cancelled `Assistant { tool_calls }` batches (missing any `tool_call_id` result)
///   downgrade to plain assistant text (if non-empty) and drop their partial results.
fn build_wire_ai_messages(
    history: &[UiChatMessage],
    current: &ProviderFingerprint,
    next_user: Option<(&str, Option<&str>)>,
) -> Vec<AiMessage> {
    let mut out = vec![AiMessage::system(SYSTEM_PROMPT_WITH_TOOLS)];
    let filtered: Vec<&UiChatMessage> = history
        .iter()
        .filter(|m| &m.fingerprint == current)
        .collect();

    let mut i = 0;
    while i < filtered.len() {
        let m = filtered[i];
        match m.role {
            "user" => {
                out.push(AiMessage::user(wire_user_text(
                    &m.user_text,
                    None,
                    m.had_context,
                )));
                i += 1;
            }
            "assistant" => {
                if m.tool_calls.is_empty() {
                    if !m.user_text.is_empty() {
                        out.push(AiMessage::assistant(m.user_text.clone()));
                    }
                    i += 1;
                } else {
                    // Gather immediately following tool results matching this assistant turn.
                    let mut j = i + 1;
                    let mut by_id: HashMap<&str, &AiToolResult> = HashMap::new();
                    while j < filtered.len() && filtered[j].role == "tool" {
                        if let Some(tr) = filtered[j].tool_result.as_ref() {
                            by_id.insert(tr.result.tool_call_id.as_str(), &tr.result);
                        }
                        j += 1;
                    }
                    let all_matched = m
                        .tool_calls
                        .iter()
                        .all(|tc| by_id.contains_key(tc.id.as_str()));
                    if all_matched {
                        out.push(AiMessage::assistant_with_tools(
                            m.user_text.clone(),
                            m.tool_calls.clone(),
                        ));
                        for tc in &m.tool_calls {
                            if let Some(tr) = by_id.get(tc.id.as_str()) {
                                out.push(AiMessage::tool_result((*tr).clone()));
                            }
                        }
                    } else if !m.user_text.is_empty() {
                        out.push(AiMessage::assistant(m.user_text.clone()));
                    }
                    i = j;
                }
            }
            // Orphaned tool result without a preceding matching assistant turn: never emit.
            _ => {
                i += 1;
            }
        }
    }

    if let Some((user_text, context)) = next_user {
        out.push(AiMessage::user(wire_user_text(
            user_text,
            context,
            context.is_some(),
        )));
    }
    out
}

/// Everything `execute_send` needs to start a tool-enabled Round 0 turn.
fn begin_turn_with_tools(
    history: &[UiChatMessage],
    fingerprint: &ProviderFingerprint,
    user_text: &str,
    context: Option<&AttachedContext>,
) -> (Vec<AiMessage>, UiChatMessage) {
    let wire = build_wire_ai_messages(
        history,
        fingerprint,
        Some((user_text, context.map(|c| c.text.as_str()))),
    );
    let turn = UiChatMessage::user(
        user_text.to_string(),
        context.is_some(),
        context.is_some_and(|c| c.cut),
        fingerprint.clone(),
    );
    (wire, turn)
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

struct InFlightRequest {
    req_id: u64,
    cancel: Arc<AtomicBool>,
    request_gen: u64,
    clear_gen: u64,
    fingerprint: ProviderFingerprint,
    key_source: AiKeySource,
    with_tools: bool,
    round: usize,
    registry: ToolRegistry,
}

#[derive(Clone, Debug)]
struct ExecutingTool {
    exec_gen: u64,
}

#[derive(Clone, Debug)]
struct PendingToolBatch {
    total_calls: usize,
    remaining: VecDeque<AiToolCall>,
    /// Pre-formatted, sanitized JSON argument previews parallel to the original calls
    /// (indexed by `results.len()`).
    args_previews: Vec<String>,
    results: Vec<AiToolResult>,
    round: usize,
    fingerprint: ProviderFingerprint,
    key_source: AiKeySource,
    request_gen: u64,
    clear_gen: u64,
    registry: ToolRegistry,
    executing: Option<ExecutingTool>,
}

impl PendingToolBatch {
    fn precompute_args_previews(calls: &[AiToolCall]) -> Vec<String> {
        calls.iter().map(format_tool_call_args_preview).collect()
    }

    fn head_args_preview(&self) -> String {
        if let Some(cached) = self.args_previews.get(self.results.len()) {
            return cached.clone();
        }
        self.remaining
            .front()
            .map(format_tool_call_args_preview)
            .unwrap_or_else(|| "{}".to_string())
    }
}

/// Cached parsed AI/MCP settings keyed by the held `Arc<AppSettings>` (keeping the old `Arc`
/// alive guarantees `Arc::ptr_eq` is ABA-free).
struct CachedAiSettings {
    settings: Arc<nekoterm_store::AppSettings>,
    provider: AiProvider,
    fingerprint: ProviderFingerprint,
    subtitle: String,
    enabled_servers: Arc<Vec<McpServerConfig>>,
}

/// Throttle Markdown re-parsing during live token streaming so long replies avoid O(N^2) work (M4).
const STREAM_MD_PARSE_INTERVAL: Duration = Duration::from_millis(50);

/// Live streaming assistant turn accumulated from SSE/NDJSON deltas before commit.
#[derive(Clone, Debug)]
struct StreamingTurn {
    id: u64,
    req_id: u64,
    raw_text: String,
    blocks: Vec<MdBlock>,
    last_md_parse: Instant,
}

enum StreamChatMsg {
    Delta(String),
    Done(Result<String, SendFailure>),
}

enum StreamToolMsg {
    Delta(String),
    Done(Result<AiReply, SendFailure>),
}

/// One virtualized item inside the chat history `gpui::list`.
#[derive(Clone, Debug, Eq)]
enum HistoryRow {
    DisabledNotice,
    EmptyHint,
    ProviderSeparator(String),
    Message {
        index: usize,
        id: u64,
        expanded: bool,
    },
    PendingUser {
        id: u64,
    },
    StreamingAssistant {
        id: u64,
        text_len: usize,
    },
    ToolApproval {
        step: usize,
        call_id: String,
        running: bool,
        blocked_private: bool,
    },
}

/// Compare `HistoryRow` by visual identity and layout-affecting state (ignoring `index` on
/// `Message` so front-trims or prepends keep matching existing messages in the suffix and
/// preserve scroll position via `sync_list_state_keys`).
impl PartialEq for HistoryRow {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::DisabledNotice, Self::DisabledNotice) | (Self::EmptyHint, Self::EmptyHint) => {
                true
            }
            (Self::ProviderSeparator(a), Self::ProviderSeparator(b)) => a == b,
            (
                Self::Message {
                    id: a_id,
                    expanded: a_exp,
                    ..
                },
                Self::Message {
                    id: b_id,
                    expanded: b_exp,
                    ..
                },
            ) => a_id == b_id && a_exp == b_exp,
            (Self::PendingUser { id: a }, Self::PendingUser { id: b }) => a == b,
            (
                Self::StreamingAssistant {
                    id: a_id,
                    text_len: a_len,
                },
                Self::StreamingAssistant {
                    id: b_id,
                    text_len: b_len,
                },
            ) => a_id == b_id && a_len == b_len,
            (
                Self::ToolApproval {
                    step: a_step,
                    call_id: a_cid,
                    running: a_run,
                    blocked_private: a_blk,
                },
                Self::ToolApproval {
                    step: b_step,
                    call_id: b_cid,
                    running: b_run,
                    blocked_private: b_blk,
                },
            ) => a_step == b_step && a_cid == b_cid && a_run == b_run && a_blk == b_blk,
            _ => false,
        }
    }
}

pub struct AiPanel {
    focus: FocusHandle,
    prompt: Entity<TextField>,
    mcp_args: Entity<TextField>,
    messages: Vec<UiChatMessage>,
    pending_user: Option<PendingTurn>,
    streaming_reply: Option<StreamingTurn>,
    /// Local persisted AI chat threads (newest first). Never written for Private tabs.
    threads: Vec<AiThread>,
    active_thread_id: Option<String>,
    /// True once any turn in the current in-memory conversation ran on a Private tab:
    /// blocks all SQLite writes for the current conversation until switched/cleared.
    ephemeral_private: bool,
    thread_gen: u64,
    loading_thread: Option<u64>,
    threads_loaded: bool,
    threads_drawer_open: bool,
    threads_scroll: ScrollHandle,
    /// Prompts of failed or cancelled turns that could not go back into a field already in use.
    unsent: Vec<String>,
    /// The oldest unsent prompt was dropped at the cap; said under the list.
    unsent_dropped: bool,
    attach: AttachChoice,
    /// Opt-in tool calling for chat (OFF by default). Kept separate from Private-pane clamping so
    /// visiting a Private tab clamps built-in pane tools without losing the user's choice.
    tools_enabled: bool,
    in_flight: Option<InFlightRequest>,
    pending_tools: Option<PendingToolBatch>,
    next_req_id: u64,
    request_gen: u64,
    tool_exec_gen: u64,
    error: Option<String>,
    tool_notice: Option<String>,
    history_list: ListState,
    history_rows: Arc<Vec<HistoryRow>>,
    cached_settings: Option<Arc<CachedAiSettings>>,
    mcp_scroll: ScrollHandle,
    mcp_tools: HashMap<String, LoadedTools>,
    mcp_resources: HashMap<String, LoadedResources>,
    mcp_prompts: HashMap<String, LoadedPrompts>,
    manual_tool: Option<ManualToolRunner>,
    manual_prompt: Option<ManualPromptRunner>,
    mcp_busy: McpBusy,
    mcp_output: Option<McpOutput>,
    mcp_output_gen: u64,
    clear_gen: u64,
    #[cfg(feature = "test-hooks")]
    e2e_opened_logged: bool,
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
        subs.push(cx.subscribe_in(
            &mcp_args,
            window,
            |this, _f, ev: &FieldEvent, _w, cx| match ev {
                FieldEvent::Changed => {
                    if let Some(r) = this.manual_tool.as_mut()
                        && r.mode_error.take().is_some()
                    {
                        cx.notify();
                    }
                }
                FieldEvent::Submit => this.submit_active_manual_mcp_tool(cx),
                FieldEvent::Cancel => cx.emit(AiPanelEvent::Close),
            },
        ));
        subs.push(
            cx.observe_global::<crate::app::SettingsGlobal>(|this: &mut AiPanel, cx| {
                this.on_settings_changed(cx);
            }),
        );
        Self {
            focus: cx.focus_handle(),
            prompt,
            mcp_args,
            messages: Vec::new(),
            pending_user: None,
            streaming_reply: None,
            threads: Vec::new(),
            active_thread_id: None,
            ephemeral_private: false,
            thread_gen: 1,
            loading_thread: None,
            threads_loaded: false,
            threads_drawer_open: false,
            threads_scroll: ScrollHandle::new(),
            unsent: Vec::new(),
            unsent_dropped: false,
            attach: AttachChoice::default(),
            tools_enabled: false,
            in_flight: None,
            pending_tools: None,
            next_req_id: 1,
            request_gen: 1,
            tool_exec_gen: 1,
            error: None,
            tool_notice: None,
            history_list: ListState::new(0, ListAlignment::Top, px(240.0)),
            history_rows: Arc::new(Vec::new()),
            cached_settings: None,
            mcp_scroll: ScrollHandle::new(),
            mcp_tools: HashMap::new(),
            mcp_resources: HashMap::new(),
            mcp_prompts: HashMap::new(),
            manual_tool: None,
            manual_prompt: None,
            mcp_busy: McpBusy::default(),
            mcp_output: None,
            mcp_output_gen: 1,
            clear_gen: 1,
            #[cfg(feature = "test-hooks")]
            e2e_opened_logged: false,
            _subs: subs,
        }
    }

    pub fn focus_handles(&self, cx: &gpui::App) -> Vec<FocusHandle> {
        let mut handles = vec![
            self.focus.clone(),
            self.prompt.read(cx).focus_handle(cx),
            self.mcp_args.read(cx).focus_handle(cx),
        ];
        if let Some(runner) = &self.manual_tool {
            for field in runner.text_fields.values() {
                handles.push(field.read(cx).focus_handle(cx));
            }
        }
        if let Some(runner) = &self.manual_prompt {
            for field in runner.text_fields.values() {
                handles.push(field.read(cx).focus_handle(cx));
            }
        }
        handles
    }

    /// Pre-seed the chat composer with an explain prompt (e.g. from right-clicking a selection or
    /// failed OSC 133 command) WITHOUT auto-sending so the user always reviews first.
    pub fn seed_explain_prompt(&mut self, prompt: String, cx: &mut Context<Self>) {
        self.error = None;
        self.prompt.update(cx, |f, cx| f.set_text(&prompt, cx));
        cx.notify();
    }

    pub fn primary_focus_handle(&self, cx: &gpui::App) -> FocusHandle {
        self.prompt.read(cx).focus_handle(cx)
    }

    fn ensure_cached_settings(
        &mut self,
        settings: &Arc<nekoterm_store::AppSettings>,
    ) -> Arc<CachedAiSettings> {
        if let Some(c) = &self.cached_settings
            && Arc::ptr_eq(&c.settings, settings)
        {
            return Arc::clone(c);
        }
        let (provider, endpoint, model, _) = read_ai_settings(settings);
        let fingerprint = ProviderFingerprint::new(provider, &endpoint, &model);
        let subtitle = header_subtitle(provider, &endpoint, &model);
        let enabled: Vec<McpServerConfig> = load_servers(settings)
            .into_iter()
            .filter(|s| s.may_spawn())
            .collect();
        let next = Arc::new(CachedAiSettings {
            settings: Arc::clone(settings),
            provider,
            fingerprint,
            subtitle,
            enabled_servers: Arc::new(enabled),
        });
        self.cached_settings = Some(Arc::clone(&next));
        next
    }

    fn build_history_rows(
        &self,
        provider: AiProvider,
        current_fp: &ProviderFingerprint,
    ) -> Vec<HistoryRow> {
        let mut rows = Vec::with_capacity(self.messages.len() + 4);
        if provider == AiProvider::Disabled {
            rows.push(HistoryRow::DisabledNotice);
        }
        if self.messages.is_empty()
            && self.pending_user.is_none()
            && provider != AiProvider::Disabled
        {
            rows.push(HistoryRow::EmptyHint);
        }
        let mut prev_fp: Option<&ProviderFingerprint> = None;
        for (mi, msg) in self.messages.iter().enumerate() {
            if let Some(prev) = prev_fp
                && prev != &msg.fingerprint
            {
                rows.push(HistoryRow::ProviderSeparator(sanitize_chat_text(
                    &provider_change_notice(prev, &msg.fingerprint),
                )));
            }
            prev_fp = Some(&msg.fingerprint);
            let expanded = msg.tool_result.as_ref().is_some_and(|tr| tr.expanded);
            rows.push(HistoryRow::Message {
                index: mi,
                id: msg.id,
                expanded,
            });
        }
        if let Some(pending) = &self.pending_user {
            let msg = &pending.ui_message;
            if let Some(prev) = prev_fp
                && prev != &msg.fingerprint
            {
                rows.push(HistoryRow::ProviderSeparator(sanitize_chat_text(
                    &provider_change_notice(prev, &msg.fingerprint),
                )));
            }
            prev_fp = Some(&msg.fingerprint);
            rows.push(HistoryRow::PendingUser { id: msg.id });
        }
        if let Some(streaming) = &self.streaming_reply {
            rows.push(HistoryRow::StreamingAssistant {
                id: streaming.id,
                text_len: streaming.raw_text.len(),
            });
        }
        if let Some(batch) = &self.pending_tools
            && let Some(call) = batch.remaining.front()
        {
            let blocked_private = batch.registry.lookup(&call.name).is_some_and(|reg| {
                matches!(reg.target, ToolTarget::Builtin(k) if k.is_pane_tool())
                    && self.attach.pane_private
            });
            rows.push(HistoryRow::ToolApproval {
                step: batch.results.len(),
                call_id: call.id.clone(),
                running: batch.executing.is_some(),
                blocked_private,
            });
        }
        if provider != AiProvider::Disabled
            && let Some(prev) = prev_fp
            && prev != current_fp
        {
            rows.push(HistoryRow::ProviderSeparator(sanitize_chat_text(
                &provider_change_notice(prev, current_fp),
            )));
        }
        rows
    }

    fn sync_history_list(
        &mut self,
        scroll_to_bottom: bool,
        provider: AiProvider,
        current_fp: &ProviderFingerprint,
    ) {
        let rows = self.build_history_rows(provider, current_fp);
        let new_len = rows.len();
        sync_list_state_keys(&self.history_list, &self.history_rows, &rows);
        self.history_rows = Arc::new(rows);
        if scroll_to_bottom && new_len > 0 {
            self.history_list.scroll_to(ListOffset {
                item_ix: new_len,
                offset_in_item: px(0.0),
            });
        }
    }

    fn sync_history_list_from_cx(&mut self, scroll_to_bottom: bool, cx: &gpui::App) {
        let settings = crate::app::settings(cx);
        let cached = self.ensure_cached_settings(&settings);
        self.sync_history_list(scroll_to_bottom, cached.provider, &cached.fingerprint);
    }

    fn on_settings_changed(&mut self, cx: &mut Context<Self>) {
        self.prune_mcp_tools(cx);
        let settings = crate::app::settings(cx);
        let cached = self.ensure_cached_settings(&settings);
        let provider = cached.provider;
        let live_fp = &cached.fingerprint;

        let pending_mismatch = self
            .pending_tools
            .as_ref()
            .is_some_and(|b| provider == AiProvider::Disabled || &b.fingerprint != live_fp);
        let in_flight_tool_mismatch = self.in_flight.as_ref().is_some_and(|req| {
            req.with_tools && (provider == AiProvider::Disabled || &req.fingerprint != live_fp)
        });
        if pending_mismatch || in_flight_tool_mismatch {
            self.abort_active_session(
                Some("AI provider settings changed; cancelled active tool session.".into()),
                false,
                cx,
            );
        } else {
            self.sync_history_list(false, provider, live_fp);
        }
    }

    /// Abort any active vault-backed AI request or tool session when the vault locks.
    pub fn on_vault_locked(&mut self, cx: &mut Context<Self>) {
        let settings = crate::app::settings(cx);
        let (_, _, _, live_key_source) = read_ai_settings(&settings);
        let uses_vault = live_key_source == AiKeySource::Vault
            || self
                .in_flight
                .as_ref()
                .is_some_and(|r| r.key_source == AiKeySource::Vault)
            || self
                .pending_tools
                .as_ref()
                .is_some_and(|b| b.key_source == AiKeySource::Vault);
        if uses_vault && (self.in_flight.is_some() || self.pending_tools.is_some()) {
            self.abort_active_session(
                Some("The password vault locked; cancelled the active AI request.".into()),
                true,
                cx,
            );
        }
    }

    fn toggle_tools_enabled(&mut self, cx: &mut Context<Self>) {
        self.tools_enabled = !self.tools_enabled;
        if !self.tools_enabled {
            let tool_active = self.pending_tools.is_some()
                || self.in_flight.as_ref().is_some_and(|r| r.with_tools);
            if tool_active {
                self.abort_active_session(
                    Some("Chat tools disabled; cancelled active tool session.".into()),
                    false,
                    cx,
                );
                return;
            }
        }
        cx.notify();
    }

    fn abort_active_session(
        &mut self,
        note: Option<String>,
        as_error: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(req) = self.in_flight.take() {
            req.cancel.store(true, Ordering::SeqCst);
        }
        // Do NOT end `self.mcp_busy` here: if an external stdio MCP call is still running in the
        // background, `finish_async_tool_execution` remains the single owner that clears its busy
        // slot when the subprocess call actually returns.
        self.pending_tools = None;
        self.streaming_reply = None;
        self.request_gen = self.request_gen.wrapping_add(1);
        self.tool_exec_gen = self.tool_exec_gen.wrapping_add(1);
        self.restore_pending_turn(cx);
        if let Some(msg) = note {
            if as_error {
                self.error = Some(msg);
            } else {
                self.tool_notice = Some(msg);
            }
        }
        self.sync_history_list_from_cx(false, cx);
        cx.notify();
    }

    fn prune_mcp_tools(&mut self, cx: &mut Context<Self>) {
        let settings = crate::app::settings(cx);
        let enabled = Arc::clone(&self.ensure_cached_settings(&settings).enabled_servers);
        let before_tools = self.mcp_tools.len();
        let before_res = self.mcp_resources.len();
        let before_prompts = self.mcp_prompts.len();
        // A listing stays only for a server that is still enabled with the same execution config
        // (command, args, cwd, env) it was loaded with.
        self.mcp_tools
            .retain(|id, l| enabled.iter().any(|s| s.id == *id && l.is_current(s)));
        self.mcp_resources
            .retain(|id, l| enabled.iter().any(|s| s.id == *id && l.is_current(s)));
        self.mcp_prompts
            .retain(|id, l| enabled.iter().any(|s| s.id == *id && l.is_current(s)));
        let runner_stale = self.manual_tool.as_ref().is_some_and(|r| {
            !enabled.iter().any(|s| {
                s.id == r.server_id
                    && s.execution_fingerprint() == r.exec_key
                    && !s.is_tool_disabled(&r.tool_name)
            }) || !self
                .mcp_tools
                .get(&r.server_id)
                .is_some_and(|l| l.tools.iter().any(|t| t.name == r.tool_name))
        });
        if runner_stale {
            self.manual_tool = None;
        }
        let prompt_stale = self.manual_prompt.as_ref().is_some_and(|r| {
            !enabled
                .iter()
                .any(|s| s.id == r.server_id && s.execution_fingerprint() == r.exec_key)
                || !self
                    .mcp_prompts
                    .get(&r.server_id)
                    .is_some_and(|l| l.prompts.iter().any(|p| p.name == r.prompt_name))
        });
        if prompt_stale {
            self.manual_prompt = None;
        }
        if self.mcp_tools.len() != before_tools
            || self.mcp_resources.len() != before_res
            || self.mcp_prompts.len() != before_prompts
            || runner_stale
            || prompt_stale
        {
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
        if self.in_flight.is_some() || self.pending_tools.is_some() || self.loading_thread.is_some()
        {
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
        if self.in_flight.is_some() || self.pending_tools.is_some() || self.loading_thread.is_some()
        {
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
        let is_private_turn = ctx.is_private || self.attach.pane_private;
        if is_private_turn {
            // CRITICAL PRIVACY: once a turn runs on a Private tab, mark the active conversation
            // ephemeral so NOTHING is ever persisted to SQLite.
            self.ephemeral_private = true;
            self.active_thread_id = None;
        }
        let attached = if should_attach(self.attach.wanted, ctx.is_private, ctx.input_hidden) {
            ctx.context_text
                .as_deref()
                .and_then(|t| attach_context(t, ctx.context_pre_cut))
        } else {
            None
        };

        let fingerprint = ProviderFingerprint::new(provider, &endpoint, &model);
        self.error = None;
        self.tool_notice = None;
        self.streaming_reply = None;
        self.prompt.update(cx, |f, cx| f.clear(cx));

        let req_id = self.next_req_id;
        self.next_req_id += 1;
        self.request_gen = self.request_gen.wrapping_add(1);
        let request_gen = self.request_gen;
        let clear_gen = self.clear_gen;
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = cancel.clone();

        if !self.tools_enabled {
            let (wire_messages, ui_message) =
                begin_turn(&self.messages, &fingerprint, &user_text, attached.as_ref());
            self.pending_user = Some(PendingTurn {
                ui_message,
                restore_prompt: user_text,
            });
            self.in_flight = Some(InFlightRequest {
                req_id,
                cancel,
                request_gen,
                clear_gen,
                fingerprint,
                key_source,
                with_tools: false,
                round: 0,
                registry: ToolRegistry::default(),
            });
            self.sync_history_list_from_cx(true, cx);
            cx.notify();

            let (tx, mut rx) = futures::channel::mpsc::unbounded::<StreamChatMsg>();
            let tx_done = tx.clone();
            let spawn_res = std::thread::Builder::new()
                .name("ai-chat-stream".into())
                .stack_size(nekoterm_core::IO_THREAD_STACK)
                .spawn(move || {
                    let res = (|| -> Result<String, SendFailure> {
                        let leased_key = resolve_ai_key_material(key_source, svc)?;
                        let api_key = extract_ai_api_key(leased_key.as_ref())?;
                        let cfg = AiConfig {
                            provider,
                            endpoint,
                            model,
                            api_key,
                        };
                        send_chat_stream(&cfg, &wire_messages, Some(&cancel_bg), |delta| {
                            if !cancel_bg.load(Ordering::Relaxed) {
                                let _ = tx.unbounded_send(StreamChatMsg::Delta(delta.to_string()));
                            }
                        })
                        .map_err(SendFailure::Ai)
                    })();
                    let _ = tx_done.unbounded_send(StreamChatMsg::Done(res));
                });
            if spawn_res.is_err() {
                self.finish_send(
                    req_id,
                    Err(SendFailure::Message(
                        "Could not start AI request thread.".into(),
                    )),
                    cx,
                );
                return;
            }
            cx.spawn(async move |this, cx| {
                while let Some(first) = rx.next().await {
                    let mut delta_buf = String::new();
                    let mut done_res: Option<Result<String, SendFailure>> = None;
                    match first {
                        StreamChatMsg::Delta(s) => delta_buf.push_str(&s),
                        StreamChatMsg::Done(r) => done_res = Some(r),
                    }
                    // Coalesce burst of queued token deltas into one UI update.
                    while done_res.is_none() {
                        match rx.try_recv() {
                            Ok(StreamChatMsg::Delta(s)) => delta_buf.push_str(&s),
                            Ok(StreamChatMsg::Done(r)) => done_res = Some(r),
                            Err(_) => break,
                        }
                    }
                    if !delta_buf.is_empty()
                        && this
                            .update(cx, |panel, cx| {
                                panel.append_stream_delta(req_id, &delta_buf, cx);
                            })
                            .is_err()
                    {
                        break;
                    }
                    if let Some(res) = done_res {
                        let _ = this.update(cx, |panel, cx| {
                            panel.finish_send(req_id, res, cx);
                        });
                        break;
                    }
                }
            })
            .detach();
            return;
        }

        // Tool-calling path (Round 0): Private tab omits built-in pane tools.
        let pane_private = is_private_turn;
        let servers = Arc::clone(&self.ensure_cached_settings(&settings).enabled_servers);
        let registry = ToolRegistry::build(pane_private, &servers, &self.mcp_tools);
        let tool_defs = registry.defs();
        let (wire_messages, ui_message) =
            begin_turn_with_tools(&self.messages, &fingerprint, &user_text, attached.as_ref());

        self.pending_user = Some(PendingTurn {
            ui_message,
            restore_prompt: user_text,
        });
        self.in_flight = Some(InFlightRequest {
            req_id,
            cancel,
            request_gen,
            clear_gen,
            fingerprint,
            key_source,
            with_tools: true,
            round: 0,
            registry,
        });
        self.sync_history_list_from_cx(true, cx);
        cx.notify();

        self.spawn_tool_stream_request(
            req_id,
            request_gen,
            clear_gen,
            provider,
            endpoint,
            model,
            key_source,
            svc,
            wire_messages,
            tool_defs,
            cancel_bg,
            cx,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_tool_stream_request(
        &mut self,
        req_id: u64,
        request_gen: u64,
        clear_gen: u64,
        provider: AiProvider,
        endpoint: String,
        model: String,
        key_source: AiKeySource,
        svc: Option<crate::app::Services>,
        wire_messages: Vec<AiMessage>,
        tool_defs: Vec<AiToolDef>,
        cancel_bg: Arc<AtomicBool>,
        cx: &mut Context<Self>,
    ) {
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<StreamToolMsg>();
        let tx_done = tx.clone();
        let spawn_res = std::thread::Builder::new()
            .name("ai-tool-stream".into())
            .stack_size(nekoterm_core::IO_THREAD_STACK)
            .spawn(move || {
                let res = (|| -> Result<AiReply, SendFailure> {
                    let leased_key = resolve_ai_key_material(key_source, svc)?;
                    let api_key = extract_ai_api_key(leased_key.as_ref())?;
                    let cfg = AiConfig {
                        provider,
                        endpoint,
                        model,
                        api_key,
                    };
                    send_chat_with_tools_stream(
                        &cfg,
                        &wire_messages,
                        &tool_defs,
                        Some(&cancel_bg),
                        |delta| {
                            if !cancel_bg.load(Ordering::Relaxed) {
                                let _ = tx.unbounded_send(StreamToolMsg::Delta(delta.to_string()));
                            }
                        },
                    )
                    .map_err(SendFailure::Ai)
                })();
                let _ = tx_done.unbounded_send(StreamToolMsg::Done(res));
            });
        if spawn_res.is_err() {
            self.finish_send_with_tools(
                req_id,
                request_gen,
                clear_gen,
                Err(SendFailure::Message(
                    "Could not start AI request thread.".into(),
                )),
                cx,
            );
            return;
        }
        cx.spawn(async move |this, cx| {
            while let Some(first) = rx.next().await {
                let mut delta_buf = String::new();
                let mut done_res: Option<Result<AiReply, SendFailure>> = None;
                match first {
                    StreamToolMsg::Delta(s) => delta_buf.push_str(&s),
                    StreamToolMsg::Done(r) => done_res = Some(r),
                }
                while done_res.is_none() {
                    match rx.try_recv() {
                        Ok(StreamToolMsg::Delta(s)) => delta_buf.push_str(&s),
                        Ok(StreamToolMsg::Done(r)) => done_res = Some(r),
                        Err(_) => break,
                    }
                }
                if !delta_buf.is_empty()
                    && this
                        .update(cx, |panel, cx| {
                            panel.append_stream_delta(req_id, &delta_buf, cx);
                        })
                        .is_err()
                {
                    break;
                }
                if let Some(res) = done_res {
                    let _ = this.update(cx, |panel, cx| {
                        panel.finish_send_with_tools(req_id, request_gen, clear_gen, res, cx);
                    });
                    break;
                }
            }
        })
        .detach();
    }

    fn append_stream_delta(&mut self, req_id: u64, delta: &str, cx: &mut Context<Self>) {
        if !self.in_flight.as_ref().is_some_and(|r| r.req_id == req_id) {
            return;
        }
        let now = Instant::now();
        let is_new = self.streaming_reply.is_none();
        let turn = self.streaming_reply.get_or_insert_with(|| StreamingTurn {
            id: next_ui_msg_id(),
            req_id,
            raw_text: String::new(),
            blocks: Vec::new(),
            last_md_parse: now,
        });
        if turn.req_id != req_id {
            return;
        }
        turn.raw_text.push_str(delta);
        // Throttle full Markdown re-parsing during rapid token streaming (M4).
        if is_new || now.duration_since(turn.last_md_parse) >= STREAM_MD_PARSE_INTERVAL {
            turn.blocks = parse_markdown(&turn.raw_text);
            turn.last_md_parse = now;
        }
        self.sync_history_list_from_cx(true, cx);
        cx.notify();
    }

    fn finish_send(
        &mut self,
        req_id: u64,
        res: Result<String, SendFailure>,
        cx: &mut Context<Self>,
    ) {
        let active = self
            .in_flight
            .as_ref()
            .is_some_and(|r| r.req_id == req_id && !r.with_tools);
        if !active {
            return;
        }
        self.in_flight = None;
        self.streaming_reply = None;
        let mut scroll_to_bottom = false;
        match res {
            Ok(reply) => {
                if let Some(pending) = self.pending_user.take() {
                    let first_prompt = pending.ui_message.user_text.clone();
                    commit_turn(&mut self.messages, pending.ui_message, reply);
                    let len = self.messages.len();
                    if len >= 2 {
                        let committed = vec![
                            self.messages[len - 2].clone(),
                            self.messages[len - 1].clone(),
                        ];
                        self.persist_committed_messages(&first_prompt, committed, cx);
                    }
                }
                trim_chat_history(&mut self.messages, MAX_CHAT_HISTORY);
                self.error = None;
                scroll_to_bottom = true;
            }
            Err(err) => self.handle_send_failure(err, true, cx),
        }
        self.sync_history_list_from_cx(scroll_to_bottom, cx);
        cx.notify();
    }

    fn finish_send_with_tools(
        &mut self,
        req_id: u64,
        request_gen: u64,
        clear_gen: u64,
        res: Result<AiReply, SendFailure>,
        cx: &mut Context<Self>,
    ) {
        let matches = self.in_flight.as_ref().is_some_and(|r| {
            r.req_id == req_id
                && r.with_tools
                && r.request_gen == request_gen
                && r.clear_gen == clear_gen
        });
        if !matches || request_gen != self.request_gen || clear_gen != self.clear_gen {
            return;
        }
        let Some(req) = self.in_flight.take() else {
            return;
        };
        self.streaming_reply = None;

        // Re-verify tools toggle and live provider fingerprint before entering approval.
        let settings = crate::app::settings(cx);
        let (provider, endpoint, model, _) = read_ai_settings(&settings);
        let live_fp = ProviderFingerprint::new(provider, &endpoint, &model);
        if !self.tools_enabled || provider == AiProvider::Disabled || live_fp != req.fingerprint {
            if req.round == 0 {
                self.restore_pending_turn(cx);
            }
            self.tool_notice =
                Some("AI settings changed while waiting; cancelled tool session.".into());
            self.sync_history_list(false, provider, &live_fp);
            cx.notify();
            return;
        }

        let mut scroll_to_bottom = false;
        match res {
            Ok(reply) => {
                scroll_to_bottom = true;
                let mut newly_committed: Vec<UiChatMessage> = Vec::new();
                let mut title_seed = String::new();
                if let Some(pending) = self.pending_user.take() {
                    title_seed = pending.ui_message.user_text.clone();
                    newly_committed.push(pending.ui_message.clone());
                    self.messages.push(pending.ui_message);
                }
                self.error = None;

                if reply.tool_calls.is_empty() {
                    #[cfg(feature = "test-hooks")]
                    eprintln!(
                        "E2E_EVENT ai_reply_done round={} text_len={}",
                        req.round,
                        reply.text.len()
                    );
                    let commands = extract_suggested_commands(&reply.text);
                    let msg = UiChatMessage::assistant(reply.text, commands, req.fingerprint);
                    newly_committed.push(msg.clone());
                    self.messages.push(msg);
                    trim_chat_history(&mut self.messages, MAX_CHAT_HISTORY);
                } else if req.round >= MAX_TOOL_ROUNDS {
                    if !reply.text.is_empty() {
                        let commands = extract_suggested_commands(&reply.text);
                        let msg = UiChatMessage::assistant(reply.text, commands, req.fingerprint);
                        newly_committed.push(msg.clone());
                        self.messages.push(msg);
                    }
                    trim_chat_history(&mut self.messages, MAX_CHAT_HISTORY);
                    self.tool_notice = Some(format!(
                        "Stopped after {MAX_TOOL_ROUNDS} tool rounds (limit reached)."
                    ));
                } else {
                    let msg = UiChatMessage::assistant_tool_calls(
                        reply.text,
                        reply.tool_calls.clone(),
                        req.fingerprint.clone(),
                    );
                    newly_committed.push(msg.clone());
                    self.messages.push(msg);
                    let total_calls = reply.tool_calls.len();
                    let args_previews =
                        PendingToolBatch::precompute_args_previews(&reply.tool_calls);
                    self.pending_tools = Some(PendingToolBatch {
                        total_calls,
                        remaining: VecDeque::from(reply.tool_calls),
                        args_previews,
                        results: Vec::with_capacity(total_calls),
                        round: req.round,
                        fingerprint: req.fingerprint,
                        key_source: req.key_source,
                        request_gen: req.request_gen,
                        clear_gen: req.clear_gen,
                        registry: req.registry,
                        executing: None,
                    });
                    #[cfg(feature = "test-hooks")]
                    self.e2e_log_pending_tool();
                }
                if !newly_committed.is_empty() {
                    self.persist_committed_messages(&title_seed, newly_committed, cx);
                }
            }
            Err(err) => {
                self.handle_send_failure(err, req.round == 0, cx);
            }
        }
        self.sync_history_list(scroll_to_bottom, provider, &live_fp);
        cx.notify();
    }

    fn handle_send_failure(
        &mut self,
        err: SendFailure,
        restore_prompt: bool,
        cx: &mut Context<Self>,
    ) {
        if restore_prompt {
            self.restore_pending_turn(cx);
        }
        match err {
            SendFailure::Ai(AiError::Cancelled) => {
                self.error = Some("Request cancelled.".into());
            }
            SendFailure::Ai(e) => {
                self.error = Some(e.to_string());
            }
            SendFailure::NeedsUnlock(msg) => {
                self.error = Some(msg);
                cx.emit(AiPanelEvent::OpenDialog(DialogKind::Unlock {
                    reason: "Unlock to read your saved AI API key.".into(),
                }));
            }
            SendFailure::MissingKey(msg) => {
                self.error = Some(msg);
            }
            SendFailure::Message(msg) => {
                self.error = Some(msg);
            }
        }
    }

    fn approve_pending_tool(&mut self, cx: &mut Context<Self>) {
        let Some(batch) = self.pending_tools.as_ref() else {
            return;
        };
        if batch.executing.is_some() {
            return;
        }
        if batch.request_gen != self.request_gen || batch.clear_gen != self.clear_gen {
            self.pending_tools = None;
            cx.notify();
            return;
        }
        let settings = crate::app::settings(cx);
        let (provider, endpoint, model, _) = read_ai_settings(&settings);
        let live_fp = ProviderFingerprint::new(provider, &endpoint, &model);
        if !self.tools_enabled || provider == AiProvider::Disabled || live_fp != batch.fingerprint {
            self.abort_active_session(
                Some("AI settings changed before approval; cancelled tool session.".into()),
                false,
                cx,
            );
            return;
        }
        let Some(head_call) = batch.remaining.front().cloned() else {
            self.advance_pending_tools(cx);
            return;
        };

        let Some(registered) = batch.registry.lookup(&head_call.name).cloned() else {
            self.record_head_tool_result(
                AiToolResult {
                    tool_call_id: head_call.id,
                    name: head_call.name.clone(),
                    content: "Unknown or unavailable tool.".into(),
                    is_error: true,
                },
                "Unknown tool".into(),
                display_text(&head_call.name, 80),
                false,
                cx,
            );
            return;
        };

        self.error = None;
        match registered.target.clone() {
            ToolTarget::Builtin(kind) => {
                if kind.is_pane_tool() && self.attach.pane_private {
                    self.record_head_tool_result(
                        AiToolResult {
                            tool_call_id: head_call.id,
                            name: head_call.name,
                            content:
                                "Built-in pane tools are blocked while a Private tab is active."
                                    .into(),
                            is_error: true,
                        },
                        registered.display_source,
                        registered.display_name,
                        false,
                        cx,
                    );
                    return;
                }
                match kind {
                    BuiltinToolKind::ListBookmarks | BuiltinToolKind::SearchBookmarks => {
                        let query = if kind == BuiltinToolKind::SearchBookmarks {
                            match parse_search_bookmarks_query(&head_call.arguments) {
                                Ok(q) => Some(q),
                                Err(msg) => {
                                    self.record_head_tool_result(
                                        AiToolResult {
                                            tool_call_id: head_call.id,
                                            name: head_call.name,
                                            content: msg,
                                            is_error: true,
                                        },
                                        registered.display_source,
                                        registered.display_name,
                                        false,
                                        cx,
                                    );
                                    return;
                                }
                            }
                        } else {
                            None
                        };
                        let Some(svc) = services(cx) else {
                            self.record_head_tool_result(
                                AiToolResult {
                                    tool_call_id: head_call.id,
                                    name: head_call.name,
                                    content: "Store is not available.".into(),
                                    is_error: true,
                                },
                                registered.display_source,
                                registered.display_name,
                                false,
                                cx,
                            );
                            return;
                        };
                        self.tool_exec_gen = self.tool_exec_gen.wrapping_add(1);
                        let exec_gen = self.tool_exec_gen;
                        let request_gen = batch.request_gen;
                        let clear_gen = batch.clear_gen;
                        let call_id = head_call.id;
                        let wire_name = head_call.name;
                        let source = registered.display_source;
                        let display_name = registered.display_name;
                        if let Some(b) = self.pending_tools.as_mut() {
                            b.executing = Some(ExecutingTool { exec_gen });
                        }
                        cx.notify();

                        bg(
                            cx,
                            move || -> Result<String, String> {
                                let items = match query.as_deref() {
                                    Some(q) => {
                                        crate::mcp_server::search_bookmarks_scrubbed(svc.store(), q)
                                    }
                                    None => crate::mcp_server::list_bookmarks_scrubbed(svc.store()),
                                }?;
                                serde_json::to_string_pretty(&items).map_err(|e| e.to_string())
                            },
                            move |this, res, cx| {
                                this.finish_async_tool_execution(
                                    request_gen,
                                    clear_gen,
                                    exec_gen,
                                    None,
                                    call_id,
                                    wire_name,
                                    source,
                                    display_name,
                                    res.map(|text| (text, false)),
                                    cx,
                                );
                            },
                        );
                    }
                    BuiltinToolKind::ListPanes => {
                        let panes = crate::mcp_bridge::list_panes_across_windows(cx);
                        let (content, is_error) = match serde_json::to_string_pretty(
                            &serde_json::json!({ "panes": panes }),
                        ) {
                            Ok(s) => (cap_tool_result_content(&s), false),
                            Err(e) => (e.to_string(), true),
                        };
                        self.record_head_tool_result(
                            AiToolResult {
                                tool_call_id: head_call.id,
                                name: head_call.name,
                                content,
                                is_error,
                            },
                            registered.display_source,
                            registered.display_name,
                            false,
                            cx,
                        );
                    }
                    BuiltinToolKind::ReadPaneOutput => {
                        let parsed =
                            (|| -> Result<(u64, Option<usize>, Option<usize>, bool), String> {
                                let pane_id = parse_required_pane_id_arg(&head_call.arguments)?;
                                let max_lines = parse_optional_positive_usize_arg(
                                    &head_call.arguments,
                                    "max_lines",
                                )?;
                                let max_bytes = parse_optional_positive_usize_arg(
                                    &head_call.arguments,
                                    "max_bytes",
                                )?;
                                let raw_ansi =
                                    parse_optional_bool_arg(&head_call.arguments, "raw_ansi")?;
                                Ok((pane_id, max_lines, max_bytes, raw_ansi))
                            })();
                        let (content, is_error) = match parsed {
                            Ok((pane_id, max_lines, max_bytes, raw_ansi)) => {
                                let bounded_bytes = Some(
                                    max_bytes
                                        .unwrap_or(MAX_TOOL_RESULT_BYTES)
                                        .min(MAX_TOOL_RESULT_BYTES),
                                );
                                match crate::mcp_bridge::read_pane_output_across_windows(
                                    pane_id,
                                    max_lines,
                                    bounded_bytes,
                                    raw_ansi,
                                    cx,
                                ) {
                                    Ok(out) => match serde_json::to_string_pretty(&out) {
                                        Ok(s) => (cap_tool_result_content(&s), false),
                                        Err(e) => (e.to_string(), true),
                                    },
                                    Err(err) => {
                                        (format!("{}: {}", err.code.as_str(), err.message), true)
                                    }
                                }
                            }
                            Err(msg) => (msg, true),
                        };
                        self.record_head_tool_result(
                            AiToolResult {
                                tool_call_id: head_call.id,
                                name: head_call.name,
                                content,
                                is_error,
                            },
                            registered.display_source,
                            registered.display_name,
                            false,
                            cx,
                        );
                    }
                    BuiltinToolKind::ReadLastCommand => {
                        let parsed = (|| -> Result<(u64, Option<usize>, bool), String> {
                            let pane_id = parse_required_pane_id_arg(&head_call.arguments)?;
                            let max_bytes = parse_optional_positive_usize_arg(
                                &head_call.arguments,
                                "max_bytes",
                            )?;
                            let raw_ansi =
                                parse_optional_bool_arg(&head_call.arguments, "raw_ansi")?;
                            Ok((pane_id, max_bytes, raw_ansi))
                        })();
                        let (content, is_error) = match parsed {
                            Ok((pane_id, max_bytes, raw_ansi)) => {
                                let bounded_bytes = Some(
                                    max_bytes
                                        .unwrap_or(MAX_TOOL_RESULT_BYTES)
                                        .min(MAX_TOOL_RESULT_BYTES),
                                );
                                match crate::mcp_bridge::read_last_command_across_windows(
                                    pane_id,
                                    bounded_bytes,
                                    raw_ansi,
                                    cx,
                                ) {
                                    Ok(out) => match serde_json::to_string_pretty(&out) {
                                        Ok(s) => (cap_tool_result_content(&s), false),
                                        Err(e) => (e.to_string(), true),
                                    },
                                    Err(err) => {
                                        (format!("{}: {}", err.code.as_str(), err.message), true)
                                    }
                                }
                            }
                            Err(msg) => (msg, true),
                        };
                        self.record_head_tool_result(
                            AiToolResult {
                                tool_call_id: head_call.id,
                                name: head_call.name,
                                content,
                                is_error,
                            },
                            registered.display_source,
                            registered.display_name,
                            false,
                            cx,
                        );
                    }
                }
            }
            ToolTarget::ExternalMcp {
                server_id,
                server_name: _,
                exec_key,
                original_tool_name,
            } => {
                // Click-time TOCTOU check against fresh settings: server must still exist,
                // satisfy may_spawn(), and match the exact execution_fingerprint() registered.
                // Distinguish single-tool disable from server disable so we do not wipe cached
                // tools for the whole server (L5).
                let current_srv = load_servers(&settings).into_iter().find(|s| {
                    s.id == server_id && s.may_spawn() && s.execution_fingerprint() == *exec_key
                });
                let Some(current_srv) = current_srv else {
                    self.mcp_tools.remove(&server_id);
                    self.record_head_tool_result(
                        AiToolResult {
                            tool_call_id: head_call.id,
                            name: head_call.name,
                            content:
                                "MCP server was disabled, removed, or reconfigured before approval."
                                    .into(),
                            is_error: true,
                        },
                        registered.display_source,
                        registered.display_name,
                        false,
                        cx,
                    );
                    return;
                };
                if current_srv.is_tool_disabled(&original_tool_name) {
                    self.record_head_tool_result(
                        AiToolResult {
                            tool_call_id: head_call.id,
                            name: head_call.name,
                            content: format!(
                                "MCP tool \"{}\" was disabled before approval.",
                                display_text(&original_tool_name, 48)
                            ),
                            is_error: true,
                        },
                        registered.display_source,
                        registered.display_name,
                        false,
                        cx,
                    );
                    return;
                }
                if self.mcp_busy.is_busy(&current_srv.id) {
                    self.error =
                        Some("MCP server is currently busy; try Approve again in a moment.".into());
                    cx.notify();
                    return;
                }
                if !head_call.arguments.is_object() {
                    self.record_head_tool_result(
                        AiToolResult {
                            tool_call_id: head_call.id,
                            name: head_call.name,
                            content: "Tool call arguments must be a JSON object.".into(),
                            is_error: true,
                        },
                        registered.display_source,
                        registered.display_name,
                        false,
                        cx,
                    );
                    return;
                }
                let args = head_call.arguments;
                self.tool_exec_gen = self.tool_exec_gen.wrapping_add(1);
                let exec_gen = self.tool_exec_gen;
                let request_gen = batch.request_gen;
                let clear_gen = batch.clear_gen;
                let call_id = head_call.id;
                let wire_name = head_call.name;
                let source = registered.display_source;
                let display_name = registered.display_name;
                let srv_done = (current_srv.id.clone(), *exec_key);
                let mgr = crate::window_hub::mcp_clients(cx);

                self.mcp_busy.begin(&current_srv.id, McpWork::Calling);
                if let Some(b) = self.pending_tools.as_mut() {
                    b.executing = Some(ExecutingTool { exec_gen });
                }
                cx.notify();

                crate::window_hub::run_mcp_client_bg(
                    cx,
                    move || -> Result<(String, bool), String> {
                        let out = if let Some(mgr) = mgr {
                            mgr.call_tool(&current_srv, &original_tool_name, args)
                                .map_err(|e| e.to_string())?
                        } else {
                            match &current_srv.transport {
                                McpTransportKind::Stdio => {
                                    let mut client = McpClient::connect_stdio(
                                        &current_srv,
                                        MCP_INITIALIZE_TIMEOUT,
                                    )
                                    .map_err(|e| e.to_string())?;
                                    client
                                        .call_tool(&original_tool_name, args)
                                        .map_err(|e| e.to_string())?
                                }
                                McpTransportKind::StreamableHttp { .. } => {
                                    let mut client = McpHttpClient::connect(
                                        &current_srv,
                                        None,
                                        MCP_INITIALIZE_TIMEOUT,
                                    )
                                    .map_err(|e| e.to_string())?;
                                    client
                                        .call_tool(&original_tool_name, args)
                                        .map_err(|e| e.to_string())?
                                }
                            }
                        };
                        let sanitized = nekoterm_core::mcp::strip_ansi_and_sanitize(&out.text);
                        Ok((cap_tool_result_content(&sanitized), out.is_error))
                    },
                    move |this, res, cx| {
                        this.finish_async_tool_execution(
                            request_gen,
                            clear_gen,
                            exec_gen,
                            Some(srv_done),
                            call_id,
                            wire_name,
                            source,
                            display_name,
                            res,
                            cx,
                        );
                    },
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_async_tool_execution(
        &mut self,
        request_gen: u64,
        clear_gen: u64,
        exec_gen: u64,
        external_server: Option<(String, McpExecutionKey)>,
        tool_call_id: String,
        wire_name: String,
        source: String,
        display_name: String,
        res: Result<(String, bool), String>,
        cx: &mut Context<Self>,
    ) {
        if let Some((ref srv_id, _)) = external_server {
            self.mcp_busy.end(srv_id, McpWork::Calling);
        }
        let still_current = request_gen == self.request_gen
            && clear_gen == self.clear_gen
            && exec_gen == self.tool_exec_gen
            && self.tools_enabled
            && self.pending_tools.as_ref().is_some_and(|b| {
                b.request_gen == request_gen
                    && b.clear_gen == clear_gen
                    && b.executing.as_ref().is_some_and(|e| e.exec_gen == exec_gen)
            });
        if !still_current {
            cx.notify();
            return;
        }
        let settings = crate::app::settings(cx);
        let (provider, endpoint, model, _) = read_ai_settings(&settings);
        let live_fp = ProviderFingerprint::new(provider, &endpoint, &model);
        let fp_matches = self
            .pending_tools
            .as_ref()
            .is_some_and(|b| provider != AiProvider::Disabled && b.fingerprint == live_fp);
        if !fp_matches {
            self.abort_active_session(
                Some("AI provider settings changed while tool ran; cancelled session.".into()),
                false,
                cx,
            );
            return;
        }

        if let Some(b) = self.pending_tools.as_mut() {
            b.executing = None;
        }

        // Re-verify external MCP server config after the background call completes so a server
        // disabled or modified mid-call never feeds late output into the LLM turn.
        if let Some((ref srv_id, ref expected_key)) = external_server {
            let still_valid = load_servers(&settings).into_iter().any(|s| {
                s.id == *srv_id && s.may_spawn() && s.execution_fingerprint() == *expected_key
            });
            if !still_valid {
                self.mcp_tools.remove(srv_id);
                self.record_head_tool_result(
                    AiToolResult {
                        tool_call_id,
                        name: wire_name,
                        content: "MCP server was disabled or modified while the tool was running; result discarded."
                            .into(),
                        is_error: true,
                    },
                    source,
                    display_name,
                    false,
                    cx,
                );
                return;
            }
        }

        let (content, is_error) = match res {
            Ok((text, is_err)) => (cap_tool_result_content(&text), is_err),
            Err(err) => (cap_tool_result_content(&err), true),
        };
        self.record_head_tool_result(
            AiToolResult {
                tool_call_id,
                name: wire_name,
                content,
                is_error,
            },
            source,
            display_name,
            false,
            cx,
        );
    }

    fn deny_pending_tool(&mut self, cx: &mut Context<Self>) {
        let Some(batch) = self.pending_tools.as_ref() else {
            return;
        };
        if batch.executing.is_some() {
            return;
        }
        if batch.request_gen != self.request_gen || batch.clear_gen != self.clear_gen {
            self.pending_tools = None;
            cx.notify();
            return;
        }
        let settings = crate::app::settings(cx);
        let (provider, endpoint, model, _) = read_ai_settings(&settings);
        let live_fp = ProviderFingerprint::new(provider, &endpoint, &model);
        if !self.tools_enabled || provider == AiProvider::Disabled || live_fp != batch.fingerprint {
            self.abort_active_session(
                Some("AI settings changed; cancelled pending tool session.".into()),
                false,
                cx,
            );
            return;
        }
        let Some(head_call) = batch.remaining.front().cloned() else {
            self.advance_pending_tools(cx);
            return;
        };
        let (source, display_name) = match batch.registry.lookup(&head_call.name) {
            Some(reg) => (reg.display_source.clone(), reg.display_name.clone()),
            None => ("Unknown tool".into(), display_text(&head_call.name, 80)),
        };
        self.record_head_tool_result(
            AiToolResult {
                tool_call_id: head_call.id,
                name: head_call.name,
                content: "Tool call declined by user".into(),
                is_error: true,
            },
            source,
            display_name,
            true,
            cx,
        );
    }

    #[cfg(feature = "test-hooks")]
    fn e2e_log_pending_tool(&self) {
        if let Some(batch) = &self.pending_tools
            && let Some(call) = batch.remaining.front()
        {
            e2e_hooks::reset_btns(&["ai-tool-approve", "ai-tool-deny"]);
            eprintln!(
                "E2E_EVENT ai_tool_pending id={} name={}",
                e2e_hooks::clean_token(&call.id),
                e2e_hooks::clean_token(&call.name),
            );
        }
    }

    fn record_head_tool_result(
        &mut self,
        result: AiToolResult,
        source: String,
        display_name: String,
        declined: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(batch) = self.pending_tools.as_mut() else {
            return;
        };
        #[cfg(feature = "test-hooks")]
        eprintln!(
            "E2E_EVENT ai_tool_result id={} is_error={}",
            e2e_hooks::clean_token(&result.tool_call_id),
            result.is_error,
        );
        batch.remaining.pop_front();
        let fp = batch.fingerprint.clone();
        batch.results.push(result.clone());
        let tool_msg = UiChatMessage::tool_result(result, source, display_name, declined, fp);
        self.messages.push(tool_msg.clone());
        self.persist_committed_messages("", vec![tool_msg], cx);
        self.advance_pending_tools(cx);
    }

    fn advance_pending_tools(&mut self, cx: &mut Context<Self>) {
        let done = self
            .pending_tools
            .as_ref()
            .is_some_and(|b| b.remaining.is_empty());
        if !done {
            #[cfg(feature = "test-hooks")]
            self.e2e_log_pending_tool();
            self.sync_history_list_from_cx(true, cx);
            cx.notify();
            return;
        }
        let Some(batch) = self.pending_tools.take() else {
            return;
        };
        if batch.request_gen != self.request_gen
            || batch.clear_gen != self.clear_gen
            || !self.tools_enabled
        {
            self.sync_history_list_from_cx(false, cx);
            cx.notify();
            return;
        }

        let settings = crate::app::settings(cx);
        let (provider, endpoint, model, key_source) = read_ai_settings(&settings);
        let live_fp = ProviderFingerprint::new(provider, &endpoint, &model);
        if provider == AiProvider::Disabled || live_fp != batch.fingerprint {
            self.tool_notice = Some("AI provider settings changed; stopped tool session.".into());
            self.sync_history_list(false, provider, &live_fp);
            cx.notify();
            return;
        }
        let svc = services(cx);
        if key_source == AiKeySource::Vault && svc.is_none() {
            self.error = Some("Store is not available.".into());
            self.sync_history_list(false, provider, &live_fp);
            cx.notify();
            return;
        }
        if key_source == AiKeySource::Env
            && let Err(SendFailure::MissingKey(msg)) = env_key_material(std::env::var(AI_ENV_VAR))
        {
            self.error = Some(msg);
            self.sync_history_list(false, provider, &live_fp);
            cx.notify();
            return;
        }

        // Rebuild registry fresh for the follow-up round so Private tab / MCP server changes take effect.
        let servers = Arc::clone(&self.ensure_cached_settings(&settings).enabled_servers);
        let registry = ToolRegistry::build(self.attach.pane_private, &servers, &self.mcp_tools);
        let tool_defs = registry.defs();
        let wire_messages = build_wire_ai_messages(&self.messages, &batch.fingerprint, None);

        let req_id = self.next_req_id;
        self.next_req_id += 1;
        let next_round = batch.round + 1;
        let request_gen = batch.request_gen;
        let clear_gen = batch.clear_gen;
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = cancel.clone();

        self.in_flight = Some(InFlightRequest {
            req_id,
            cancel,
            request_gen,
            clear_gen,
            fingerprint: batch.fingerprint,
            key_source,
            with_tools: true,
            round: next_round,
            registry,
        });
        self.sync_history_list(true, provider, &live_fp);
        cx.notify();

        self.spawn_tool_stream_request(
            req_id,
            request_gen,
            clear_gen,
            provider,
            endpoint,
            model,
            key_source,
            svc,
            wire_messages,
            tool_defs,
            cancel_bg,
            cx,
        );
    }

    fn toggle_tool_result_expanded(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(msg) = self.messages.get_mut(index)
            && let Some(tr) = msg.tool_result.as_mut()
        {
            tr.expanded = !tr.expanded;
            self.sync_history_list_from_cx(false, cx);
            cx.notify();
        }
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
        if self.unsent.is_empty() {
            self.unsent_dropped = false;
        }
        let field = self.prompt.read(cx).text();
        let merged = restored_field_text(field, &text);
        self.prompt.update(cx, |f, cx| f.set_text(&merged, cx));
        cx.notify();
    }

    fn discard_unsent(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.unsent.len() {
            return;
        }
        self.unsent.remove(index);
        if self.unsent.is_empty() {
            self.unsent_dropped = false;
        }
        cx.notify();
    }

    fn can_clear_history(&self) -> bool {
        !self.messages.is_empty()
            || self.pending_user.is_some()
            || self.pending_tools.is_some()
            || !self.unsent.is_empty()
            || self.unsent_dropped
            || self.mcp_output.is_some()
            || self.tool_notice.is_some()
    }

    fn cancel_in_flight(&mut self, cx: &mut Context<Self>) {
        if self.in_flight.is_none() && self.pending_tools.is_none() {
            return;
        }
        let msg = if self.pending_tools.is_some() {
            "Tool session cancelled."
        } else {
            "Request cancelled."
        };
        self.abort_active_session(Some(msg.into()), true, cx);
    }

    fn clear_history(&mut self, cx: &mut Context<Self>) {
        if let Some(req) = self.in_flight.take() {
            req.cancel.store(true, Ordering::Relaxed);
        }
        // Leave `self.mcp_busy` untouched for any in-flight background MCP call; its completion
        // callback clears `mcp_busy` once the subprocess finishes.
        self.pending_tools = None;
        self.pending_user = None;
        self.streaming_reply = None;
        self.unsent.clear();
        self.unsent_dropped = false;
        self.messages.clear();
        self.error = None;
        self.tool_notice = None;
        self.mcp_output = None;
        self.request_gen = self.request_gen.wrapping_add(1);
        self.tool_exec_gen = self.tool_exec_gen.wrapping_add(1);
        self.clear_gen = self.clear_gen.wrapping_add(1);
        self.mcp_output_gen = self.mcp_output_gen.wrapping_add(1);
        // Bump `thread_gen` and clear `loading_thread` so any in-flight thread load or commit
        // cannot repopulate or re-attach after Clear (H5b/H5c).
        self.thread_gen = self.thread_gen.wrapping_add(1);
        self.loading_thread = None;
        // Never mutate a saved SQLite thread while on a Private tab (L4).
        if !self.ephemeral_private
            && !self.attach.pane_private
            && let Some(tid) = self.active_thread_id.clone()
        {
            with_store(
                cx,
                move |svc| {
                    svc.store()
                        .clear_ai_thread_messages(&tid)
                        .map_err(|e| e.to_string())
                },
                |_this, _res, _cx| {},
            );
        }
        if self.attach.pane_private {
            self.active_thread_id = None;
        }
        self.ephemeral_private = false;
        self.history_rows = Arc::new(Vec::new());
        self.history_list.reset(0);
        self.sync_history_list_from_cx(false, cx);
        cx.notify();
    }

    // -----------------------------------------------------------------------
    // Local Multi-Thread Persistence (strictly local SQLite; never for Private tabs)
    // -----------------------------------------------------------------------

    fn refresh_threads_async(&mut self, cx: &mut Context<Self>) {
        if services(cx).is_none() {
            return;
        }
        self.threads_loaded = true;
        with_store(
            cx,
            |svc| svc.store().list_ai_threads(50).map_err(|e| e.to_string()),
            |this, res, cx| {
                if let Some(Ok(list)) = res {
                    this.threads = list;
                    cx.notify();
                }
            },
        );
    }

    fn start_new_thread(&mut self, cx: &mut Context<Self>) {
        if let Some(req) = self.in_flight.take() {
            req.cancel.store(true, Ordering::SeqCst);
        }
        self.pending_tools = None;
        self.pending_user = None;
        self.streaming_reply = None;
        self.active_thread_id = None;
        self.ephemeral_private = false;
        self.threads_drawer_open = false;
        self.messages.clear();
        self.error = None;
        self.tool_notice = None;
        self.thread_gen = self.thread_gen.wrapping_add(1);
        self.loading_thread = None;
        self.request_gen = self.request_gen.wrapping_add(1);
        self.tool_exec_gen = self.tool_exec_gen.wrapping_add(1);
        self.clear_gen = self.clear_gen.wrapping_add(1);
        self.history_rows = Arc::new(Vec::new());
        self.history_list.reset(0);
        self.sync_history_list_from_cx(false, cx);
        cx.notify();
    }

    fn switch_thread(&mut self, thread_id: String, cx: &mut Context<Self>) {
        if let Some(req) = self.in_flight.take() {
            req.cancel.store(true, Ordering::SeqCst);
        }
        self.pending_tools = None;
        self.pending_user = None;
        self.streaming_reply = None;
        self.ephemeral_private = false;
        self.threads_drawer_open = false;
        self.error = None;
        self.tool_notice = None;
        self.active_thread_id = Some(thread_id.clone());
        self.thread_gen = self.thread_gen.wrapping_add(1);
        let tgen = self.thread_gen;
        self.loading_thread = Some(tgen);
        self.request_gen = self.request_gen.wrapping_add(1);
        self.tool_exec_gen = self.tool_exec_gen.wrapping_add(1);
        self.messages.clear();
        self.history_rows = Arc::new(Vec::new());
        self.history_list.reset(0);
        self.sync_history_list_from_cx(false, cx);
        cx.notify();

        with_store(
            cx,
            move |svc| {
                svc.store()
                    .load_ai_messages(&thread_id, 200)
                    .map_err(|e| e.to_string())
            },
            move |this, res, cx| {
                if this.thread_gen != tgen {
                    return;
                }
                if this.loading_thread == Some(tgen) {
                    this.loading_thread = None;
                }
                match res {
                    Some(Ok(stored)) => {
                        this.messages = stored.into_iter().map(stored_message_to_ui).collect();
                        trim_chat_history(&mut this.messages, MAX_CHAT_HISTORY);
                        this.history_rows = Arc::new(Vec::new());
                        this.history_list.reset(0);
                        this.sync_history_list_from_cx(true, cx);
                        cx.notify();
                    }
                    Some(Err(err)) => {
                        this.error = Some(format!("Could not load thread: {err}"));
                        cx.notify();
                    }
                    None => {
                        cx.notify();
                    }
                }
            },
        );
    }

    fn open_rename_thread_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tid) = self.active_thread_id.clone() else {
            return;
        };
        let initial = self
            .threads
            .iter()
            .find(|t| t.id == tid)
            .map(|t| t.title.clone())
            .unwrap_or_default();
        let dlg = crate::text_edit::build_text_editor_dialog(
            crate::text_edit::TextEditSpec {
                title: "Rename chat thread".into(),
                hint: "Give this local AI chat thread a short title.".into(),
                placeholder: "Thread title".into(),
                initial,
                rows: 1,
                max_chars: 120,
                parts: Vec::new(),
                validate: |s| {
                    if s.trim().is_empty() {
                        Err("Thread title cannot be empty.".into())
                    } else {
                        Ok(())
                    }
                },
                preview: None,
            },
            move |_this: &mut AiPanel, text, cx| {
                let new_title = text.trim().to_string();
                let tid_db = tid.clone();
                let tid_ui = tid.clone();
                let title_db = new_title.clone();
                with_store(
                    cx,
                    move |svc| {
                        svc.store()
                            .rename_ai_thread(&tid_db, &title_db)
                            .map_err(|e| e.to_string())
                    },
                    move |this, res, cx| {
                        if matches!(res, Some(Ok(_))) {
                            if let Some(t) = this.threads.iter_mut().find(|t| t.id == tid_ui) {
                                t.title = new_title;
                            }
                            cx.notify();
                        }
                    },
                );
            },
            window,
            cx,
        );
        cx.emit(AiPanelEvent::OpenDialog(dlg));
    }

    fn delete_thread(&mut self, thread_id: String, cx: &mut Context<Self>) {
        let deleting_active = self.active_thread_id.as_deref() == Some(thread_id.as_str());
        if deleting_active {
            self.start_new_thread(cx);
        }
        let tid_done = thread_id.clone();
        with_store(
            cx,
            move |svc| {
                svc.store()
                    .delete_ai_thread(&thread_id)
                    .map_err(|e| e.to_string())
            },
            move |this, res, cx| {
                if matches!(res, Some(Ok(_))) {
                    this.threads.retain(|t| t.id != tid_done);
                    cx.notify();
                }
            },
        );
    }

    /// Persist committed messages to local SQLite unless the conversation is on a Private tab or
    /// marked ephemeral. Every string is scrubbed for secrets before writing.
    ///
    /// Synchronously reserves a thread ID on the UI thread before spawning the DB write so
    /// concurrent commits (e.g. rapid tool results) never split across duplicate threads (H5a).
    fn persist_committed_messages(
        &mut self,
        title_seed: &str,
        committed: Vec<UiChatMessage>,
        cx: &mut Context<Self>,
    ) {
        if self.ephemeral_private || self.attach.pane_private || committed.is_empty() {
            return;
        }
        let to_store: Vec<NewAiMessage> = committed.iter().map(ui_message_to_new_stored).collect();
        let tid = match self.active_thread_id.clone() {
            Some(id) => id,
            None => {
                let id = nekoterm_store::util::new_id();
                self.active_thread_id = Some(id.clone());
                id
            }
        };
        let tgen = self.thread_gen;
        let auto_title = {
            let scrubbed = scrub_secrets(title_seed, None);
            let t = display_text(&scrubbed, 48);
            if t.trim().is_empty() {
                "New chat".to_string()
            } else {
                t
            }
        };
        let (prov, ep, model) = to_store
            .first()
            .map(|m| (m.provider.clone(), m.endpoint.clone(), m.model.clone()))
            .unwrap_or_default();

        with_store(
            cx,
            move |svc| -> Result<(String, Vec<AiThread>), String> {
                let store = svc.store();
                store
                    .ensure_ai_thread(&tid, &auto_title, &prov, &ep, &model)
                    .map_err(|e| e.to_string())?;
                for m in &to_store {
                    store
                        .append_ai_message(&tid, m)
                        .map_err(|e| e.to_string())?;
                }
                let threads = store.list_ai_threads(50).map_err(|e| e.to_string())?;
                Ok((tid, threads))
            },
            move |this, res, cx| {
                if let Some(Ok((tid, threads))) = res {
                    this.threads = threads;
                    if this.thread_gen == tgen && !this.ephemeral_private {
                        this.active_thread_id = Some(tid);
                    }
                    cx.notify();
                }
            },
        );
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
                    match &cfg.transport {
                        McpTransportKind::Stdio => {
                            let mut client = McpClient::connect_stdio(&cfg, MCP_INITIALIZE_TIMEOUT)
                                .map_err(|e| e.to_string())?;
                            client.list_tools().map_err(|e| e.to_string())
                        }
                        McpTransportKind::StreamableHttp { .. } => {
                            let mut client =
                                McpHttpClient::connect(&cfg, None, MCP_INITIALIZE_TIMEOUT)
                                    .map_err(|e| e.to_string())?;
                            client.list_tools().map_err(|e| e.to_string())
                        }
                    }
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
        let current_srv = load_servers(&settings)
            .into_iter()
            .find(|s| s.id == id && s.may_spawn() && s.execution_fingerprint() == *expected_key);
        let Some(srv) = current_srv else {
            self.mcp_tools.remove(id);
            if self.manual_tool.as_ref().is_some_and(|r| r.server_id == id) {
                self.manual_tool = None;
            }
            cx.notify();
            return;
        };
        match res {
            Ok(tools) => {
                let sync_action = self.manual_tool.as_ref().map(|r| {
                    (
                        r.tool_name.clone(),
                        manual_tool_sync_action(
                            &r.server_id,
                            &r.tool_name,
                            &r.input_schema,
                            id,
                            true,
                            Some(&tools),
                        ),
                    )
                });
                match sync_action {
                    Some((_, ManualToolSyncAction::Clear)) => {
                        self.manual_tool = None;
                    }
                    Some((tool_name, ManualToolSyncAction::Rebuild)) => {
                        if let Some(updated_tool) = tools.iter().find(|t| t.name == tool_name) {
                            let rebuilt = self.build_manual_tool_runner(&srv, updated_tool, cx);
                            self.mcp_args.update(cx, |f, cx| f.set_text("{}", cx));
                            self.manual_tool = Some(rebuilt);
                        } else {
                            self.manual_tool = None;
                        }
                    }
                    _ => {}
                }
                #[cfg(feature = "test-hooks")]
                eprintln!(
                    "E2E_EVENT ai_mcp_tools_loaded id={} n={}",
                    e2e_hooks::clean_token(id),
                    tools.len(),
                );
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
                    match &cfg.transport {
                        McpTransportKind::Stdio => {
                            let mut client = McpClient::connect_stdio(&cfg, MCP_INITIALIZE_TIMEOUT)
                                .map_err(|e| e.to_string())?;
                            client.list_resources().map_err(|e| e.to_string())
                        }
                        McpTransportKind::StreamableHttp { .. } => {
                            let mut client =
                                McpHttpClient::connect(&cfg, None, MCP_INITIALIZE_TIMEOUT)
                                    .map_err(|e| e.to_string())?;
                            client.list_resources().map_err(|e| e.to_string())
                        }
                    }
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
                server_target_detail_line(&cfg),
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
        let expected_key = current.execution_fingerprint();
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
                    match &current.transport {
                        McpTransportKind::Stdio => {
                            let mut client =
                                McpClient::connect_stdio(&current, MCP_INITIALIZE_TIMEOUT)
                                    .map_err(|e| e.to_string())?;
                            client.read_resource(&uri).map_err(|e| e.to_string())
                        }
                        McpTransportKind::StreamableHttp { .. } => {
                            let mut client =
                                McpHttpClient::connect(&current, None, MCP_INITIALIZE_TIMEOUT)
                                    .map_err(|e| e.to_string())?;
                            client.read_resource(&uri).map_err(|e| e.to_string())
                        }
                    }
                }
            },
            move |this, res, cx| {
                this.finish_invoke_mcp_read_resource(
                    &id_done,
                    &expected_key,
                    clear_gen,
                    output_gen,
                    source,
                    res,
                    cx,
                );
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_invoke_mcp_read_resource(
        &mut self,
        id: &str,
        expected_key: &McpExecutionKey,
        clear_gen: u64,
        output_gen: u64,
        source: String,
        res: Result<nekoterm_core::mcp::McpToolResult, String>,
        cx: &mut Context<Self>,
    ) {
        self.mcp_busy.end(id, McpWork::ReadingResource);
        let settings = crate::app::settings(cx);
        if !mcp_server_matches_fingerprint(&load_servers(&settings), id, expected_key) {
            cx.notify();
            return;
        }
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
                self.mcp_output = Some(McpOutput::new(
                    out.text,
                    out.is_error,
                    out.truncated,
                    source,
                ));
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

    fn build_manual_tool_runner(
        &mut self,
        srv: &McpServerConfig,
        tool: &McpToolInfo,
        cx: &mut Context<Self>,
    ) -> ManualToolRunner {
        let spec = parse_tool_arg_form_spec(&tool.input_schema);
        let mut text_fields = HashMap::new();
        let mut bool_values = HashMap::new();
        let mut enum_values = HashMap::new();
        let mut subs = Vec::new();
        let mode = match &spec {
            ToolArgFormSpec::Supported { fields } => {
                let defaults = default_form_values(fields);
                for (fi, f) in fields.iter().enumerate() {
                    match &f.kind {
                        ToolArgFieldKind::String
                        | ToolArgFieldKind::Integer
                        | ToolArgFieldKind::Number => {
                            let placeholder = match &f.kind {
                                ToolArgFieldKind::String => "string",
                                ToolArgFieldKind::Integer => "integer",
                                ToolArgFieldKind::Number => "number",
                                _ => "",
                            };
                            let field_id = format!("ai-mcp-arg-{fi}");
                            let entity = cx.new(move |cx| {
                                TextField::new(field_id, cx).placeholder(placeholder)
                            });
                            let fname_for_sub = f.name.clone();
                            subs.push(cx.subscribe(
                                &entity,
                                move |this, _field, ev: &FieldEvent, cx| match ev {
                                    FieldEvent::Changed => {
                                        if let Some(r) = this.manual_tool.as_mut() {
                                            let had_err =
                                                r.field_errors.remove(&fname_for_sub).is_some()
                                                    || r.mode_error.take().is_some();
                                            if had_err {
                                                cx.notify();
                                            }
                                        }
                                    }
                                    FieldEvent::Submit => this.submit_active_manual_mcp_tool(cx),
                                    FieldEvent::Cancel => cx.emit(AiPanelEvent::Close),
                                },
                            ));
                            text_fields.insert(f.name.clone(), entity);
                        }
                        ToolArgFieldKind::Boolean => {
                            let init = match defaults.get(&f.name) {
                                Some(ToolArgValue::Bool(b)) => *b,
                                _ => None,
                            };
                            bool_values.insert(f.name.clone(), init);
                        }
                        ToolArgFieldKind::Enum(_) => {
                            enum_values.insert(f.name.clone(), None);
                        }
                    }
                }
                ToolArgsMode::Form
            }
            ToolArgFormSpec::Unsupported { .. } => ToolArgsMode::RawJson,
        };
        ManualToolRunner {
            server_id: srv.id.clone(),
            tool_name: tool.name.clone(),
            exec_key: srv.execution_fingerprint(),
            input_schema: tool.input_schema.clone(),
            spec,
            mode,
            text_fields,
            bool_values,
            enum_values,
            field_errors: HashMap::new(),
            mode_error: None,
            _subs: subs,
        }
    }

    fn submit_active_manual_mcp_tool(&mut self, cx: &mut Context<Self>) {
        let Some((server_id, tool_name)) = self
            .manual_tool
            .as_ref()
            .map(|r| (r.server_id.clone(), r.tool_name.clone()))
        else {
            return;
        };
        if self.mcp_busy.is_busy(&server_id) {
            return;
        }
        let settings = crate::app::settings(cx);
        let Some(cfg) = load_servers(&settings)
            .into_iter()
            .find(|s| s.id == server_id && s.may_spawn())
        else {
            self.manual_tool = None;
            cx.notify();
            return;
        };
        let Some(tool) = self
            .mcp_tools
            .get(&server_id)
            .filter(|l| l.exec_key == cfg.execution_fingerprint())
            .and_then(|l| l.tools.iter().find(|t| t.name == tool_name).cloned())
        else {
            self.manual_tool = None;
            cx.notify();
            return;
        };
        self.run_manual_mcp_tool(cfg, tool, cx);
    }

    fn select_manual_mcp_tool(
        &mut self,
        srv: &McpServerConfig,
        tool: &McpToolInfo,
        cx: &mut Context<Self>,
    ) {
        if srv.is_tool_disabled(&tool.name) {
            self.error = Some(format!(
                "MCP tool \"{}\" is disabled. Re-enable it before running.",
                display_text(&tool.name, 48)
            ));
            cx.notify();
            return;
        }
        if self
            .manual_tool
            .as_ref()
            .is_some_and(|r| r.server_id == srv.id && r.tool_name == tool.name)
        {
            // Clicking the already-selected tool chip closes the runner form.
            self.manual_tool = None;
            cx.notify();
            return;
        }
        self.manual_prompt = None;
        let runner = self.build_manual_tool_runner(srv, tool, cx);
        #[cfg(feature = "test-hooks")]
        {
            e2e_hooks::reset_btns(&["ai-manual-run"]);
            e2e_hooks::reset_btn_prefix("ai-form-field-");
        }
        self.mcp_args.update(cx, |f, cx| f.set_text("{}", cx));
        self.manual_tool = Some(runner);
        self.error = None;
        cx.notify();
    }

    fn toggle_external_mcp_tool_disabled(
        &mut self,
        server_id: String,
        tool_name: String,
        cx: &mut Context<Self>,
    ) {
        let settings = crate::app::settings(cx);
        let will_disable = load_servers(&settings)
            .into_iter()
            .find(|s| s.id == server_id)
            .is_some_and(|s| !s.is_tool_disabled(&tool_name));
        if will_disable
            && self
                .manual_tool
                .as_ref()
                .is_some_and(|r| r.server_id == server_id && r.tool_name == tool_name)
        {
            self.manual_tool = None;
        }
        with_store(
            cx,
            move |svc| {
                store_edit(
                    svc.store(),
                    &McpEdit::ToggleToolDisabled {
                        id: server_id,
                        tool_name,
                    },
                )
            },
            |this, res, cx| {
                if let Some(Err(err)) = res {
                    this.error = Some(err);
                }
                cx.notify();
            },
        );
    }

    // -----------------------------------------------------------------------
    // MCP Prompts UI (`prompts/list` + `prompts/get` with danger confirmation)
    // -----------------------------------------------------------------------

    fn load_mcp_prompts(&mut self, cfg: McpServerConfig, cx: &mut Context<Self>) {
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
        self.mcp_busy.begin(&id, McpWork::ListingPrompts);
        self.error = None;
        cx.notify();

        crate::window_hub::run_mcp_client_bg(
            cx,
            move || -> Result<Vec<McpPromptInfo>, String> {
                if let Some(mgr) = mgr {
                    mgr.list_prompts(&cfg).map_err(|e| e.to_string())
                } else {
                    match &cfg.transport {
                        McpTransportKind::Stdio => {
                            let mut client = McpClient::connect_stdio(&cfg, MCP_INITIALIZE_TIMEOUT)
                                .map_err(|e| e.to_string())?;
                            client.list_prompts().map_err(|e| e.to_string())
                        }
                        McpTransportKind::StreamableHttp { .. } => {
                            let mut client =
                                McpHttpClient::connect(&cfg, None, MCP_INITIALIZE_TIMEOUT)
                                    .map_err(|e| e.to_string())?;
                            client.list_prompts().map_err(|e| e.to_string())
                        }
                    }
                }
            },
            move |this, res, cx| {
                this.finish_load_mcp_prompts(&id_done, &expected_key, res, cx);
            },
        );
    }

    fn finish_load_mcp_prompts(
        &mut self,
        id: &str,
        expected_key: &McpExecutionKey,
        res: Result<Vec<McpPromptInfo>, String>,
        cx: &mut Context<Self>,
    ) {
        self.mcp_busy.end(id, McpWork::ListingPrompts);
        let settings = crate::app::settings(cx);
        let still_valid = load_servers(&settings)
            .into_iter()
            .any(|s| s.id == id && s.may_spawn() && s.execution_fingerprint() == *expected_key);
        if !still_valid {
            self.mcp_prompts.remove(id);
            if self
                .manual_prompt
                .as_ref()
                .is_some_and(|r| r.server_id == id)
            {
                self.manual_prompt = None;
            }
            cx.notify();
            return;
        }
        match res {
            Ok(prompts) => {
                if prompts.is_empty() {
                    self.error = Some("MCP server advertised 0 prompts.".into());
                }
                self.mcp_prompts.insert(
                    id.to_string(),
                    LoadedPrompts {
                        exec_key: expected_key.clone(),
                        prompts,
                    },
                );
            }
            Err(err) => {
                self.error = Some(format!("MCP prompts error: {err}"));
            }
        }
        cx.notify();
    }

    fn select_manual_mcp_prompt(
        &mut self,
        srv: &McpServerConfig,
        prompt: &McpPromptInfo,
        cx: &mut Context<Self>,
    ) {
        if self
            .manual_prompt
            .as_ref()
            .is_some_and(|r| r.server_id == srv.id && r.prompt_name == prompt.name)
        {
            self.manual_prompt = None;
            cx.notify();
            return;
        }
        // Align runner arguments with MAX_FORM_FIELDS: reject cleanly if required arguments exceed
        // the form field cap instead of silently hiding their input fields (L2).
        if prompt
            .arguments
            .iter()
            .skip(MAX_FORM_FIELDS)
            .any(|a| a.required)
        {
            self.manual_prompt = None;
            self.error = Some(format!(
                "MCP prompt \"{}\" requires more than {MAX_FORM_FIELDS} arguments and cannot be edited here.",
                display_text(&prompt.name, 48)
            ));
            cx.notify();
            return;
        }
        let capped_args: Vec<McpPromptArg> = prompt
            .arguments
            .iter()
            .take(MAX_FORM_FIELDS)
            .cloned()
            .collect();
        self.manual_tool = None;
        let mut text_fields = HashMap::new();
        let mut subs = Vec::new();
        for (ai, arg) in capped_args.iter().enumerate() {
            let field_id = format!("ai-mcp-prompt-arg-{ai}");
            let placeholder = arg
                .description
                .as_deref()
                .map(|d| display_text(d, 48))
                .unwrap_or_else(|| "value".to_string());
            let entity = cx.new(move |cx| TextField::new(field_id, cx).placeholder(placeholder));
            let aname = arg.name.clone();
            subs.push(
                cx.subscribe(&entity, move |this, _f, ev: &FieldEvent, cx| match ev {
                    FieldEvent::Changed => {
                        if let Some(r) = this.manual_prompt.as_mut()
                            && r.field_errors.remove(&aname).is_some()
                        {
                            cx.notify();
                        }
                    }
                    FieldEvent::Submit => this.submit_manual_mcp_prompt(cx),
                    FieldEvent::Cancel => cx.emit(AiPanelEvent::Close),
                }),
            );
            text_fields.insert(arg.name.clone(), entity);
        }
        self.manual_prompt = Some(ManualPromptRunner {
            server_id: srv.id.clone(),
            prompt_name: prompt.name.clone(),
            description: prompt.description.clone(),
            exec_key: srv.execution_fingerprint(),
            args: capped_args,
            text_fields,
            field_errors: HashMap::new(),
            _subs: subs,
        });
        self.error = None;
        cx.notify();
    }

    fn submit_manual_mcp_prompt(&mut self, cx: &mut Context<Self>) {
        let Some((server_id, prompt_name, exec_key, args_spec)) =
            self.manual_prompt.as_ref().map(|r| {
                (
                    r.server_id.clone(),
                    r.prompt_name.clone(),
                    r.exec_key.clone(),
                    r.args.clone(),
                )
            })
        else {
            return;
        };
        if self.mcp_busy.is_busy(&server_id) {
            return;
        }
        let settings = crate::app::settings(cx);
        let Some(cfg) = load_servers(&settings)
            .into_iter()
            .find(|s| s.id == server_id && s.may_spawn() && s.execution_fingerprint() == exec_key)
        else {
            self.manual_prompt = None;
            self.error = Some("MCP server must be confirmed and enabled first.".into());
            cx.notify();
            return;
        };

        let mut arg_map = serde_json::Map::new();
        let mut errors = HashMap::new();
        if let Some(runner) = &self.manual_prompt {
            for arg in &args_spec {
                let val = runner
                    .text_fields
                    .get(&arg.name)
                    .map(|f| f.read(cx).text().to_string())
                    .unwrap_or_default();
                if arg.required && val.trim().is_empty() {
                    errors.insert(arg.name.clone(), "Required argument.".to_string());
                } else if !val.is_empty() {
                    arg_map.insert(arg.name.clone(), serde_json::Value::String(val));
                }
            }
        }
        if !errors.is_empty() {
            if let Some(runner) = self.manual_prompt.as_mut() {
                runner.field_errors = errors;
            }
            cx.notify();
            return;
        }
        let args_val = if arg_map.is_empty() {
            None
        } else {
            Some(serde_json::Value::Object(arg_map))
        };
        self.confirm_mcp_get_prompt(cfg, prompt_name, args_val, cx);
    }

    fn confirm_mcp_get_prompt(
        &mut self,
        cfg: McpServerConfig,
        prompt_name: String,
        arguments: Option<serde_json::Value>,
        cx: &mut Context<Self>,
    ) {
        let this = cx.entity();
        let args_preview = arguments
            .as_ref()
            .and_then(|v| serde_json::to_string_pretty(v).ok())
            .unwrap_or_else(|| "{}".to_string());
        let prompt_for_cb = prompt_name.clone();
        let spec = ConfirmSpec {
            title: format!("Run MCP prompt \"{}\"?", display_text(&prompt_name, 50)),
            message: format!(
                "Fetch prompt \"{}\" from MCP server \"{}\" and insert its sanitized text into your chat composer?",
                display_text(&prompt_name, 60),
                display_text(&cfg.name, 60),
            ),
            confirm_label: "Fetch prompt".into(),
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
                server_target_detail_line(&cfg),
                DetailLine {
                    label: "Prompt".into(),
                    text: display_text(&prompt_name, 120),
                    danger: false,
                },
                DetailLine {
                    label: "Arguments".into(),
                    text: display_text(&args_preview, 240),
                    danger: false,
                },
            ],
            require_phrase: None,
            then: Rc::new(move |_w, cx| {
                let cfg = cfg.clone();
                let prompt_name = prompt_for_cb.clone();
                let arguments = arguments.clone();
                this.update(cx, |panel, cx| {
                    panel.invoke_mcp_get_prompt(cfg, prompt_name, arguments, cx);
                });
            }),
        };
        cx.emit(AiPanelEvent::OpenDialog(DialogKind::Confirm(spec)));
    }

    fn invoke_mcp_get_prompt(
        &mut self,
        cfg: McpServerConfig,
        prompt_name: String,
        arguments: Option<serde_json::Value>,
        cx: &mut Context<Self>,
    ) {
        let settings = crate::app::settings(cx);
        let Some(current) = load_servers(&settings)
            .into_iter()
            .find(|s| s.id == cfg.id && s.may_spawn())
        else {
            self.mcp_prompts.remove(&cfg.id);
            self.manual_prompt = None;
            self.error =
                Some("MCP server was disabled or removed before fetching the prompt.".into());
            cx.notify();
            return;
        };
        // Close confirmation TOCTOU gap (H4b): reject if execution config changed since confirmation.
        if !current.same_execution_config(&cfg) {
            self.mcp_prompts.remove(&cfg.id);
            self.manual_prompt = None;
            self.error = Some(
                "MCP server configuration changed before fetching the prompt; confirm again."
                    .into(),
            );
            cx.notify();
            return;
        }
        if self.mcp_busy.is_busy(&current.id) {
            return;
        }
        let id = current.id.clone();
        let id_done = id.clone();
        let expected_key = current.execution_fingerprint();
        let clear_gen = self.clear_gen;
        self.mcp_output_gen = self.mcp_output_gen.wrapping_add(1);
        let output_gen = self.mcp_output_gen;
        let source = format!("{} / prompt:{}", current.name, prompt_name);
        let mgr = crate::window_hub::mcp_clients(cx);
        self.mcp_busy.begin(&id, McpWork::GettingPrompt);
        self.error = None;
        cx.notify();

        crate::window_hub::run_mcp_client_bg(
            cx,
            move || -> Result<nekoterm_core::mcp::McpToolResult, String> {
                let args_val = arguments.unwrap_or_else(|| serde_json::json!({}));
                if let Some(mgr) = mgr {
                    mgr.get_prompt(&current, &prompt_name, args_val)
                        .map_err(|e| e.to_string())
                } else {
                    match &current.transport {
                        McpTransportKind::Stdio => {
                            let mut client =
                                McpClient::connect_stdio(&current, MCP_INITIALIZE_TIMEOUT)
                                    .map_err(|e| e.to_string())?;
                            client
                                .get_prompt(&prompt_name, args_val)
                                .map_err(|e| e.to_string())
                        }
                        McpTransportKind::StreamableHttp { .. } => {
                            let mut client =
                                McpHttpClient::connect(&current, None, MCP_INITIALIZE_TIMEOUT)
                                    .map_err(|e| e.to_string())?;
                            client
                                .get_prompt(&prompt_name, args_val)
                                .map_err(|e| e.to_string())
                        }
                    }
                }
            },
            move |this, res, cx| {
                this.finish_invoke_mcp_get_prompt(
                    &id_done,
                    &expected_key,
                    clear_gen,
                    output_gen,
                    source,
                    res,
                    cx,
                );
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_invoke_mcp_get_prompt(
        &mut self,
        id: &str,
        expected_key: &McpExecutionKey,
        clear_gen: u64,
        output_gen: u64,
        source: String,
        res: Result<nekoterm_core::mcp::McpToolResult, String>,
        cx: &mut Context<Self>,
    ) {
        self.mcp_busy.end(id, McpWork::GettingPrompt);
        let settings = crate::app::settings(cx);
        if !mcp_server_matches_fingerprint(&load_servers(&settings), id, expected_key) {
            cx.notify();
            return;
        }
        match check_mcp_result_freshness(
            McpResultKind::PromptGet,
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
                let clean = sanitize_chat_text(&out.text);
                let (bounded, _) =
                    nekoterm_core::mcp::cap_utf8_head(clean.trim(), MAX_CONTEXT_BYTES);
                if !bounded.is_empty() {
                    let existing = self.prompt.read(cx).text().to_string();
                    let next = if existing.trim().is_empty() {
                        bounded.to_string()
                    } else {
                        format!("{}\n\n{bounded}", existing.trim_end())
                    };
                    self.prompt.update(cx, |f, cx| f.set_text(&next, cx));
                }
                self.mcp_output = Some(McpOutput::new(
                    out.text,
                    out.is_error,
                    out.truncated,
                    source,
                ));
                self.manual_prompt = None;
            }
            Err(err) => {
                self.error = Some(format!("MCP prompt failed: {err}"));
            }
        }
        cx.notify();
    }

    fn switch_manual_tool_mode(&mut self, target: ToolArgsMode, cx: &mut Context<Self>) {
        let Some(runner) = self.manual_tool.as_ref() else {
            return;
        };
        if runner.mode == target {
            return;
        }
        match target {
            ToolArgsMode::RawJson => {
                if let ToolArgFormSpec::Supported { fields } = &runner.spec {
                    let values = runner.collect_values(cx);
                    match export_form_to_raw_json(fields, &values) {
                        Ok(pretty) => {
                            self.mcp_args.update(cx, |f, cx| f.set_text(&pretty, cx));
                            if let Some(r) = self.manual_tool.as_mut() {
                                r.field_errors.clear();
                                r.mode_error = None;
                                r.mode = ToolArgsMode::RawJson;
                            }
                        }
                        Err(errs) => {
                            if let Some(r) = self.manual_tool.as_mut() {
                                r.field_errors = errs;
                                r.mode_error = Some(
                                    "Fix invalid number/integer fields before switching to Raw JSON."
                                        .into(),
                                );
                            }
                        }
                    }
                } else if let Some(r) = self.manual_tool.as_mut() {
                    r.mode = ToolArgsMode::RawJson;
                }
            }
            ToolArgsMode::Form => {
                let fields_clone = match &runner.spec {
                    ToolArgFormSpec::Supported { fields } => fields.clone(),
                    ToolArgFormSpec::Unsupported { reason } => {
                        let msg = reason.clone();
                        if let Some(r) = self.manual_tool.as_mut() {
                            r.mode_error = Some(msg);
                        }
                        cx.notify();
                        return;
                    }
                };
                let raw = self.mcp_args.read(cx).text().to_string();
                match parse_raw_json_into_form(&raw, &fields_clone) {
                    Ok(values) => {
                        if let Some(mut r) = self.manual_tool.take() {
                            r.apply_values(values, cx);
                            r.field_errors.clear();
                            r.mode_error = None;
                            r.mode = ToolArgsMode::Form;
                            self.manual_tool = Some(r);
                        }
                    }
                    Err(why) => {
                        if let Some(r) = self.manual_tool.as_mut() {
                            r.mode_error = Some(why);
                        }
                    }
                }
            }
        }
        cx.notify();
    }

    fn toggle_manual_bool_field(&mut self, field_name: &str, cx: &mut Context<Self>) {
        if let Some(r) = self.manual_tool.as_mut() {
            let required = match &r.spec {
                ToolArgFormSpec::Supported { fields } => fields
                    .iter()
                    .find(|f| f.name == field_name)
                    .is_some_and(|f| f.required),
                ToolArgFormSpec::Unsupported { .. } => false,
            };
            let cur = r.bool_values.get(field_name).copied().flatten();
            let next = if required {
                Some(cur != Some(true))
            } else {
                match cur {
                    None => Some(true),
                    Some(true) => Some(false),
                    Some(false) => None,
                }
            };
            r.bool_values.insert(field_name.to_string(), next);
            r.field_errors.remove(field_name);
            r.mode_error = None;
            cx.notify();
        }
    }

    fn select_manual_enum_field(&mut self, field_name: &str, option: &str, cx: &mut Context<Self>) {
        if let Some(r) = self.manual_tool.as_mut() {
            let required = match &r.spec {
                ToolArgFormSpec::Supported { fields } => fields
                    .iter()
                    .find(|f| f.name == field_name)
                    .is_some_and(|f| f.required),
                ToolArgFormSpec::Unsupported { .. } => false,
            };
            let same = r.enum_values.get(field_name).and_then(|v| v.as_deref()) == Some(option);
            let next = if same && !required {
                None
            } else {
                Some(option.to_string())
            };
            r.enum_values.insert(field_name.to_string(), next);
            r.field_errors.remove(field_name);
            r.mode_error = None;
            cx.notify();
        }
    }

    fn run_manual_mcp_tool(
        &mut self,
        cfg: McpServerConfig,
        tool: McpToolInfo,
        cx: &mut Context<Self>,
    ) {
        let use_form = self.manual_tool.as_ref().is_some_and(|r| {
            r.server_id == cfg.id
                && r.tool_name == tool.name
                && r.mode == ToolArgsMode::Form
                && matches!(r.spec, ToolArgFormSpec::Supported { .. })
        });
        if use_form {
            let parsed = {
                let Some(runner) = self.manual_tool.as_ref() else {
                    return;
                };
                let ToolArgFormSpec::Supported { fields } = &runner.spec else {
                    return;
                };
                let values = runner.collect_values(cx);
                build_args_from_form(fields, &values)
            };
            match parsed {
                Ok(val) => {
                    if let Some(r) = self.manual_tool.as_mut() {
                        r.field_errors.clear();
                        r.mode_error = None;
                    }
                    self.confirm_mcp_tool_call_with_args(cfg, tool, val, cx);
                }
                Err(errs) => {
                    if let Some(r) = self.manual_tool.as_mut() {
                        r.field_errors = errs;
                        r.mode_error =
                            Some("Please fill in required fields and fix invalid values.".into());
                    }
                    cx.notify();
                }
            }
        } else {
            self.confirm_mcp_tool_call(cfg, tool, cx);
        }
    }

    fn confirm_mcp_tool_call(
        &mut self,
        cfg: McpServerConfig,
        tool: McpToolInfo,
        cx: &mut Context<Self>,
    ) {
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
        self.confirm_mcp_tool_call_with_args(cfg, tool, parsed_args, cx);
    }

    fn confirm_mcp_tool_call_with_args(
        &mut self,
        cfg: McpServerConfig,
        tool: McpToolInfo,
        parsed_args: serde_json::Value,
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
        if cfg.is_tool_disabled(&tool.name) {
            self.error = Some(format!(
                "MCP tool \"{}\" is disabled. Re-enable it before running.",
                display_text(&tool.name, 48)
            ));
            cx.notify();
            return;
        }
        if self.mcp_busy.is_busy(&cfg.id) {
            return;
        }
        let args_pretty =
            serde_json::to_string_pretty(&parsed_args).unwrap_or_else(|_| "{}".into());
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
                server_target_detail_line(&cfg),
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
        if current.is_tool_disabled(&tool_name) {
            self.error = Some(format!(
                "MCP tool \"{}\" was disabled before it ran.",
                display_text(&tool_name, 48)
            ));
            cx.notify();
            return;
        }
        if self.mcp_busy.is_busy(&current.id) {
            return;
        }
        let id_done = current.id.clone();
        let expected_key = current.execution_fingerprint();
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
                    match &current.transport {
                        McpTransportKind::Stdio => {
                            let mut client =
                                McpClient::connect_stdio(&current, MCP_INITIALIZE_TIMEOUT)
                                    .map_err(|e| e.to_string())?;
                            client
                                .call_tool(&tool_name, args)
                                .map_err(|e| e.to_string())
                        }
                        McpTransportKind::StreamableHttp { .. } => {
                            let mut client =
                                McpHttpClient::connect(&current, None, MCP_INITIALIZE_TIMEOUT)
                                    .map_err(|e| e.to_string())?;
                            client
                                .call_tool(&tool_name, args)
                                .map_err(|e| e.to_string())
                        }
                    }
                }
            },
            move |this, res, cx| {
                this.finish_invoke_mcp_tool(
                    &id_done,
                    &expected_key,
                    clear_gen,
                    output_gen,
                    source,
                    res,
                    cx,
                );
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_invoke_mcp_tool(
        &mut self,
        id: &str,
        expected_key: &McpExecutionKey,
        clear_gen: u64,
        output_gen: u64,
        source: String,
        res: Result<nekoterm_core::mcp::McpToolResult, String>,
        cx: &mut Context<Self>,
    ) {
        self.mcp_busy.end(id, McpWork::Calling);
        let settings = crate::app::settings(cx);
        if !mcp_server_matches_fingerprint(&load_servers(&settings), id, expected_key) {
            cx.notify();
            return;
        }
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
                #[cfg(feature = "test-hooks")]
                eprintln!("E2E_EVENT ai_manual_result is_error={}", out.is_error);
                self.mcp_output = Some(McpOutput::new(
                    out.text,
                    out.is_error,
                    out.truncated,
                    source,
                ));
            }
            Err(err) => {
                #[cfg(feature = "test-hooks")]
                eprintln!("E2E_EVENT ai_manual_result is_error=true");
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

pub(crate) enum SendFailure {
    Ai(AiError),
    NeedsUnlock(String),
    MissingKey(String),
    Message(String),
}

pub(crate) fn describe_send_failure(err: &SendFailure) -> String {
    match err {
        SendFailure::Ai(e) => e.to_string(),
        SendFailure::NeedsUnlock(m) | SendFailure::MissingKey(m) | SendFailure::Message(m) => {
            m.clone()
        }
    }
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
pub(crate) enum KeyMaterial {
    Owned(Zeroizing<String>),
    Leased(Arc<nekoterm_store::lease::Leased<Zeroizing<String>>>),
}

pub(crate) fn resolve_ai_key_material(
    key_source: AiKeySource,
    svc: Option<crate::app::Services>,
) -> Result<Option<KeyMaterial>, SendFailure> {
    match key_source {
        AiKeySource::None => Ok(None),
        AiKeySource::Env => Ok(Some(KeyMaterial::Owned(env_key_material(std::env::var(
            AI_ENV_VAR,
        ))?))),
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
                Ok(Some(lease)) => Ok(Some(KeyMaterial::Leased(lease))),
                Ok(None) => Err(SendFailure::MissingKey(
                    "No AI API key is saved in the vault. Save one in Settings > AI assistant."
                        .into(),
                )),
                Err(e)
                    if matches!(
                        e,
                        StoreError::VaultLocked
                            | StoreError::VaultNotInitialised
                            | StoreError::VaultChanged
                    ) =>
                {
                    Err(SendFailure::NeedsUnlock(crate::app::describe_store_error(
                        &e,
                    )))
                }
                Err(e) => Err(SendFailure::Message(crate::app::describe_store_error_for(
                    &svc, &e,
                ))),
            }
        }
    }
}

pub(crate) fn extract_ai_api_key(
    leased_key: Option<&KeyMaterial>,
) -> Result<Option<Zeroizing<String>>, SendFailure> {
    match leased_key {
        None => Ok(None),
        Some(KeyMaterial::Owned(k)) => Ok(Some(k.clone())),
        Some(KeyMaterial::Leased(lease)) => {
            let Some(k) = lease.with(|v| v.clone()) else {
                return Err(SendFailure::NeedsUnlock(
                    "The password vault locked before the request could be sent.".into(),
                ));
            };
            if k.trim().is_empty() {
                return Err(SendFailure::MissingKey(
                    "The saved AI API key is empty. Save one in Settings > AI assistant.".into(),
                ));
            }
            Ok(Some(k))
        }
    }
}

fn cap_preview_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}\n…")
    } else {
        head
    }
}

fn trim_chat_history(messages: &mut Vec<UiChatMessage>, max: usize) {
    while messages.first().is_some_and(|m| m.role != "user") {
        messages.remove(0);
    }
    while messages.len() > max {
        // Drop only whole oldest user turns so the latest/active turn (even a >max-message
        // multi-round tool turn) is never wiped and no assistant(tool_calls)/tool_result group is
        // ever split across a trim boundary.
        let Some(next_user_idx) = messages
            .iter()
            .enumerate()
            .skip(1)
            .find(|(_, m)| m.role == "user")
            .map(|(i, _)| i)
        else {
            break;
        };
        messages.drain(0..next_user_idx);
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

/// Whether the value under `key` is a secret whatever it looks like: a credential's name, or a
/// `key: value` that the text scrubber redacts.
fn is_secret_key(key: &str, value: &serde_json::Value) -> bool {
    use serde_json::Value;
    let probe = format!("\"{key}\": \"x\"");
    match value {
        Value::Null | Value::Bool(_) => false,
        _ if scrub_secrets(&probe, None) != probe => true,
        // A number under a name like `max_tokens` is a count.
        Value::Number(_) => false,
        _ => crate::mcp_bridge::policy::is_sensitive_json_key(key),
    }
}

/// `value` with its secrets redacted, string by string: scrubbing the serialised text would see
/// escapes in place of quotes and line ends, and could leave it unreadable. Nothing is cut.
fn scrub_json(value: &serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match value {
        Value::String(s) => Value::String(scrub_secrets(s, None)),
        Value::Array(items) => Value::Array(items.iter().map(scrub_json).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    let v = if is_secret_key(k, v) {
                        Value::String("[REDACTED]".into())
                    } else {
                        scrub_json(v)
                    };
                    (scrub_secrets(k, None), v)
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Convert a committed UI message into a secret-scrubbed SQLite record.
/// Raw attached terminal context is NEVER persisted.
fn ui_message_to_new_stored(msg: &UiChatMessage) -> NewAiMessage {
    // Ids and tool names are ours to find the call by: only what was said is scrubbed.
    let tool_calls_json = (!msg.tool_calls.is_empty())
        .then(|| {
            let calls: Vec<AiToolCall> = msg
                .tool_calls
                .iter()
                .map(|c| AiToolCall {
                    id: c.id.clone(),
                    name: c.name.clone(),
                    arguments: scrub_json(&c.arguments),
                })
                .collect();
            serde_json::to_string(&calls).ok()
        })
        .flatten();
    let tool_result_json = msg.tool_result.as_ref().and_then(|tr| {
        serde_json::to_string(&AiToolResult {
            content: scrub_secrets(&tr.result.content, None),
            ..tr.result.clone()
        })
        .ok()
    });
    NewAiMessage {
        role: msg.role.to_string(),
        content: scrub_secrets(&msg.text, None),
        user_text: scrub_secrets(&msg.user_text, None),
        had_context: msg.had_context,
        provider: msg.fingerprint.provider.as_str().to_string(),
        endpoint: msg.fingerprint.endpoint.clone(),
        model: msg.fingerprint.model.clone(),
        tool_calls_json,
        tool_result_json,
    }
}

/// Reconstruct a [`UiChatMessage`] from a locally persisted [`StoredAiMessage`].
fn stored_message_to_ui(stored: StoredAiMessage) -> UiChatMessage {
    let fp = ProviderFingerprint::new(
        AiProvider::parse(&stored.provider),
        &stored.endpoint,
        &stored.model,
    );
    match stored.role.as_str() {
        "user" => UiChatMessage::user(stored.user_text, stored.had_context, false, fp),
        "tool" => {
            let res = stored
                .tool_result_json
                .as_deref()
                .and_then(|s| serde_json::from_str::<AiToolResult>(s).ok())
                .unwrap_or_else(|| AiToolResult {
                    tool_call_id: stored.id.clone(),
                    name: "tool".into(),
                    content: stored.content.clone(),
                    is_error: false,
                });
            let name = res.name.clone();
            UiChatMessage::tool_result(res, "Saved thread".into(), name, false, fp)
        }
        _ => {
            let reply = if stored.user_text.is_empty() {
                stored.content
            } else {
                stored.user_text
            };
            let tool_calls: Vec<AiToolCall> = stored
                .tool_calls_json
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_default();
            if tool_calls.is_empty() {
                let commands = extract_suggested_commands(&reply);
                UiChatMessage::assistant(reply, commands, fp)
            } else {
                UiChatMessage::assistant_tool_calls(reply, tool_calls, fp)
            }
        }
    }
}

impl AiPanel {
    fn render_message_card(
        mi: usize,
        is_committed: bool,
        msg: &UiChatMessage,
        p: &crate::ui::palette::Palette,
        me: &Entity<Self>,
    ) -> AnyElement {
        if msg.role == "tool"
            && let Some(tr) = msg.tool_result.as_ref()
        {
            let shown = if tr.expanded {
                tr.preview_expanded.clone()
            } else {
                tr.preview_collapsed.clone()
            };
            let mut tool_header = div().hbox_center().justify_between().gap(px(4.0)).child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(if tr.result.is_error {
                        p.danger
                    } else {
                        p.text_dim
                    }))
                    .truncate()
                    .child(tr.display_title.clone()),
            );
            if tr.is_long && is_committed {
                let me_toggle = me.clone();
                tool_header = tool_header.child(
                    Btn::ghost(
                        gpui::ElementId::Name(format!("ai-tr-toggle-{mi}").into()),
                        if tr.expanded {
                            "Show less"
                        } else {
                            "Show more"
                        },
                        p,
                    )
                    .on(move |_e, _w, cx| {
                        me_toggle.update(cx, |this, cx| this.toggle_tool_result_expanded(mi, cx));
                    }),
                );
            }
            let mut tool_card = div()
                .vbox()
                .gap(px(4.0))
                .p(px(6.0))
                .rounded(px(R_CONTROL))
                .border_1()
                .border_color(hsla(if tr.result.is_error {
                    p.danger
                } else {
                    p.border
                }))
                .bg(hsla(p.panel))
                .child(tool_header)
                .child(
                    div()
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(p.text))
                        .child(shown),
                );
            if tr.expanded {
                tool_card = tool_card.max_h(px(220.0)).overflow_hidden();
            }
            return tool_card.into_any_element();
        }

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
            );
        let rendered_shell_blocks = !is_user
            && msg
                .blocks
                .iter()
                .any(|b| matches!(b, MdBlock::CodeBlock { is_shell: true, .. }));
        if !is_user && !msg.blocks.is_empty() {
            let me_copy = me.clone();
            let me_ins = me.clone();
            let me_run = me.clone();
            let cbs = CodeBlockCallbacks {
                on_copy: Rc::new(move |code, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(code));
                    me_copy.update(cx, |_t, cx| {
                        cx.emit(AiPanelEvent::Toast(
                            ToastLevel::Info,
                            "Copied code block.".into(),
                        ))
                    });
                }),
                on_insert: Rc::new(move |cmd, cx| {
                    me_ins.update(cx, |_t, cx| cx.emit(AiPanelEvent::InsertCommand(cmd)));
                }),
                on_run: Rc::new(move |cmd, cx| {
                    me_run.update(cx, |_t, cx| cx.emit(AiPanelEvent::RunCommand(cmd)));
                }),
            };
            card = card.child(render_markdown_blocks(
                &format!("ai-md-{mi}"),
                &msg.blocks,
                true,
                p,
                Some(&cbs),
            ));
        } else if !msg.text.is_empty() {
            card = card.child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text))
                    .child(msg.text.clone()),
            );
        }
        if let Some(tools_label) = &msg.requested_tools_label {
            card = card.child(
                div()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child(tools_label.clone()),
            );
        }

        if !rendered_shell_blocks {
            for (ci, cmd) in msg.commands.iter().enumerate() {
                let cmd_insert = cmd.command.clone();
                let cmd_run = cmd.command.clone();
                let (cmd_header, cmd_preview) = match msg.command_displays.get(ci) {
                    Some(d) => (d.header.clone(), d.preview.clone()),
                    None => (
                        format!("Command ({})", display_text(&cmd.language, 24)),
                        format_command_preview(&cmd.command),
                    ),
                };
                let me_ins = me.clone();
                let me_run = me.clone();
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
                                .child(cmd_header),
                        )
                        .child(
                            div()
                                .text_size(px(T_SMALL))
                                .text_color(hsla(p.text))
                                .child(cmd_preview),
                        )
                        .child(
                            div()
                                .hbox()
                                .gap(px(6.0))
                                .child(
                                    Btn::secondary(
                                        gpui::ElementId::Name(format!("ai-ins-{mi}-{ci}").into()),
                                        "Insert (no Enter)",
                                        p,
                                    )
                                    .on(move |_e, _w, cx| {
                                        let cmd_copy = cmd_insert.clone();
                                        me_ins.update(cx, |_t, cx| {
                                            cx.emit(AiPanelEvent::InsertCommand(cmd_copy))
                                        });
                                    }),
                                )
                                .child(
                                    Btn::danger(
                                        gpui::ElementId::Name(format!("ai-run-{mi}-{ci}").into()),
                                        "Run in terminal...",
                                        p,
                                    )
                                    .on(move |_e, _w, cx| {
                                        let cmd_copy = cmd_run.clone();
                                        me_run.update(cx, |_t, cx| {
                                            cx.emit(AiPanelEvent::RunCommand(cmd_copy))
                                        });
                                    }),
                                ),
                        ),
                );
            }
        }
        card.into_any_element()
    }

    fn render_history_row(
        &self,
        row: &HistoryRow,
        p: &crate::ui::palette::Palette,
        me: &Entity<Self>,
    ) -> AnyElement {
        let inner: AnyElement = match row {
            HistoryRow::DisabledNotice => {
                let me_open = me.clone();
                card_box(p)
                    .vbox()
                    .gap(px(6.0))
                    .child(message(
                        "AI Assistant is disabled by default. Configure a local or HTTPS provider in Settings.",
                        p.text_dim,
                    ))
                    .child(
                        Btn::secondary("ai-open-settings", "Configure in Settings...", p).on(
                            move |_e, _w, cx| {
                                me_open.update(cx, |_t, cx| {
                                    cx.emit(AiPanelEvent::OpenSettings(SettingsSection::Ai))
                                });
                            },
                        ),
                    )
                    .into_any_element()
            }
            HistoryRow::EmptyHint => message(
                "Ask a shell or operations question. Suggested commands never run without your confirmation.",
                p.text_dim,
            )
            .into_any_element(),
            HistoryRow::ProviderSeparator(text) => div()
                .text_size(px(T_CAPTION))
                .text_color(hsla(p.text_dim))
                .child(text.clone())
                .into_any_element(),
            HistoryRow::Message { index, .. } => match self.messages.get(*index) {
                Some(msg) => Self::render_message_card(*index, true, msg, p, me),
                None => div().into_any_element(),
            },
            HistoryRow::PendingUser { .. } => match self.pending_user.as_ref() {
                Some(pending) => {
                    Self::render_message_card(self.messages.len(), false, &pending.ui_message, p, me)
                }
                None => div().into_any_element(),
            },
            HistoryRow::StreamingAssistant { .. } => match self.streaming_reply.as_ref() {
                Some(turn) => div()
                    .vbox()
                    .gap(px(6.0))
                    .p(px(8.0))
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(hsla(p.accent))
                    .bg(hsla(p.input_bg))
                    .child(
                        div()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.accent))
                            .child("Assistant · streaming..."),
                    )
                    .child(render_markdown_blocks(
                        "ai-md-stream",
                        &turn.blocks,
                        false,
                        p,
                        None,
                    ))
                    .into_any_element(),
                None => div().into_any_element(),
            },
            HistoryRow::ToolApproval {
                blocked_private, ..
            } => {
                let Some(batch) = &self.pending_tools else {
                    return div().into_any_element();
                };
                let Some(call) = batch.remaining.front() else {
                    return div().into_any_element();
                };
                let call_num = batch.results.len() + 1;
                let step_text = format!(
                    "Call {call_num} of {} • Round {} of {}",
                    batch.total_calls,
                    batch.round + 1,
                    MAX_TOOL_ROUNDS
                );
                let (source_label, tool_label) = match batch.registry.lookup(&call.name) {
                    Some(reg) => (reg.display_source.clone(), reg.display_name.clone()),
                    None => ("Unknown tool".to_string(), display_text(&call.name, 80)),
                };
                let args_preview = batch.head_args_preview();
                let running = batch.executing.is_some();

                let mut approval_card = div()
                    .vbox()
                    .gap(px(6.0))
                    .p(px(8.0))
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(hsla(p.accent))
                    .bg(hsla(p.raised))
                    .child(
                        div()
                            .hbox_center()
                            .justify_between()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_size(px(T_CAPTION))
                                    .text_color(hsla(p.accent))
                                    .child("Tool approval required"),
                            )
                            .child(
                                div()
                                    .text_size(px(T_CAPTION))
                                    .text_color(hsla(p.text_dim))
                                    .child(step_text),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.text_dim))
                            .child(format!("Source: {}", display_text(&source_label, 80))),
                    )
                    .child(
                        div()
                            .text_size(px(T_SMALL))
                            .text_color(hsla(p.text))
                            .child(format!("Tool: {}", display_text(&tool_label, 80))),
                    )
                    .child(
                        div()
                            .p(px(6.0))
                            .max_h(px(140.0))
                            .overflow_hidden()
                            .rounded(px(R_CONTROL))
                            .border_1()
                            .border_color(hsla(p.border))
                            .bg(hsla(p.panel))
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.text))
                            .child(args_preview),
                    );

                if *blocked_private {
                    approval_card = approval_card.child(
                        div()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.danger))
                            .child("Active tab is Private; pane tool calls are blocked."),
                    );
                }

                if running {
                    let me_cancel = me.clone();
                    approval_card = approval_card.child(
                        div()
                            .hbox_center()
                            .justify_between()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_size(px(T_CAPTION))
                                    .text_color(hsla(p.text_dim))
                                    .child("Running tool..."),
                            )
                            .child(Btn::ghost("ai-tool-cancel", "Cancel", p).on(
                                move |_e, _w, cx| {
                                    me_cancel.update(cx, |this, cx| this.cancel_in_flight(cx));
                                },
                            )),
                    );
                } else {
                    let me_approve = me.clone();
                    let me_deny = me.clone();
                    let me_cancel = me.clone();
                    approval_card = approval_card.child(
                        div()
                            .hbox()
                            .gap(px(6.0))
                            .child(with_e2e_list_probe(
                                Btn::primary("ai-tool-approve", "Approve", p).on(
                                    move |_e, _w, cx| {
                                        me_approve
                                            .update(cx, |this, cx| this.approve_pending_tool(cx));
                                    },
                                ),
                                &self.history_list,
                                || "ai-tool-approve".into(),
                            ))
                            .child(with_e2e_list_probe(
                                Btn::secondary("ai-tool-deny", "Deny", p).on(move |_e, _w, cx| {
                                    me_deny.update(cx, |this, cx| this.deny_pending_tool(cx));
                                }),
                                &self.history_list,
                                || "ai-tool-deny".into(),
                            ))
                            .child(Btn::ghost("ai-tool-cancel", "Cancel", p).on(
                                move |_e, _w, cx| {
                                    me_cancel.update(cx, |this, cx| this.cancel_in_flight(cx));
                                },
                            )),
                    );
                }
                approval_card.into_any_element()
            }
        };

        div()
            .w_full()
            .pl(px(10.0))
            .pr(px(SCROLLBAR_GUTTER + 2.0))
            .pb(px(8.0))
            .child(inner)
            .into_any_element()
    }
}

impl Render for AiPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(feature = "test-hooks")]
        if !self.e2e_opened_logged {
            self.e2e_opened_logged = true;
            eprintln!("E2E_EVENT ai_panel_open");
        }
        let p = palette::current(cx);
        if !self.threads_loaded && services(cx).is_some() {
            self.refresh_threads_async(cx);
        }
        self.prompt.update(cx, |f, _| f.set_palette(p));
        self.mcp_args.update(cx, |f, _| f.set_palette(p));
        if let Some(runner) = &self.manual_tool {
            for field in runner.text_fields.values() {
                field.update(cx, |f, _| f.set_palette(p));
            }
        }
        if let Some(runner) = &self.manual_prompt {
            for field in runner.text_fields.values() {
                field.update(cx, |f, _| f.set_palette(p));
            }
        }

        let settings = crate::app::settings(cx);
        let cached = self.ensure_cached_settings(&settings);
        let provider = cached.provider;
        let current_fp = cached.fingerprint.clone();
        let subtitle = cached.subtitle.clone();
        let enabled_servers = Arc::clone(&cached.enabled_servers);
        self.sync_history_list(false, provider, &current_fp);

        let header = panel_header_bar(&p)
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
                            .child(subtitle),
                    ),
            )
            .child(
                div()
                    .hbox()
                    .gap(px(4.0))
                    .child(
                        Btn::ghost("ai-clear", "Clear", &p)
                            .enabled(self.can_clear_history())
                            .on(cx.listener(|this, _e, _w, cx| this.clear_history(cx))),
                    )
                    .child(close_icon_btn(
                        "ai-close",
                        "Close AI Assistant",
                        &p,
                        cx.listener(|_this, _e, _w, cx| cx.emit(AiPanelEvent::Close)),
                    )),
            );

        let me = cx.entity();
        let rows_for_list = Arc::clone(&self.history_rows);
        let history_list_el = list(self.history_list.clone(), move |ix, _w, cx| {
            let Some(row) = rows_for_list.get(ix) else {
                return div().into_any_element();
            };
            me.read(cx).render_history_row(row, &p, &me)
        })
        .size_full()
        .pt(px(10.0))
        .pb(px(2.0));

        let history = div()
            .id("ai-history")
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(history_list_el)
            .child(list_thumb_overlay(self.history_list.clone(), p));

        // Compact local thread switcher bar directly under the header.
        let is_private_bar = self.ephemeral_private || self.attach.pane_private;
        let current_thread_label = if is_private_bar {
            "Private tab — not saved".to_string()
        } else if let Some(tid) = self.active_thread_id.as_deref() {
            self.threads
                .iter()
                .find(|t| t.id == tid)
                .map(|t| display_text(&t.title, 36))
                .unwrap_or_else(|| "Saved chat".to_string())
        } else {
            "New chat".to_string()
        };
        let mut thread_bar = div()
            .flex_none()
            .vbox()
            .gap(px(4.0))
            .px(px(10.0))
            .py(px(6.0))
            .border_b_1()
            .border_color(hsla(p.border))
            .child(
                div()
                    .hbox_center()
                    .justify_between()
                    .gap(px(4.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(if is_private_bar { p.warn } else { p.text_dim }))
                            .child(current_thread_label),
                    )
                    .child(
                        div()
                            .hbox()
                            .gap(px(4.0))
                            .child(
                                Btn::ghost(
                                    "ai-threads-toggle",
                                    format!("Chats ({})", self.threads.len()),
                                    &p,
                                )
                                .on(cx.listener(
                                    |this, _e, _w, cx| {
                                        this.threads_drawer_open = !this.threads_drawer_open;
                                        if this.threads_drawer_open {
                                            this.refresh_threads_async(cx);
                                        }
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(
                                Btn::ghost("ai-thread-new", "New", &p)
                                    .on(cx.listener(|this, _e, _w, cx| this.start_new_thread(cx))),
                            )
                            .when(self.active_thread_id.is_some() && !is_private_bar, |d| {
                                d.child(Btn::ghost("ai-thread-rename", "Rename...", &p).on(
                                    cx.listener(|this, _e, w, cx| {
                                        this.open_rename_thread_dialog(w, cx);
                                    }),
                                ))
                            }),
                    ),
            );
        if self.threads_drawer_open {
            let mut list_box = scroll_container("ai-threads-scroll", &self.threads_scroll, &p)
                .vbox()
                .gap(px(3.0))
                .max_h(px(140.0))
                .pt(px(2.0));
            if self.threads.is_empty() {
                list_box = list_box.child(
                    div()
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(p.text_dim))
                        .child("No saved local chats yet."),
                );
            } else {
                for (ti, t) in self.threads.iter().enumerate() {
                    let is_cur = self.active_thread_id.as_deref() == Some(t.id.as_str());
                    let tid_sw = t.id.clone();
                    let tid_del = t.id.clone();
                    let switch_btn = if is_cur {
                        Btn::primary(
                            gpui::ElementId::Name(format!("ai-thread-sw-{ti}").into()),
                            display_text(&t.title, 34),
                            &p,
                        )
                    } else {
                        Btn::secondary(
                            gpui::ElementId::Name(format!("ai-thread-sw-{ti}").into()),
                            display_text(&t.title, 34),
                            &p,
                        )
                    };
                    list_box = list_box.child(
                        div()
                            .hbox_center()
                            .justify_between()
                            .gap(px(4.0))
                            .child(div().flex_1().min_w_0().child(switch_btn.on(cx.listener(
                                move |this, _e, _w, cx| {
                                    this.switch_thread(tid_sw.clone(), cx);
                                },
                            ))))
                            .child(
                                Btn::ghost(
                                    gpui::ElementId::Name(format!("ai-thread-del-{ti}").into()),
                                    "Delete",
                                    &p,
                                )
                                .on(cx.listener(
                                    move |this, _e, _w, cx| {
                                        this.delete_thread(tid_del.clone(), cx);
                                    },
                                )),
                            ),
                    );
                }
            }
            thread_bar = thread_bar.child(list_box);
        }

        // MCP tools strip inside the panel (bounded height & scrollable so tools never crush chat history).
        let mcp_strip_max_h = if self.manual_tool.is_some() || self.manual_prompt.is_some() {
            px(220.0)
        } else {
            px(96.0)
        };
        let mut mcp_strip = scroll_container("ai-mcp-strip", &self.mcp_scroll, &p)
            .max_h(mcp_strip_max_h)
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
            for (si, srv) in enabled_servers.iter().enumerate() {
                let srv_load = srv.clone();
                let srv_res = srv.clone();
                let srv_prompts = srv.clone();
                let work = self.mcp_busy.of(&srv.id);
                let loading = work.is_some();
                let srv_row = div()
                    .vbox()
                    .gap(px(4.0))
                    .child(
                        div()
                            .min_w_0()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.text))
                            .truncate()
                            .child(display_text(&srv.name, 40)),
                    )
                    .child(
                        div()
                            .hbox()
                            .flex_wrap()
                            .gap(px(4.0))
                            .child(with_e2e_probe(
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
                                Some(&self.mcp_scroll),
                                || format!("ai-load-tools-{}", srv.id),
                            ))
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
                            )
                            .child(
                                Btn::secondary(
                                    gpui::ElementId::Name(format!("ai-mcp-prompts-{si}").into()),
                                    match work {
                                        Some(McpWork::ListingPrompts) => "Loading...",
                                        Some(McpWork::GettingPrompt) => "Fetching...",
                                        _ => "Prompts",
                                    },
                                    &p,
                                )
                                .enabled(!loading)
                                .on(cx.listener(
                                    move |this, _e, _w, cx| {
                                        this.load_mcp_prompts(srv_prompts.clone(), cx);
                                    },
                                )),
                            ),
                    );
                mcp_strip = mcp_strip.child(srv_row);
                if let Some(loaded) = self.mcp_tools.get(&srv.id).filter(|l| l.is_current(srv)) {
                    let mut tools_wrap = div().hbox().flex_wrap().gap(px(4.0));
                    for (ti, tool) in loaded.tools.iter().enumerate() {
                        let srv_select = srv.clone();
                        let tool_select = tool.clone();
                        let is_disabled = srv.is_tool_disabled(&tool.name);
                        let selected = self
                            .manual_tool
                            .as_ref()
                            .is_some_and(|r| r.server_id == srv.id && r.tool_name == tool.name);
                        let label = if is_disabled {
                            format!("{} (off)", display_text(&tool.name, 26))
                        } else {
                            display_text(&tool.name, 32)
                        };
                        let chip = if is_disabled {
                            Btn::ghost(
                                gpui::ElementId::Name(format!("ai-mcp-tool-{si}-{ti}").into()),
                                label,
                                &p,
                            )
                        } else if selected {
                            Btn::primary(
                                gpui::ElementId::Name(format!("ai-mcp-tool-{si}-{ti}").into()),
                                label,
                                &p,
                            )
                        } else {
                            Btn::secondary(
                                gpui::ElementId::Name(format!("ai-mcp-tool-{si}-{ti}").into()),
                                label,
                                &p,
                            )
                        };
                        let srv_id_tog = srv.id.clone();
                        let tname_tog = tool.name.clone();
                        tools_wrap = tools_wrap.child(
                            div()
                                .hbox_center()
                                .gap(px(2.0))
                                .child(with_e2e_probe(
                                    chip.enabled(!loading && !is_disabled).on(cx.listener(
                                        move |this, _e, _w, cx| {
                                            this.select_manual_mcp_tool(
                                                &srv_select,
                                                &tool_select,
                                                cx,
                                            );
                                        },
                                    )),
                                    Some(&self.mcp_scroll),
                                    || format!("ai-tool-chip-{}", tool.name),
                                ))
                                .child(
                                    Btn::ghost(
                                        gpui::ElementId::Name(
                                            format!("ai-mcp-tool-tog-{si}-{ti}").into(),
                                        ),
                                        if is_disabled { "On" } else { "Off" },
                                        &p,
                                    )
                                    .on(cx.listener(
                                        move |this, _e, _w, cx| {
                                            this.toggle_external_mcp_tool_disabled(
                                                srv_id_tog.clone(),
                                                tname_tog.clone(),
                                                cx,
                                            );
                                        },
                                    )),
                                ),
                        );
                    }
                    mcp_strip = mcp_strip.child(tools_wrap);
                }
                if let Some(loaded) = self
                    .mcp_prompts
                    .get(&srv.id)
                    .filter(|l| l.is_current(srv) && !l.prompts.is_empty())
                {
                    let mut prompts_wrap = div().hbox().flex_wrap().gap(px(4.0));
                    for (pi, prompt_info) in loaded.prompts.iter().enumerate() {
                        let srv_p = srv.clone();
                        let p_info = prompt_info.clone();
                        let selected = self.manual_prompt.as_ref().is_some_and(|r| {
                            r.server_id == srv.id && r.prompt_name == prompt_info.name
                        });
                        let pbtn = if selected {
                            Btn::primary(
                                gpui::ElementId::Name(format!("ai-mcp-prompt-{si}-{pi}").into()),
                                format!("/{}", display_text(&prompt_info.name, 28)),
                                &p,
                            )
                        } else {
                            Btn::secondary(
                                gpui::ElementId::Name(format!("ai-mcp-prompt-{si}-{pi}").into()),
                                format!("/{}", display_text(&prompt_info.name, 28)),
                                &p,
                            )
                        };
                        prompts_wrap = prompts_wrap.child(pbtn.enabled(!loading).on(cx.listener(
                            move |this, _e, _w, cx| {
                                this.select_manual_mcp_prompt(&srv_p, &p_info, cx);
                            },
                        )));
                    }
                    mcp_strip = mcp_strip.child(prompts_wrap);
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

            // Schema-driven manual MCP tool argument runner for the selected tool.
            if let Some(runner) = &self.manual_tool
                && let Some(srv) = enabled_servers.iter().find(|s| {
                    s.id == runner.server_id && s.execution_fingerprint() == runner.exec_key
                })
                && let Some(tool) = self
                    .mcp_tools
                    .get(&srv.id)
                    .and_then(|l| l.tools.iter().find(|t| t.name == runner.tool_name))
            {
                let srv_run = srv.clone();
                let tool_run = tool.clone();
                let busy = self.mcp_busy.is_busy(&srv.id);
                let form_supported = matches!(runner.spec, ToolArgFormSpec::Supported { .. });

                let mut runner_card = div()
                    .vbox()
                    .gap(px(5.0))
                    .p(px(6.0))
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(hsla(p.accent))
                    .bg(hsla(p.panel))
                    .child(
                        div()
                            .hbox_center()
                            .justify_between()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(T_CAPTION))
                                    .text_color(hsla(p.text))
                                    .truncate()
                                    .child(format!(
                                        "{} / {}",
                                        display_text(&srv.name, 24),
                                        display_text(&tool.name, 32)
                                    )),
                            )
                            .child(
                                div()
                                    .hbox()
                                    .gap(px(4.0))
                                    .child({
                                        let btn = if runner.mode == ToolArgsMode::Form {
                                            Btn::primary("ai-mcp-mode-form", "Form", &p)
                                        } else {
                                            Btn::secondary("ai-mcp-mode-form", "Form", &p)
                                        };
                                        btn.enabled(form_supported).on(cx.listener(
                                            |this, _e, _w, cx| {
                                                this.switch_manual_tool_mode(
                                                    ToolArgsMode::Form,
                                                    cx,
                                                );
                                            },
                                        ))
                                    })
                                    .child({
                                        let btn = if runner.mode == ToolArgsMode::RawJson {
                                            Btn::primary("ai-mcp-mode-json", "Raw JSON", &p)
                                        } else {
                                            Btn::secondary("ai-mcp-mode-json", "Raw JSON", &p)
                                        };
                                        btn.on(cx.listener(|this, _e, _w, cx| {
                                            this.switch_manual_tool_mode(ToolArgsMode::RawJson, cx);
                                        }))
                                    }),
                            ),
                    );

                if !tool.description.trim().is_empty() {
                    runner_card = runner_card.child(
                        div()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.text_dim))
                            .child(display_text(&tool.description, 160)),
                    );
                }

                match (&runner.spec, runner.mode) {
                    (ToolArgFormSpec::Supported { fields }, ToolArgsMode::Form) => {
                        if fields.is_empty() {
                            runner_card = runner_card.child(
                                div()
                                    .text_size(px(T_CAPTION))
                                    .text_color(hsla(p.text_dim))
                                    .child("No arguments required."),
                            );
                        }
                        for (fi, field) in fields.iter().enumerate() {
                            let label = if field.required {
                                format!("{} *", display_text(&field.name, 48))
                            } else {
                                display_text(&field.name, 48)
                            };
                            let mut field_box = div().vbox().gap(px(2.0));
                            match &field.kind {
                                ToolArgFieldKind::String
                                | ToolArgFieldKind::Integer
                                | ToolArgFieldKind::Number => {
                                    field_box = field_box.child(
                                        div()
                                            .text_size(px(T_CAPTION))
                                            .text_color(hsla(p.text_dim))
                                            .child(label),
                                    );
                                    if let Some(ent) = runner.text_fields.get(&field.name) {
                                        field_box = field_box.child(with_e2e_field_probe(
                                            ent.clone(),
                                            Some(&self.mcp_scroll),
                                            || format!("ai-form-field-{}", field.name),
                                        ));
                                    }
                                }
                                ToolArgFieldKind::Boolean => {
                                    let cur =
                                        runner.bool_values.get(&field.name).copied().flatten();
                                    let fname = field.name.clone();
                                    let state_suffix = match cur {
                                        Some(true) => " (true)",
                                        Some(false) => " (false)",
                                        None => " (unset)",
                                    };
                                    field_box = field_box.child(checkbox(
                                        gpui::ElementId::Name(format!("ai-mcp-bool-{fi}").into()),
                                        format!("{label}{state_suffix}"),
                                        cur == Some(true),
                                        true,
                                        &p,
                                        cx.listener(move |this, _e, _w, cx| {
                                            this.toggle_manual_bool_field(&fname, cx);
                                        }),
                                    ));
                                }
                                ToolArgFieldKind::Enum(options) => {
                                    let cur =
                                        runner.enum_values.get(&field.name).cloned().flatten();
                                    field_box = field_box.child(
                                        div()
                                            .text_size(px(T_CAPTION))
                                            .text_color(hsla(p.text_dim))
                                            .child(label),
                                    );
                                    let mut opts_row = div().hbox().flex_wrap().gap(px(4.0));
                                    for (oi, opt) in options.iter().enumerate() {
                                        let is_sel = cur.as_deref() == Some(opt.as_str());
                                        let fname = field.name.clone();
                                        let opt_val = opt.clone();
                                        let btn = if is_sel {
                                            Btn::primary(
                                                gpui::ElementId::Name(
                                                    format!("ai-mcp-enum-{fi}-{oi}").into(),
                                                ),
                                                display_text(opt, 28),
                                                &p,
                                            )
                                        } else {
                                            Btn::secondary(
                                                gpui::ElementId::Name(
                                                    format!("ai-mcp-enum-{fi}-{oi}").into(),
                                                ),
                                                display_text(opt, 28),
                                                &p,
                                            )
                                        };
                                        opts_row = opts_row.child(btn.on(cx.listener(
                                            move |this, _e, _w, cx| {
                                                this.select_manual_enum_field(&fname, &opt_val, cx);
                                            },
                                        )));
                                    }
                                    field_box = field_box.child(opts_row);
                                }
                            }
                            if let Some(desc) = &field.description {
                                field_box = field_box.child(
                                    div()
                                        .text_size(px(T_CAPTION))
                                        .text_color(hsla(p.text_dim))
                                        .child(desc.clone()),
                                );
                            }
                            if let Some(err) = runner.field_errors.get(&field.name) {
                                field_box = field_box.child(
                                    div()
                                        .text_size(px(T_CAPTION))
                                        .text_color(hsla(p.danger))
                                        .child(err.clone()),
                                );
                            }
                            runner_card = runner_card.child(field_box);
                        }
                    }
                    (spec, ToolArgsMode::RawJson) => {
                        if let ToolArgFormSpec::Unsupported { reason } = spec {
                            runner_card = runner_card.child(
                                div()
                                    .text_size(px(T_CAPTION))
                                    .text_color(hsla(p.text_dim))
                                    .child(display_text(reason, 160)),
                            );
                        }
                        runner_card = runner_card.child(self.mcp_args.clone());
                    }
                    (ToolArgFormSpec::Unsupported { reason }, ToolArgsMode::Form) => {
                        runner_card = runner_card
                            .child(
                                div()
                                    .text_size(px(T_CAPTION))
                                    .text_color(hsla(p.text_dim))
                                    .child(display_text(reason, 160)),
                            )
                            .child(self.mcp_args.clone());
                    }
                }

                if let Some(err) = &runner.mode_error {
                    runner_card = runner_card.child(
                        div()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.danger))
                            .child(display_text(err, 180)),
                    );
                }

                runner_card = runner_card.child(
                    div()
                        .hbox()
                        .justify_end()
                        .gap(px(4.0))
                        .child(
                            Btn::ghost("ai-mcp-runner-close", "Cancel", &p).on(cx.listener(
                                |this, _e, _w, cx| {
                                    this.manual_tool = None;
                                    cx.notify();
                                },
                            )),
                        )
                        .child(with_e2e_probe(
                            Btn::primary("ai-mcp-runner-run", "Run tool...", &p)
                                .enabled(!busy)
                                .on(cx.listener(move |this, _e, _w, cx| {
                                    this.run_manual_mcp_tool(srv_run.clone(), tool_run.clone(), cx);
                                })),
                            Some(&self.mcp_scroll),
                            || "ai-manual-run".into(),
                        )),
                );
                mcp_strip = mcp_strip.child(runner_card);
            }

            // MCP Prompt runner card (`prompts/get` with argument inputs & danger confirmation).
            if let Some(prunner) = &self.manual_prompt
                && let Some(srv) = enabled_servers.iter().find(|s| {
                    s.id == prunner.server_id && s.execution_fingerprint() == prunner.exec_key
                })
            {
                let busy = self.mcp_busy.is_busy(&srv.id);
                let mut pcard = div()
                    .vbox()
                    .gap(px(5.0))
                    .p(px(6.0))
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(hsla(p.accent))
                    .bg(hsla(p.panel))
                    .child(
                        div()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.text))
                            .truncate()
                            .child(format!(
                                "{} / prompt: {}",
                                display_text(&srv.name, 24),
                                display_text(&prunner.prompt_name, 32)
                            )),
                    );
                if let Some(desc) = &prunner.description
                    && !desc.trim().is_empty()
                {
                    pcard = pcard.child(
                        div()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.text_dim))
                            .child(display_text(desc, 160)),
                    );
                }
                if prunner.args.is_empty() {
                    pcard = pcard.child(
                        div()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.text_dim))
                            .child("No arguments required."),
                    );
                } else {
                    for arg in &prunner.args {
                        let label = if arg.required {
                            format!("{} *", display_text(&arg.name, 48))
                        } else {
                            display_text(&arg.name, 48)
                        };
                        let mut fbox = div().vbox().gap(px(2.0)).child(
                            div()
                                .text_size(px(T_CAPTION))
                                .text_color(hsla(p.text_dim))
                                .child(label),
                        );
                        if let Some(ent) = prunner.text_fields.get(&arg.name) {
                            fbox = fbox.child(ent.clone());
                        }
                        if let Some(err) = prunner.field_errors.get(&arg.name) {
                            fbox = fbox.child(
                                div()
                                    .text_size(px(T_CAPTION))
                                    .text_color(hsla(p.danger))
                                    .child(err.clone()),
                            );
                        }
                        pcard = pcard.child(fbox);
                    }
                }
                pcard = pcard.child(
                    div()
                        .hbox()
                        .justify_end()
                        .gap(px(4.0))
                        .child(
                            Btn::ghost("ai-mcp-prompt-close", "Cancel", &p).on(cx.listener(
                                |this, _e, _w, cx| {
                                    this.manual_prompt = None;
                                    cx.notify();
                                },
                            )),
                        )
                        .child(
                            Btn::primary("ai-mcp-prompt-run", "Fetch & Insert...", &p)
                                .enabled(!busy)
                                .on(cx.listener(|this, _e, _w, cx| {
                                    this.submit_manual_mcp_prompt(cx);
                                })),
                        ),
                );
                mcp_strip = mcp_strip.child(pcard);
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
                            .child(output.display_preview.clone()),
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
            .child(with_e2e_probe(
                checkbox(
                    "ai-enable-tools",
                    "Enable tools for chat",
                    self.tools_enabled,
                    true,
                    &p,
                    cx.listener(|this, _e, _w, cx| this.toggle_tools_enabled(cx)),
                ),
                None,
                || "ai-tools-toggle".into(),
            ));

        if self.tools_enabled {
            let offered_count =
                ToolRegistry::build(self.attach.pane_private, &enabled_servers, &self.mcp_tools)
                    .len();
            let note = if self.attach.pane_private {
                format!(
                    "Tools on ({offered_count} available; pane tools disabled in Private tabs; approval required)"
                )
            } else {
                format!("Tools on ({offered_count} available; approval required per call)")
            };
            composer = composer.child(
                div()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child(note),
            );
        }

        composer = composer.child(with_e2e_field_probe(self.prompt.clone(), None, || {
            "ai-prompt".into()
        }));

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
                                cx.listener(move |this, _e, _w, cx| this.discard_unsent(ui, cx)),
                            )),
                    ),
            );
        }

        if let Some(note) = &self.tool_notice {
            composer = composer.child(
                div()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child(crate::ui::display::message_text(note)),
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
        let awaiting_tool = self.pending_tools.is_some();
        let busy = sending || awaiting_tool;
        let mut actions_row = div().hbox().justify_end().gap(px(6.0));
        if busy {
            actions_row = actions_row.child(
                Btn::secondary("ai-cancel", "Cancel", &p)
                    .on(cx.listener(|this, _e, _w, cx| this.cancel_in_flight(cx))),
            );
        }
        let send_label = if awaiting_tool {
            "Waiting..."
        } else if sending {
            "Sending..."
        } else {
            "Send"
        };
        actions_row = actions_row.child(with_e2e_probe(
            Btn::primary("ai-send", send_label, &p)
                .enabled(!busy)
                .on(cx.listener(|this, _e, _w, cx| this.request_send(cx))),
            None,
            || "ai-send".into(),
        ));
        composer = composer.child(actions_row);

        let root = div()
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
            .child(thread_bar)
            .child(history)
            .child(mcp_strip)
            .child(composer);
        #[cfg(feature = "test-hooks")]
        let root = root
            .relative()
            .child(e2e_hooks::viewport_probe(
                "ai-history",
                e2e_hooks::ProbeViewport::List(self.history_list.clone()),
            ))
            .child(e2e_hooks::viewport_probe(
                "ai-mcp-strip",
                e2e_hooks::ProbeViewport::Scroll(self.mcp_scroll.clone()),
            ));
        root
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
            transport: McpTransportKind::Stdio,
            command: cmd.into(),
            args: args.iter().map(|a| a.to_string()).collect(),
            cwd: None,
            env: std::collections::BTreeMap::new(),
            enabled: true,
            confirmed: true,
            disabled_tools: std::collections::BTreeSet::new(),
        }
    }

    #[test]
    fn schema_form_parser_handles_supported_types_and_complex_fallbacks() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "host": { "type": "string", "description": "Target host" },
                "port": { "type": "integer" },
                "ratio": { "type": "number" },
                "dry_run": { "type": "boolean" },
                "mode": { "type": "string", "enum": ["fast", "safe"] }
            },
            "required": ["host", "dry_run"]
        });
        let ToolArgFormSpec::Supported { fields } = parse_tool_arg_form_spec(&schema) else {
            panic!("expected supported schema");
        };
        assert_eq!(fields.len(), 5);
        let by_name: HashMap<&str, &ToolArgFieldSpec> =
            fields.iter().map(|f| (f.name.as_str(), f)).collect();
        assert_eq!(by_name["host"].kind, ToolArgFieldKind::String);
        assert!(by_name["host"].required);
        assert_eq!(by_name["host"].description.as_deref(), Some("Target host"));
        assert_eq!(by_name["port"].kind, ToolArgFieldKind::Integer);
        assert!(!by_name["port"].required);
        assert_eq!(by_name["ratio"].kind, ToolArgFieldKind::Number);
        assert_eq!(by_name["dry_run"].kind, ToolArgFieldKind::Boolean);
        assert!(by_name["dry_run"].required);
        assert_eq!(
            by_name["mode"].kind,
            ToolArgFieldKind::Enum(vec!["fast".into(), "safe".into()])
        );

        // Complex schemas fall back to Raw JSON.
        assert!(matches!(
            parse_tool_arg_form_spec(&serde_json::json!({
                "type": "object",
                "properties": { "nested": { "type": "object" } }
            })),
            ToolArgFormSpec::Unsupported { .. }
        ));
        assert!(matches!(
            parse_tool_arg_form_spec(&serde_json::json!({
                "type": "object",
                "properties": { "items": { "type": "array" } }
            })),
            ToolArgFormSpec::Unsupported { .. }
        ));
        assert!(matches!(
            parse_tool_arg_form_spec(&serde_json::json!({
                "anyOf": [{ "type": "object" }]
            })),
            ToolArgFormSpec::Unsupported { .. }
        ));
        let mut too_many = serde_json::Map::new();
        for i in 0..=MAX_FORM_FIELDS {
            too_many.insert(format!("f{i}"), serde_json::json!({ "type": "string" }));
        }
        assert!(matches!(
            parse_tool_arg_form_spec(&serde_json::json!({
                "type": "object",
                "properties": too_many
            })),
            ToolArgFormSpec::Unsupported { .. }
        ));
    }

    #[test]
    fn schema_form_validation_and_raw_json_roundtrip() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "host": { "type": "string" },
                "port": { "type": "integer" },
                "timeout": { "type": "number" },
                "tls": { "type": "boolean" },
                "mode": { "type": "string", "enum": ["fast", "safe"] }
            },
            "required": ["host"]
        });
        let ToolArgFormSpec::Supported { fields } = parse_tool_arg_form_spec(&schema) else {
            panic!("supported");
        };

        // Missing required field fails with inline error; optional blank fields are omitted.
        let mut vals = default_form_values(&fields);
        let errs = build_args_from_form(&fields, &vals).unwrap_err();
        assert!(errs.contains_key("host"));
        assert!(!errs.contains_key("port"));

        // Invalid integer & non-finite number fail cleanly.
        vals.insert("host".into(), ToolArgValue::Text("db.example".into()));
        vals.insert("port".into(), ToolArgValue::Text("not-an-int".into()));
        vals.insert("timeout".into(), ToolArgValue::Text("NaN".into()));
        let errs = build_args_from_form(&fields, &vals).unwrap_err();
        assert!(errs.contains_key("port"));
        assert!(errs.contains_key("timeout"));

        // Valid values build exact JSON and round-trip cleanly through Raw JSON.
        vals.insert("port".into(), ToolArgValue::Text("5432".into()));
        vals.insert("timeout".into(), ToolArgValue::Text("2.5".into()));
        vals.insert("tls".into(), ToolArgValue::Bool(Some(true)));
        vals.insert("mode".into(), ToolArgValue::Enum(Some("safe".into())));
        let built = build_args_from_form(&fields, &vals).expect("valid form");
        assert_eq!(
            built,
            serde_json::json!({
                "host": "db.example",
                "port": 5432,
                "timeout": 2.5,
                "tls": true,
                "mode": "safe"
            })
        );

        let pretty = export_form_to_raw_json(&fields, &vals).expect("export");
        let reparsed = parse_raw_json_into_form(&pretty, &fields).expect("reparse");
        let rebuilt = build_args_from_form(&fields, &reparsed).expect("rebuild");
        assert_eq!(rebuilt, built);

        // Unknown keys or wrong types in Raw JSON refuse switching back to Form without data loss.
        assert!(parse_raw_json_into_form(r#"{"unknown": 1}"#, &fields).is_err());
        assert!(parse_raw_json_into_form(r#"{"port": "abc"}"#, &fields).is_err());
        assert!(parse_raw_json_into_form(r#"{"mode": "invalid"}"#, &fields).is_err());
        assert!(parse_raw_json_into_form(r#"not json"#, &fields).is_err());
    }

    #[test]
    fn schema_form_rejects_undeclared_required_keys_and_matches_required_bool_roundtrip() {
        // Required key absent from `properties` must fall back to Raw JSON.
        assert!(matches!(
            parse_tool_arg_form_spec(&serde_json::json!({
                "type": "object",
                "properties": { "host": { "type": "string" } },
                "required": ["host", "undeclared_secret"]
            })),
            ToolArgFormSpec::Unsupported { .. }
        ));
        assert!(matches!(
            parse_tool_arg_form_spec(&serde_json::json!({
                "type": "object",
                "required": ["missing_prop"]
            })),
            ToolArgFormSpec::Unsupported { .. }
        ));

        // Required boolean: fresh defaults and parsing `{}` into Form must agree (both unset),
        // require an explicit choice before submit, and round-trip cleanly once set.
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "confirm": { "type": "boolean" }
            },
            "required": ["confirm"]
        });
        let ToolArgFormSpec::Supported { fields } = parse_tool_arg_form_spec(&schema) else {
            panic!("expected supported schema");
        };
        let defaults = default_form_values(&fields);
        let from_empty_json = parse_raw_json_into_form("{}", &fields).expect("parse {}");
        assert_eq!(defaults, from_empty_json);
        assert_eq!(defaults.get("confirm"), Some(&ToolArgValue::Bool(None)));
        assert!(build_args_from_form(&fields, &defaults).is_err());
        assert_eq!(export_form_to_raw_json(&fields, &defaults).unwrap(), "{}");

        // Once explicitly set to false, export -> reparse -> build preserves `false`.
        let mut set_false = defaults;
        set_false.insert("confirm".into(), ToolArgValue::Bool(Some(false)));
        let exported = export_form_to_raw_json(&fields, &set_false).expect("export");
        let reparsed = parse_raw_json_into_form(&exported, &fields).expect("reparse");
        assert_eq!(
            reparsed.get("confirm"),
            Some(&ToolArgValue::Bool(Some(false)))
        );
        assert_eq!(
            build_args_from_form(&fields, &reparsed).expect("build"),
            serde_json::json!({ "confirm": false })
        );
    }

    #[test]
    fn manual_tool_sync_action_clears_or_rebuilds_on_refresh() {
        let schema_v1 = serde_json::json!({
            "type": "object",
            "properties": { "q": { "type": "string" } },
            "required": ["q"]
        });
        let schema_v2 = serde_json::json!({
            "type": "object",
            "properties": {
                "q": { "type": "string" },
                "limit": { "type": "integer" }
            },
            "required": ["q"]
        });
        let tool_v1 = McpToolInfo {
            name: "search".into(),
            description: String::new(),
            input_schema: schema_v1.clone(),
        };
        let tool_v2 = McpToolInfo {
            name: "search".into(),
            description: String::new(),
            input_schema: schema_v2,
        };
        let other_tool = McpToolInfo {
            name: "other".into(),
            description: String::new(),
            input_schema: serde_json::json!({ "type": "object", "properties": {} }),
        };

        // Different server refreshed -> keep.
        assert_eq!(
            manual_tool_sync_action("s1", "search", &schema_v1, "s2", false, None),
            ManualToolSyncAction::Keep
        );
        // Same server no longer valid -> clear.
        assert_eq!(
            manual_tool_sync_action("s1", "search", &schema_v1, "s1", false, None),
            ManualToolSyncAction::Clear
        );
        // Tool disappeared from refreshed list -> clear.
        assert_eq!(
            manual_tool_sync_action("s1", "search", &schema_v1, "s1", true, Some(&[other_tool])),
            ManualToolSyncAction::Clear
        );
        // Tool still present with identical schema -> keep.
        assert_eq!(
            manual_tool_sync_action("s1", "search", &schema_v1, "s1", true, Some(&[tool_v1])),
            ManualToolSyncAction::Keep
        );
        // Tool still present with changed schema -> rebuild.
        assert_eq!(
            manual_tool_sync_action("s1", "search", &schema_v1, "s1", true, Some(&[tool_v2])),
            ManualToolSyncAction::Rebuild
        );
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

        let out = McpOutput::new("t".into(), false, true, "Local / ping".into());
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
        let out = McpOutput::new(
            "\x1b[32mline1\x1b[0m\nline2\u{202E}".into(),
            false,
            false,
            "Local / status".into(),
        );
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
        let huge = McpOutput::new(
            "z".repeat(MAX_CONTEXT_BYTES + 2048),
            false,
            false,
            "Local / big".into(),
        );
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

    fn is_valid_wire_tool_name(name: &str) -> bool {
        !name.is_empty()
            && name.len() <= MAX_WIRE_TOOL_NAME_LEN
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    }

    #[test]
    fn tool_registry_namespacing_caps_collisions_and_private_tab_filtering() {
        let mut s_ok = mcp_server("srv-ok", &["--mcp"]);
        s_ok.id = "s-ok".into();
        s_ok.name = "Ops Server".into();

        let mut s_stale = mcp_server("srv-stale-v2", &["--mcp"]);
        s_stale.id = "s-stale".into();
        s_stale.name = "Stale".into();

        let mut s_disabled = mcp_server("srv-off", &["--mcp"]);
        s_disabled.id = "s-off".into();
        s_disabled.enabled = false;

        let mut s_unconfirmed = mcp_server("srv-unconf", &["--mcp"]);
        s_unconfirmed.id = "s-unconf".into();
        s_unconfirmed.confirmed = false;

        let mut loaded = HashMap::new();
        // Deliberately include long names, invalid chars, collisions, and > MAX_AI_TOOLS entries.
        let mut many_tools = vec![
            McpToolInfo {
                name: "weird/name with spaces! & emojis 🚀".into(),
                description: "d1".into(),
                input_schema: serde_json::json!({}),
            },
            McpToolInfo {
                name: "weird/name with spaces? & emojis 🔥".into(),
                description: "d2".into(),
                input_schema: serde_json::json!({}),
            },
            McpToolInfo {
                name: "a".repeat(120),
                description: "long 1".into(),
                input_schema: serde_json::json!({}),
            },
            McpToolInfo {
                name: "a".repeat(120),
                description: "long 2".into(),
                input_schema: serde_json::json!({}),
            },
        ];
        for i in 0..MAX_AI_TOOLS {
            many_tools.push(McpToolInfo {
                name: format!("extra_{i}"),
                description: String::new(),
                input_schema: serde_json::json!({}),
            });
        }
        loaded.insert(
            s_ok.id.clone(),
            LoadedTools {
                exec_key: s_ok.execution_fingerprint(),
                tools: many_tools,
            },
        );
        // Stale exec_key (different command) must be omitted.
        loaded.insert(
            s_stale.id.clone(),
            LoadedTools {
                exec_key: mcp_server("srv-stale-v1", &["--mcp"]).execution_fingerprint(),
                tools: vec![McpToolInfo {
                    name: "stale_tool".into(),
                    description: String::new(),
                    input_schema: serde_json::json!({}),
                }],
            },
        );
        // Disabled / unconfirmed servers must be omitted even if cached.
        loaded.insert(
            s_disabled.id.clone(),
            LoadedTools {
                exec_key: s_disabled.execution_fingerprint(),
                tools: vec![McpToolInfo {
                    name: "off_tool".into(),
                    description: String::new(),
                    input_schema: serde_json::json!({}),
                }],
            },
        );
        loaded.insert(
            s_unconfirmed.id.clone(),
            LoadedTools {
                exec_key: s_unconfirmed.execution_fingerprint(),
                tools: vec![McpToolInfo {
                    name: "unconf_tool".into(),
                    description: String::new(),
                    input_schema: serde_json::json!({}),
                }],
            },
        );

        let servers = vec![s_ok.clone(), s_stale, s_disabled, s_unconfirmed];

        // Normal (non-Private) tab: includes all 5 built-ins + eligible external MCP tools capped at 64.
        let reg = ToolRegistry::build(false, &servers, &loaded);
        assert_eq!(reg.len(), MAX_AI_TOOLS);
        for name in [
            "nekoterm__list_bookmarks",
            "nekoterm__search_bookmarks",
            "nekoterm__list_panes",
            "nekoterm__read_pane_output",
            "nekoterm__read_last_command",
        ] {
            assert!(reg.lookup(name).is_some(), "missing built-in {name}");
        }
        let mut seen = HashSet::new();
        for def in reg.defs() {
            assert!(
                is_valid_wire_tool_name(&def.name),
                "invalid wire tool name: {:?}",
                def.name
            );
            assert!(seen.insert(def.name.clone()), "duplicate wire name");
            assert!(!def.name.contains("stale_tool"));
            assert!(!def.name.contains("off_tool"));
            assert!(!def.name.contains("unconf_tool"));
        }

        // Private tab: built-in pane tools are strictly omitted; bookmark tools remain.
        let priv_reg = ToolRegistry::build(true, &[], &HashMap::new());
        assert_eq!(priv_reg.len(), 2);
        assert!(priv_reg.lookup("nekoterm__list_bookmarks").is_some());
        assert!(priv_reg.lookup("nekoterm__search_bookmarks").is_some());
        assert!(priv_reg.lookup("nekoterm__list_panes").is_none());
        assert!(priv_reg.lookup("nekoterm__read_pane_output").is_none());
        assert!(priv_reg.lookup("nekoterm__read_last_command").is_none());
    }

    #[test]
    fn build_wire_ai_messages_filters_providers_and_drops_orphans_or_incomplete_batches() {
        let old = fp(AiProvider::OpenAiCompat, "https://old.example/v1", "m1");
        let cur = fp(AiProvider::Anthropic, "https://api.anthropic.com", "claude");

        let history = vec![
            // Old provider turns (including tool calls and results) must never leak to `cur`.
            UiChatMessage::user("old q".into(), false, false, old.clone()),
            UiChatMessage::assistant_tool_calls(
                "old call".into(),
                vec![AiToolCall {
                    id: "old_1".into(),
                    name: "nekoterm__list_panes".into(),
                    arguments: serde_json::json!({}),
                }],
                old.clone(),
            ),
            UiChatMessage::tool_result(
                AiToolResult {
                    tool_call_id: "old_1".into(),
                    name: "nekoterm__list_panes".into(),
                    content: "old pane data".into(),
                    is_error: false,
                },
                BUILTIN_SOURCE_LABEL.into(),
                "list_panes".into(),
                false,
                old,
            ),
            // Stray orphaned tool result for `cur` must be dropped.
            UiChatMessage::tool_result(
                AiToolResult {
                    tool_call_id: "orphan_0".into(),
                    name: "nekoterm__list_panes".into(),
                    content: "orphan".into(),
                    is_error: false,
                },
                BUILTIN_SOURCE_LABEL.into(),
                "list_panes".into(),
                false,
                cur.clone(),
            ),
            // Valid user -> complete 2-call batch -> assistant answer.
            UiChatMessage::user("check panes".into(), false, false, cur.clone()),
            UiChatMessage::assistant_tool_calls(
                "".into(),
                vec![
                    AiToolCall {
                        id: "c1".into(),
                        name: "nekoterm__list_panes".into(),
                        arguments: serde_json::json!({}),
                    },
                    AiToolCall {
                        id: "c2".into(),
                        name: "nekoterm__list_bookmarks".into(),
                        arguments: serde_json::json!({}),
                    },
                ],
                cur.clone(),
            ),
            UiChatMessage::tool_result(
                AiToolResult {
                    tool_call_id: "c1".into(),
                    name: "nekoterm__list_panes".into(),
                    content: "{\"panes\":[]}".into(),
                    is_error: false,
                },
                BUILTIN_SOURCE_LABEL.into(),
                "list_panes".into(),
                false,
                cur.clone(),
            ),
            UiChatMessage::tool_result(
                AiToolResult {
                    tool_call_id: "c2".into(),
                    name: "nekoterm__list_bookmarks".into(),
                    content: "Tool call declined by user".into(),
                    is_error: true,
                },
                BUILTIN_SOURCE_LABEL.into(),
                "list_bookmarks".into(),
                true,
                cur.clone(),
            ),
            UiChatMessage::assistant("No panes open.".into(), Vec::new(), cur.clone()),
            // Cancelled/incomplete batch (requested c3 and c4, only c3 present): must downgrade.
            UiChatMessage::user("second question".into(), false, false, cur.clone()),
            UiChatMessage::assistant_tool_calls(
                "Trying two tools".into(),
                vec![
                    AiToolCall {
                        id: "c3".into(),
                        name: "nekoterm__list_panes".into(),
                        arguments: serde_json::json!({}),
                    },
                    AiToolCall {
                        id: "c4".into(),
                        name: "nekoterm__list_bookmarks".into(),
                        arguments: serde_json::json!({}),
                    },
                ],
                cur.clone(),
            ),
            UiChatMessage::tool_result(
                AiToolResult {
                    tool_call_id: "c3".into(),
                    name: "nekoterm__list_panes".into(),
                    content: "partial".into(),
                    is_error: false,
                },
                BUILTIN_SOURCE_LABEL.into(),
                "list_panes".into(),
                false,
                cur.clone(),
            ),
        ];

        let wire = build_wire_ai_messages(&history, &cur, Some(("next", None)));
        let dump = format!("{wire:?}");
        assert!(!dump.contains("old q") && !dump.contains("old pane data"));
        assert!(!dump.contains("orphan_0"));
        assert!(!dump.contains("partial") && !dump.contains("c3") && !dump.contains("c4"));
        assert!(dump.contains("c1") && dump.contains("c2"));
        assert!(dump.contains("Trying two tools"));

        // Plain non-tool wire builder skips tool turns and empty-text tool-call turns cleanly.
        let plain = build_wire_messages(&history, &cur, "plain next", None);
        let plain_dump = format!("{plain:?}");
        assert!(!plain_dump.contains("old pane data"));
        assert!(!plain_dump.contains("{\"panes\":[]}"));
        assert!(plain_dump.contains("No panes open."));
    }

    #[test]
    fn builtin_tool_arg_parsers_validate_strictly() {
        assert_eq!(
            parse_search_bookmarks_query(&serde_json::json!({"query": "prod"})).unwrap(),
            "prod"
        );
        assert!(parse_search_bookmarks_query(&serde_json::json!({})).is_err());
        assert!(parse_search_bookmarks_query(&serde_json::json!({"query": 42})).is_err());
        assert!(
            parse_search_bookmarks_query(&serde_json::json!({"query": "a".repeat(513)})).is_err()
        );

        assert_eq!(
            parse_required_pane_id_arg(&serde_json::json!({"pane_id": 7})).unwrap(),
            7
        );
        assert!(parse_required_pane_id_arg(&serde_json::json!({})).is_err());
        assert!(parse_required_pane_id_arg(&serde_json::json!({"pane_id": 0})).is_err());
        assert!(parse_required_pane_id_arg(&serde_json::json!({"pane_id": "7"})).is_err());

        assert_eq!(
            parse_optional_positive_usize_arg(&serde_json::json!({"max_lines": 50}), "max_lines")
                .unwrap(),
            Some(50)
        );
        assert!(
            parse_optional_positive_usize_arg(&serde_json::json!({"max_lines": 0}), "max_lines")
                .is_err()
        );
        assert!(
            parse_optional_positive_usize_arg(&serde_json::json!({"max_lines": "x"}), "max_lines")
                .is_err()
        );
        assert!(!parse_optional_bool_arg(&serde_json::json!({}), "raw_ansi").unwrap());
        assert!(
            parse_optional_bool_arg(&serde_json::json!({"raw_ansi": "yes"}), "raw_ansi").is_err()
        );
    }

    #[test]
    fn in_process_bookmark_scrubbing_omits_secrets_and_private_keys() {
        let store = nekoterm_store::Store::open_in_memory().expect("in-memory store");
        let mut bm = nekoterm_store::Bookmark::ssh("Prod App", "app.internal", "deploy");
        bm.tags = vec!["prod".into(), "web".into()];
        if let nekoterm_store::Session::Ssh(ref mut ssh) = bm.session {
            ssh.port = 2222;
            ssh.key_path = Some("/secret/path/id_ed25519_private".into());
            ssh.startup_input = Some("echo super-secret-startup".into());
        } else {
            panic!("expected ssh bookmark");
        }
        let saved = store.create_bookmark(bm).expect("save bookmark");

        let listed = crate::mcp_server::list_bookmarks_scrubbed(&store).expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, saved.id);
        assert_eq!(listed[0].host, "app.internal");
        assert_eq!(listed[0].port, Some(2222));
        let json_text = serde_json::to_string_pretty(&listed).unwrap();
        assert!(!json_text.contains("id_ed25519_private"));
        assert!(!json_text.contains("super-secret-startup"));

        let found = crate::mcp_server::search_bookmarks_scrubbed(&store, "web").expect("search");
        assert_eq!(found.len(), 1);
        let empty =
            crate::mcp_server::search_bookmarks_scrubbed(&store, "nonexistent").expect("search");
        assert!(empty.is_empty());
    }

    #[test]
    fn trim_chat_history_preserves_large_single_tool_turn_and_drops_whole_older_turns() {
        let f = fp(AiProvider::OpenAiCompat, "https://e.example", "m");

        // (a) Single user turn with > MAX_CHAT_HISTORY tool-call/result messages + final reply
        // must remain completely intact (never wiped).
        let mut single_turn = vec![UiChatMessage::user(
            "investigate".into(),
            false,
            false,
            f.clone(),
        )];
        for round in 0..6 {
            let mut calls = Vec::new();
            for j in 0..7 {
                calls.push(AiToolCall {
                    id: format!("r{round}_c{j}"),
                    name: "nekoterm__list_panes".into(),
                    arguments: serde_json::json!({}),
                });
            }
            single_turn.push(UiChatMessage::assistant_tool_calls(
                String::new(),
                calls.clone(),
                f.clone(),
            ));
            for tc in calls {
                single_turn.push(UiChatMessage::tool_result(
                    AiToolResult {
                        tool_call_id: tc.id,
                        name: tc.name,
                        content: "{}".into(),
                        is_error: false,
                    },
                    BUILTIN_SOURCE_LABEL.into(),
                    "list_panes".into(),
                    false,
                    f.clone(),
                ));
            }
        }
        single_turn.push(UiChatMessage::assistant(
            "Final root cause found.".into(),
            Vec::new(),
            f.clone(),
        ));
        let expected_len = single_turn.len();
        assert!(expected_len > MAX_CHAT_HISTORY);
        trim_chat_history(&mut single_turn, MAX_CHAT_HISTORY);
        assert_eq!(single_turn.len(), expected_len);
        assert_eq!(single_turn.first().map(|m| m.role), Some("user"));
        assert_eq!(
            single_turn.last().map(|m| m.text.as_str()),
            Some("Final root cause found.")
        );

        // (b) Multiple user turns exceeding `max`: drops oldest whole user turn(s) at the "user"
        // boundary without splitting an assistant(tool_calls) + tool_result group.
        let mut multi = vec![
            UiChatMessage::user("turn-1".into(), false, false, f.clone()),
            UiChatMessage::assistant_tool_calls(
                String::new(),
                vec![AiToolCall {
                    id: "t1_c1".into(),
                    name: "nekoterm__list_panes".into(),
                    arguments: serde_json::json!({}),
                }],
                f.clone(),
            ),
            UiChatMessage::tool_result(
                AiToolResult {
                    tool_call_id: "t1_c1".into(),
                    name: "nekoterm__list_panes".into(),
                    content: "old".into(),
                    is_error: false,
                },
                BUILTIN_SOURCE_LABEL.into(),
                "list_panes".into(),
                false,
                f.clone(),
            ),
            UiChatMessage::assistant("turn-1 answer".into(), Vec::new(), f.clone()),
            UiChatMessage::user("turn-2".into(), false, false, f.clone()),
            UiChatMessage::assistant_tool_calls(
                String::new(),
                vec![AiToolCall {
                    id: "t2_c1".into(),
                    name: "nekoterm__list_panes".into(),
                    arguments: serde_json::json!({}),
                }],
                f.clone(),
            ),
            UiChatMessage::tool_result(
                AiToolResult {
                    tool_call_id: "t2_c1".into(),
                    name: "nekoterm__list_panes".into(),
                    content: "new".into(),
                    is_error: false,
                },
                BUILTIN_SOURCE_LABEL.into(),
                "list_panes".into(),
                false,
                f.clone(),
            ),
            UiChatMessage::assistant("turn-2 answer".into(), Vec::new(), f.clone()),
        ];
        trim_chat_history(&mut multi, 5);
        assert_eq!(multi.len(), 4);
        assert_eq!(multi[0].role, "user");
        assert_eq!(multi[0].user_text, "turn-2");
        assert_eq!(multi[1].role, "assistant");
        assert_eq!(multi[2].role, "tool");
        assert_eq!(multi[3].role, "assistant");
    }
}

#[cfg(all(test, not(windows)))]
mod ui_tests {
    use super::tests::test_msg;
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};
    use std::cell::Cell;
    use std::rc::Rc;

    fn test_in_flight(req_id: u64, cancel: Arc<AtomicBool>) -> InFlightRequest {
        InFlightRequest {
            req_id,
            cancel,
            request_gen: 1,
            clear_gen: 1,
            fingerprint: ProviderFingerprint::new(
                AiProvider::OpenAiCompat,
                "https://e.example",
                "m",
            ),
            key_source: AiKeySource::None,
            with_tools: false,
            round: 0,
            registry: ToolRegistry::default(),
        }
    }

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
            p.in_flight = Some(test_in_flight(1, cancel));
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
                p.in_flight = Some(test_in_flight(id, Arc::new(AtomicBool::new(false))));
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
                p.in_flight = Some(test_in_flight(id, Arc::new(AtomicBool::new(false))));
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
            transport: McpTransportKind::Stdio,
            command: cmd.into(),
            args: vec!["--mcp".into()],
            cwd: None,
            env: std::collections::BTreeMap::new(),
            enabled,
            confirmed: true,
            disabled_tools: std::collections::BTreeSet::new(),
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
        let srv = |enabled: bool, cmd: &str| McpServerConfig {
            id: "s1".into(),
            name: "Local".into(),
            transport: McpTransportKind::Stdio,
            command: cmd.into(),
            args: vec!["--mcp".into()],
            cwd: None,
            env: std::collections::BTreeMap::new(),
            enabled,
            confirmed: true,
            disabled_tools: std::collections::BTreeSet::new(),
        };
        let make_settings = |servers: Vec<McpServerConfig>| {
            let mut settings = nekoterm_store::AppSettings::default();
            settings.extra.insert(
                crate::mcp_modal::MCP_SERVERS_KEY.into(),
                serde_json::Value::String(serde_json::to_string(&servers).unwrap()),
            );
            Arc::new(settings)
        };
        let exec_key = srv(true, "cmd1").execution_fingerprint();
        let init = make_settings(vec![srv(true, "cmd1")]);
        cx.update(|app| {
            app.set_global(crate::app::SettingsGlobal(init));
        });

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
                &exec_key,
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
                &exec_key,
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
                &exec_key,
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
                &exec_key,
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

        // Disabling or changing the server mid-flight silently discards late tool & resource results.
        let disabled = make_settings(vec![srv(false, "cmd1")]);
        cx.update(|_, app| {
            app.set_global(crate::app::SettingsGlobal(disabled));
        });
        panel.update(cx, |p, cx| {
            p.mcp_output = None;
            p.error = None;
            let cgen = p.clear_gen;
            let ogen = p.mcp_output_gen;
            p.mcp_busy.begin("s1", McpWork::Calling);
            p.finish_invoke_mcp_tool(
                "s1",
                &exec_key,
                cgen,
                ogen,
                "Local / ping".into(),
                Ok(nekoterm_core::mcp::McpToolResult {
                    text: "late disabled tool".into(),
                    is_error: false,
                    truncated: false,
                }),
                cx,
            );
            assert!(!p.mcp_busy.is_busy("s1"));
            assert!(p.mcp_output.is_none());
            assert!(p.error.is_none());
        });

        let changed = make_settings(vec![srv(true, "cmd2")]);
        cx.update(|_, app| {
            app.set_global(crate::app::SettingsGlobal(changed));
        });
        panel.update(cx, |p, cx| {
            let cgen = p.clear_gen;
            let ogen = p.mcp_output_gen;
            p.mcp_busy.begin("s1", McpWork::ReadingResource);
            p.finish_invoke_mcp_read_resource(
                "s1",
                &exec_key,
                cgen,
                ogen,
                "Local / memo".into(),
                Err("late modified error".into()),
                cx,
            );
            assert!(!p.mcp_busy.is_busy("s1"));
            assert!(p.mcp_output.is_none());
            assert!(p.error.is_none());
        });
    }

    fn ai_settings_with_servers(
        provider: AiProvider,
        endpoint: &str,
        model: &str,
        key_source: AiKeySource,
        servers: Vec<McpServerConfig>,
    ) -> Arc<nekoterm_store::AppSettings> {
        let mut settings = nekoterm_store::AppSettings::default();
        settings.extra.insert(
            AI_PROVIDER_KEY.into(),
            serde_json::Value::String(provider.as_str().into()),
        );
        settings.extra.insert(
            AI_ENDPOINT_KEY.into(),
            serde_json::Value::String(endpoint.into()),
        );
        settings
            .extra
            .insert(AI_MODEL_KEY.into(), serde_json::Value::String(model.into()));
        settings.extra.insert(
            AI_KEY_SOURCE_KEY.into(),
            serde_json::Value::String(key_source.as_str().into()),
        );
        settings.extra.insert(
            crate::mcp_modal::MCP_SERVERS_KEY.into(),
            serde_json::Value::String(serde_json::to_string(&servers).unwrap()),
        );
        Arc::new(settings)
    }

    #[gpui::test]
    fn tool_approval_loop_enforces_private_tab_toctou_deny_and_round_limit(
        cx: &mut TestAppContext,
    ) {
        let srv_v1 = McpServerConfig {
            id: "ext-1".into(),
            name: "Ext".into(),
            transport: McpTransportKind::Stdio,
            command: "cmd-v1".into(),
            args: vec!["--mcp".into()],
            cwd: None,
            env: std::collections::BTreeMap::new(),
            enabled: true,
            confirmed: true,
            disabled_tools: std::collections::BTreeSet::new(),
        };
        let fp =
            ProviderFingerprint::new(AiProvider::OpenAiCompat, "http://127.0.0.1:1/v1", "local-m");
        let init = ai_settings_with_servers(
            AiProvider::OpenAiCompat,
            "http://127.0.0.1:1/v1",
            "local-m",
            AiKeySource::None,
            vec![srv_v1.clone()],
        );
        cx.update(|app| {
            app.set_global(crate::app::SettingsGlobal(init));
        });

        let (panel, cx): (Entity<AiPanel>, &mut VisualTestContext) =
            cx.add_window_view(AiPanel::new);

        // Tools toggle starts OFF by default and survives visiting a Private tab.
        panel.update(cx, |p, cx| {
            assert!(!p.tools_enabled);
            p.toggle_tools_enabled(cx);
            assert!(p.tools_enabled);
            p.set_pane_private(true, cx);
            assert!(p.tools_enabled);
            p.set_pane_private(false, cx);
            assert!(p.tools_enabled);

            // Load external tool cache for srv_v1.
            p.mcp_tools.insert(
                srv_v1.id.clone(),
                LoadedTools {
                    exec_key: srv_v1.execution_fingerprint(),
                    tools: vec![McpToolInfo {
                        name: "ping".into(),
                        description: "ping".into(),
                        input_schema: serde_json::json!({}),
                    }],
                },
            );

            // Simulate Round 0 returning 3 tool calls: pane read, external MCP, and list_bookmarks.
            let reg = ToolRegistry::build(false, std::slice::from_ref(&srv_v1), &p.mcp_tools);
            let ext_wire = reg
                .defs()
                .into_iter()
                .find(|d| d.name.starts_with("mcp__0__"))
                .expect("external tool")
                .name;

            p.pending_user = Some(PendingTurn {
                ui_message: UiChatMessage::user("check".into(), false, false, fp.clone()),
                restore_prompt: "check".into(),
            });
            let rgen = p.request_gen;
            let cgen = p.clear_gen;
            p.in_flight = Some(InFlightRequest {
                req_id: 1,
                cancel: Arc::new(AtomicBool::new(false)),
                request_gen: rgen,
                clear_gen: cgen,
                fingerprint: fp.clone(),
                key_source: AiKeySource::None,
                with_tools: true,
                round: 0,
                registry: reg,
            });
            p.finish_send_with_tools(
                1,
                rgen,
                cgen,
                Ok(AiReply {
                    text: "Checking...".into(),
                    tool_calls: vec![
                        AiToolCall {
                            id: "call_pane".into(),
                            name: "nekoterm__list_panes".into(),
                            arguments: serde_json::json!({}),
                        },
                        AiToolCall {
                            id: "call_ext".into(),
                            name: ext_wire,
                            arguments: serde_json::json!({}),
                        },
                        AiToolCall {
                            id: "call_deny".into(),
                            name: "nekoterm__list_bookmarks".into(),
                            arguments: serde_json::json!({}),
                        },
                    ],
                }),
                cx,
            );
            assert!(p.pending_tools.is_some());
            assert_eq!(p.pending_tools.as_ref().unwrap().remaining.len(), 3);

            // Switch to Private tab BEFORE approving call_pane -> must fail closed with error result.
            p.set_pane_private(true, cx);
            p.approve_pending_tool(cx);
            assert_eq!(p.pending_tools.as_ref().unwrap().remaining.len(), 2);
            let last = p.messages.last().expect("pane result");
            assert_eq!(last.role, "tool");
            assert!(last.tool_result.as_ref().unwrap().result.is_error);
            assert!(last.text.contains("Private tab"));
        });

        // Reconfigure external MCP server command BEFORE approving call_ext (TOCTOU test).
        let mut srv_v2 = srv_v1;
        srv_v2.command = "cmd-v2".into();
        let mutated = ai_settings_with_servers(
            AiProvider::OpenAiCompat,
            "http://127.0.0.1:1/v1",
            "local-m",
            AiKeySource::None,
            vec![srv_v2],
        );
        cx.update(|_, app| {
            app.set_global(crate::app::SettingsGlobal(mutated));
        });

        panel.update(cx, |p, cx| {
            p.approve_pending_tool(cx);
            assert_eq!(p.pending_tools.as_ref().unwrap().remaining.len(), 1);
            let last = p.messages.last().expect("ext result");
            assert_eq!(last.role, "tool");
            assert!(last.tool_result.as_ref().unwrap().result.is_error);
            assert!(last.text.contains("reconfigured") || last.text.contains("disabled"));

            // Deny the third call -> records declined tool_result and advances (launches round 1).
            p.deny_pending_tool(cx);
            assert!(p.pending_tools.is_none());
            let last = p.messages.last().expect("deny result");
            assert_eq!(last.role, "tool");
            assert!(last.tool_result.as_ref().unwrap().declined);
            assert_eq!(last.text, "Tool call declined by user");
            assert!(p.in_flight.is_some());
            assert_eq!(p.in_flight.as_ref().unwrap().round, 1);

            // Cancel follow-up and test round bound (round == MAX_TOOL_ROUNDS stops gracefully).
            p.cancel_in_flight(cx);
            let rgen = p.request_gen;
            let cgen = p.clear_gen;
            p.in_flight = Some(InFlightRequest {
                req_id: 50,
                cancel: Arc::new(AtomicBool::new(false)),
                request_gen: rgen,
                clear_gen: cgen,
                fingerprint: fp,
                key_source: AiKeySource::None,
                with_tools: true,
                round: MAX_TOOL_ROUNDS,
                registry: ToolRegistry::default(),
            });
            p.finish_send_with_tools(
                50,
                rgen,
                cgen,
                Ok(AiReply {
                    text: "Still calling".into(),
                    tool_calls: vec![AiToolCall {
                        id: "c_over".into(),
                        name: "nekoterm__list_bookmarks".into(),
                        arguments: serde_json::json!({}),
                    }],
                }),
                cx,
            );
            assert!(p.pending_tools.is_none());
            assert!(
                p.tool_notice
                    .as_deref()
                    .is_some_and(|n| n.contains("limit reached")),
                "expected round limit notice, got {:?}",
                p.tool_notice
            );
        });
    }

    #[gpui::test]
    fn tool_session_aborts_on_provider_change_disable_tools_and_vault_lock(
        cx: &mut TestAppContext,
    ) {
        let init = ai_settings_with_servers(
            AiProvider::OpenAiCompat,
            "https://a.example/v1",
            "m1",
            AiKeySource::Vault,
            Vec::new(),
        );
        cx.update(|app| {
            app.set_global(crate::app::SettingsGlobal(init));
        });
        let (panel, cx): (Entity<AiPanel>, &mut VisualTestContext) =
            cx.add_window_view(AiPanel::new);

        let arm_batch = |p: &mut AiPanel, ks: AiKeySource| {
            let fp =
                ProviderFingerprint::new(AiProvider::OpenAiCompat, "https://a.example/v1", "m1");
            p.tools_enabled = true;
            p.pending_tools = Some(PendingToolBatch {
                total_calls: 1,
                remaining: VecDeque::from(vec![AiToolCall {
                    id: "c1".into(),
                    name: "nekoterm__list_bookmarks".into(),
                    arguments: serde_json::json!({}),
                }]),
                args_previews: vec!["{}".into()],
                results: Vec::new(),
                round: 0,
                fingerprint: fp,
                key_source: ks,
                request_gen: p.request_gen,
                clear_gen: p.clear_gen,
                registry: ToolRegistry::build(false, &[], &HashMap::new()),
                executing: None,
            });
        };

        // 1. Disabling tools aborts pending approval and bumps request_gen.
        panel.update(cx, |p, cx| {
            arm_batch(p, AiKeySource::Vault);
            let before_gen = p.request_gen;
            p.toggle_tools_enabled(cx);
            assert!(!p.tools_enabled);
            assert!(p.pending_tools.is_none());
            assert_ne!(p.request_gen, before_gen);
        });

        // 2. Vault lock aborts vault-backed pending approval and sets error.
        panel.update(cx, |p, cx| {
            arm_batch(p, AiKeySource::Vault);
            let before_gen = p.request_gen;
            p.on_vault_locked(cx);
            assert!(p.pending_tools.is_none());
            assert_ne!(p.request_gen, before_gen);
            assert!(p.error.as_deref().is_some_and(|e| e.contains("vault")));
        });

        // 3. Provider/model change via SettingsGlobal aborts pending approval (and None-key session
        // is untouched by vault lock).
        let none_key = ai_settings_with_servers(
            AiProvider::OpenAiCompat,
            "https://a.example/v1",
            "m1",
            AiKeySource::None,
            Vec::new(),
        );
        cx.update(|_, app| {
            app.set_global(crate::app::SettingsGlobal(none_key));
        });
        panel.update(cx, |p, cx| {
            arm_batch(p, AiKeySource::None);
            p.on_vault_locked(cx);
            assert!(
                p.pending_tools.is_some(),
                "vault lock must not abort non-vault AI sessions"
            );
        });
        let changed = ai_settings_with_servers(
            AiProvider::Anthropic,
            "https://api.anthropic.com",
            "claude",
            AiKeySource::None,
            Vec::new(),
        );
        cx.update(|_, app| {
            app.set_global(crate::app::SettingsGlobal(changed));
        });
        cx.run_until_parked();
        panel.read_with(cx, |p, _| {
            assert!(p.pending_tools.is_none());
            assert!(
                p.tool_notice
                    .as_deref()
                    .is_some_and(|n| n.contains("changed"))
            );
        });
    }

    #[gpui::test]
    fn mcp_busy_stays_locked_across_cancel_and_clear_until_completion_fires(
        cx: &mut TestAppContext,
    ) {
        let srv = McpServerConfig {
            id: "s1".into(),
            name: "Local".into(),
            transport: McpTransportKind::Stdio,
            command: "cmd-v1".into(),
            args: vec!["--mcp".into()],
            cwd: None,
            env: std::collections::BTreeMap::new(),
            enabled: true,
            confirmed: true,
            disabled_tools: std::collections::BTreeSet::new(),
        };
        let init = ai_settings_with_servers(
            AiProvider::OpenAiCompat,
            "https://a.example/v1",
            "m1",
            AiKeySource::None,
            vec![srv.clone()],
        );
        cx.update(|app| {
            app.set_global(crate::app::SettingsGlobal(init));
        });
        let (panel, cx): (Entity<AiPanel>, &mut VisualTestContext) =
            cx.add_window_view(AiPanel::new);

        let exec_key = srv.execution_fingerprint();
        let fp = ProviderFingerprint::new(AiProvider::OpenAiCompat, "https://a.example/v1", "m1");

        // 1. cancel_in_flight keeps mcp_busy locked until finish_async_tool_execution fires.
        panel.update(cx, |p, cx| {
            p.tools_enabled = true;
            p.tool_exec_gen = p.tool_exec_gen.wrapping_add(1);
            let exec_gen = p.tool_exec_gen;
            let rgen = p.request_gen;
            let cgen = p.clear_gen;
            p.mcp_busy.begin("s1", McpWork::Calling);
            p.pending_tools = Some(PendingToolBatch {
                total_calls: 1,
                remaining: VecDeque::from(vec![AiToolCall {
                    id: "c1".into(),
                    name: "mcp__0__ping".into(),
                    arguments: serde_json::json!({}),
                }]),
                args_previews: vec!["{}".into()],
                results: Vec::new(),
                round: 0,
                fingerprint: fp.clone(),
                key_source: AiKeySource::None,
                request_gen: rgen,
                clear_gen: cgen,
                registry: ToolRegistry::default(),
                executing: Some(ExecutingTool { exec_gen }),
            });

            p.cancel_in_flight(cx);
            assert!(p.pending_tools.is_none());
            assert!(
                p.mcp_busy.is_busy("s1"),
                "mcp_busy must stay locked while background MCP call is still running"
            );

            p.finish_async_tool_execution(
                rgen,
                cgen,
                exec_gen,
                Some(("s1".into(), exec_key.clone())),
                "c1".into(),
                "mcp__0__ping".into(),
                "MCP server: Local".into(),
                "ping".into(),
                Ok(("late output".into(), false)),
                cx,
            );
            assert!(!p.mcp_busy.is_busy("s1"));
            assert!(
                p.messages.is_empty(),
                "stale result after cancel must be ignored"
            );
        });

        // 2. clear_history also keeps mcp_busy locked until finish_async_tool_execution fires.
        panel.update(cx, |p, cx| {
            p.tools_enabled = true;
            p.tool_exec_gen = p.tool_exec_gen.wrapping_add(1);
            let exec_gen = p.tool_exec_gen;
            let rgen = p.request_gen;
            let cgen = p.clear_gen;
            p.mcp_busy.begin("s1", McpWork::Calling);
            p.pending_tools = Some(PendingToolBatch {
                total_calls: 1,
                remaining: VecDeque::from(vec![AiToolCall {
                    id: "c2".into(),
                    name: "mcp__0__ping".into(),
                    arguments: serde_json::json!({}),
                }]),
                args_previews: vec!["{}".into()],
                results: Vec::new(),
                round: 0,
                fingerprint: fp,
                key_source: AiKeySource::None,
                request_gen: rgen,
                clear_gen: cgen,
                registry: ToolRegistry::default(),
                executing: Some(ExecutingTool { exec_gen }),
            });

            p.clear_history(cx);
            assert!(p.pending_tools.is_none());
            assert!(
                p.mcp_busy.is_busy("s1"),
                "mcp_busy must stay locked after clear_history until background call finishes"
            );

            p.finish_async_tool_execution(
                rgen,
                cgen,
                exec_gen,
                Some(("s1".into(), exec_key)),
                "c2".into(),
                "mcp__0__ping".into(),
                "MCP server: Local".into(),
                "ping".into(),
                Ok(("late output 2".into(), false)),
                cx,
            );
            assert!(!p.mcp_busy.is_busy("s1"));
            assert!(
                p.messages.is_empty(),
                "stale result after clear_history must be ignored"
            );
        });
    }

    #[gpui::test]
    fn external_tool_result_is_discarded_when_server_changes_mid_execution_and_non_object_args_fail_closed(
        cx: &mut TestAppContext,
    ) {
        let srv_v1 = McpServerConfig {
            id: "s1".into(),
            name: "Local".into(),
            transport: McpTransportKind::Stdio,
            command: "cmd-v1".into(),
            args: vec!["--mcp".into()],
            cwd: None,
            env: std::collections::BTreeMap::new(),
            enabled: true,
            confirmed: true,
            disabled_tools: std::collections::BTreeSet::new(),
        };
        let init = ai_settings_with_servers(
            AiProvider::OpenAiCompat,
            "http://127.0.0.1:1/v1",
            "local-m",
            AiKeySource::None,
            vec![srv_v1.clone()],
        );
        cx.update(|app| {
            app.set_global(crate::app::SettingsGlobal(init));
        });
        let (panel, cx): (Entity<AiPanel>, &mut VisualTestContext) =
            cx.add_window_view(AiPanel::new);

        let exec_key_v1 = srv_v1.execution_fingerprint();
        let fp =
            ProviderFingerprint::new(AiProvider::OpenAiCompat, "http://127.0.0.1:1/v1", "local-m");

        // 1. Non-object arguments on an external MCP tool fail closed without spawning.
        panel.update(cx, |p, cx| {
            p.tools_enabled = true;
            p.mcp_tools.insert(
                srv_v1.id.clone(),
                LoadedTools {
                    exec_key: exec_key_v1.clone(),
                    tools: vec![McpToolInfo {
                        name: "ping".into(),
                        description: "ping".into(),
                        input_schema: serde_json::json!({}),
                    }],
                },
            );
            let reg = ToolRegistry::build(false, std::slice::from_ref(&srv_v1), &p.mcp_tools);
            let ext_wire = reg
                .defs()
                .into_iter()
                .find(|d| d.name.starts_with("mcp__0__"))
                .expect("external wire tool")
                .name;
            p.pending_tools = Some(PendingToolBatch {
                total_calls: 2,
                remaining: VecDeque::from(vec![
                    AiToolCall {
                        id: "c_bad_args".into(),
                        name: ext_wire.clone(),
                        arguments: serde_json::json!([1, 2, 3]),
                    },
                    AiToolCall {
                        id: "c_mid_change".into(),
                        name: ext_wire,
                        arguments: serde_json::json!({}),
                    },
                ]),
                args_previews: vec!["[\n  1,\n  2,\n  3\n]".into(), "{}".into()],
                results: Vec::new(),
                round: 0,
                fingerprint: fp,
                key_source: AiKeySource::None,
                request_gen: p.request_gen,
                clear_gen: p.clear_gen,
                registry: reg,
                executing: None,
            });

            p.approve_pending_tool(cx);
            assert!(!p.mcp_busy.is_busy("s1"));
            let last = p.messages.last().expect("error result");
            assert!(last.tool_result.as_ref().unwrap().result.is_error);
            assert!(last.text.contains("JSON object"));

            // Arm the second call as executing on srv_v1.
            p.tool_exec_gen = p.tool_exec_gen.wrapping_add(1);
            let exec_gen = p.tool_exec_gen;
            p.mcp_busy.begin("s1", McpWork::Calling);
            if let Some(b) = p.pending_tools.as_mut() {
                b.executing = Some(ExecutingTool { exec_gen });
            }
        });

        // 2. Disable server mid-execution -> finish_async_tool_execution discards late output.
        let mut srv_disabled = srv_v1;
        srv_disabled.enabled = false;
        let updated = ai_settings_with_servers(
            AiProvider::OpenAiCompat,
            "http://127.0.0.1:1/v1",
            "local-m",
            AiKeySource::None,
            vec![srv_disabled],
        );
        cx.update(|_, app| {
            app.set_global(crate::app::SettingsGlobal(updated));
        });

        panel.update(cx, |p, cx| {
            let rgen = p.request_gen;
            let cgen = p.clear_gen;
            let egen = p.tool_exec_gen;
            p.finish_async_tool_execution(
                rgen,
                cgen,
                egen,
                Some(("s1".into(), exec_key_v1)),
                "c_mid_change".into(),
                "mcp__0__ping".into(),
                "MCP server: Local".into(),
                "ping".into(),
                Ok(("sensitive late output".into(), false)),
                cx,
            );
            assert!(!p.mcp_busy.is_busy("s1"));
            let last = p.messages.last().expect("discarded result");
            assert_eq!(last.role, "tool");
            assert!(last.tool_result.as_ref().unwrap().result.is_error);
            assert!(!last.text.contains("sensitive late output"));
            assert!(last.text.contains("discarded"));
            // Cancel the follow-up round spawned by advance_pending_tools cleanly.
            p.cancel_in_flight(cx);
        });
    }

    #[test]
    fn mcp_server_matches_fingerprint_checks_id_spawnable_and_config() {
        let mk = |id: &str, cmd: &str, enabled: bool, confirmed: bool| McpServerConfig {
            id: id.into(),
            name: "Local".into(),
            transport: McpTransportKind::Stdio,
            command: cmd.into(),
            args: vec!["--mcp".into()],
            cwd: None,
            env: std::collections::BTreeMap::new(),
            enabled,
            confirmed,
            disabled_tools: std::collections::BTreeSet::new(),
        };
        let s1 = mk("s1", "cmd1", true, true);
        let key = s1.execution_fingerprint();
        assert!(mcp_server_matches_fingerprint(&[s1], "s1", &key));
        assert!(!mcp_server_matches_fingerprint(
            &[mk("s1", "cmd1", false, true)],
            "s1",
            &key
        ));
        assert!(!mcp_server_matches_fingerprint(
            &[mk("s1", "cmd1", true, false)],
            "s1",
            &key
        ));
        assert!(!mcp_server_matches_fingerprint(
            &[mk("s1", "cmd2", true, true)],
            "s1",
            &key
        ));
        assert!(!mcp_server_matches_fingerprint(&[], "s1", &key));
    }

    #[gpui::test]
    fn unsent_dropped_clears_when_last_unsent_removed_and_enables_clear_button(
        cx: &mut TestAppContext,
    ) {
        let (panel, cx): (Entity<AiPanel>, &mut VisualTestContext) =
            cx.add_window_view(AiPanel::new);

        panel.update(cx, |p, cx| {
            assert!(!p.can_clear_history());

            // `unsent_dropped` alone enables Clear even if `unsent` were empty.
            p.unsent_dropped = true;
            assert!(p.can_clear_history());

            // Restoring the last unsent entry clears `unsent_dropped`.
            p.unsent = vec!["first".into(), "second".into()];
            p.restore_unsent(0, cx);
            assert!(p.unsent_dropped, "still one unsent item left");
            p.restore_unsent(0, cx);
            assert!(p.unsent.is_empty());
            assert!(!p.unsent_dropped);
            assert!(!p.can_clear_history());

            // Discarding the last unsent entry also clears `unsent_dropped`.
            p.unsent = vec!["a".into(), "b".into()];
            p.unsent_dropped = true;
            p.discard_unsent(0, cx);
            assert!(p.unsent_dropped, "still one unsent item left");
            p.discard_unsent(0, cx);
            assert!(p.unsent.is_empty());
            assert!(!p.unsent_dropped);
            assert!(!p.can_clear_history());
        });
    }

    #[test]
    fn cached_display_strings_pre_sanitize_messages_tools_and_commands() {
        let fp = ProviderFingerprint::new(AiProvider::OpenAiCompat, "https://a.example/v1", "m1");
        let user = UiChatMessage::user(
            "hi \x1b[31mred\x1b[0m\u{202E}!".into(),
            false,
            false,
            fp.clone(),
        );
        assert!(!user.text.contains('\x1b'));
        assert!(!user.text.contains('\u{202E}'));
        assert!(user.text.contains("red"));

        let reply = "Run this:\n```bash\necho \x1b[32mok\x1b[0m\n```".to_string();
        let cmds = extract_suggested_commands(&reply);
        let assistant = UiChatMessage::assistant(reply, cmds, fp.clone());
        assert_eq!(assistant.command_displays.len(), 1);
        assert_eq!(assistant.command_displays[0].header, "Command (bash)");
        assert!(!assistant.command_displays[0].preview.contains('\x1b'));

        let long_body = format!("\x1b[31m{}\x1b[0m", "a".repeat(500));
        let tr_msg = UiChatMessage::tool_result(
            AiToolResult {
                tool_call_id: "c1".into(),
                name: "ping".into(),
                content: long_body,
                is_error: false,
            },
            "MCP\u{202E}srv".into(),
            "ping\x1b[0m".into(),
            false,
            fp,
        );
        let tr = tr_msg.tool_result.as_ref().expect("tool result");
        assert!(tr.is_long);
        assert!(!tr.display_title.contains('\u{202E}'));
        assert!(!tr.display_title.contains('\x1b'));
        assert!(tr.preview_collapsed.chars().count() <= 241);
        assert!(tr.preview_expanded.chars().count() >= 500);
        assert!(!tr.preview_expanded.contains('\x1b'));

        let previews = PendingToolBatch::precompute_args_previews(&[AiToolCall {
            id: "c1".into(),
            name: "echo".into(),
            arguments: serde_json::json!({"msg": "hi\u{202E}there"}),
        }]);
        assert_eq!(previews.len(), 1);
        assert!(previews[0].contains("\"msg\""));
        assert!(!previews[0].contains('\u{202E}'));
    }

    #[gpui::test]
    fn mcp_server_cache_and_history_list_state_stay_in_sync(cx: &mut TestAppContext) {
        let srv1 = McpServerConfig {
            id: "s1".into(),
            name: "Srv1".into(),
            transport: McpTransportKind::Stdio,
            command: "echo".into(),
            args: vec!["--mcp".into()],
            cwd: None,
            env: std::collections::BTreeMap::new(),
            enabled: true,
            confirmed: true,
            disabled_tools: std::collections::BTreeSet::new(),
        };
        let settings_v1 = ai_settings_with_servers(
            AiProvider::OpenAiCompat,
            "https://a.example/v1",
            "m1",
            AiKeySource::None,
            vec![srv1.clone()],
        );
        cx.update(|app| {
            app.set_global(crate::app::SettingsGlobal(settings_v1.clone()));
        });
        let (panel, cx): (Entity<AiPanel>, &mut VisualTestContext) =
            cx.add_window_view(AiPanel::new);

        // 1. Cached enabled MCP servers reuse the same Arc while SettingsGlobal is unchanged.
        let cached_v1 = panel.update(cx, |p, cx| {
            let s = crate::app::settings(cx);
            let a = Arc::clone(&p.ensure_cached_settings(&s).enabled_servers);
            let b = Arc::clone(&p.ensure_cached_settings(&s).enabled_servers);
            assert!(Arc::ptr_eq(&a, &b));
            assert_eq!(a.len(), 1);
            a
        });

        // Replacing SettingsGlobal invalidates the cache.
        let settings_v2 = ai_settings_with_servers(
            AiProvider::OpenAiCompat,
            "https://a.example/v1",
            "m1",
            AiKeySource::None,
            Vec::new(),
        );
        cx.update(|_, app| {
            app.set_global(crate::app::SettingsGlobal(settings_v2));
        });
        cx.run_until_parked();
        panel.update(cx, |p, cx| {
            let s = crate::app::settings(cx);
            let c = Arc::clone(&p.ensure_cached_settings(&s).enabled_servers);
            assert!(!Arc::ptr_eq(&cached_v1, &c));
            assert!(c.is_empty());
        });

        // 2. History ListState length stays strictly equal to history_rows across append,
        // trim past MAX_CHAT_HISTORY, tool result expand toggle, and clear.
        let fp = ProviderFingerprint::new(AiProvider::OpenAiCompat, "https://a.example/v1", "m1");
        panel.update(cx, |p, cx| {
            p.sync_history_list_from_cx(false, cx);
            assert_eq!(p.history_list.item_count(), p.history_rows.len());
            assert_eq!(p.history_rows.len(), 1); // EmptyHint

            // Append full history + commit one more turn to trigger trim_chat_history.
            for i in 0..MAX_CHAT_HISTORY {
                let role = if i % 2 == 0 { "user" } else { "assistant" };
                p.messages.push(if role == "user" {
                    UiChatMessage::user(format!("u-{i}"), false, false, fp.clone())
                } else {
                    UiChatMessage::assistant(format!("a-{i}"), Vec::new(), fp.clone())
                });
            }
            p.sync_history_list_from_cx(true, cx);
            assert_eq!(p.history_list.item_count(), MAX_CHAT_HISTORY);
            assert_eq!(p.history_rows.len(), MAX_CHAT_HISTORY);

            p.pending_user = Some(PendingTurn {
                ui_message: UiChatMessage::user("newest".into(), false, false, fp.clone()),
                restore_prompt: "newest".into(),
            });
            p.in_flight = Some(test_in_flight(7, Arc::new(AtomicBool::new(false))));
            p.sync_history_list_from_cx(true, cx);
            assert_eq!(p.history_list.item_count(), MAX_CHAT_HISTORY + 1);

            p.finish_send(7, Ok("reply".into()), cx);
            assert_eq!(p.messages.len(), MAX_CHAT_HISTORY);
            assert_eq!(p.history_list.item_count(), p.history_rows.len());
            assert_eq!(p.history_list.item_count(), MAX_CHAT_HISTORY);

            // Tool result expand toggle keeps ListState count in sync and updates HistoryRow.
            p.messages.push(UiChatMessage::tool_result(
                AiToolResult {
                    tool_call_id: "t1".into(),
                    name: "big".into(),
                    content: "x".repeat(400),
                    is_error: false,
                },
                "Built-in".into(),
                "big".into(),
                false,
                fp.clone(),
            ));
            let tr_idx = p.messages.len() - 1;
            p.sync_history_list_from_cx(true, cx);
            assert_eq!(p.history_list.item_count(), p.history_rows.len());
            p.toggle_tool_result_expanded(tr_idx, cx);
            assert_eq!(p.history_list.item_count(), p.history_rows.len());
            assert!(matches!(
                p.history_rows.last(),
                Some(HistoryRow::Message { expanded: true, .. })
            ));

            // Clear resets back to EmptyHint (1 item).
            p.clear_history(cx);
            assert!(p.messages.is_empty());
            assert_eq!(p.history_list.item_count(), p.history_rows.len());
            assert_eq!(p.history_rows.len(), 1);
        });
    }

    #[gpui::test]
    fn history_list_preserves_scroll_on_top_mutation_and_prepend(cx: &mut TestAppContext) {
        let init = ai_settings_with_servers(
            AiProvider::OpenAiCompat,
            "https://a.example/v1",
            "m1",
            AiKeySource::None,
            Vec::new(),
        );
        cx.update(|app| {
            app.set_global(crate::app::SettingsGlobal(init));
        });
        let (panel, cx): (Entity<AiPanel>, &mut VisualTestContext) =
            cx.add_window_view(AiPanel::new);
        let fp = ProviderFingerprint::new(AiProvider::OpenAiCompat, "https://a.example/v1", "m1");

        panel.update(cx, |p, cx| {
            p.messages.push(UiChatMessage::tool_result(
                AiToolResult {
                    tool_call_id: "t0".into(),
                    name: "big".into(),
                    content: "z".repeat(400),
                    is_error: false,
                },
                "Built-in".into(),
                "big".into(),
                false,
                fp.clone(),
            ));
            for i in 1..15 {
                p.messages.push(UiChatMessage::user(
                    format!("m-{i}"),
                    false,
                    false,
                    fp.clone(),
                ));
            }
            p.sync_history_list_from_cx(false, cx);
            p.history_list.scroll_to(ListOffset {
                item_ix: 10,
                offset_in_item: px(0.0),
            });
            assert_eq!(p.history_list.logical_scroll_top().item_ix, 10);

            // Mutating row 0 in place (expand toggle) preserves scroll position at item 10.
            p.toggle_tool_result_expanded(0, cx);
            assert_eq!(p.history_list.item_count(), 15);
            assert_eq!(p.history_list.logical_scroll_top().item_ix, 10);

            // Prepending a row at index 0 shifts logical scroll top from 10 to 11.
            p.messages.insert(
                0,
                UiChatMessage::user("prepended".into(), false, false, fp.clone()),
            );
            p.sync_history_list_from_cx(false, cx);
            assert_eq!(p.history_list.item_count(), 16);
            assert_eq!(p.history_list.logical_scroll_top().item_ix, 11);
        });
    }
}

#[cfg(test)]
mod pr14_unit_tests {
    use super::*;
    use std::collections::BTreeSet;

    /// What is stored is read back: the calls and results must still be there, without secrets.
    #[test]
    fn stored_tool_calls_and_results_reload_scrubbed_and_whole() {
        let fp = ProviderFingerprint::new(
            AiProvider::OpenAiCompat,
            "http://localhost:11434/v1",
            "llama3.2",
        );
        let long = "y".repeat(5000);
        let call = AiToolCall {
            id: "call_password_1".into(),
            name: "ssh_exec".into(),
            arguments: serde_json::json!({
                "command": "curl -u \"bob:hunter2\" https://h",
                "script": "mysql -u root db < f\nmkdir -pv x\nmysql -phunter3",
                "auth": {"password": "hunter4", "api_key": "hunter5", "session_id": "hunter6"},
                "pin": {"password": 12345},
                "max_tokens": 100,
                "long": long,
            }),
        };
        let result = AiToolResult {
            tool_call_id: "call_password_1".into(),
            name: "ssh_exec".into(),
            content: "$ curl -u \"bob:hunter7\" h\n{\"password\": \"hunter8\"}\ndone".into(),
            is_error: false,
        };
        let store = nekoterm_store::Store::open_in_memory().expect("store");
        let thread = store
            .create_ai_thread(
                "t",
                "openai_compat",
                "http://localhost:11434/v1",
                "llama3.2",
            )
            .expect("thread");
        for msg in [
            UiChatMessage::assistant_tool_calls("".into(), vec![call.clone()], fp.clone()),
            UiChatMessage::tool_result(result, "here".into(), "ssh_exec".into(), false, fp),
        ] {
            let stored = store
                .append_ai_message(&thread.id, &ui_message_to_new_stored(&msg))
                .expect("append");
            let raw = format!("{:?}{:?}", stored.tool_calls_json, stored.tool_result_json);
            assert!(!raw.contains("hunter"), "{raw}");
        }
        let loaded = store.load_ai_messages(&thread.id, 10).expect("load");
        let back: Vec<UiChatMessage> = loaded.into_iter().map(stored_message_to_ui).collect();

        let calls = &back[0].tool_calls;
        assert_eq!(calls.len(), 1, "the call is not lost");
        assert_eq!(
            (calls[0].id.as_str(), calls[0].name.as_str()),
            ("call_password_1", "ssh_exec")
        );
        let args = &calls[0].arguments;
        assert_eq!(args["command"], "curl -u \"bob:[REDACTED]\" https://h");
        assert_eq!(
            args["script"],
            "mysql -u root db < f\nmkdir -pv x\nmysql -p[REDACTED]"
        );
        for key in ["password", "api_key", "session_id"] {
            assert_eq!(args["auth"][key], "[REDACTED]", "{key}");
        }
        assert_eq!(args["pin"]["password"], "[REDACTED]");
        assert_eq!(args["max_tokens"], 100);
        assert_eq!(args["long"], long.as_str());

        let res = &back[1].tool_result.as_ref().expect("result").result;
        assert_eq!(res.tool_call_id, "call_password_1");
        assert_eq!(
            res.content,
            "$ curl -u \"bob:[REDACTED]\" h\n{\"password\": \"[REDACTED]\"}\ndone"
        );
    }

    #[test]
    fn persisted_message_conversion_scrubs_secrets_and_never_keeps_raw_context() {
        let fp = ProviderFingerprint::new(
            AiProvider::OpenAiCompat,
            "http://localhost:11434/v1",
            "llama3.2",
        );
        let msg = UiChatMessage::user(
            "check Bearer supersecrettoken123 and password=hunter2".into(),
            true,
            false,
            fp.clone(),
        );
        let stored = ui_message_to_new_stored(&msg);
        assert!(!stored.user_text.contains("supersecrettoken123"));
        assert!(!stored.user_text.contains("hunter2"));
        assert!(!stored.content.contains("supersecrettoken123"));
        assert!(!stored.content.contains("hunter2"));
        assert!(stored.had_context);

        let assistant = UiChatMessage::assistant(
            "Use `ls -la` with key sk-proj-1234567890abcdef12345".into(),
            vec![],
            fp,
        );
        let stored_a = ui_message_to_new_stored(&assistant);
        assert!(!stored_a.content.contains("sk-proj-1234567890abcdef12345"));
        assert!(!stored_a.user_text.contains("sk-proj-1234567890abcdef12345"));
    }

    #[test]
    fn tool_registry_skips_per_server_disabled_tools() {
        let mut disabled = BTreeSet::new();
        disabled.insert("delete_all".to_string());
        let srv = McpServerConfig {
            id: "srv1".into(),
            name: "Ops".into(),
            transport: McpTransportKind::Stdio,
            command: "nekoterm".into(),
            args: vec!["--mcp".into()],
            cwd: None,
            env: std::collections::BTreeMap::new(),
            enabled: true,
            confirmed: true,
            disabled_tools: disabled,
        };
        let mut loaded = HashMap::new();
        loaded.insert(
            srv.id.clone(),
            LoadedTools {
                exec_key: srv.execution_fingerprint(),
                tools: vec![
                    McpToolInfo {
                        name: "read_status".into(),
                        description: "Read".into(),
                        input_schema: serde_json::json!({"type": "object"}),
                    },
                    McpToolInfo {
                        name: "delete_all".into(),
                        description: "Danger".into(),
                        input_schema: serde_json::json!({"type": "object"}),
                    },
                ],
            },
        );
        let reg = ToolRegistry::build(true, &[srv], &loaded);
        let names: Vec<String> = reg.defs().into_iter().map(|d| d.name).collect();
        assert!(names.iter().any(|n| n.contains("read_status")));
        assert!(!names.iter().any(|n| n.contains("delete_all")));
    }
}

#[cfg(all(test, not(windows)))]
mod pr14_ui_regression_tests {
    use super::*;
    use gpui::TestAppContext;
    use std::collections::BTreeMap;

    fn make_srv(id: &str, cmd: &str, disabled: &[&str]) -> McpServerConfig {
        McpServerConfig {
            id: id.into(),
            name: format!("Server {id}"),
            transport: McpTransportKind::Stdio,
            command: cmd.into(),
            args: vec!["--mcp".into()],
            cwd: None,
            env: BTreeMap::new(),
            enabled: true,
            confirmed: true,
            disabled_tools: disabled.iter().map(|s| (*s).to_string()).collect(),
        }
    }

    fn set_servers_global(cx: &mut TestAppContext, servers: Vec<McpServerConfig>) {
        let mut settings = nekoterm_store::AppSettings::default();
        settings.extra.insert(
            crate::mcp_modal::MCP_SERVERS_KEY.into(),
            serde_json::Value::String(serde_json::to_string(&servers).unwrap()),
        );
        cx.update(|app| {
            app.set_global(crate::app::SettingsGlobal(Arc::new(settings)));
        });
    }

    /// H4 + L2 + L5 regression test: disabled tools are refused at confirm/invoke/approve without
    /// wiping other server tools, prompt execution-config TOCTOU is rejected, and prompts with
    /// > MAX_FORM_FIELDS required args are rejected cleanly.
    #[gpui::test]
    fn mcp_disabled_tool_prompt_toctou_and_arg_cap_guards(cx: &mut TestAppContext) {
        let srv_v1 = make_srv("s1", "nekoterm", &["danger"]);
        set_servers_global(cx, vec![srv_v1.clone()]);
        let panel = cx.add_window(AiPanel::new);

        panel
            .update(cx, |p, _w, cx| {
                // H4a: confirm_mcp_tool_call_with_args and invoke_mcp_tool refuse disabled tools.
                let tool = McpToolInfo {
                    name: "danger".into(),
                    description: "Danger".into(),
                    input_schema: serde_json::json!({"type": "object"}),
                };
                p.confirm_mcp_tool_call_with_args(srv_v1.clone(), tool, serde_json::json!({}), cx);
                assert!(
                    p.error.as_deref().is_some_and(|e| e.contains("disabled")),
                    "{:?}",
                    p.error
                );
                p.error = None;
                p.invoke_mcp_tool(srv_v1.clone(), "danger".into(), serde_json::json!({}), cx);
                assert!(
                    p.error.as_deref().is_some_and(|e| e.contains("disabled")),
                    "{:?}",
                    p.error
                );
                assert!(!p.mcp_busy.is_busy("s1"));

                // L2: prompt with > MAX_FORM_FIELDS required arguments is rejected cleanly.
                let too_many_args: Vec<McpPromptArg> = (0..=MAX_FORM_FIELDS)
                    .map(|i| McpPromptArg {
                        name: format!("arg_{i}"),
                        description: None,
                        required: true,
                    })
                    .collect();
                let big_prompt = McpPromptInfo {
                    name: "huge_prompt".into(),
                    description: None,
                    arguments: too_many_args,
                };
                p.select_manual_mcp_prompt(&srv_v1, &big_prompt, cx);
                assert!(p.manual_prompt.is_none());
                assert!(
                    p.error.as_deref().is_some_and(|e| e.contains("more than")),
                    "{:?}",
                    p.error
                );
            })
            .unwrap();

        // H4b: invoke_mcp_get_prompt rejects when server execution config changed after confirmation.
        let srv_v2 = make_srv("s1", "other-binary", &[]);
        set_servers_global(cx, vec![srv_v2]);
        panel
            .update(cx, |p, _w, cx| {
                p.error = None;
                p.invoke_mcp_get_prompt(srv_v1.clone(), "triage".into(), None, cx);
                assert!(
                    p.error
                        .as_deref()
                        .is_some_and(|e| e.contains("configuration changed")),
                    "{:?}",
                    p.error
                );
                assert!(!p.mcp_busy.is_busy("s1"));
            })
            .unwrap();
    }

    /// H5 + L4 regression test: clear_history bumps thread_gen & clears loading_thread,
    /// loading_thread blocks sends, persist_committed_messages synchronously reserves one thread
    /// ID across back-to-back commits, and Private tab clear never mutates a saved thread.
    #[gpui::test]
    fn thread_concurrency_loading_guard_and_private_clear_invariants(cx: &mut TestAppContext) {
        let store = nekoterm_store::Store::open_in_memory().expect("store");
        cx.update(|app| {
            app.set_global(crate::app::Services::new(store.clone()));
            app.set_global(crate::app::SettingsGlobal(Arc::new(
                nekoterm_store::AppSettings::default(),
            )));
        });
        let panel = cx.add_window(AiPanel::new);

        let fp = ProviderFingerprint::new(
            AiProvider::OpenAiCompat,
            "http://localhost:11434/v1",
            "llama3.2",
        );

        panel
            .update(cx, |p, _w, cx| {
                // H5a: back-to-back commits synchronously share the same pre-minted thread ID.
                assert!(p.active_thread_id.is_none());
                p.persist_committed_messages(
                    "first prompt",
                    vec![UiChatMessage::user(
                        "first prompt".into(),
                        false,
                        false,
                        fp.clone(),
                    )],
                    cx,
                );
                let tid1 = p.active_thread_id.clone().expect("reserved synchronously");
                p.persist_committed_messages(
                    "second",
                    vec![UiChatMessage::assistant("reply".into(), vec![], fp.clone())],
                    cx,
                );
                assert_eq!(p.active_thread_id.as_deref(), Some(tid1.as_str()));

                // H5c: while loading_thread is set, execute_send is a no-op.
                p.loading_thread = Some(p.thread_gen);
                p.prompt.update(cx, |f, cx| f.set_text("hello", cx));
                p.execute_send(ActivePaneContext::default(), cx);
                assert!(p.in_flight.is_none());
                assert_eq!(p.prompt.read(cx).text(), "hello");

                // H5b: clear_history bumps thread_gen and clears loading_thread.
                let gen_before = p.thread_gen;
                p.set_pane_private(true, cx);
                // L4: clear_history while on a Private tab detaches active_thread_id without wiping DB.
                p.clear_history(cx);
                assert_ne!(p.thread_gen, gen_before);
                assert!(p.loading_thread.is_none());
                assert!(p.active_thread_id.is_none());
            })
            .unwrap();
        cx.run_until_parked();
        // Verify the previously persisted messages survived the Private-tab clear (L4).
        let threads = store.list_ai_threads(10).expect("threads");
        assert_eq!(threads.len(), 1);
        let msgs = store.load_ai_messages(&threads[0].id, 10).expect("msgs");
        assert_eq!(msgs.len(), 2);
    }
}
