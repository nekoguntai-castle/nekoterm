//! MCP Live Bridge Activity, Session Grants & Kill Switch dialog (`DialogKind::McpBridgeActivity`,
//! `Action::McpBridgeActivity`, and clicking the bottom status-bar `MCP · ...` pill).

use super::policy::{AuditDecision, GrantTarget, SessionGrantKey};
use crate::app::AppRequest;
use crate::ui::display::display_text;
use crate::ui::flex::LayoutExt;
use crate::ui::modal::{ModalKey, dialog_footer, dialog_key, modal_frame};
use crate::ui::palette::{self, hsla, text_on};
use crate::ui::scale::{R_CONTROL, T_BODY, T_CAPTION, T_SMALL};
use crate::ui::scroll::scroll_container;
use crate::ui::toast::ToastLevel;
use crate::ui::widgets::{Btn, message};
use gpui::{
    Context, ElementId, EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement,
    KeyDownEvent, ParentElement, Render, ScrollHandle, Styled, Window, div, px,
};
use nekoterm_ipc::mcp_bridge::BridgeMode;

/// Modal showing live MCP bridge status, active non-PROD session grants, recent sanitized tool
/// calls, and the one-click Kill Switch (`Disconnect & Stop Bridge`).
pub struct McpBridgeActivityDialog {
    focus: FocusHandle,
    scroll: ScrollHandle,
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
            scroll: ScrollHandle::new(),
        }
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(dialog_key(ev, window, cx), Some(ModalKey::Cancel)) {
            cx.emit(AppRequest::CloseDialog);
            cx.stop_propagation();
        }
    }

    fn remove_grant(&mut self, key: SessionGrantKey, cx: &mut Context<Self>) {
        super::remove_session_grant(&key, cx);
        cx.notify();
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

        let mut audit_list = div().vbox().gap(px(4.0));
        if snap.audit.is_empty() {
            audit_list = audit_list.child(message(
                "No MCP bridge actions recorded in this session yet.",
                p.text_dim,
            ));
        } else {
            for entry in &snap.audit {
                let (pill_bg, pill_fg) = match entry.decision {
                    AuditDecision::Allowed | AuditDecision::Approved | AuditDecision::Granted => {
                        (p.accent, text_on(p.accent))
                    }
                    AuditDecision::Denied | AuditDecision::TimedOut => (p.hover, p.text),
                    AuditDecision::Blocked | AuditDecision::Revoked | AuditDecision::Error => {
                        (p.danger, text_on(p.danger))
                    }
                };
                audit_list = audit_list.child(
                    div()
                        .hbox_center()
                        .justify_between()
                        .gap(px(8.0))
                        .px(px(8.0))
                        .py(px(4.0))
                        .rounded(px(R_CONTROL))
                        .bg(hsla(p.input_bg))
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
                                        .child(display_text(&entry.target_summary, 96)),
                                ),
                        )
                        .child(
                            div()
                                .hbox_center()
                                .gap(px(6.0))
                                .flex_none()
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
                                        .child(format!("{} ms", entry.duration_ms)),
                                ),
                        ),
                );
            }
        }

        let body = div()
            .vbox()
            .flex_1()
            .min_h_0()
            .gap(px(10.0))
            .child(status_card)
            .child(grants_section)
            .child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text))
                    .child(format!("Recent activity ({})", snap.audit.len())),
            )
            .child(
                scroll_container("mcp-activity-scroll", &self.scroll, &p)
                    .flex_1()
                    .min_h_0()
                    .max_h(px(220.0))
                    .child(audit_list),
            );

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

        div()
            .id("mcp-bridge-activity-dialog")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .child(modal_frame(
                &p,
                window,
                "MCP Live Bridge Activity",
                620.0,
                body.into_any_element(),
                Some(footer),
            ))
    }
}
