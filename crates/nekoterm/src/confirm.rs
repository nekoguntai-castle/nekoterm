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

/// How long a dialog raised by external input ([`ConfirmSpec::quiet_period`]) must have seen no key
/// press before its non-default buttons answer.
pub const QUIET_PERIOD: std::time::Duration = std::time::Duration::from_secs(1);

/// The buttons of a confirm dialog, as far as the quiet-period rule is concerned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateButton {
    /// Cancel (and Escape): always works at once.
    Cancel,
    /// The confirm button.
    Confirm,
    /// The second choice ([`ConfirmSpec::alt`]).
    Alt,
}

/// The quiet-period rule for a dialog that something outside the user's hands raised. Keys the
/// user was already typing (into a terminal underneath, say) can land on the dialog; so every key
/// press restarts the wait, and the buttons that act (Connect, the alt choice) answer only once
/// the dialog has seen [`QUIET_PERIOD`] with no key press. The first key that arrives after such a
/// pause arms the dialog, so "pause, Tab, Return" works while continuous typing never gets
/// through. A mouse click needs only the pause. Pure: the caller passes the time.
#[derive(Clone, Copy, Debug)]
pub struct QuietGate {
    enabled: bool,
    last_key: std::time::Instant,
    armed: bool,
}

impl QuietGate {
    /// A gate for a dialog opened at `opened`; with `enabled` false every button answers always.
    pub fn new(enabled: bool, opened: std::time::Instant) -> QuietGate {
        QuietGate {
            enabled,
            last_key: opened,
            armed: false,
        }
    }

    fn quiet_at(&self, now: std::time::Instant) -> bool {
        now.saturating_duration_since(self.last_key) >= QUIET_PERIOD
    }

    /// Record a key press (any key, Escape included) at `now`.
    pub fn key(&mut self, now: std::time::Instant) {
        if self.quiet_at(now) {
            self.armed = true;
        }
        self.last_key = now.max(self.last_key);
    }

    /// Has no key been pressed for [`QUIET_PERIOD`] before `now`? Unlike [`QuietGate::allows`] this
    /// forgets any earlier pause (the `armed` flag): a caller that must never let typed text answer
    /// asks this BEFORE recording the key.
    pub fn quiet_now(&self, now: std::time::Instant) -> bool {
        self.quiet_at(now)
    }

    /// Start the wait again at `now`: the dialog has just become visible to the user.
    pub fn restart(&mut self, now: std::time::Instant) {
        self.last_key = now;
        self.armed = false;
    }

    /// Does `button` answer a key or a click at `now`?
    pub fn allows(&self, button: GateButton, now: std::time::Instant) -> bool {
        !self.enabled || button == GateButton::Cancel || self.armed || self.quiet_at(now)
    }
}

/// Where the keyboard is when Enter is pressed in a confirm dialog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EnterAt {
    ConfirmButton,
    CancelButton,
    AltButton,
    /// The dialog itself (or anything else in it).
    Elsewhere,
}

/// What an Enter press does in a confirm dialog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EnterAnswer {
    Confirm,
    Cancel,
    Alt,
    /// Nothing on the press: a focused button takes the key's release, as before.
    Release,
}

/// What Enter does. A dialog that starts on its confirm button ([`ConfirmSpec::starts_on_confirm`])
/// answers on the press, for the button that has the keyboard (the confirm button when the dialog
/// itself has it). Otherwise, as before: a plain question confirms when the dialog itself has the
/// keyboard, a dangerous one never on Enter alone, and a focused button takes the release.
fn enter_answer(starts_on_confirm: bool, danger: bool, at: EnterAt) -> EnterAnswer {
    match at {
        _ if !starts_on_confirm => {
            if !danger && at == EnterAt::Elsewhere {
                EnterAnswer::Confirm
            } else {
                EnterAnswer::Release
            }
        }
        EnterAt::ConfirmButton | EnterAt::Elsewhere => EnterAnswer::Confirm,
        EnterAt::CancelButton => EnterAnswer::Cancel,
        EnterAt::AltButton => EnterAnswer::Alt,
    }
}

/// Enter (or the keypad's) with no modifier.
fn is_enter(k: &gpui::Keystroke) -> bool {
    matches!(k.key.as_str(), "enter" | "numpadenter") && !k.modifiers.modified()
}

/// Space with no modifier.
fn is_space(k: &gpui::Keystroke) -> bool {
    k.key == "space" && !k.modifiers.modified()
}

/// May this key release "click" the focused button of a dialog that starts on its confirm
/// button? Enter never (it answered on its press); Space only when the dialog saw its press after
/// the grace period, so a Space pressed before the dialog could be seen cannot confirm.
fn release_clicks(enter: bool, space: bool, space_pressed_here: bool) -> bool {
    if enter {
        return false;
    }
    !space || space_pressed_here
}

pub struct ConfirmDialog {
    spec: ConfirmSpec,
    /// The dialog saw a Space press (after the grace period), not yet released.
    space_pressed: bool,
    gate: QuietGate,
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
        if spec.starts_on_confirm {
            // Something the user has just asked for: Enter confirms (keys typed before the dialog
            // could be seen are still ignored on a dangerous one).
            window.focus(&confirm_focus);
        } else if spec.danger {
            // Default focus is Cancel: a stray Enter or Space cannot confirm.
            window.focus(&cancel_focus);
        }
        let opened = std::time::Instant::now();
        ConfirmDialog {
            gate: QuietGate::new(spec.quiet_period, opened),
            spec,
            space_pressed: false,
            focus: cx.focus_handle(),
            cancel_focus,
            confirm_focus,
            alt_focus,
            scroll: ScrollHandle::new(),
            opened,
        }
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self
            .gate
            .allows(GateButton::Confirm, std::time::Instant::now())
        {
            return;
        }
        let then = self.spec.then.clone();
        cx.emit(AppRequest::CloseDialog);
        window.defer(cx, move |window, cx| then(window, cx));
    }

    fn choose_alt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(alt) = self.spec.alt.clone() else {
            return;
        };
        if !self.gate.allows(GateButton::Alt, std::time::Instant::now()) {
            return;
        }
        cx.emit(AppRequest::CloseDialog);
        window.defer(cx, move |window, cx| (alt.then)(window, cx));
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match dialog_key(ev, window, cx) {
            Some(ModalKey::Cancel) => {
                cx.emit(AppRequest::CloseDialog);
                cx.stop_propagation();
            }
            _ if is_enter(&ev.keystroke) => {
                // Auto-repeat of an Enter held since before the dialog answers nothing.
                if ev.is_held && self.spec.starts_on_confirm {
                    cx.stop_propagation();
                    return;
                }
                let at = if self.confirm_focus.is_focused(window) {
                    EnterAt::ConfirmButton
                } else if self.cancel_focus.is_focused(window) {
                    EnterAt::CancelButton
                } else if self.alt_focus.is_focused(window) {
                    EnterAt::AltButton
                } else {
                    EnterAt::Elsewhere
                };
                match enter_answer(self.spec.starts_on_confirm, self.spec.danger, at) {
                    EnterAnswer::Confirm => self.confirm(window, cx),
                    EnterAnswer::Cancel => cx.emit(AppRequest::CloseDialog),
                    EnterAnswer::Alt => self.choose_alt(window, cx),
                    EnterAnswer::Release => return,
                }
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    /// A dialog that starts on its confirm button: the keyboard "click" of a focused button comes
    /// with the key's release, which [`release_clicks`] decides.
    fn on_key_up_capture(
        &mut self,
        ev: &gpui::KeyUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.spec.starts_on_confirm {
            return;
        }
        let space = is_space(&ev.keystroke);
        if !release_clicks(is_enter(&ev.keystroke), space, self.space_pressed) {
            window.prevent_default();
            cx.stop_propagation();
        }
        if space {
            self.space_pressed = false;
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
        self.gate.key(std::time::Instant::now());
        if key_in_grace(
            self.spec.danger,
            self.spec.unattended,
            &ev.keystroke.key,
            self.opened,
            std::time::Instant::now(),
        ) {
            cx.stop_propagation();
            return;
        }
        if self.spec.starts_on_confirm && is_space(&ev.keystroke) {
            if ev.is_held {
                cx.stop_propagation();
            } else {
                self.space_pressed = true;
            }
        }
    }
}

impl Render for ConfirmDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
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
            .capture_key_up(cx.listener(Self::on_key_up_capture))
            .on_key_down(cx.listener(Self::on_key))
            .child(modal_frame(
                &p,
                window,
                self.spec.title.clone(),
                width,
                body.into_any_element(),
                Some(footer),
            ))
    }
}

/// What a prompt dialog passes on: the trimmed text, or `None` for an empty answer where a name
/// is required (the dialog then shows its error instead).
fn prompt_answer(raw: &str, allow_empty: bool) -> Option<String> {
    let t = raw.trim();
    (allow_empty || !t.is_empty()).then(|| t.to_string())
}

pub struct PromptDialog {
    spec: PromptSpec,
    field: Entity<TextField>,
    focus: FocusHandle,
    error: Option<String>,
    /// The answer was given: a repeated Enter (or a second click) before the dialog is gone does nothing.
    answered: crate::ui::in_flight::InFlight,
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
            answered: Default::default(),
            _sub: sub,
        }
    }

    fn accept(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = prompt_answer(self.field.read(cx).text(), self.spec.allow_empty) else {
            self.error = Some("A name is required.".into());
            cx.notify();
            return;
        };
        if !self.answered.begin() {
            return;
        }
        let then = self.spec.then.clone();
        cx.emit(AppRequest::CloseDialog);
        window.defer(cx, move |window, cx| then(text, window, cx));
    }
}

impl Render for PromptDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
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
                window,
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
    fn continuous_typing_never_activates_connect_but_a_pause_then_tab_return_does() {
        let t = Instant::now();
        let ms = |n| t + Duration::from_millis(n);
        let mut g = QuietGate::new(true, t);
        // Keys 300 ms apart for six seconds: Tab, Return and the rest all land while typing.
        for i in 1..=20 {
            g.key(ms(i * 300));
            assert!(
                !g.allows(GateButton::Confirm, ms(i * 300)),
                "key {i} must not reach Connect"
            );
            assert!(!g.allows(GateButton::Alt, ms(i * 300)));
            assert!(g.allows(GateButton::Cancel, ms(i * 300)));
        }
        // Typing stops at 6.0 s: a click 1 s later is fine, 0.999 s later is not.
        assert!(!g.allows(GateButton::Confirm, ms(6000 + 999)));
        assert!(g.allows(GateButton::Confirm, ms(6000 + 1000)));
        // A key half a second after the last one restarts the wait and arms nothing.
        let mut g2 = g;
        g2.key(ms(6500));
        assert!(!g2.allows(GateButton::Confirm, ms(6500)));
        // After a pause: Tab arms, Return right after goes through.
        g.key(ms(7500));
        assert!(g.allows(GateButton::Confirm, ms(7600)));
        g.key(ms(7600));
        assert!(g.allows(GateButton::Confirm, ms(7600)));
    }

    #[test]
    fn the_alt_button_obeys_the_same_quiet_period() {
        let t = Instant::now();
        let ms = |n| t + Duration::from_millis(n);
        let mut g = QuietGate::new(true, t);
        g.key(ms(300));
        g.key(ms(700));
        assert!(!g.allows(GateButton::Alt, ms(800)));
        assert!(!QuietGate::new(true, t).allows(GateButton::Alt, ms(999)));
        assert!(QuietGate::new(true, t).allows(GateButton::Alt, ms(1000)));
        g.key(ms(2000));
        g.key(ms(2050));
        assert!(g.allows(GateButton::Alt, ms(2060)));
    }

    #[test]
    fn a_dialog_that_did_not_opt_in_has_no_quiet_period() {
        let t = Instant::now();
        let mut g = QuietGate::new(false, t);
        g.key(t);
        assert!(g.allows(GateButton::Confirm, t));
        assert!(g.allows(GateButton::Alt, t));
    }

    /// The owner's new-user review: a question about something the user has just asked for
    /// (close a tab, reconnect, send their own text) starts on its button and Enter answers it.
    #[test]
    fn a_dialog_that_starts_on_confirm_answers_enter_for_the_focused_button() {
        use EnterAnswer as A;
        use EnterAt as At;
        for danger in [true, false] {
            assert_eq!(enter_answer(true, danger, At::Elsewhere), A::Confirm);
            assert_eq!(enter_answer(true, danger, At::ConfirmButton), A::Confirm);
            assert_eq!(enter_answer(true, danger, At::CancelButton), A::Cancel);
            assert_eq!(enter_answer(true, danger, At::AltButton), A::Alt);
        }
    }

    #[test]
    fn other_dialogs_keep_their_enter() {
        use EnterAnswer as A;
        use EnterAt as At;
        // A plain question confirms on Enter when the dialog itself has the keyboard.
        assert_eq!(enter_answer(false, false, At::Elsewhere), A::Confirm);
        // A dangerous one never on Enter alone: only a focused button, on the key's release.
        assert_eq!(enter_answer(false, true, At::Elsewhere), A::Release);
        for at in [At::ConfirmButton, At::CancelButton, At::AltButton] {
            assert_eq!(enter_answer(false, true, at), A::Release);
            assert_eq!(enter_answer(false, false, at), A::Release);
        }
    }

    #[test]
    fn a_key_release_never_clicks_for_enter_and_only_for_a_space_pressed_here() {
        assert!(
            !release_clicks(true, false, false),
            "Enter answered on its press"
        );
        assert!(
            !release_clicks(false, true, false),
            "a Space pressed before the dialog"
        );
        assert!(release_clicks(false, true, true));
        assert!(release_clicks(false, false, false), "other keys pass");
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

    #[test]
    fn an_empty_prompt_answer_passes_only_where_it_is_allowed() {
        assert_eq!(prompt_answer("  name ", false), Some("name".into()));
        assert_eq!(prompt_answer("   ", false), None);
        assert_eq!(prompt_answer("", false), None);
        assert_eq!(
            prompt_answer("  ", true),
            Some(String::new()),
            "a rename to nothing means the automatic label"
        );
    }
}
