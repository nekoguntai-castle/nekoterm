//! MCP Live Bridge Activity, Session Grants & Kill Switch dialog (`DialogKind::McpBridgeActivity`,
//! `Action::McpBridgeActivity`, and clicking the bottom status-bar `MCP · ...` pill).

use super::policy::{AuditDecision, GrantTarget, SessionGrantKey};
use crate::app::AppRequest;
use crate::ui::display::display_text;
use crate::ui::flex::LayoutExt;
use crate::ui::list::{SCROLLBAR_GUTTER, virtual_list};
use crate::ui::modal::{ModalKey, dialog_footer, dialog_key, modal_frame};
use crate::ui::palette::{self, hsla, text_on};
use crate::ui::scale::{R_CONTROL, T_BODY, T_CAPTION, T_SMALL};
use crate::ui::toast::ToastLevel;
use crate::ui::widgets::{Btn, message};
use gpui::{
    AnyElement, Context, ElementId, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, Styled, UniformListScrollHandle, Window, div,
    px,
};
use nekoterm_ipc::mcp_bridge::BridgeMode;
use std::sync::Arc;

const AUDIT_ROW_H: f32 = 30.0;
const AUDIT_LIST_MAX_H: f32 = 220.0;

fn audit_list_height(count: usize) -> f32 {
    (count as f32 * AUDIT_ROW_H).min(AUDIT_LIST_MAX_H)
}

/// Modal showing live MCP bridge status, active non-PROD session grants, recent sanitized tool
/// calls, and the one-click Kill Switch (`Disconnect & Stop Bridge`).
pub struct McpBridgeActivityDialog {
    focus: FocusHandle,
    scroll: UniformListScrollHandle,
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
                            Some(
                                div()
                                    .h(px(AUDIT_ROW_H))
                                    .pb(px(4.0))
                                    .pr(px(SCROLLBAR_GUTTER))
                                    .child(
                                        div()
                                            .size_full()
                                            .hbox_center()
                                            .justify_between()
                                            .gap(px(8.0))
                                            .px(px(8.0))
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
                    .child(format!("Recent activity ({audit_count})")),
            )
            .child(audit_section);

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
}
