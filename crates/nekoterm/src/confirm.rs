//! Two small dialogs the rest of the app uses: a yes/no confirmation and a one-line
//! text prompt (group names). They are also the reference for how a dialog is built:
//! an entity that is `Focusable + EventEmitter<AppRequest>` and renders through
//! `modal_frame`; the root shows it in a backdrop and traps Tab inside it.

use crate::app::{AppRequest, ConfirmSpec, PromptSpec};
use crate::ui::flex::LayoutExt;
use crate::ui::modal::{ModalKey, dialog_footer, dialog_key, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::scale::{R_CONTROL, T_CAPTION, T_SMALL};
use crate::ui::scroll::scroll_container;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{Btn, ButtonKind, button};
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

/// Whether the text typed into a [`crate::app::ConfirmPhrase`] input matches the required phrase
/// (exact case-sensitive match after trimming surrounding whitespace).
pub fn phrase_matches(entered: &str, expected: &str) -> bool {
    !expected.is_empty() && entered.trim() == expected
}

/// Whether confirming a dialog is permitted right now: outside `DANGER_GRACE` (when `danger`) AND,
/// if a confirmation phrase is required, the typed phrase matches `expected`.
pub fn can_confirm_with_phrase(
    phrase: Option<(&str, &str)>,
    danger: bool,
    opened: std::time::Instant,
    now: std::time::Instant,
) -> bool {
    if confirm_click_in_grace(danger, opened, now) {
        return false;
    }
    match phrase {
        Some((entered, expected)) => phrase_matches(entered, expected),
        None => true,
    }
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
/// the dialog has seen its quiet window with no key press. The first key that arrives after such a
/// pause arms the dialog, so "pause, Tab, Return" works while continuous typing never gets
/// through. A mouse click needs only the pause. Pure: the caller passes the time.
#[derive(Clone, Copy, Debug)]
pub struct QuietGate {
    enabled: bool,
    last_key: std::time::Instant,
    duration: std::time::Duration,
    armed: bool,
}

impl QuietGate {
    /// A gate for a dialog opened at `opened`; with `enabled` false every button answers always.
    pub fn new(enabled: bool, opened: std::time::Instant) -> QuietGate {
        Self::with_duration(enabled, opened, QUIET_PERIOD)
    }

    /// A gate with an explicit quiet window `duration` (e.g. [`DANGER_GRACE`] for 500 ms consent
    /// dialogs).
    pub fn with_duration(
        enabled: bool,
        opened: std::time::Instant,
        duration: std::time::Duration,
    ) -> QuietGate {
        QuietGate {
            enabled,
            last_key: opened,
            duration,
            armed: false,
        }
    }

    fn quiet_at(&self, now: std::time::Instant) -> bool {
        now.saturating_duration_since(self.last_key) >= self.duration
    }

    /// Record a key press (any key, Escape included) at `now`.
    pub fn key(&mut self, now: std::time::Instant) {
        if self.quiet_at(now) {
            self.armed = true;
        }
        self.last_key = now.max(self.last_key);
    }

    /// Has no key been pressed for the quiet window before `now`? Unlike [`QuietGate::allows`] this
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

/// Outcome of one poll tick in [`watch_request_gone`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WatchPoll {
    /// Request is still waiting and unanswered: keep polling.
    Wait,
    /// Request went away before being answered: emit [`AppRequest::CloseDialog`] and stop polling.
    Close,
    /// Dialog was already answered: stop polling immediately without emitting again.
    Stop,
}

/// Poll every 250 ms via `poll`: emit [`AppRequest::CloseDialog`] on [`WatchPoll::Close`] and exit
/// immediately on either [`WatchPoll::Close`] or [`WatchPoll::Stop`]. Shared by unattended
/// trust-consent dialogs (`X11TrustDialog`, `AgentFwdTrustDialog`).
pub(crate) fn watch_request_gone<V: EventEmitter<AppRequest> + 'static>(
    cx: &mut Context<V>,
    poll: impl Fn(&mut V) -> WatchPoll + 'static,
) -> gpui::Task<()> {
    const WATCH_EVERY: std::time::Duration = std::time::Duration::from_millis(250);
    cx.spawn(async move |this, cx| {
        loop {
            cx.background_executor().timer(WATCH_EVERY).await;
            let keep_going = this.update(cx, |d, cx| match poll(d) {
                WatchPoll::Wait => true,
                WatchPoll::Close => {
                    cx.emit(AppRequest::CloseDialog);
                    false
                }
                WatchPoll::Stop => false,
            });
            if !keep_going.unwrap_or(false) {
                break;
            }
        }
    })
}

/// Capture-phase key handler for unattended trust-consent dialogs: optionally advances a
/// [`QuietGate`] on non-Escape keys, then swallows keys within [`key_in_grace`].
pub(crate) fn trust_key_capture(
    ev: &KeyDownEvent,
    opened: std::time::Instant,
    gate: Option<&mut QuietGate>,
    cx: &mut gpui::App,
) {
    let now = std::time::Instant::now();
    if let Some(g) = gate
        && ev.keystroke.key != "escape"
    {
        g.key(now);
    }
    if key_in_grace(true, true, &ev.keystroke.key, opened, now) {
        cx.stop_propagation();
    }
}

/// True when a keyboard-activated button click landed inside [`DANGER_GRACE`].
pub(crate) fn keyboard_click_in_grace(e: &gpui::ClickEvent, opened: std::time::Instant) -> bool {
    e.is_keyboard() && in_grace(opened, std::time::Instant::now())
}

/// Shared body layout for trust-consent dialogs (`X11TrustDialog`, `AgentFwdTrustDialog`):
/// primary warning paragraph, dim explanation paragraph, and dim caption metadata lines.
pub(crate) fn trust_consent_body(
    warning: String,
    explanation: &'static str,
    metadata: impl IntoIterator<Item = String>,
    p: &palette::Palette,
) -> gpui::Div {
    let mut body = div()
        .vbox()
        .gap(px(8.0))
        .text_color(hsla(p.text))
        .child(div().child(warning))
        .child(div().text_color(hsla(p.text_dim)).child(explanation));
    for line in metadata {
        body = body.child(
            div()
                .text_size(px(T_CAPTION))
                .text_color(hsla(p.text_dim))
                .child(line),
        );
    }
    body
}

/// Where the keyboard is when Enter or Space is pressed or released in a confirm dialog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyAt {
    ConfirmButton,
    CancelButton,
    AltButton,
    /// The dialog itself (or anything else in it).
    Elsewhere,
}

/// The two keys that answer a dialog that starts on its confirm button.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AnswerKey {
    Enter,
    Space,
}

/// What a dialog that starts on its confirm button does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    Confirm,
    Cancel,
    Alt,
}

/// Within this time after the dialog saw a key's release, a press of the same key is auto-repeat
/// (X11 sends a held key as release and press pairs, without marking them held).
const REPEAT_GAP: std::time::Duration = std::time::Duration::from_millis(120);

/// The key of an Enter, keypad Enter or Space event, whatever the modifiers.
fn answer_key(k: &gpui::Keystroke) -> Option<AnswerKey> {
    match k.key.as_str() {
        "enter" | "numpadenter" => Some(AnswerKey::Enter),
        "space" => Some(AnswerKey::Space),
        _ => None,
    }
}

/// What a key answers in a dialog that starts on its confirm button: the focused button, and
/// Enter with the dialog itself focused confirms.
fn answer(key: AnswerKey, at: KeyAt) -> Option<Answer> {
    match at {
        KeyAt::ConfirmButton => Some(Answer::Confirm),
        KeyAt::CancelButton => Some(Answer::Cancel),
        KeyAt::AltButton => Some(Answer::Alt),
        KeyAt::Elsewhere => (key == AnswerKey::Enter).then_some(Answer::Confirm),
    }
}

/// The Enter and Space presses a dialog that starts on its confirm button has seen. It answers on
/// a key's release, and only for a press it saw itself: not held, not a repeat, no modifier, no
/// other key in between, on the same button. So a key pressed before the dialog existed (the Enter
/// that ran a palette entry), held, or pressed in another window answers nothing, and the release
/// that answers never reaches what gets the keyboard after the dialog closes.
#[derive(Default)]
struct Presses {
    down: Option<(AnswerKey, KeyAt)>,
    last_up: Option<(AnswerKey, std::time::Instant)>,
}

impl Presses {
    /// A key press the dialog saw (after its grace period).
    fn press(
        &mut self,
        key: Option<AnswerKey>,
        plain: bool,
        held: bool,
        at: KeyAt,
        now: std::time::Instant,
    ) {
        let repeat = |k: AnswerKey| {
            self.last_up
                .is_some_and(|(u, t)| u == k && now.saturating_duration_since(t) < REPEAT_GAP)
        };
        self.down = match key {
            Some(k) if plain && !held && !repeat(k) => Some((k, at)),
            _ => None,
        };
    }

    /// A release of Enter or Space: the answer it gives, if any.
    fn release(&mut self, key: AnswerKey, at: KeyAt, now: std::time::Instant) -> Option<Answer> {
        self.last_up = Some((key, now));
        match self.down.take() {
            Some((k, a)) if k == key && a == at => answer(key, at),
            _ => None,
        }
    }
}

pub struct ConfirmDialog {
    spec: ConfirmSpec,
    /// Enter and Space presses seen by a dialog that starts on its confirm button.
    presses: Presses,
    gate: QuietGate,
    focus: FocusHandle,
    /// The Cancel button: where a dangerous dialog starts.
    cancel_focus: FocusHandle,
    confirm_focus: FocusHandle,
    alt_focus: FocusHandle,
    /// Optional confirmation-phrase input when `spec.require_phrase` is set.
    phrase_field: Option<Entity<TextField>>,
    _phrase_sub: Option<Subscription>,
    scroll: ScrollHandle,
    opened: std::time::Instant,
    /// Set synchronously right before emitting `CloseDialog` on Confirm or Alt so `Root::remove_modal`
    /// can distinguish user acceptance from Cancel / Escape / window close before the deferred `then` runs.
    accepted: bool,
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
        if spec.require_phrase.is_some() {
            // A phrase-gated confirmation never starts on Confirm or answers on bare Enter.
            spec.starts_on_confirm = false;
        }
        let cancel_focus = cx.focus_handle().tab_stop(true);
        let confirm_focus = cx.focus_handle().tab_stop(true);
        let alt_focus = cx.focus_handle().tab_stop(true);
        let (phrase_field, phrase_sub) = if let Some(phrase) = &spec.require_phrase {
            let ph = crate::ui::display::display_text(&phrase.expected, 40);
            let field = cx.new(|cx| TextField::new("confirm-phrase-field", cx).placeholder(ph));
            let sub =
                cx.subscribe_in(
                    &field,
                    window,
                    |this, _f, ev: &FieldEvent, window, cx| match ev {
                        FieldEvent::Submit => {
                            if this.confirm_allowed(std::time::Instant::now(), cx) {
                                this.confirm(window, cx);
                            }
                        }
                        FieldEvent::Cancel => cx.emit(AppRequest::CloseDialog),
                        FieldEvent::Changed => cx.notify(),
                    },
                );
            field.update(cx, |f, _| f.focus(window));
            (Some(field), Some(sub))
        } else {
            if spec.starts_on_confirm {
                // Something the user has just asked for: Enter confirms (keys typed before the dialog
                // could be seen are still ignored on a dangerous one).
                window.focus(&confirm_focus);
            } else if spec.danger {
                // Default focus is Cancel: a stray Enter or Space cannot confirm.
                window.focus(&cancel_focus);
            }
            (None, None)
        };
        let opened = std::time::Instant::now();
        ConfirmDialog {
            gate: QuietGate::new(spec.quiet_period, opened),
            spec,
            presses: Presses::default(),
            focus: cx.focus_handle(),
            cancel_focus,
            confirm_focus,
            alt_focus,
            phrase_field,
            _phrase_sub: phrase_sub,
            scroll: ScrollHandle::new(),
            opened,
            accepted: false,
        }
    }

    /// True if the dialog closed because the user clicked Confirm or the secondary Alt action
    /// (as opposed to Cancel, Escape, backdrop click, or window close).
    pub fn is_accepted(&self) -> bool {
        self.accepted
    }

    /// How far the list of details scrolls: 0 when all of it is on screen.
    #[cfg(all(test, not(windows)))]
    pub(crate) fn hidden_details_for_test(&self) -> f32 {
        f32::from(self.scroll.max_offset().height)
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn message_for_test(&self) -> String {
        self.spec.message.clone()
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn confirm_for_test(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.gate.armed = true;
        if let Some(past) = self
            .opened
            .checked_sub(DANGER_GRACE + QUIET_PERIOD + std::time::Duration::from_secs(1))
        {
            self.opened = past;
        }
        self.confirm(window, cx);
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn choose_alt_for_test(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.gate.armed = true;
        if let Some(past) = self
            .opened
            .checked_sub(DANGER_GRACE + QUIET_PERIOD + std::time::Duration::from_secs(1))
        {
            self.opened = past;
        }
        self.choose_alt(window, cx);
    }

    fn phrase_ready(&self, cx: &gpui::App) -> bool {
        match (&self.spec.require_phrase, &self.phrase_field) {
            (Some(req), Some(field)) => phrase_matches(field.read(cx).text(), &req.expected),
            (Some(_), None) => false,
            (None, _) => true,
        }
    }

    fn confirm_allowed(&self, now: std::time::Instant, cx: &gpui::App) -> bool {
        let phrase = match (&self.spec.require_phrase, &self.phrase_field) {
            (Some(req), Some(field)) => Some((field.read(cx).text(), req.expected.as_str())),
            (Some(req), None) => Some(("", req.expected.as_str())),
            (None, _) => None,
        };
        can_confirm_with_phrase(phrase, self.spec.danger, self.opened, now)
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.accepted {
            return;
        }
        let now = std::time::Instant::now();
        if !self.confirm_allowed(now, cx) || !self.gate.allows(GateButton::Confirm, now) {
            return;
        }
        self.accepted = true;
        let then = self.spec.then.clone();
        cx.emit(AppRequest::CloseDialog);
        window.defer(cx, move |window, cx| then(window, cx));
    }

    fn choose_alt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.accepted {
            return;
        }
        let Some(alt) = self.spec.alt.clone() else {
            return;
        };
        if !self.gate.allows(GateButton::Alt, std::time::Instant::now()) {
            return;
        }
        self.accepted = true;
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
            // by Enter alone. (A dialog that starts on its confirm button answers in the capture
            // handlers instead: Enter never gets here.)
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

    /// Which button has the keyboard.
    fn key_at(&self, window: &Window) -> KeyAt {
        if self.confirm_focus.is_focused(window) {
            KeyAt::ConfirmButton
        } else if self.cancel_focus.is_focused(window) {
            KeyAt::CancelButton
        } else if self.alt_focus.is_focused(window) {
            KeyAt::AltButton
        } else {
            KeyAt::Elsewhere
        }
    }

    /// A dialog that starts on its confirm button answers on the release of an Enter or Space it
    /// saw pressed ([`Presses`]). No Enter or Space release goes on from here: not to a button
    /// (whose own keyboard click would skip these checks), and not to whatever has the keyboard
    /// once the dialog is gone.
    fn on_key_up_capture(
        &mut self,
        ev: &gpui::KeyUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.spec.starts_on_confirm {
            return;
        }
        let Some(key) = answer_key(&ev.keystroke) else {
            return;
        };
        window.prevent_default();
        cx.stop_propagation();
        let at = self.key_at(window);
        match self.presses.release(key, at, std::time::Instant::now()) {
            Some(Answer::Confirm) => self.confirm(window, cx),
            Some(Answer::Cancel) => cx.emit(AppRequest::CloseDialog),
            Some(Answer::Alt) => self.choose_alt(window, cx),
            None => {}
        }
    }

    /// A button "click" made by a key (Enter or Space released on a focused button) within the
    /// grace period of a dangerous dialog: the key was typed before the dialog existed.
    fn keyboard_click_too_early(&self, e: &gpui::ClickEvent) -> bool {
        self.spec.danger && e.is_keyboard() && in_grace(self.opened, std::time::Instant::now())
    }

    /// Runs before the buttons see a key (capture phase): a dangerous dialog ignores keys typed
    /// right after it appeared. Esc still cancels. A dialog that starts on its confirm button
    /// notes Enter and Space presses here (they answer on their release) and keeps them from the
    /// buttons and the dialog's own Enter.
    fn on_key_capture(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let now = std::time::Instant::now();
        self.gate.key(now);
        if key_in_grace(
            self.spec.danger,
            self.spec.unattended,
            &ev.keystroke.key,
            self.opened,
            now,
        ) {
            self.presses
                .press(None, false, false, KeyAt::Elsewhere, now);
            cx.stop_propagation();
            return;
        }
        if self.spec.starts_on_confirm {
            let key = answer_key(&ev.keystroke);
            let at = self.key_at(window);
            let plain = !ev.keystroke.modifiers.modified();
            self.presses.press(key, plain, ev.is_held, at, now);
            if key.is_some() {
                cx.stop_propagation();
            }
        }
    }
}

impl Render for ConfirmDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        let width = if self.spec.details.is_empty() {
            420.0
        } else {
            640.0
        };
        // Body and list are as tall as what they hold and give way only when the window is short.
        let mut body = div()
            .vbox()
            .flex_shrink()
            .min_h_0()
            .gap(px(8.0))
            .text_color(hsla(p.text))
            .child(div().flex_none().child(self.spec.message.clone()));
        if !self.spec.details.is_empty() {
            // The padding is the content's: on the scrolling box itself it counts twice (the thumb
            // covers it too), and a list that fits would still scroll.
            let mut list = div().vbox().flex_none().gap(px(6.0)).p(px(8.0));
            for l in &self.spec.details {
                let color = if l.danger { p.danger } else { p.text };
                list = list.child(
                    div()
                        .vbox()
                        .flex_none()
                        .child(
                            div()
                                .text_size(px(T_CAPTION))
                                .text_color(hsla(p.text_dim))
                                .child(crate::ui::display::display_text(&l.label, 120)),
                        )
                        .child(div().text_color(hsla(color)).child(l.text.clone())),
                );
            }
            body = body.child(
                scroll_container("confirm-details", &self.scroll, &p)
                    .flex_shrink()
                    .min_h_0()
                    .vbox()
                    .border_1()
                    .border_color(hsla(p.border))
                    .rounded(px(R_CONTROL))
                    .bg(hsla(p.input_bg))
                    .child(list),
            );
        }
        if let (Some(req), Some(field)) = (&self.spec.require_phrase, &self.phrase_field) {
            field.update(cx, |f, _| f.set_palette(p));
            body = body.child(
                div()
                    .vbox()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_size(px(T_SMALL))
                            .text_color(hsla(p.danger))
                            .child(crate::ui::display::display_text(&req.prompt, 160)),
                    )
                    .child(field.clone()),
            );
        }
        let confirm_enabled = self.phrase_ready(cx);
        let alt_button = self.spec.alt.as_ref().map(|alt| {
            Btn::secondary("alt", crate::ui::display::display_text(&alt.label, 80), &p)
                .on(cx.listener(|this, _e: &gpui::ClickEvent, window, cx| {
                    if !confirm_click_in_grace(
                        this.spec.danger,
                        this.opened,
                        std::time::Instant::now(),
                    ) {
                        this.choose_alt(window, cx)
                    }
                }))
                .track_focus(&self.alt_focus)
        });
        let footer = dialog_footer()
            .child(
                Btn::secondary(
                    "cancel",
                    crate::ui::display::display_text(self.spec.cancel_text(), 40),
                    &p,
                )
                .on(cx.listener(|this, e: &gpui::ClickEvent, _w, cx| {
                    // The key-up of a key typed before the dialog appeared must not click.
                    if !this.keyboard_click_too_early(e) {
                        cx.emit(AppRequest::CloseDialog)
                    }
                }))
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
                    confirm_enabled,
                    &p,
                    cx.listener(|this, _e: &gpui::ClickEvent, window, cx| {
                        // A pointer click counts too: the dialog can appear under a click.
                        if this.confirm_allowed(std::time::Instant::now(), cx) {
                            this.confirm(window, cx)
                        }
                    }),
                )
                .track_focus(&self.confirm_focus),
            )
            .into_any_element();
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
    shown_scroll: gpui::ScrollHandle,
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
            shown_scroll: Default::default(),
            answered: Default::default(),
            _sub: sub,
        }
    }

    /// The note and text shown under the field.
    #[cfg(all(test, not(windows)))]
    pub(crate) fn shown_for_test(&self) -> Option<(&'static str, String)> {
        self.spec.shown.as_ref().map(|s| (s.note, s.text.clone()))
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
            .vbox()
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
        if let Some(shown) = &self.spec.shown {
            let mut list = scroll_container("prompt-shown", &self.shown_scroll, &p)
                .max_h(px(240.0))
                .vbox()
                .p(px(8.0))
                .border_1()
                .border_color(hsla(p.border))
                .rounded(px(R_CONTROL))
                .bg(hsla(p.input_bg))
                .text_color(hsla(p.text));
            for line in shown.text.lines() {
                list = list.child(div().child(line.to_string()));
            }
            body = body
                .child(div().text_color(hsla(p.text)).child(shown.note))
                .child(list);
        }
        let width = if self.spec.shown.is_some() {
            640.0
        } else {
            420.0
        };
        let footer = dialog_footer()
            .child(
                Btn::secondary("cancel", "Cancel", &p)
                    .on(cx.listener(|_t, _e, _w, cx| cx.emit(AppRequest::CloseDialog))),
            )
            .child(
                Btn::primary("ok", self.spec.confirm_label.clone(), &p)
                    .on(cx.listener(|this, _e, window, cx| this.accept(window, cx))),
            )
            .into_any_element();
        crate::dialogs::dialog_root_close("prompt-dialog", &self.focus, cx).child(modal_frame(
            &p,
            window,
            self.spec.title.clone(),
            width,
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

    #[test]
    fn quiet_gate_with_custom_duration_respects_that_window() {
        let t = Instant::now();
        let ms = |n| t + Duration::from_millis(n);
        let mut g = QuietGate::with_duration(true, t, DANGER_GRACE);
        assert!(g.allows(GateButton::Cancel, t));
        assert!(!g.allows(GateButton::Confirm, ms(499)));
        assert!(g.allows(GateButton::Confirm, ms(500)));
        g.key(ms(400));
        assert!(!g.allows(GateButton::Confirm, ms(899)));
        assert!(g.allows(GateButton::Confirm, ms(900)));
    }

    /// Owner decision D8: a Delete or Remove question about something the person asked to delete
    /// starts on its action (Enter answers it). The sources of every such question are listed; a
    /// Delete/Remove question whose spec says `starts_on_confirm: false` fails this test unless it
    /// is in the table of exceptions with its reason. Questions that keep Cancel and are not in
    /// this scan: PROD LOCK ones (typed phrase), a changed host key, trusting X11, overwrite or
    /// replace-a-different-file questions, "Discard changes?", and "Reset all shortcuts?".
    #[test]
    fn delete_and_remove_questions_start_on_their_action() {
        // (label, reason): the question is not about something the person asked to delete.
        const EXCEPTIONS: &[(&str, &str)] = &[
            (
                "Remove shortcut",
                "asked after a shortcut was run whose command is gone, not asked for",
            ),
            (
                "Delete saved passwords\"",
                "the vault reset wipes every saved password: a security question (D4), keeps Cancel",
            ),
        ];
        let sources: &[(&str, &str)] = &[
            ("sidebar.rs", include_str!("sidebar.rs")),
            ("secrets_ui.rs", include_str!("secrets_ui.rs")),
            ("known_hosts_ui.rs", include_str!("known_hosts_ui.rs")),
            ("settings_ui.rs", include_str!("settings_ui.rs")),
            (
                "settings_ui/env_labels.rs",
                include_str!("settings_ui/env_labels.rs"),
            ),
            (
                "settings_ui/profiles.rs",
                include_str!("settings_ui/profiles.rs"),
            ),
            (
                "settings_ui/quick_commands.rs",
                include_str!("settings_ui/quick_commands.rs"),
            ),
            ("root/quick.rs", include_str!("root/quick.rs")),
            ("files/mod.rs", include_str!("files/mod.rs")),
            ("files/local.rs", include_str!("files/local.rs")),
            ("files/dialogs.rs", include_str!("files/dialogs.rs")),
        ];
        let mut checked = 0;
        for (name, src) in sources {
            let src = src.replace("\r\n", "\n");
            // Only the code, not the tests at the end of the file.
            let code = src
                .split("\n#[cfg(test)]\nmod tests")
                .next()
                .unwrap_or(&src);
            for (at, _) in code.match_indices("confirm_label:") {
                let rest = &code[at..];
                let line = rest.lines().next().unwrap_or("");
                let label = line
                    .trim_start_matches("confirm_label:")
                    .trim()
                    .trim_start_matches("format!(")
                    .trim_start_matches('"');
                if !(label.starts_with("Delete") || label.starts_with("Remove")) {
                    continue;
                }
                if EXCEPTIONS.iter().any(|(l, _)| label.starts_with(l)) {
                    continue;
                }
                let next = rest
                    .match_indices("starts_on_confirm:")
                    .next()
                    .map(|(i, _)| rest[i..].lines().next().unwrap_or(""))
                    .unwrap_or("");
                assert!(
                    !next.contains("false"),
                    "{name}: a question labelled {label:?} starts on Cancel: {next}"
                );
                checked += 1;
            }
        }
        assert!(checked >= 9, "the scan found only {checked} questions");
    }
    /// The owner's new-user review: a question about something the user has just asked for
    /// (close a tab, reconnect, send their own text) starts on its button, and Enter or Space
    /// answers for the focused button; Enter with the dialog itself focused confirms.
    #[test]
    fn a_dialog_that_starts_on_confirm_answers_for_the_focused_button() {
        use AnswerKey::{Enter, Space};
        for key in [Enter, Space] {
            assert_eq!(answer(key, KeyAt::ConfirmButton), Some(Answer::Confirm));
            assert_eq!(answer(key, KeyAt::CancelButton), Some(Answer::Cancel));
            assert_eq!(answer(key, KeyAt::AltButton), Some(Answer::Alt));
        }
        assert_eq!(answer(Enter, KeyAt::Elsewhere), Some(Answer::Confirm));
        assert_eq!(answer(Space, KeyAt::Elsewhere), None);
    }

    /// Review finding: answering on the press let the release reach the button that had the
    /// keyboard before the dialog (and click it again). The answer now comes with the release of a
    /// press the dialog saw itself.
    #[test]
    fn only_the_release_of_a_press_seen_here_answers() {
        use AnswerKey::{Enter, Space};
        let t = Instant::now();
        let ms = |n| t + Duration::from_millis(n);
        let at = KeyAt::ConfirmButton;

        // A tap: press, then release, on the same button.
        let mut p = Presses::default();
        p.press(Some(Enter), true, false, at, ms(0));
        assert_eq!(p.release(Enter, at, ms(80)), Some(Answer::Confirm));
        assert_eq!(p.release(Enter, at, ms(90)), None, "one answer per press");

        // A release whose press came before the dialog (the Enter that ran a palette entry).
        let mut p = Presses::default();
        assert_eq!(p.release(Enter, at, ms(0)), None);

        // Held: an auto-repeat press (marked held, or X11's release and press pair) arms nothing.
        let mut p = Presses::default();
        p.press(Some(Enter), true, true, at, ms(0));
        assert_eq!(p.release(Enter, at, ms(600)), None);
        let mut p = Presses::default();
        assert_eq!(p.release(Enter, at, ms(600)), None);
        p.press(Some(Enter), true, false, at, ms(601));
        assert_eq!(p.release(Enter, at, ms(630)), None, "X11 repeat");
        p.press(Some(Enter), true, false, at, ms(900));
        assert_eq!(
            p.release(Enter, at, ms(980)),
            Some(Answer::Confirm),
            "a new press"
        );

        // A modifier, another key in between, another key's release, or the keyboard moving to
        // another button between press and release: nothing.
        let mut p = Presses::default();
        p.press(Some(Space), false, false, at, ms(0));
        assert_eq!(p.release(Space, at, ms(80)), None, "Shift+Space");
        p.press(Some(Space), true, false, KeyAt::CancelButton, ms(300));
        p.press(None, true, false, KeyAt::ConfirmButton, ms(320));
        assert_eq!(p.release(Space, at, ms(380)), None, "Tab in between");
        p.press(Some(Space), true, false, KeyAt::CancelButton, ms(600));
        assert_eq!(p.release(Space, at, ms(680)), None, "pressed on Cancel");
        p.press(Some(Space), true, false, at, ms(900));
        assert_eq!(
            p.release(Enter, at, ms(980)),
            None,
            "Enter released, Space pressed"
        );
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

    #[test]
    fn confirm_phrase_requires_exact_match_and_grace_period() {
        let t = Instant::now();
        let ms = |n| t + Duration::from_millis(n);
        assert!(phrase_matches("DELETE", "DELETE"));
        assert!(phrase_matches("  DELETE  ", "DELETE"));
        assert!(!phrase_matches("delete", "DELETE"));
        assert!(!phrase_matches("", "DELETE"));
        assert!(!phrase_matches("DELETE!", "DELETE"));
        assert!(!phrase_matches("anything", ""));

        // Even with matching phrase, DANGER_GRACE blocks early confirm.
        assert!(!can_confirm_with_phrase(
            Some(("DELETE", "DELETE")),
            true,
            t,
            ms(200)
        ));
        // After grace, wrong phrase still blocks.
        assert!(!can_confirm_with_phrase(
            Some(("delete", "DELETE")),
            true,
            t,
            ms(600)
        ));
        // After grace with exact phrase -> allowed.
        assert!(can_confirm_with_phrase(
            Some(("DELETE", "DELETE")),
            true,
            t,
            ms(600)
        ));
        // No phrase required -> follows grace only.
        assert!(!can_confirm_with_phrase(None, true, t, ms(200)));
        assert!(can_confirm_with_phrase(None, true, t, ms(600)));
    }
}
