//! Two small dialogs the rest of the app uses: a yes/no confirmation and a one-line
//! text prompt (group names). They are also the reference for how a dialog is built:
//! an entity that is `Focusable + EventEmitter<AppRequest>` and renders through
//! `modal_frame`; the root shows it in a backdrop and traps Tab inside it.

use crate::app::{AppRequest, ConfirmSpec, PromptSpec};
use crate::ui::modal::{ModalKey, dialog_key, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{ButtonKind, button};
use gpui::{
    AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, Styled, Subscription, Window, div, px,
};

pub struct ConfirmDialog {
    spec: ConfirmSpec,
    focus: FocusHandle,
}

impl EventEmitter<AppRequest> for ConfirmDialog {}

impl Focusable for ConfirmDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ConfirmDialog {
    pub fn new(mut spec: ConfirmSpec, cx: &mut Context<Self>) -> ConfirmDialog {
        // The texts embed bookmark titles, which can come from an imported file or a server.
        spec.title = crate::ui::display::display_text(&spec.title, 120);
        spec.message = crate::ui::display::display_text(&spec.message, 500);
        ConfirmDialog {
            spec,
            focus: cx.focus_handle(),
        }
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let then = self.spec.then.clone();
        cx.emit(AppRequest::CloseDialog);
        window.defer(cx, move |window, cx| then(window, cx));
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match dialog_key(ev, window, cx) {
            Some(ModalKey::Cancel) => {
                cx.emit(AppRequest::CloseDialog);
                cx.stop_propagation();
            }
            _ if ev.keystroke.key == "enter" && self.focus.is_focused(window) => {
                self.confirm(window, cx);
                cx.stop_propagation();
            }
            _ => {}
        }
    }
}

impl Render for ConfirmDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        let body = div()
            .text_color(hsla(p.text))
            .child(self.spec.message.clone())
            .into_any_element();
        let footer = div()
            .flex()
            .gap(px(8.0))
            .child(button(
                "cancel",
                "Cancel",
                ButtonKind::Secondary,
                true,
                &p,
                cx.listener(|_t, _e, _w, cx| cx.emit(AppRequest::CloseDialog)),
            ))
            .child(button(
                "confirm",
                self.spec.confirm_label.clone(),
                if self.spec.danger {
                    ButtonKind::Danger
                } else {
                    ButtonKind::Primary
                },
                true,
                &p,
                cx.listener(|this, _e, window, cx| this.confirm(window, cx)),
            ))
            .into_any_element();
        div()
            .id("confirm-dialog")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .child(modal_frame(
                &p,
                self.spec.title.clone(),
                420.0,
                body,
                Some(footer),
            ))
    }
}

pub struct PromptDialog {
    spec: PromptSpec,
    field: Entity<TextField>,
    focus: FocusHandle,
    error: Option<String>,
    _sub: Subscription,
}

impl EventEmitter<AppRequest> for PromptDialog {}

impl Focusable for PromptDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl PromptDialog {
    pub fn new(spec: PromptSpec, window: &mut Window, cx: &mut Context<Self>) -> PromptDialog {
        let initial = spec.initial.clone();
        let field = cx.new(|cx| TextField::new("prompt-field", cx).with_text(&initial));
        let sub = cx.subscribe_in(
            &field,
            window,
            |this, _f, ev: &FieldEvent, window, cx| match ev {
                FieldEvent::Submit => this.accept(window, cx),
                FieldEvent::Cancel => cx.emit(AppRequest::CloseDialog),
                FieldEvent::Changed => {
                    this.error = None;
                    cx.notify();
                }
            },
        );
        field.update(cx, |f, cx| {
            f.select_all(cx);
            f.focus(window);
        });
        PromptDialog {
            spec,
            field,
            focus: cx.focus_handle(),
            error: None,
            _sub: sub,
        }
    }

    fn accept(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.field.read(cx).text().trim().to_string();
        if text.is_empty() {
            self.error = Some("A name is required.".into());
            cx.notify();
            return;
        }
        let then = self.spec.then.clone();
        cx.emit(AppRequest::CloseDialog);
        window.defer(cx, move |window, cx| then(text, window, cx));
    }
}

impl Render for PromptDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        self.field.update(cx, |f, _| f.set_palette(p));
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div()
                    .text_color(hsla(p.text))
                    .child(self.spec.label.clone()),
            )
            .child(self.field.clone());
        body = body.child(crate::ui::widgets::message_slot(
            self.error.as_ref().map(|e| (e.clone().into(), p.danger)),
            1,
        ));
        let footer = div()
            .flex()
            .gap(px(8.0))
            .child(button(
                "cancel",
                "Cancel",
                ButtonKind::Secondary,
                true,
                &p,
                cx.listener(|_t, _e, _w, cx| cx.emit(AppRequest::CloseDialog)),
            ))
            .child(button(
                "ok",
                self.spec.confirm_label.clone(),
                ButtonKind::Primary,
                true,
                &p,
                cx.listener(|this, _e, window, cx| this.accept(window, cx)),
            ))
            .into_any_element();
        div()
            .id("prompt-dialog")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|_this, ev: &KeyDownEvent, window, cx| {
                if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
                    cx.emit(AppRequest::CloseDialog);
                    cx.stop_propagation();
                }
            }))
            .child(modal_frame(
                &p,
                self.spec.title.clone(),
                420.0,
                body.into_any_element(),
                Some(footer),
            ))
    }
}
