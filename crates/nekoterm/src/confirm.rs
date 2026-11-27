//! Two small dialogs the rest of the app uses: a yes/no confirmation and a one-line
//! text prompt (group names). They are also the reference for how a dialog is built:
//! an entity that is `Focusable + EventEmitter<AppRequest>` and renders through
//! `modal_frame`; the root shows it in a backdrop and traps Tab inside it.

use crate::app::{AppRequest, ConfirmSpec, PromptSpec};
use crate::ui::modal::{ModalKey, dialog_key, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::scroll::scroll_container;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{ButtonKind, button};
use gpui::{
    AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, ScrollHandle, Styled, Subscription, Window,
    div, px,
};

/// Keys typed this soon after a dangerous dialog appeared are ignored: the dialog can open
/// asynchronously after a key press while the user is still typing.
pub const DANGER_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

/// Does a dangerous dialog that appeared at `opened` still ignore keys at `now`?
pub fn in_grace(opened: std::time::Instant, now: std::time::Instant) -> bool {
    now.saturating_duration_since(opened) < DANGER_GRACE
}

/// On a dialog that opened without a direct user action on it ([`ConfirmSpec::unattended`]), Tab
/// does not move focus this long: a command being typed underneath cannot walk to the button.
pub const UNATTENDED_TAB_GRACE: std::time::Duration = std::time::Duration::from_millis(1500);

/// Is a key press of `key` at `now` swallowed by the grace rules of a dialog opened at `opened`?
/// Dangerous dialogs ignore every key but Esc for [`DANGER_GRACE`]; unattended ones also ignore
/// Tab for [`UNATTENDED_TAB_GRACE`].
pub fn key_in_grace(
    danger: bool,
    unattended: bool,
    key: &str,
    opened: std::time::Instant,
    now: std::time::Instant,
) -> bool {
    if !danger || key == "escape" {
        return false;
    }
    in_grace(opened, now)
        || (unattended
            && key == "tab"
            && now.saturating_duration_since(opened) < UNATTENDED_TAB_GRACE)
}

/// Does a click on the confirm button at `now` count as one typed or aimed before the user could
/// see a dangerous dialog opened at `opened`? Any click, pointer or key.
pub fn confirm_click_in_grace(
    danger: bool,
    opened: std::time::Instant,
    now: std::time::Instant,
) -> bool {
    danger && in_grace(opened, now)
}

pub struct ConfirmDialog {
    spec: ConfirmSpec,
    focus: FocusHandle,
    /// The Cancel button: where a dangerous dialog starts.
    cancel_focus: FocusHandle,
    confirm_focus: FocusHandle,
    alt_focus: FocusHandle,
    scroll: ScrollHandle,
    opened: std::time::Instant,
}

impl EventEmitter<AppRequest> for ConfirmDialog {}

impl Focusable for ConfirmDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ConfirmDialog {
    pub fn new(
        mut spec: ConfirmSpec,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> ConfirmDialog {
        // The texts embed bookmark titles, which can come from an imported file or a server.
        spec.title = crate::ui::display::display_text(&spec.title, 120);
        spec.message = crate::ui::display::display_text(&spec.message, 500);
        let cancel_focus = cx.focus_handle().tab_stop(true);
        let confirm_focus = cx.focus_handle().tab_stop(true);
        let alt_focus = cx.focus_handle().tab_stop(true);
        if spec.danger {
            // Default focus is Cancel: a stray Enter or Space cannot confirm.
            window.focus(&cancel_focus);
        }
        ConfirmDialog {
            spec,
            focus: cx.focus_handle(),
            cancel_focus,
            confirm_focus,
            alt_focus,
            scroll: ScrollHandle::new(),
            opened: std::time::Instant::now(),
        }
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let then = self.spec.then.clone();
        cx.emit(AppRequest::CloseDialog);
        window.defer(cx, move |window, cx| then(window, cx));
    }

    fn choose_alt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(alt) = self.spec.alt.clone() else {
            return;
        };
        cx.emit(AppRequest::CloseDialog);
        window.defer(cx, move |window, cx| (alt.then)(window, cx));
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match dialog_key(ev, window, cx) {
            Some(ModalKey::Cancel) => {
                cx.emit(AppRequest::CloseDialog);
                cx.stop_propagation();
            }
            // A dangerous dialog is confirmed by its button (Tab to it, then Enter or Space), never
            // by Enter alone.
            _ if !self.spec.danger
                && ev.keystroke.key == "enter"
                && self.focus.is_focused(window) =>
            {
                self.confirm(window, cx);
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    /// A button "click" made by a key (Enter or Space released on a focused button) within the
    /// grace period of a dangerous dialog: the key was typed before the dialog existed.
    fn keyboard_click_too_early(&self, e: &gpui::ClickEvent) -> bool {
        self.spec.danger && e.is_keyboard() && in_grace(self.opened, std::time::Instant::now())
    }

    /// Runs before the buttons see a key (capture phase): a dangerous dialog ignores keys typed
    /// right after it appeared. Esc still cancels.
    fn on_key_capture(&mut self, ev: &KeyDownEvent, _w: &mut Window, cx: &mut Context<Self>) {
        if key_in_grace(
            self.spec.danger,
            self.spec.unattended,
            &ev.keystroke.key,
            self.opened,
            std::time::Instant::now(),
        ) {
            cx.stop_propagation();
        }
    }
}

impl Render for ConfirmDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        let mut body = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap(px(8.0))
            .text_color(hsla(p.text))
            .child(div().child(self.spec.message.clone()));
        if !self.spec.details.is_empty() {
            let mut list = scroll_container("confirm-details", &self.scroll, &p)
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .p(px(8.0))
                .border_1()
                .border_color(hsla(p.border))
                .rounded(px(4.0))
                .bg(hsla(p.input_bg));
            for l in &self.spec.details {
                let color = if l.danger { p.danger } else { p.text };
                list = list.child(
                    div()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(hsla(p.text_dim))
                                .child(crate::ui::display::display_text(&l.label, 120)),
                        )
                        .child(div().text_color(hsla(color)).child(l.text.clone())),
                );
            }
            body = body.child(list);
        }
        let alt_button = self.spec.alt.as_ref().map(|alt| {
            button(
                "alt",
                crate::ui::display::display_text(&alt.label, 80),
                ButtonKind::Secondary,
                true,
                &p,
                cx.listener(|this, _e: &gpui::ClickEvent, window, cx| {
                    if !confirm_click_in_grace(
                        this.spec.danger,
                        this.opened,
                        std::time::Instant::now(),
                    ) {
                        this.choose_alt(window, cx)
                    }
                }),
            )
            .track_focus(&self.alt_focus)
        });
        let footer = div()
            .flex()
            .gap(px(8.0))
            .child(
                button(
                    "cancel",
                    "Cancel",
                    ButtonKind::Secondary,
                    true,
                    &p,
                    cx.listener(|this, e: &gpui::ClickEvent, _w, cx| {
                        // The key-up of a key typed before the dialog appeared must not click.
                        if !this.keyboard_click_too_early(e) {
                            cx.emit(AppRequest::CloseDialog)
                        }
                    }),
                )
                .track_focus(&self.cancel_focus),
            )
            .children(alt_button)
            .child(
                button(
                    "confirm",
                    self.spec.confirm_label.clone(),
                    if self.spec.danger {
                        ButtonKind::Danger
                    } else {
                        ButtonKind::Primary
                    },
                    true,
                    &p,
                    cx.listener(|this, _e: &gpui::ClickEvent, window, cx| {
                        // A pointer click counts too: the dialog can appear under a click.
                        if !confirm_click_in_grace(
                            this.spec.danger,
                            this.opened,
                            std::time::Instant::now(),
                        ) {
                            this.confirm(window, cx)
                        }
                    }),
                )
                .track_focus(&self.confirm_focus),
            )
            .into_any_element();
        let width = if self.spec.details.is_empty() {
            420.0
        } else {
            640.0
        };
        div()
            .id("confirm-dialog")
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::on_key_capture))
            .on_key_down(cx.listener(Self::on_key))
            .child(modal_frame(
                &p,
                self.spec.title.clone(),
                width,
                body.into_any_element(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn unattended_dialogs_also_hold_tab_and_clicks_wait() {
        let t = Instant::now();
        let ms = |n| t + Duration::from_millis(n);
        // Attended: Tab is free after the half second.
        assert!(!key_in_grace(true, false, "tab", t, ms(600)));
        // Unattended: Tab waits 1.5 s, other keys only 0.5 s, Esc never waits.
        assert!(key_in_grace(true, true, "tab", t, ms(1400)));
        assert!(!key_in_grace(true, true, "tab", t, ms(1500)));
        assert!(!key_in_grace(true, true, "x", t, ms(600)));
        assert!(!key_in_grace(true, true, "escape", t, ms(10)));
        // A plain question has no grace.
        assert!(!key_in_grace(false, true, "tab", t, ms(10)));
        // A pointer click on the confirm button of a dangerous dialog waits half a second too.
        assert!(confirm_click_in_grace(true, t, ms(100)));
        assert!(!confirm_click_in_grace(true, t, ms(500)));
        assert!(!confirm_click_in_grace(false, t, ms(100)));
    }

    #[test]
    fn keys_in_the_first_half_second_are_ignored() {
        let t = Instant::now();
        assert!(in_grace(t, t));
        assert!(in_grace(t, t + Duration::from_millis(499)));
        assert!(!in_grace(t, t + Duration::from_millis(500)));
        // A clock that went backwards does not unlock the dialog early forever.
        assert!(in_grace(t + Duration::from_secs(1), t));
    }
}
