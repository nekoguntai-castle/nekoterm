//! The question before the first trusted X11 forward to a host: a danger dialog with three
//! answers (cancel the connection, restricted this time, allow trusted for this host key). Built
//! like `confirm::ConfirmDialog`: it starts on Cancel, ignores keys typed before it could be seen,
//! and is answered by its buttons only. Closing it any other way (Esc, the pane closing) cancels.

use crate::app::{AppRequest, X11TrustSpec};
use crate::confirm::{confirm_click_in_grace, key_in_grace};
use crate::ui::flex::LayoutExt;
use crate::ui::modal::{ModalKey, dialog_key, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::widgets::{ButtonKind, button};
use crate::x11::{Answer, allow_writes};
use gpui::{
    Context, EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement, KeyDownEvent,
    ParentElement, Render, Styled, Window, div, px,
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

/// How often the dialog checks that its request is still wanted.
const WATCH_EVERY: std::time::Duration = std::time::Duration::from_millis(250);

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

    fn too_early(&self, e: &gpui::ClickEvent) -> bool {
        e.is_keyboard() && crate::confirm::in_grace(self.opened, std::time::Instant::now())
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
        let body = div()
            .vbox()
            .gap(px(8.0))
            .text_color(hsla(p.text))
            .child(div().child(format!(
                "The bookmark \"{title}\" ({label}) is set to forward X11 in trusted mode. A trusted forward lets programs on that host read the screen and the keystrokes of every X11 application on this computer, including passwords you type into them, and type for you. Allow it only for a host you trust as much as this computer."
            )))
            .child(div().text_color(hsla(p.text_dim)).child(
                "Restricted forwarding limits this and needs no question. Your answer applies to this host key only: if the host presents another key, you are asked again.",
            ))
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(hsla(p.text_dim))
                    .child(format!("Host key: {key}")),
            );
        let footer = div()
            .flex()
            .gap(px(8.0))
            .child(
                button(
                    "x11-cancel",
                    "Cancel the connection",
                    ButtonKind::Secondary,
                    true,
                    &p,
                    cx.listener(|this, e: &gpui::ClickEvent, window, cx| {
                        if !this.too_early(e) {
                            this.answer(Answer::Cancel, window, cx)
                        }
                    }),
                )
                .track_focus(&self.cancel_focus),
            )
            .child(
                button(
                    "x11-restricted",
                    "Use restricted this time",
                    ButtonKind::Secondary,
                    true,
                    &p,
                    cx.listener(|this, e: &gpui::ClickEvent, window, cx| {
                        if !this.too_early(e) {
                            this.answer(Answer::RestrictedThisTime, window, cx)
                        }
                    }),
                )
                .track_focus(&self.restricted_focus),
            )
            .child(
                button(
                    "x11-allow",
                    "Allow trusted for this host",
                    ButtonKind::Danger,
                    true,
                    &p,
                    cx.listener(|this, _e: &gpui::ClickEvent, window, cx| {
                        if !confirm_click_in_grace(true, this.opened, std::time::Instant::now()) {
                            this.answer(Answer::TrustedAllowed, window, cx)
                        }
                    }),
                )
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
