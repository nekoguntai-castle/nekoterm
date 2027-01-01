//! Danger confirmation dialog before SSH agent forwarding is enabled for a host.
//!
//! Default focus starts on Cancel, keys typed right as the dialog opens are swallowed, and the
//! dangerous allow buttons enforce a 500 ms [`QuietGate`] over [`DANGER_GRACE`] so a keystroke or
//! click that was already in flight cannot grant signing access to the remote host.

use crate::agent_fwd::{Answer, allow_writes};
use crate::app::{AgentFwdTrustSpec, AppRequest};
use crate::confirm::{
    DANGER_GRACE, GateButton, QuietGate, WatchPoll, keyboard_click_in_grace, trust_consent_body,
    trust_key_capture, watch_request_gone,
};
use crate::ui::modal::{ModalKey, dialog_footer, dialog_key, modal_frame};
use crate::ui::palette;
use crate::ui::widgets::Btn;
use gpui::{
    Context, EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement, KeyDownEvent,
    ParentElement, Render, Styled, Window, div,
};

pub struct AgentFwdTrustDialog {
    spec: AgentFwdTrustSpec,
    gate: QuietGate,
    focus: FocusHandle,
    cancel_focus: FocusHandle,
    skip_focus: FocusHandle,
    allow_once_focus: FocusHandle,
    remember_focus: FocusHandle,
    opened: std::time::Instant,
    answered: bool,
    _watch: gpui::Task<()>,
}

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
        let watch = watch_request_gone(cx, |d| {
            if d.answered {
                return WatchPoll::Stop;
            }
            if !d.spec.ask.reply.is_gone() {
                return WatchPoll::Wait;
            }
            d.answered = true;
            WatchPoll::Close
        });
        let opened = std::time::Instant::now();
        AgentFwdTrustDialog {
            spec,
            gate: QuietGate::with_duration(true, opened, DANGER_GRACE),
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
        !self
            .gate
            .allows(GateButton::Confirm, std::time::Instant::now())
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            self.answer(Answer::Cancel, window, cx);
            cx.stop_propagation();
        }
    }

    fn on_key_capture(&mut self, ev: &KeyDownEvent, _w: &mut Window, cx: &mut Context<Self>) {
        trust_key_capture(ev, self.opened, Some(&mut self.gate), cx);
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
        let body = trust_consent_body(
            format!(
                "The bookmark \"{title}\" ({label}) is set to forward your local SSH agent. Anyone with access to your forwarded socket on that server (including root) can sign authentication requests using every key loaded in your local SSH agent while this session is active."
            ),
            "Allow agent forwarding only for a host you trust. Your remembered decision is bound to this host key fingerprint: if the host presents another key, NekoTerm asks again.",
            [
                format!("Host: {label}   •   Host key: {key}"),
                format!("Local agent: {endpoint}"),
            ],
            &p,
        );
        let footer = dialog_footer()
            .flex_wrap()
            .child(
                Btn::secondary("agent-fwd-cancel", "Cancel", &p)
                    .on(cx.listener(|this, e: &gpui::ClickEvent, window, cx| {
                        if !keyboard_click_in_grace(e, this.opened) {
                            this.answer(Answer::Cancel, window, cx)
                        }
                    }))
                    .track_focus(&self.cancel_focus),
            )
            .child(
                Btn::secondary("agent-fwd-skip", "Skip forwarding", &p)
                    .on(cx.listener(|this, e: &gpui::ClickEvent, window, cx| {
                        if !keyboard_click_in_grace(e, this.opened) {
                            this.answer(Answer::SkipForwarding, window, cx)
                        }
                    }))
                    .track_focus(&self.skip_focus),
            )
            .child(
                Btn::danger("agent-fwd-allow-once", "Allow once", &p)
                    .on(cx.listener(|this, _e: &gpui::ClickEvent, window, cx| {
                        if !this.danger_blocked() {
                            this.answer(Answer::AllowOnce, window, cx)
                        }
                    }))
                    .track_focus(&self.allow_once_focus),
            )
            .child(
                Btn::danger("agent-fwd-remember", "Remember for this host", &p)
                    .on(cx.listener(|this, _e: &gpui::ClickEvent, window, cx| {
                        if !this.danger_blocked() {
                            this.answer(Answer::RememberForHost, window, cx)
                        }
                    }))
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
        let mut g = QuietGate::with_duration(true, t0, DANGER_GRACE);
        let ms = |n| t0 + Duration::from_millis(n);

        assert!(g.allows(GateButton::Cancel, t0), "cancel always works");
        assert!(!g.allows(GateButton::Confirm, ms(499)));
        assert!(g.allows(GateButton::Confirm, ms(500)));

        // Typing at 400ms pushes the quiet window out by another 500ms.
        g.key(ms(400));
        assert!(!g.allows(GateButton::Confirm, ms(500)));
        assert!(!g.allows(GateButton::Confirm, ms(899)));
        assert!(g.allows(GateButton::Confirm, ms(900)));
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
            assert!(
                !d.gate
                    .allows(GateButton::Confirm, d.opened + Duration::from_millis(100))
            );
            assert!(
                d.gate
                    .allows(GateButton::Confirm, d.opened + Duration::from_millis(500))
            );
        });
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(rx.try_recv(), Ok(Some(Answer::Cancel)));
    }
}
