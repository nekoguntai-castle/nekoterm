//! Danger confirmation dialog before SSH agent forwarding is enabled for a host.
//!
//! Default focus starts on Cancel, keys typed right as the dialog opens are swallowed, and the
//! dangerous allow buttons enforce a 500 ms [`AgentConsentGate`] (`QuietGate` over
//! [`DANGER_GRACE`]) so a keystroke or click that was already in flight cannot grant signing
//! access to the remote host.

use crate::agent_fwd::{Answer, allow_writes};
use crate::app::{AgentFwdTrustSpec, AppRequest};
use crate::confirm::{DANGER_GRACE, key_in_grace};
use crate::ui::flex::LayoutExt;
use crate::ui::modal::{ModalKey, dialog_key, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::widgets::{ButtonKind, button};
use gpui::{
    Context, EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement, KeyDownEvent,
    ParentElement, Render, Styled, Window, div, px,
};

/// 500 ms quiet-period gate for SSH agent forwarding consent.
/// Cancel (and Esc) always work at once; Allow once / Remember for this host require at least
/// `DANGER_GRACE` (500 ms) since open and since the last keystroke (or a post-pause arming key).
#[derive(Clone, Copy, Debug)]
pub struct AgentConsentGate {
    last_key: std::time::Instant,
    armed: bool,
}

impl AgentConsentGate {
    pub fn new(opened: std::time::Instant) -> Self {
        Self {
            last_key: opened,
            armed: false,
        }
    }

    fn quiet_at(&self, now: std::time::Instant) -> bool {
        now.saturating_duration_since(self.last_key) >= DANGER_GRACE
    }

    pub fn key(&mut self, now: std::time::Instant) {
        if self.quiet_at(now) {
            self.armed = true;
        }
        self.last_key = now.max(self.last_key);
    }

    pub fn allows(&self, allow_immediately: bool, now: std::time::Instant) -> bool {
        allow_immediately || self.armed || self.quiet_at(now)
    }
}

pub struct AgentFwdTrustDialog {
    spec: AgentFwdTrustSpec,
    gate: AgentConsentGate,
    focus: FocusHandle,
    cancel_focus: FocusHandle,
    skip_focus: FocusHandle,
    allow_once_focus: FocusHandle,
    remember_focus: FocusHandle,
    opened: std::time::Instant,
    answered: bool,
    _watch: gpui::Task<()>,
}

const WATCH_EVERY: std::time::Duration = std::time::Duration::from_millis(250);

impl EventEmitter<AppRequest> for AgentFwdTrustDialog {}

impl Focusable for AgentFwdTrustDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl AgentFwdTrustDialog {
    pub fn new(
        spec: AgentFwdTrustSpec,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AgentFwdTrustDialog {
        let cancel_focus = cx.focus_handle().tab_stop(true);
        // Default focus is Cancel: stray Enter or Space cannot enable agent forwarding.
        window.focus(&cancel_focus);
        let watch = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(WATCH_EVERY).await;
                let keep_going = this.update(cx, |d, cx| {
                    if d.answered || !d.spec.ask.reply.is_gone() {
                        return true;
                    }
                    d.answered = true;
                    cx.emit(AppRequest::CloseDialog);
                    false
                });
                if !keep_going.unwrap_or(false) {
                    break;
                }
            }
        });
        let opened = std::time::Instant::now();
        AgentFwdTrustDialog {
            spec,
            gate: AgentConsentGate::new(opened),
            focus: cx.focus_handle(),
            cancel_focus,
            skip_focus: cx.focus_handle().tab_stop(true),
            allow_once_focus: cx.focus_handle().tab_stop(true),
            remember_focus: cx.focus_handle().tab_stop(true),
            opened,
            answered: false,
            _watch: watch,
        }
    }

    fn answer(&mut self, a: Answer, window: &mut Window, cx: &mut Context<Self>) {
        if self.answered {
            return;
        }
        self.answered = true;
        if allow_writes(a, self.spec.ask.reply.is_gone()) {
            let allow = self.spec.allow.clone();
            allow(window, cx);
        }
        self.spec.ask.reply.send(a);
        cx.emit(AppRequest::CloseDialog);
    }

    fn danger_blocked(&self) -> bool {
        !self.gate.allows(false, std::time::Instant::now())
    }

    fn too_early_keyboard(&self, e: &gpui::ClickEvent) -> bool {
        e.is_keyboard() && crate::confirm::in_grace(self.opened, std::time::Instant::now())
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            self.answer(Answer::Cancel, window, cx);
            cx.stop_propagation();
        }
    }

    fn on_key_capture(&mut self, ev: &KeyDownEvent, _w: &mut Window, cx: &mut Context<Self>) {
        if ev.keystroke.key != "escape" {
            self.gate.key(std::time::Instant::now());
        }
        if key_in_grace(
            true,
            true,
            &ev.keystroke.key,
            self.opened,
            std::time::Instant::now(),
        ) {
            cx.stop_propagation();
        }
    }
}

impl Drop for AgentFwdTrustDialog {
    fn drop(&mut self) {
        self.spec.ask.reply.send(Answer::Cancel);
    }
}

impl Render for AgentFwdTrustDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        let title = crate::ui::display::display_text(&self.spec.ask.title, 80);
        let label = crate::ui::display::display_text(&self.spec.ask.label, 80);
        let key = crate::ui::display::display_text(&self.spec.ask.key, 80);
        let endpoint = crate::ui::display::display_text(&self.spec.ask.endpoint, 120);
        let body = div()
            .vbox()
            .gap(px(8.0))
            .text_color(hsla(p.text))
            .child(div().child(format!(
                "The bookmark \"{title}\" ({label}) is set to forward your local SSH agent. Anyone with access to your forwarded socket on that server (including root) can sign authentication requests using every key loaded in your local SSH agent while this session is active."
            )))
            .child(div().text_color(hsla(p.text_dim)).child(
                "Allow agent forwarding only for a host you trust. Your remembered decision is bound to this host key fingerprint: if the host presents another key, NekoTerm asks again.",
            ))
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(hsla(p.text_dim))
                    .child(format!("Host: {label}   •   Host key: {key}")),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(hsla(p.text_dim))
                    .child(format!("Local agent: {endpoint}")),
            );
        let footer = div()
            .flex()
            .flex_wrap()
            .gap(px(8.0))
            .child(
                button(
                    "agent-fwd-cancel",
                    "Cancel",
                    ButtonKind::Secondary,
                    true,
                    &p,
                    cx.listener(|this, e: &gpui::ClickEvent, window, cx| {
                        if !this.too_early_keyboard(e) {
                            this.answer(Answer::Cancel, window, cx)
                        }
                    }),
                )
                .track_focus(&self.cancel_focus),
            )
            .child(
                button(
                    "agent-fwd-skip",
                    "Skip forwarding",
                    ButtonKind::Secondary,
                    true,
                    &p,
                    cx.listener(|this, e: &gpui::ClickEvent, window, cx| {
                        if !this.too_early_keyboard(e) {
                            this.answer(Answer::SkipForwarding, window, cx)
                        }
                    }),
                )
                .track_focus(&self.skip_focus),
            )
            .child(
                button(
                    "agent-fwd-allow-once",
                    "Allow once",
                    ButtonKind::Danger,
                    true,
                    &p,
                    cx.listener(|this, _e: &gpui::ClickEvent, window, cx| {
                        if !this.danger_blocked() {
                            this.answer(Answer::AllowOnce, window, cx)
                        }
                    }),
                )
                .track_focus(&self.allow_once_focus),
            )
            .child(
                button(
                    "agent-fwd-remember",
                    "Remember for this host",
                    ButtonKind::Danger,
                    true,
                    &p,
                    cx.listener(|this, _e: &gpui::ClickEvent, window, cx| {
                        if !this.danger_blocked() {
                            this.answer(Answer::RememberForHost, window, cx)
                        }
                    }),
                )
                .track_focus(&self.remember_focus),
            )
            .into_any_element();
        div()
            .id("agent-fwd-trust-dialog")
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::on_key_capture))
            .on_key_down(cx.listener(Self::on_key))
            .child(modal_frame(
                &p,
                window,
                "Allow SSH agent forwarding?",
                660.0,
                body.into_any_element(),
                Some(footer),
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn consent_gate_blocks_danger_actions_for_500ms_and_across_typing() {
        let t0 = Instant::now();
        let mut g = AgentConsentGate::new(t0);
        let ms = |n| t0 + Duration::from_millis(n);

        assert!(g.allows(true, t0), "cancel always works");
        assert!(!g.allows(false, ms(499)));
        assert!(g.allows(false, ms(500)));

        // Typing at 400ms pushes the quiet window out by another 500ms.
        g.key(ms(400));
        assert!(!g.allows(false, ms(500)));
        assert!(!g.allows(false, ms(899)));
        assert!(g.allows(false, ms(900)));
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn dialog_defaults_focus_to_cancel_and_cancels_on_close(cx: &mut gpui::TestAppContext) {
        use futures::channel::oneshot;
        let (tx, mut rx) = oneshot::channel();
        let ask = crate::agent_fwd::AskRequest {
            key: "SHA256:testfingerprint".into(),
            title: "prod".into(),
            label: "prod.example:22".into(),
            endpoint: "\"/tmp/agent.sock\"".into(),
            reply: crate::agent_fwd::AskReply::new(tx),
        };
        let spec = AgentFwdTrustSpec {
            ask,
            allow: std::rc::Rc::new(|_, _| {}),
        };
        let (dialog, cx) =
            cx.add_window_view(|window, cx| AgentFwdTrustDialog::new(spec, window, cx));
        cx.run_until_parked();
        let focused = cx.update(|w, app| w.focused(app));
        dialog.read_with(cx, |d, _| {
            assert_eq!(focused, Some(d.cancel_focus.clone()));
            assert!(!d.gate.allows(false, d.opened + Duration::from_millis(100)));
            assert!(d.gate.allows(false, d.opened + Duration::from_millis(500)));
        });
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(rx.try_recv(), Ok(Some(Answer::Cancel)));
    }
}
