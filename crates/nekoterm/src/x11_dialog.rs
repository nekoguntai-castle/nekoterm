//! The question before the first trusted X11 forward to a host: a danger dialog with three
//! answers (cancel the connection, restricted this time, allow trusted for this host key). Built
//! like `confirm::ConfirmDialog`: it starts on Cancel, ignores keys typed before it could be seen,
//! and is answered by its buttons only. Closing it any other way (Esc, the pane closing) cancels.

use crate::app::{AppRequest, X11TrustSpec};
use crate::confirm::{
    WatchPoll, confirm_click_in_grace, keyboard_click_in_grace, trust_consent_body,
    trust_key_capture, watch_request_gone,
};
use crate::ui::modal::{ModalKey, dialog_footer, dialog_key, modal_frame};
use crate::ui::palette;
use crate::ui::widgets::Btn;
use crate::x11::{Answer, allow_writes};
use gpui::{
    Context, EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement, KeyDownEvent,
    ParentElement, Render, Window, div,
};

pub struct X11TrustDialog {
    spec: X11TrustSpec,
    focus: FocusHandle,
    cancel_focus: FocusHandle,
    restricted_focus: FocusHandle,
    allow_focus: FocusHandle,
    opened: std::time::Instant,
    answered: bool,
    /// Closes the dialog when nobody waits for its answer any more (the attempt was cancelled,
    /// the pane was closed).
    _watch: gpui::Task<()>,
}

impl EventEmitter<AppRequest> for X11TrustDialog {}

impl Focusable for X11TrustDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl X11TrustDialog {
    pub fn new(spec: X11TrustSpec, window: &mut Window, cx: &mut Context<Self>) -> X11TrustDialog {
        let cancel_focus = cx.focus_handle().tab_stop(true);
        // Default focus is Cancel: a stray Enter or Space cannot allow anything.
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
        X11TrustDialog {
            answered: false,
            _watch: watch,
            spec,
            focus: cx.focus_handle(),
            cancel_focus,
            restricted_focus: cx.focus_handle().tab_stop(true),
            allow_focus: cx.focus_handle().tab_stop(true),
            opened: std::time::Instant::now(),
        }
    }

    fn answer(&mut self, a: Answer, window: &mut Window, cx: &mut Context<Self>) {
        if self.answered {
            return;
        }
        self.answered = true;
        // "Allow" on a request nobody waits for any more writes nothing.
        if allow_writes(a, self.spec.ask.reply.is_gone()) {
            // Remembered before the dialog closes, so the next waiting question already sees it.
            let allow = self.spec.allow.clone();
            allow(window, cx);
        }
        self.spec.ask.reply.send(a);
        cx.emit(AppRequest::CloseDialog);
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            self.answer(Answer::Cancel, window, cx);
            cx.stop_propagation();
        }
    }

    fn on_key_capture(&mut self, ev: &KeyDownEvent, _w: &mut Window, cx: &mut Context<Self>) {
        // Opened without a user action on it: keys right after it appears, and Tab for a while
        // longer, are swallowed (Esc still cancels).
        trust_key_capture(ev, self.opened, None, cx);
    }
}

impl Drop for X11TrustDialog {
    fn drop(&mut self) {
        // Removed without an answer (the window closing, the pane going away): that is a cancel.
        self.spec.ask.reply.send(Answer::Cancel);
    }
}

impl Render for X11TrustDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        let title = crate::ui::display::display_text(&self.spec.ask.title, 80);
        let label = crate::ui::display::display_text(&self.spec.ask.label, 80);
        let key = crate::ui::display::display_text(&self.spec.ask.key, 80);
        let body = trust_consent_body(
            format!(
                "The bookmark \"{title}\" ({label}) is set to forward X11 in trusted mode. A trusted forward lets programs on that host read the screen and the keystrokes of every X11 application on this computer, including passwords you type into them, and type for you. Allow it only for a host you trust as much as this computer."
            ),
            "Restricted forwarding limits this and needs no question. Your answer applies to this host key only: if the host presents another key, you are asked again.",
            [format!("Host key: {key}")],
            &p,
        );
        let footer = dialog_footer()
            .child(
                Btn::secondary("x11-cancel", "Cancel the connection", &p)
                    .on(cx.listener(|this, e: &gpui::ClickEvent, window, cx| {
                        if !keyboard_click_in_grace(e, this.opened) {
                            this.answer(Answer::Cancel, window, cx)
                        }
                    }))
                    .track_focus(&self.cancel_focus),
            )
            .child(
                Btn::secondary("x11-restricted", "Use restricted this time", &p)
                    .on(cx.listener(|this, e: &gpui::ClickEvent, window, cx| {
                        if !keyboard_click_in_grace(e, this.opened) {
                            this.answer(Answer::RestrictedThisTime, window, cx)
                        }
                    }))
                    .track_focus(&self.restricted_focus),
            )
            .child(
                Btn::danger("x11-allow", "Allow trusted for this host", &p)
                    .on(cx.listener(|this, _e: &gpui::ClickEvent, window, cx| {
                        if !confirm_click_in_grace(true, this.opened, std::time::Instant::now()) {
                            this.answer(Answer::TrustedAllowed, window, cx)
                        }
                    }))
                    .track_focus(&self.allow_focus),
            )
            .into_any_element();
        div()
            .id("x11-trust-dialog")
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::on_key_capture))
            .on_key_down(cx.listener(Self::on_key))
            .child(modal_frame(
                &p,
                window,
                "Allow trusted X11 forwarding?",
                640.0,
                body.into_any_element(),
                Some(footer),
            ))
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;

    #[gpui::test]
    fn dialog_defaults_focus_to_cancel_and_cancels_on_escape(cx: &mut gpui::TestAppContext) {
        use futures::channel::oneshot;
        let (tx, mut rx) = oneshot::channel();
        let ask = crate::x11::AskRequest {
            key: "SHA256:testx11key".into(),
            title: "workstation".into(),
            label: "ws.example:22".into(),
            reply: crate::x11::AskReply::new(tx),
        };
        let spec = X11TrustSpec {
            ask,
            allow: std::rc::Rc::new(|_, _| {}),
        };
        let (dialog, cx) = cx.add_window_view(|window, cx| X11TrustDialog::new(spec, window, cx));
        cx.run_until_parked();
        let focused = cx.update(|w, app| w.focused(app));
        dialog.read_with(cx, |d, _| {
            assert_eq!(focused, Some(d.cancel_focus.clone()));
        });
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(rx.try_recv(), Ok(Some(Answer::Cancel)));
    }
}
