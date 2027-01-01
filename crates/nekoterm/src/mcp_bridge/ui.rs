//! MCP Live Bridge Activity, Session Grants, Per-Tool Toggles, Client Config Snippets,
//! JSON Trace Inspector & Kill Switch dialog (`DialogKind::McpBridgeActivity`,
//! `Action::McpBridgeActivity`, and clicking the bottom status-bar `MCP · ...` pill).

use super::policy::{AuditDecision, GrantTarget, SessionGrantKey};
use crate::app::AppRequest;
use crate::dialogs::dialog_root_close;
use crate::ui::display::display_text;
use crate::ui::flex::LayoutExt;
use crate::ui::list::{SCROLLBAR_GUTTER, virtual_list};
use crate::ui::modal::{dialog_footer, modal_frame};
use crate::ui::palette::{self, hsla, text_on};
use crate::ui::scale::{R_CONTROL, T_BODY, T_CAPTION, T_SMALL};
use crate::ui::scroll::scroll_container;
use crate::ui::toast::ToastLevel;
use crate::ui::widgets::{Btn, message};
use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, ClipboardItem, Context, ElementId, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, MouseButton, ParentElement, Render, ScrollHandle, Styled,
    UniformListScrollHandle, Window, div, px,
};
use nekoterm_core::mcp::BRIDGE_TOGGLEABLE_TOOLS;
use nekoterm_ipc::mcp_bridge::BridgeMode;
use serde_json::json;
use std::sync::Arc;

const AUDIT_ROW_H: f32 = 30.0;
const AUDIT_LIST_MAX_H: f32 = 180.0;

fn audit_list_height(count: usize) -> f32 {
    (count as f32 * AUDIT_ROW_H).min(AUDIT_LIST_MAX_H)
}

/// External MCP client targets supported by the ready-to-copy config snippet generator.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum McpClientTarget {
    #[default]
    ClaudeDesktop,
    Cursor,
    VsCode,
}

impl McpClientTarget {
    pub const ALL: [Self; 3] = [Self::ClaudeDesktop, Self::Cursor, Self::VsCode];

    pub fn label(self) -> &'static str {
        match self {
            Self::ClaudeDesktop => "Claude Desktop",
            Self::Cursor => "Cursor",
            Self::VsCode => "VS Code",
        }
    }

    pub fn config_path_hint(self) -> &'static str {
        match self {
            Self::ClaudeDesktop => "claude_desktop_config.json",
            Self::Cursor => ".cursor/mcp.json",
            Self::VsCode => ".vscode/mcp.json",
        }
    }
}

/// Resolve the current NekoTerm executable path for client config snippets (never embeds secrets).
pub fn resolved_nekoterm_command() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(str::to_string))
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
        .unwrap_or_else(|| {
            if cfg!(windows) {
                "nekoterm.exe".to_string()
            } else {
                "nekoterm".to_string()
            }
        })
}

/// Generate a valid, pretty-printed, secret-free MCP client JSON configuration snippet.
pub fn client_config_snippet(target: McpClientTarget, command: &str) -> String {
    let val = match target {
        McpClientTarget::ClaudeDesktop | McpClientTarget::Cursor => json!({
            "mcpServers": {
                "nekoterm": {
                    "command": command,
                    "args": ["--mcp"]
                }
            }
        }),
        McpClientTarget::VsCode => json!({
            "servers": {
                "nekoterm": {
                    "type": "stdio",
                    "command": command,
                    "args": ["--mcp"]
                }
            }
        }),
    };
    serde_json::to_string_pretty(&val).unwrap_or_else(|_| "{}".to_string())
}

/// Modal showing live MCP bridge status, active non-PROD session grants, client config snippets,
/// per-tool enable/disable toggles, recent sanitized tool calls with an expandable JSON Trace
/// Inspector, and the one-click Kill Switch (`Disconnect & Stop Bridge`).
pub struct McpBridgeActivityDialog {
    focus: FocusHandle,
    scroll: UniformListScrollHandle,
    body_scroll: ScrollHandle,
    trace_req_scroll: ScrollHandle,
    trace_resp_scroll: ScrollHandle,
    show_snippets: bool,
    snippet_target: McpClientTarget,
    show_tools: bool,
    selected_audit_id: Option<u64>,
    cached_command: String,
}

impl EventEmitter<AppRequest> for McpBridgeActivityDialog {}

impl Focusable for McpBridgeActivityDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl McpBridgeActivityDialog {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus);
        Self {
            focus,
            scroll: UniformListScrollHandle::new(),
            body_scroll: ScrollHandle::new(),
            trace_req_scroll: ScrollHandle::new(),
            trace_resp_scroll: ScrollHandle::new(),
            show_snippets: false,
            snippet_target: McpClientTarget::ClaudeDesktop,
            show_tools: false,
            selected_audit_id: None,
            cached_command: resolved_nekoterm_command(),
        }
    }

    fn remove_grant(&mut self, key: SessionGrantKey, cx: &mut Context<Self>) {
        super::remove_session_grant(&key, cx);
        cx.notify();
    }

    fn toggle_audit_selection(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.selected_audit_id == Some(id) {
            self.selected_audit_id = None;
        } else {
            self.selected_audit_id = Some(id);
        }
        cx.notify();
    }

    fn copy_snippet(&mut self, cx: &mut Context<Self>) {
        let snippet = client_config_snippet(self.snippet_target, &self.cached_command);
        cx.write_to_clipboard(ClipboardItem::new_string(snippet));
        cx.emit(AppRequest::Toast(
            ToastLevel::Success,
            format!("Copied {} MCP config snippet.", self.snippet_target.label()),
        ));
    }

    fn trigger_kill_switch(&mut self, cx: &mut Context<Self>) {
        super::kill_switch(cx);
        cx.emit(AppRequest::Toast(
            ToastLevel::Info,
            "Live MCP bridge stopped and all clients disconnected.".into(),
        ));
        cx.notify();
    }
}

fn mode_label(mode: BridgeMode) -> &'static str {
    match mode {
        BridgeMode::Off => "Off",
        BridgeMode::Read => "Read-only",
        BridgeMode::Act => "Read + Act",
    }
}

fn grant_scope_label(key: &SessionGrantKey) -> String {
    let target = match key.target {
        GrantTarget::Bookmark(_) => "Bookmark",
        GrantTarget::Pane(_) => "Pane",
    };
    format!("{} · {target}", key.scope.label())
}

impl Render for McpBridgeActivityDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        let snap = super::activity_snapshot(cx);

        let mode_pill_bg = match snap.mode {
            BridgeMode::Off => p.hover,
            BridgeMode::Read => p.accent,
            BridgeMode::Act => p.warn,
        };
        let mode_pill_fg = match snap.mode {
            BridgeMode::Off => p.text_dim,
            BridgeMode::Read | BridgeMode::Act => text_on(mode_pill_bg),
        };

        let status_card = div()
            .vbox()
            .gap(px(6.0))
            .p(px(10.0))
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
                            .hbox_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .text_size(px(T_BODY))
                                    .text_color(hsla(p.text))
                                    .child("Bridge mode"),
                            )
                            .child(
                                div()
                                    .px(px(6.0))
                                    .py(px(2.0))
                                    .rounded(px(R_CONTROL))
                                    .bg(hsla(mode_pill_bg))
                                    .text_size(px(T_CAPTION))
                                    .text_color(hsla(mode_pill_fg))
                                    .child(mode_label(snap.mode)),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.text_dim))
                            .child(format!(
                                "{} client(s) · {} pending approval(s)",
                                snap.client_count, snap.pending_approvals
                            )),
                    ),
            )
            .child(
                div()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child(if snap.block_prod_act {
                        "PROD hosts: MCP actions blocked (never prompt). Change in Settings > AI assistant."
                    } else {
                        "PROD hosts: always require per-call Prod Shield approval (never auto-granted)."
                    }),
            );

        // Collapsible Client Config Snippet Generator card.
        let mut snippet_section = div()
            .vbox()
            .gap(px(6.0))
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
                            .text_size(px(T_SMALL))
                            .text_color(hsla(p.text))
                            .child("Connect external MCP clients"),
                    )
                    .child(
                        Btn::ghost(
                            "mcp-snippets-toggle",
                            if self.show_snippets {
                                "Hide config JSON"
                            } else {
                                "Show config JSON"
                            },
                            &p,
                        )
                        .on(cx.listener(|this, _e, _w, cx| {
                            this.show_snippets = !this.show_snippets;
                            cx.notify();
                        })),
                    ),
            );
        if self.show_snippets {
            let mut tab_bar = div().hbox_center().gap(px(4.0));
            for target in McpClientTarget::ALL {
                let active = self.snippet_target == target;
                let btn = if active {
                    Btn::primary(
                        ElementId::Name(format!("mcp-snip-tab-{}", target.label()).into()),
                        target.label(),
                        &p,
                    )
                } else {
                    Btn::secondary(
                        ElementId::Name(format!("mcp-snip-tab-{}", target.label()).into()),
                        target.label(),
                        &p,
                    )
                };
                tab_bar = tab_bar.child(btn.on(cx.listener(move |this, _e, _w, cx| {
                    this.snippet_target = target;
                    cx.notify();
                })));
            }
            let snippet_text = client_config_snippet(self.snippet_target, &self.cached_command);
            snippet_section = snippet_section
                .child(
                    div()
                        .hbox_center()
                        .justify_between()
                        .gap(px(6.0))
                        .child(tab_bar)
                        .child(
                            Btn::secondary("mcp-snip-copy", "Copy JSON", &p)
                                .on(cx.listener(|this, _e, _w, cx| this.copy_snippet(cx))),
                        ),
                )
                .child(
                    div()
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(p.text_dim))
                        .child(format!(
                            "Add to {} (no credentials or API keys included):",
                            self.snippet_target.config_path_hint()
                        )),
                )
                .child(
                    div()
                        .p(px(6.0))
                        .rounded(px(R_CONTROL))
                        .border_1()
                        .border_color(hsla(p.border))
                        .bg(hsla(p.panel))
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(p.text))
                        .child(snippet_text),
                );
        }

        // Collapsible Per-Tool Enable/Disable Toggles.
        let disabled_count = snap.disabled_tools.len();
        let mut tools_section = div()
            .vbox()
            .gap(px(6.0))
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
                    .child(div().text_size(px(T_SMALL)).text_color(hsla(p.text)).child(
                        if disabled_count == 0 {
                            "Built-in MCP tools (all enabled)".to_string()
                        } else {
                            format!("Built-in MCP tools ({disabled_count} disabled)")
                        },
                    ))
                    .child(
                        Btn::ghost(
                            "mcp-bridge-tools-toggle",
                            if self.show_tools {
                                "Hide tools"
                            } else {
                                "Configure tools"
                            },
                            &p,
                        )
                        .on(cx.listener(|this, _e, _w, cx| {
                            this.show_tools = !this.show_tools;
                            cx.notify();
                        })),
                    ),
            );
        if self.show_tools {
            let mut chips = div().hbox().flex_wrap().gap(px(4.0));
            for (ti, &(tool_name, group, _label)) in BRIDGE_TOGGLEABLE_TOOLS.iter().enumerate() {
                let is_disabled = snap.disabled_tools.iter().any(|t| t == tool_name);
                let chip_label = if is_disabled {
                    format!("Off · {tool_name} ({group})")
                } else {
                    format!("On · {tool_name} ({group})")
                };
                let chip = if is_disabled {
                    Btn::ghost(
                        ElementId::Name(format!("mcp-tool-tog-{ti}").into()),
                        chip_label,
                        &p,
                    )
                } else {
                    Btn::secondary(
                        ElementId::Name(format!("mcp-tool-tog-{ti}").into()),
                        chip_label,
                        &p,
                    )
                };
                chips = chips.child(chip.on(cx.listener(move |_this, _e, _w, cx| {
                    super::toggle_bridge_tool_disabled(tool_name, cx);
                    cx.notify();
                })));
            }
            tools_section = tools_section
                .child(
                    div()
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(p.text_dim))
                        .child("Click a tool to disable or re-enable it. Changes notify connected MCP clients immediately."),
                )
                .child(chips);
        }

        let mut grants_section = div().vbox().gap(px(6.0)).child(
            div()
                .text_size(px(T_SMALL))
                .text_color(hsla(p.text))
                .child(format!("Active session grants ({})", snap.grants.len())),
        );

        if snap.grants.is_empty() {
            grants_section =
                grants_section.child(message("No active non-PROD session grants.", p.text_dim));
        } else {
            for (idx, grant) in snap.grants.iter().enumerate() {
                let key = grant.key.clone();
                grants_section = grants_section.child(
                    div()
                        .hbox_center()
                        .justify_between()
                        .gap(px(8.0))
                        .px(px(8.0))
                        .py(px(6.0))
                        .rounded(px(R_CONTROL))
                        .border_1()
                        .border_color(hsla(p.border))
                        .bg(hsla(p.input_bg))
                        .child(
                            div()
                                .hbox_center()
                                .gap(px(6.0))
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .px(px(5.0))
                                        .py(px(1.0))
                                        .rounded(px(R_CONTROL))
                                        .bg(hsla(p.hover))
                                        .text_size(px(T_CAPTION))
                                        .text_color(hsla(p.text_dim))
                                        .child(grant_scope_label(&grant.key)),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(T_SMALL))
                                        .text_color(hsla(p.text))
                                        .child(display_text(&grant.label, 80)),
                                ),
                        )
                        .child(
                            Btn::secondary(
                                ElementId::Name(format!("mcp-grant-remove-{idx}").into()),
                                "Remove",
                                &p,
                            )
                            .on(cx.listener(
                                move |this, _e, _w, cx| {
                                    this.remove_grant(key.clone(), cx);
                                },
                            )),
                        ),
                );
            }
        }

        let selected_entry = self
            .selected_audit_id
            .and_then(|sel_id| snap.audit.iter().find(|e| e.id == sel_id).cloned());
        let selected_id = self.selected_audit_id;
        let me = cx.entity();
        let audit_count = snap.audit.len();
        let audit_section: AnyElement = if audit_count == 0 {
            div()
                .id("mcp-activity-scroll")
                .child(message(
                    "No MCP bridge actions recorded in this session yet.",
                    p.text_dim,
                ))
                .into_any_element()
        } else {
            let audit = Arc::new(snap.audit);
            let vlist = virtual_list(
                "mcp-activity-scroll",
                audit_count,
                &self.scroll,
                &p,
                move |range, _w, _cx| {
                    range
                        .filter_map(|ix| {
                            let entry = audit.get(ix)?;
                            let entry_id = entry.id;
                            let is_selected = selected_id == Some(entry_id);
                            let (pill_bg, pill_fg) = match entry.decision {
                                AuditDecision::Allowed
                                | AuditDecision::Approved
                                | AuditDecision::Granted => (p.accent, text_on(p.accent)),
                                AuditDecision::Denied | AuditDecision::TimedOut => {
                                    (p.hover, p.text)
                                }
                                AuditDecision::Blocked
                                | AuditDecision::Revoked
                                | AuditDecision::Error => (p.danger, text_on(p.danger)),
                            };
                            let me_click = me.clone();
                            let has_trace =
                                entry.request_json.is_some() || entry.response_json.is_some();
                            Some(
                                div()
                                    .h(px(AUDIT_ROW_H))
                                    .pb(px(4.0))
                                    .pr(px(SCROLLBAR_GUTTER))
                                    .child(
                                        div()
                                            .id(ElementId::Name(
                                                format!("mcp-audit-row-{entry_id}").into(),
                                            ))
                                            .size_full()
                                            .hbox_center()
                                            .justify_between()
                                            .gap(px(8.0))
                                            .px(px(8.0))
                                            .rounded(px(R_CONTROL))
                                            .border_1()
                                            .border_color(hsla(if is_selected {
                                                p.accent
                                            } else {
                                                p.border
                                            }))
                                            .bg(hsla(if is_selected {
                                                p.raised
                                            } else {
                                                p.input_bg
                                            }))
                                            .cursor_pointer()
                                            .on_mouse_down(MouseButton::Left, move |_e, _w, cx| {
                                                me_click.update(cx, |this, cx| {
                                                    this.toggle_audit_selection(entry_id, cx);
                                                });
                                            })
                                            .child(
                                                div()
                                                    .hbox_center()
                                                    .gap(px(6.0))
                                                    .flex_1()
                                                    .min_w_0()
                                                    .child(
                                                        div()
                                                            .flex_none()
                                                            .text_size(px(T_CAPTION))
                                                            .text_color(hsla(p.text))
                                                            .child(display_text(&entry.tool, 32)),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .truncate()
                                                            .text_size(px(T_CAPTION))
                                                            .text_color(hsla(p.text_dim))
                                                            .child(display_text(
                                                                &entry.target_summary,
                                                                96,
                                                            )),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .hbox_center()
                                                    .gap(px(6.0))
                                                    .flex_none()
                                                    .when(has_trace, |d| {
                                                        d.child(
                                                            div()
                                                                .text_size(px(T_CAPTION))
                                                                .text_color(hsla(p.accent))
                                                                .child(if is_selected {
                                                                    "JSON ▾"
                                                                } else {
                                                                    "JSON ▸"
                                                                }),
                                                        )
                                                    })
                                                    .child(
                                                        div()
                                                            .px(px(5.0))
                                                            .py(px(1.0))
                                                            .rounded(px(R_CONTROL))
                                                            .bg(hsla(pill_bg))
                                                            .text_size(px(T_CAPTION))
                                                            .text_color(hsla(pill_fg))
                                                            .child(entry.decision.label()),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(T_CAPTION))
                                                            .text_color(hsla(p.text_dim))
                                                            .child(format!(
                                                                "{} ms",
                                                                entry.duration_ms
                                                            )),
                                                    ),
                                            ),
                                    )
                                    .into_any_element(),
                            )
                        })
                        .collect()
                },
            );
            div()
                .flex_shrink()
                .min_h(px(60.0))
                .h(px(audit_list_height(audit_count)))
                .w_full()
                .child(vlist)
                .into_any_element()
        };

        let trace_inspector: Option<AnyElement> = selected_entry.map(|entry| {
            let req_text = entry
                .request_json
                .clone()
                .unwrap_or_else(|| "(no request payload recorded)".into());
            let resp_text = entry
                .response_json
                .clone()
                .unwrap_or_else(|| "(no response payload recorded)".into());
            let combined_trace = format!(
                "// tool: {} ({})\n// request:\n{}\n\n// response:\n{}\n",
                entry.tool,
                entry.decision.label(),
                req_text,
                resp_text
            );
            div()
                .vbox()
                .gap(px(6.0))
                .p(px(8.0))
                .rounded(px(R_CONTROL))
                .border_1()
                .border_color(hsla(p.accent))
                .bg(hsla(p.panel))
                .child(
                    div()
                        .hbox_center()
                        .justify_between()
                        .gap(px(6.0))
                        .child(
                            div()
                                .text_size(px(T_CAPTION))
                                .text_color(hsla(p.text))
                                .child(format!(
                                    "JSON Trace Inspector · {}",
                                    display_text(&entry.tool, 40)
                                )),
                        )
                        .child(
                            div()
                                .hbox()
                                .gap(px(4.0))
                                .child(Btn::secondary("mcp-trace-copy", "Copy trace JSON", &p).on(
                                    cx.listener(move |_this, _e, _w, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            combined_trace.clone(),
                                        ));
                                        cx.emit(AppRequest::Toast(
                                            ToastLevel::Success,
                                            "Copied sanitized MCP trace JSON.".into(),
                                        ));
                                    }),
                                ))
                                .child(Btn::ghost("mcp-trace-close", "Hide", &p).on(cx.listener(
                                    |this, _e, _w, cx| {
                                        this.selected_audit_id = None;
                                        cx.notify();
                                    },
                                ))),
                        ),
                )
                .child(
                    div()
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(p.text_dim))
                        .child("Request JSON (sanitized, capped at 4 KiB)"),
                )
                .child(
                    scroll_container("mcp-trace-req", &self.trace_req_scroll, &p)
                        .max_h(px(120.0))
                        .p(px(6.0))
                        .rounded(px(R_CONTROL))
                        .border_1()
                        .border_color(hsla(p.border))
                        .bg(hsla(p.input_bg))
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(p.text))
                        .child(req_text),
                )
                .child(
                    div()
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(p.text_dim))
                        .child("Response JSON (sanitized, capped at 4 KiB)"),
                )
                .child(
                    scroll_container("mcp-trace-resp", &self.trace_resp_scroll, &p)
                        .max_h(px(120.0))
                        .p(px(6.0))
                        .rounded(px(R_CONTROL))
                        .border_1()
                        .border_color(hsla(p.border))
                        .bg(hsla(p.input_bg))
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(p.text))
                        .child(resp_text),
                )
                .into_any_element()
        });

        let mut body = scroll_container("mcp-activity-body", &self.body_scroll, &p)
            .vbox()
            .flex_1()
            .min_h_0()
            .gap(px(10.0))
            .child(status_card)
            .child(snippet_section)
            .child(tools_section)
            .child(grants_section)
            .child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text))
                    .child(format!(
                        "Recent activity ({audit_count}) — click a row to inspect JSON"
                    )),
            )
            .child(audit_section);

        if let Some(inspector) = trace_inspector {
            body = body.child(inspector);
        }

        let can_kill = snap.mode != BridgeMode::Off
            || snap.client_count > 0
            || !snap.grants.is_empty()
            || snap.pending_approvals > 0;

        let footer = dialog_footer()
            .child(
                Btn::secondary("mcp-activity-close", "Close", &p)
                    .on(cx.listener(|_this, _e, _w, cx| cx.emit(AppRequest::CloseDialog))),
            )
            .child(
                Btn::danger("mcp-bridge-kill-switch", "Disconnect & Stop Bridge", &p)
                    .enabled(can_kill)
                    .on(cx.listener(move |this, _e, _w, cx| {
                        if can_kill {
                            this.trigger_kill_switch(cx);
                        }
                    })),
            )
            .into_any_element();

        dialog_root_close("mcp-bridge-activity-dialog", &self.focus, cx).child(modal_frame(
            &p,
            window,
            "MCP Live Bridge Activity",
            660.0,
            body.into_any_element(),
            Some(footer),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_list_height_grows_per_row_and_caps_at_max() {
        assert_eq!(audit_list_height(0), 0.0);
        assert_eq!(audit_list_height(1), AUDIT_ROW_H);
        assert_eq!(audit_list_height(5), 5.0 * AUDIT_ROW_H);
        assert_eq!(audit_list_height(100), AUDIT_LIST_MAX_H);
    }

    #[test]
    fn client_config_snippets_are_valid_json_for_all_targets() {
        for target in McpClientTarget::ALL {
            let text = client_config_snippet(target, "/usr/local/bin/nekoterm");
            let v: serde_json::Value = serde_json::from_str(&text).expect("valid json");
            match target {
                McpClientTarget::ClaudeDesktop | McpClientTarget::Cursor => {
                    assert_eq!(
                        v["mcpServers"]["nekoterm"]["command"],
                        "/usr/local/bin/nekoterm"
                    );
                    assert_eq!(v["mcpServers"]["nekoterm"]["args"][0], "--mcp");
                }
                McpClientTarget::VsCode => {
                    assert_eq!(v["servers"]["nekoterm"]["type"], "stdio");
                    assert_eq!(
                        v["servers"]["nekoterm"]["command"],
                        "/usr/local/bin/nekoterm"
                    );
                    assert_eq!(v["servers"]["nekoterm"]["args"][0], "--mcp");
                }
            }
        }
    }
}
