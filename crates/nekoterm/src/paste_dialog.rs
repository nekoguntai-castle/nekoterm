//! The question before a multi-line paste (`paste_confirm.rs` decides when): the whole text in a
//! read-only, scrollable, monospace preview, Paste and Cancel, and a "Don't ask again" box.
//! Built like `confirm::ConfirmDialog`: focus starts on Cancel, keys typed before the dialog could
//! be seen are ignored, and only the buttons answer. The text is untrusted: it is drawn as plain
//! text with its control characters turned into marks, never interpreted.

use crate::app::AppRequest;
use crate::confirm::{confirm_click_in_grace, in_grace, key_in_grace};
use crate::paste_confirm::Preview;
use crate::ui::modal::{ModalKey, dialog_key, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::scroll::scroll_container;
use crate::ui::widgets::{ButtonKind, button, checkbox};
use gpui::{
    Context, EventEmitter, FocusHandle, Focusable, HighlightStyle, InteractiveElement, IntoElement,
    KeyDownEvent, ParentElement, Render, ScrollHandle, Styled, StyledText, Window, div, px,
};
use std::rc::Rc;

/// Runs when the user presses Paste; the flag is the state of "Don't ask again".
pub type PasteThen = Rc<dyn Fn(bool, &mut Window, &mut gpui::App)>;

/// What the dialog shows and does.
#[derive(Clone)]
pub struct PasteSpec {
    pub title: String,
    pub question: String,
    /// The text to show; `None` for a secret (only the question is shown).
    pub preview: Option<Preview>,
    /// Offer "Don't ask again" (only for a paste into one pane: a broadcast always asks).
    pub offer_dont_ask: bool,
    pub then: PasteThen,
}

pub struct PasteDialog {
    spec: PasteSpec,
    dont_ask: bool,
    answered: bool,
    focus: FocusHandle,
    cancel_focus: FocusHandle,
    confirm_focus: FocusHandle,
    dont_ask_focus: FocusHandle,
    scroll: ScrollHandle,
    opened: std::time::Instant,
}

impl EventEmitter<AppRequest> for PasteDialog {}

impl Focusable for PasteDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl PasteDialog {
    pub fn new(spec: PasteSpec, window: &mut Window, cx: &mut Context<Self>) -> PasteDialog {
        let cancel_focus = cx.focus_handle().tab_stop(true);
        // Default focus is Cancel: a stray Enter or Space cannot paste.
        window.focus(&cancel_focus);
        PasteDialog {
            spec,
            dont_ask: false,
            answered: false,
            focus: cx.focus_handle(),
            cancel_focus,
            confirm_focus: cx.focus_handle().tab_stop(true),
            dont_ask_focus: cx.focus_handle().tab_stop(true),
            scroll: ScrollHandle::new(),
            opened: std::time::Instant::now(),
        }
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.answered {
            return;
        }
        self.answered = true;
        let then = self.spec.then.clone();
        let dont_ask = self.dont_ask && self.spec.offer_dont_ask;
        cx.emit(AppRequest::CloseDialog);
        window.defer(cx, move |window, cx| then(dont_ask, window, cx));
    }

    /// A button "click" made by a key within the grace period: the key was typed before the dialog
    /// existed.
    fn keyboard_click_too_early(&self, e: &gpui::ClickEvent) -> bool {
        e.is_keyboard() && in_grace(self.opened, std::time::Instant::now())
    }

    fn on_key_capture(&mut self, ev: &KeyDownEvent, _w: &mut Window, cx: &mut Context<Self>) {
        if key_in_grace(
            true,
            false,
            &ev.keystroke.key,
            self.opened,
            std::time::Instant::now(),
        ) {
            cx.stop_propagation();
        }
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            cx.emit(AppRequest::CloseDialog);
            cx.stop_propagation();
        }
    }
}

impl Render for PasteDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        let mut body = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap(px(8.0))
            .text_color(hsla(p.text))
            .child(div().child(self.spec.question.clone()));
        if let Some(pv) = &self.spec.preview {
            let dim = HighlightStyle {
                color: Some(hsla(p.text_dim)),
                ..Default::default()
            };
            let text = StyledText::new(pv.text.clone())
                .with_highlights(pv.dim.iter().map(|r| (r.clone(), dim)));
            let view = scroll_container("paste-preview", &self.scroll, &p)
                .flex_1()
                .min_h_0()
                .max_h(px(360.0))
                .min_h(px(80.0))
                .p(px(8.0))
                .border_1()
                .border_color(hsla(p.border))
                .rounded(px(4.0))
                .bg(hsla(p.input_bg))
                .font_family("monospace")
                .text_size(px(12.0))
                .text_color(hsla(p.text))
                .child(text);
            body = body.child(view);
        }
        if self.spec.offer_dont_ask {
            let on = self.dont_ask;
            body = body.child(
                checkbox(
                    "paste-dont-ask",
                    "Don't ask again for multi-line paste",
                    on,
                    true,
                    &p,
                    cx.listener(move |this, _e, _w, cx| {
                        this.dont_ask = !this.dont_ask;
                        cx.notify();
                    }),
                )
                .track_focus(&self.dont_ask_focus),
            );
        }
        let footer = div()
            .flex()
            .gap(px(8.0))
            .child(
                button(
                    "paste-cancel",
                    "Cancel",
                    ButtonKind::Secondary,
                    true,
                    &p,
                    cx.listener(|this, e: &gpui::ClickEvent, _w, cx| {
                        if !this.keyboard_click_too_early(e) {
                            cx.emit(AppRequest::CloseDialog)
                        }
                    }),
                )
                .track_focus(&self.cancel_focus),
            )
            .child(
                button(
                    "paste-confirm",
                    "Paste",
                    ButtonKind::Danger,
                    true,
                    &p,
                    cx.listener(|this, e: &gpui::ClickEvent, window, cx| {
                        // A pointer click counts too: the dialog can appear under a click.
                        if !confirm_click_in_grace(true, this.opened, std::time::Instant::now())
                            && !this.keyboard_click_too_early(e)
                        {
                            this.confirm(window, cx)
                        }
                    }),
                )
                .track_focus(&self.confirm_focus),
            )
            .into_any_element();
        div()
            .id("paste-dialog")
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::on_key_capture))
            .on_key_down(cx.listener(Self::on_key))
            .child(modal_frame(
                &p,
                crate::ui::display::display_text(&self.spec.title, 120),
                640.0,
                body.into_any_element(),
                Some(footer),
            ))
    }
}
