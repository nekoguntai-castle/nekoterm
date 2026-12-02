//! The question before a multi-line paste (`paste_confirm.rs` decides when): the whole text in a
//! read-only, scrollable, monospace preview, Paste and Cancel, and a "Don't ask again" box.
//! Built like `confirm::ConfirmDialog`, except that focus starts on Paste and Enter pastes (the
//! owner's choice; a pane asking for a password still starts on Cancel). Keys typed before the
//! dialog could be seen are ignored. The text is untrusted: it is drawn as plain
//! text with its control characters turned into marks, never interpreted.
//!
//! The preview is built once, in [`PasteDialog::new`], and drawn as a virtual list: only the rows
//! in view exist, so a multi-megabyte paste opens at once and still shows every line (a line
//! wider than a row continues on the next row, marked, never cut).

use crate::app::AppRequest;
use crate::confirm::{confirm_click_in_grace, in_grace, key_in_grace};
use crate::paste_confirm::{PASSWORD_HINT, Preview, preview};
use crate::ui::list::virtual_list;
use crate::ui::modal::{ModalKey, dialog_key, modal_frame};
use crate::ui::palette::{self, Palette, hsla};
use crate::ui::widgets::{ButtonKind, button, checkbox};
use gpui::{
    AnyElement, Context, EventEmitter, FocusHandle, Focusable, HighlightStyle, InteractiveElement,
    IntoElement, KeyDownEvent, KeyUpEvent, ParentElement, Render, Styled, StyledText,
    UniformListScrollHandle, Window, div, px,
};
use std::rc::Rc;

/// Height of one preview row.
const ROW_H: f32 = 16.0;
/// Rows shown at once before the list scrolls.
const VISIBLE_ROWS: usize = 18;

/// Runs when the user presses Paste; the flag is the state of "Don't ask again".
pub type PasteThen = Rc<dyn Fn(bool, &mut Window, &mut gpui::App)>;

/// Where the keyboard is when Enter is pressed in the paste question.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EnterAt {
    PasteButton,
    CancelButton,
    /// The "Don't ask again" box, or the dialog itself.
    Elsewhere,
}

/// What Enter does in the paste question. Enter answers on its press, and its release never
/// "clicks" anything: a release whose press came before the dialog could be seen cannot paste, the
/// keypad's Enter works like the main one, and Enter never toggles "Don't ask again" (rc.4
/// on-screen item 6: Enter on the box ticked it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EnterAnswer {
    Paste,
    /// Close without pasting.
    Cancel,
}

fn enter_answer(at: EnterAt, password: bool) -> EnterAnswer {
    match at {
        EnterAt::PasteButton => EnterAnswer::Paste,
        EnterAt::CancelButton => EnterAnswer::Cancel,
        // A pane asking for a password: the first line would answer it and the rest would run, so
        // Enter keeps its cautious answer there.
        EnterAt::Elsewhere if password => EnterAnswer::Cancel,
        EnterAt::Elsewhere => EnterAnswer::Paste,
    }
}

/// Does focus start on Paste (else on Cancel)? The owner's choice: Enter pastes, except into a
/// pane asking for a password.
fn starts_on_paste(password: bool) -> bool {
    !password
}

/// Enter (or the keypad's) with no modifier.
fn is_enter(k: &gpui::Keystroke) -> bool {
    matches!(k.key.as_str(), "enter" | "numpadenter") && !k.modifiers.modified()
}

/// Space with no modifier.
fn is_space(k: &gpui::Keystroke) -> bool {
    k.key == "space" && !k.modifiers.modified()
}

/// May this key release "click" the focused element? Enter never: it answered on its press
/// ([`EnterAnswer`]). Space only when the dialog saw its press after the grace period: a Space
/// pressed before the dialog could be seen must not press the focused Paste button on release.
fn release_clicks(enter: bool, space: bool, space_pressed_here: bool) -> bool {
    if enter {
        return false;
    }
    !space || space_pressed_here
}

/// What the dialog shows and does.
#[derive(Clone)]
pub struct PasteSpec {
    pub title: String,
    pub question: String,
    /// The text to preview; `None` shows the counts only (a pane asking for a password). Shared,
    /// never copied.
    pub preview_text: Option<Rc<str>>,
    /// The pane is asking for a password: say that only the first line would answer it.
    pub password: bool,
    /// Offer "Don't ask again" (only for a paste into one pane that is not asking for a password).
    pub offer_dont_ask: bool,
    pub then: PasteThen,
}

pub struct PasteDialog {
    spec: PasteSpec,
    preview: Option<Rc<Preview>>,
    dont_ask: bool,
    answered: bool,
    /// The dialog saw a Space press after the grace period, not yet released.
    space_pressed: bool,
    focus: FocusHandle,
    cancel_focus: FocusHandle,
    confirm_focus: FocusHandle,
    dont_ask_focus: FocusHandle,
    list: UniformListScrollHandle,
    opened: std::time::Instant,
    /// A monospace family the system has (the generic "monospace" is not a font on Windows).
    mono: gpui::SharedString,
}

impl EventEmitter<AppRequest> for PasteDialog {}

impl Focusable for PasteDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

/// The monospace family of the preview, chosen once per run: listing the installed fonts is not
/// free, and a dialog that opens for every multi-line paste should not do it each time.
struct PreviewFamily(gpui::SharedString);

impl gpui::Global for PreviewFamily {}

fn preview_family(cx: &mut gpui::App) -> gpui::SharedString {
    if let Some(f) = cx.try_global::<PreviewFamily>() {
        return f.0.clone();
    }
    let family = crate::view::pick_font(&crate::app::all_fonts(cx)).family;
    cx.set_global(PreviewFamily(family.clone()));
    family
}

/// One row of the preview.
fn row_element(pv: &Preview, i: usize, p: &Palette, mono: &gpui::SharedString) -> AnyElement {
    let Some(row) = pv.rows.get(i) else {
        return div().h(px(ROW_H)).into_any_element();
    };
    let dim = HighlightStyle {
        color: Some(hsla(p.text_dim)),
        ..Default::default()
    };
    let mut line = div()
        .h(px(ROW_H))
        .flex()
        .items_center()
        .whitespace_nowrap()
        .font_family(mono.clone())
        .text_size(px(12.0))
        .text_color(hsla(p.text))
        .child(
            div()
                .w(px(14.0))
                .flex_none()
                .text_color(hsla(p.text_dim))
                .child(if row.cont { "\u{21B3}" } else { "" }),
        );
    if !row.range.is_empty() {
        let text = pv.text[row.range.clone()].to_string();
        let dims = pv.row_dims(row);
        line =
            line.child(StyledText::new(text).with_highlights(dims.into_iter().map(|r| (r, dim))));
    }
    line.into_any_element()
}

impl PasteDialog {
    pub fn new(spec: PasteSpec, window: &mut Window, cx: &mut Context<Self>) -> PasteDialog {
        let cancel_focus = cx.focus_handle().tab_stop(true);
        let confirm_focus = cx.focus_handle().tab_stop(true);
        // Focus starts on Paste, so Enter pastes (keys typed before the dialog could be seen are
        // still ignored). A pane asking for a password starts on Cancel.
        if starts_on_paste(spec.password) {
            window.focus(&confirm_focus);
        } else {
            window.focus(&cancel_focus);
        }
        let preview = spec.preview_text.as_deref().map(|t| Rc::new(preview(t)));
        PasteDialog {
            spec,
            preview,
            dont_ask: false,
            answered: false,
            space_pressed: false,
            focus: cx.focus_handle(),
            cancel_focus,
            confirm_focus,
            dont_ask_focus: cx.focus_handle().tab_stop(true),
            list: UniformListScrollHandle::new(),
            opened: std::time::Instant::now(),
            mono: preview_family(cx),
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

    fn enter_answer(&self, window: &Window) -> EnterAnswer {
        let at = if self.confirm_focus.is_focused(window) {
            EnterAt::PasteButton
        } else if self.cancel_focus.is_focused(window) {
            EnterAt::CancelButton
        } else {
            EnterAt::Elsewhere
        };
        enter_answer(at, self.spec.password)
    }

    /// A button "click" made by a key within the grace period: the key was typed before the dialog
    /// existed.
    fn keyboard_click_too_early(&self, e: &gpui::ClickEvent) -> bool {
        e.is_keyboard() && in_grace(self.opened, std::time::Instant::now())
    }

    fn on_key_capture(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if key_in_grace(
            true,
            false,
            &ev.keystroke.key,
            self.opened,
            std::time::Instant::now(),
        ) {
            cx.stop_propagation();
            return;
        }
        // Auto-repeat of a key held since before the dialog (or since an answer) answers nothing.
        if ev.is_held && (is_enter(&ev.keystroke) || is_space(&ev.keystroke)) {
            cx.stop_propagation();
            return;
        }
        if is_space(&ev.keystroke) {
            self.space_pressed = true;
        }
        if is_enter(&ev.keystroke) {
            match self.enter_answer(window) {
                EnterAnswer::Paste => {
                    self.confirm(window, cx);
                    cx.stop_propagation();
                }
                EnterAnswer::Cancel => {
                    cx.emit(AppRequest::CloseDialog);
                    cx.stop_propagation();
                }
            }
        }
    }

    /// The keyboard "click" of a focused element comes with the key's release; see
    /// [`release_clicks`].
    fn on_key_up_capture(&mut self, ev: &KeyUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        let space = is_space(&ev.keystroke);
        if !release_clicks(is_enter(&ev.keystroke), space, self.space_pressed) {
            window.prevent_default();
            cx.stop_propagation();
        }
        if space {
            self.space_pressed = false;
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
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        let mut body = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap(px(8.0))
            .text_color(hsla(p.text))
            .child(div().child(self.spec.question.clone()));
        if self.spec.password {
            body = body.child(div().text_color(hsla(p.danger)).child(PASSWORD_HINT));
        }
        if let Some(pv) = &self.preview {
            let shown = pv.rows.len().clamp(1, VISIBLE_ROWS);
            let rows = pv.rows.len();
            let pv = pv.clone();
            let mono = self.mono.clone();
            let list = virtual_list(
                "paste-preview",
                rows,
                &self.list,
                &p,
                move |range, _w, _cx| range.map(|i| row_element(&pv, i, &p, &mono)).collect(),
            );
            body = body.child(
                div()
                    .h(px(shown as f32 * ROW_H + 18.0))
                    .p(px(8.0))
                    .border_1()
                    .border_color(hsla(p.border))
                    .rounded(px(4.0))
                    .bg(hsla(p.input_bg))
                    .child(div().size_full().child(list)),
            );
        }
        if self.spec.offer_dont_ask {
            body = body.child(
                checkbox(
                    "paste-dont-ask",
                    "Don't ask again for multi-line paste",
                    self.dont_ask,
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
            .capture_key_up(cx.listener(Self::on_key_up_capture))
            .on_key_down(cx.listener(Self::on_key))
            .child(modal_frame(
                &p,
                window,
                crate::ui::display::display_text(&self.spec.title, 120),
                640.0,
                body.into_any_element(),
                Some(footer),
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enter_pastes_by_default() {
        // The owner (2026-12-02): pressing Enter on the question should paste, not cancel.
        assert!(starts_on_paste(false));
        assert_eq!(enter_answer(EnterAt::Elsewhere, false), EnterAnswer::Paste);
        assert_eq!(
            enter_answer(EnterAt::PasteButton, false),
            EnterAnswer::Paste
        );
        assert_eq!(
            enter_answer(EnterAt::CancelButton, false),
            EnterAnswer::Cancel
        );
    }

    #[test]
    fn a_key_released_after_the_grace_period_clicks_only_if_its_press_was_seen() {
        // Enter answers on its press, never on its release.
        assert!(!release_clicks(true, false, false));
        assert!(!release_clicks(true, false, true));
        // Space pressed before the dialog could be seen (its press swallowed) must not paste.
        assert!(!release_clicks(false, true, false));
        assert!(release_clicks(false, true, true));
    }

    #[test]
    fn enter_pastes_at_a_password_prompt_too() {
        // The owner (2026-12-02): the same keyboard flow everywhere; the dialog's warning says
        // that only the first line would answer the prompt.
        assert!(starts_on_paste(true));
        assert_eq!(enter_answer(EnterAt::Elsewhere, true), EnterAnswer::Paste);
        assert_eq!(
            enter_answer(EnterAt::CancelButton, true),
            EnterAnswer::Cancel
        );
        assert_eq!(enter_answer(EnterAt::PasteButton, true), EnterAnswer::Paste);
    }
}
