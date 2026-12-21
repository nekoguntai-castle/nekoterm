//! The conflict dialog: one question about one destination file that already exists, with the
//! answers the engine offers. The default (Enter on the dialog, Esc) is Skip: nothing is replaced
//! unless the user picks Overwrite on purpose.

use super::board::describe_sizes;
use super::model::format_mtime;
use crate::confirm::in_grace;
use crate::ui::flex::LayoutExt;
use crate::ui::modal::{ModalKey, dialog_footer, dialog_key, dialog_root, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::scale::{R_CONTROL, T_SMALL};
use crate::ui::widgets::{Btn, checkbox};
use gpui::{
    Context, EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement, KeyDownEvent,
    ParentElement, Render, Styled, Window, div, px,
};
use nekoterm_core::ssh::sftp::{Conflict, ConflictAction};

/// What the user chose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConflictChoice {
    pub action: ConflictAction,
    /// Also for the other conflicts of this batch of transfers.
    pub for_batch: bool,
}

pub struct ConflictDialog {
    conflict: Conflict,
    /// The transfer the question is about, as its row draws it (from the real name).
    of: String,
    /// How many more questions wait behind this one.
    more: usize,
    /// True when this conflict would overwrite an existing file on a Production host.
    prod_lock: bool,
    /// Unchecked by default on Production; must be ticked before Overwrite enables.
    prod_armed: bool,
    focus: FocusHandle,
    skip_focus: FocusHandle,
    for_batch: bool,
    opened: std::time::Instant,
    /// The keyboard was put on Skip (done at the first draw, where a window is at hand).
    did_focus: bool,
}

impl EventEmitter<ConflictChoice> for ConflictDialog {}

impl Focusable for ConflictDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ConflictDialog {
    pub fn new(
        conflict: Conflict,
        of: String,
        more: usize,
        prod_lock: bool,
        cx: &mut Context<Self>,
    ) -> ConflictDialog {
        let skip_focus = cx.focus_handle().tab_stop(true);
        ConflictDialog {
            did_focus: false,
            conflict,
            of,
            more,
            prod_lock,
            prod_armed: false,
            focus: cx.focus_handle(),
            skip_focus,
            for_batch: false,
            opened: std::time::Instant::now(),
        }
    }

    /// Whether this dialog was opened with SFTP Prod-Lock active (so Overwrite required explicit
    /// arming).
    pub fn is_prod_locked(&self) -> bool {
        self.prod_lock
    }

    /// Whether choosing `action` is allowed given `prod_lock` and `prod_armed`.
    pub fn action_allowed(action: ConflictAction, prod_lock: bool, prod_armed: bool) -> bool {
        !(prod_lock && action == ConflictAction::Overwrite && !prod_armed)
    }

    fn choose(&mut self, action: ConflictAction, cx: &mut Context<Self>) {
        // A key typed before the dialog could be seen must not answer it (Esc excepted: it is Skip).
        if action != ConflictAction::Skip && in_grace(self.opened, std::time::Instant::now()) {
            return;
        }
        if !Self::action_allowed(action, self.prod_lock, self.prod_armed) {
            return;
        }
        cx.emit(ConflictChoice {
            action,
            // Never persist batch Overwrite on a Production host.
            for_batch: self.for_batch && !(self.prod_lock && action == ConflictAction::Overwrite),
        });
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            self.choose(ConflictAction::Skip, cx);
            cx.stop_propagation();
        }
    }
}

impl Render for ConflictDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Skip is where the keyboard starts: a stray Enter or Space replaces nothing.
        if !self.did_focus {
            self.did_focus = true;
            window.focus(&self.skip_focus);
        }
        let p = palette::current(cx);
        let c = &self.conflict;
        let mut body = div().vbox().gap(px(8.0)).text_color(hsla(p.text));
        if self.prod_lock {
            body = body.child(
                div()
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(hsla(p.danger))
                    .bg(hsla(p.panel))
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.danger))
                    .child("PROD LOCK: Overwriting an existing file on a Production host. Batch overwrite is disabled on Production."),
            );
        }
        body = body
            .child(div().child(format!(
                "\"{}\" already exists in the destination.",
                super::model::safe_text(c.destination.as_str().as_bytes())
            )))
            .child(
                // The engine's text has its invisible characters removed; the row's name is drawn
                // from the real bytes, so the two can be matched.
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child(format!("Part of: {}", self.of)),
            )
            .child(
                div()
                    .text_color(hsla(p.text_dim))
                    .child(describe_sizes(c.source_size, c.destination_size)),
            )
            .child(div().text_color(hsla(p.text_dim)).child(format!(
                "New file modified {} (UTC). Existing file modified {} (UTC).",
                format_mtime(c.source_mtime),
                format_mtime(c.destination_mtime)
            )))
            .child(checkbox(
                "conflict-batch",
                if self.prod_lock {
                    "Do the same for the other conflicts of this batch (Skip / Keep both only)"
                } else {
                    "Do the same for the other conflicts of this batch"
                },
                self.for_batch,
                true,
                &p,
                cx.listener(|this, _e, _w, cx| {
                    this.for_batch = !this.for_batch;
                    cx.notify();
                }),
            ));
        if self.prod_lock {
            body = body.child(checkbox(
                "conflict-prod-arm",
                "Allow overwriting on Production",
                self.prod_armed,
                true,
                &p,
                cx.listener(|this, _e, _w, cx| {
                    this.prod_armed = !this.prod_armed;
                    cx.notify();
                }),
            ));
        }
        if self.more > 0 {
            body = body.child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child(format!(
                        "{} more question{} will follow.",
                        self.more,
                        if self.more == 1 { "" } else { "s" }
                    )),
            );
        }
        let footer = dialog_footer()
            .child(
                Btn::primary("conflict-skip", "Skip", &p)
                    .on(cx.listener(|this, _e, _w, cx| this.choose(ConflictAction::Skip, cx)))
                    .track_focus(&self.skip_focus),
            )
            .child(
                Btn::secondary("conflict-rename", "Keep both", &p)
                    .on(cx.listener(|this, _e, _w, cx| this.choose(ConflictAction::Rename, cx))),
            )
            .child(
                Btn::danger("conflict-overwrite", "Overwrite", &p)
                    .enabled(Self::action_allowed(
                        ConflictAction::Overwrite,
                        self.prod_lock,
                        self.prod_armed,
                    ))
                    .on(cx.listener(|this, _e, _w, cx| this.choose(ConflictAction::Overwrite, cx))),
            )
            .child(
                Btn::secondary("conflict-cancel", "Cancel transfer", &p)
                    .on(cx.listener(|this, _e, _w, cx| this.choose(ConflictAction::Cancel, cx))),
            )
            .into_any_element();
        dialog_root("conflict-dialog", &self.focus, cx.listener(Self::on_key)).child(modal_frame(
            &p,
            window,
            "File already exists".to_string(),
            520.0,
            body.into_any_element(),
            Some(footer),
        ))
    }
}

/// Returns `true` when an SFTP confirmation/conflict dialog opened without SFTP Prod-Lock active,
/// but Prod-Lock became active before the user confirmed (TOCTOU fail-closed abort).
pub fn prod_lock_mid_dialog_aborted(confirmed_for_prod: bool, prod_locked_now: bool) -> bool {
    !confirmed_for_prod && prod_locked_now
}

/// Which button a Delete question starts on. The person just asked for the delete, so Enter
/// answers it; only the Production-lock question (which also needs a typed phrase) starts on Cancel.
pub fn delete_question_starts_on_confirm(prod_locked: bool) -> bool {
    !prod_locked
}

/// What a confirmed question runs.
pub type ConfirmThen = std::rc::Rc<dyn Fn(&mut Window, &mut gpui::App)>;

/// The Delete question of a Files browser. Under the Production lock it also needs the typed
/// phrase and starts on Cancel (see [`delete_question_starts_on_confirm`]).
pub fn delete_confirm_spec(
    title: String,
    message: String,
    n: usize,
    prod_locked: bool,
    details: Vec<crate::binding_trust::DetailLine>,
    then: ConfirmThen,
) -> crate::app::ConfirmSpec {
    crate::app::ConfirmSpec {
        title,
        message,
        confirm_label: format!("Delete {n}"),
        cancel_label: None,
        danger: true,
        starts_on_confirm: delete_question_starts_on_confirm(prod_locked),
        unattended: false,
        quiet_period: false,
        alt: None,
        details,
        require_phrase: prod_locked.then(|| crate::app::ConfirmPhrase {
            prompt: "Type DELETE to confirm deleting from Production:".into(),
            expected: "DELETE".into(),
        }),
        then,
    }
}

/// "A folder named X is already there. Put the files into it?": asked after a download the person
/// started, so it starts on its action.
pub fn merge_confirm_spec(
    title: String,
    message: String,
    then: ConfirmThen,
) -> crate::app::ConfirmSpec {
    crate::app::ConfirmSpec {
        title,
        message,
        confirm_label: "Put the files into it".into(),
        cancel_label: None,
        danger: false,
        starts_on_confirm: true,
        unattended: false,
        quiet_period: false,
        alt: None,
        details: Vec::new(),
        require_phrase: None,
        then,
    }
}

/// Does the Production confirmation given when an edit's download was started still count when
/// the download ends? Only while the lock is still on and no lock-off period came between: the
/// answer was for the period it was given in (`period_then`), and a download that spans a lock
/// off and on again must not turn into a confirmed session.
pub fn edit_start_confirmation_holds(
    confirmed: bool,
    lock_on_now: bool,
    period_then: u64,
    period_now: u64,
) -> bool {
    confirmed && lock_on_now && period_then == period_now
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_started_after_a_lock_off_on_is_not_confirmed() {
        // The question was answered in period 3 with the lock on.
        assert!(edit_start_confirmation_holds(true, true, 3, 3));
        // Never confirmed: nothing to keep.
        assert!(!edit_start_confirmation_holds(false, true, 3, 3));
        // The lock went off meanwhile (period 4), and is on again by the time the download ends.
        assert!(!edit_start_confirmation_holds(true, true, 3, 4));
        // The lock is off at the end: nothing is confirmed either.
        assert!(!edit_start_confirmation_holds(true, false, 3, 3));
    }

    #[test]
    fn prod_lock_gates_overwrite_until_armed() {
        assert!(!ConflictDialog::action_allowed(
            ConflictAction::Overwrite,
            true,
            false
        ));
        assert!(ConflictDialog::action_allowed(
            ConflictAction::Overwrite,
            true,
            true
        ));
        assert!(ConflictDialog::action_allowed(
            ConflictAction::Skip,
            true,
            false
        ));
        assert!(ConflictDialog::action_allowed(
            ConflictAction::Rename,
            true,
            false
        ));
        assert!(ConflictDialog::action_allowed(
            ConflictAction::Overwrite,
            false,
            false
        ));
    }

    #[test]
    fn a_delete_the_person_asked_for_starts_on_delete_and_a_production_one_on_cancel() {
        assert!(delete_question_starts_on_confirm(false));
        assert!(!delete_question_starts_on_confirm(true));
    }

    fn no_then() -> ConfirmThen {
        std::rc::Rc::new(|_, _| {})
    }

    #[test]
    fn the_questions_the_person_asked_for_start_on_their_action() {
        // Remote and local Delete (no lock): starts on Delete, no phrase.
        let d = delete_confirm_spec(
            "Delete 2 items?".into(),
            "m".into(),
            2,
            false,
            vec![],
            no_then(),
        );
        assert!(d.starts_on_confirm && d.danger && d.require_phrase.is_none());
        assert_eq!(d.confirm_label, "Delete 2");
        // Under the Production lock: Cancel first, and the typed phrase.
        let p = delete_confirm_spec(
            "PROD LOCK: Delete 2 items?".into(),
            "m".into(),
            2,
            true,
            vec![],
            no_then(),
        );
        assert!(!p.starts_on_confirm && p.danger);
        assert_eq!(
            p.require_phrase.as_ref().map(|r| r.expected.as_str()),
            Some("DELETE")
        );
        // The folder merge question of a download the person started.
        let m = merge_confirm_spec("t".into(), "m".into(), no_then());
        assert!(m.starts_on_confirm);
        assert_eq!(m.confirm_label, "Put the files into it");
    }

    #[test]
    fn prod_lock_mid_dialog_aborts_only_when_lock_activated_after_open() {
        assert!(prod_lock_mid_dialog_aborted(false, true));
        assert!(!prod_lock_mid_dialog_aborted(false, false));
        assert!(!prod_lock_mid_dialog_aborted(true, true));
        assert!(!prod_lock_mid_dialog_aborted(true, false));
    }
}
