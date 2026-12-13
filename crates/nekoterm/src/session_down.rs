//! What a remote tab knows when its session goes down, and before it is (re)started: one model
//! for the SSH, remote desktop (RDP/VNC) and stream (telnet/serial) views.
//!
//! Each view used to keep the same facts as a dozen loose fields (`asked`, `banner_aside`,
//! `answered`, `edited`, the banner's question id and quiet gate, the edit form, the retry clock
//! and the failure count) and reset them by hand in every start path, differently in each. Now
//! each view holds one [`Down`] and every start path calls [`Down::reset_for`] with the kind of
//! start it is. The rules are written once, below, and tested without a window.
//!
//! What stays in the views: the session itself, why it ended (`State`, `Phase`, `SessionEnd`: they
//! differ in shape per protocol), and anything that is not about the down period.
//!
//! # Reset rules ([`StartKind`])
//!
//! Every start drops what belongs to one down period: the reconnect wait (`asked`), the "not now"
//! mark (`banner_aside`), the banner's question id, its quiet gate, the edit form and the retry
//! clock. What survives a start is `answered` (the last banner or prompt the user acted on: the
//! window's dialog may close after the start, and must find that it was answered, not that it
//! vanished). An SSH view keeps the end of a security-key touch apart from it
//! (`SshView::touch_answered`, `pane_question::Answered`).
//! The kinds differ in three facts:
//!
//! | kind                           | `edited` | failure count | auto-reconnect history |
//! |--------------------------------|----------|---------------|------------------------|
//! | `Fresh`                        | cleared  | cleared       | forgotten              |
//! | `Reconnect { target_changed }` | cleared  | kept, unless the target changed | forgotten only if the target changed |
//! | `RestartSame`                  | kept     | kept          | kept (a countdown is stopped) |
//! | `Edited`                       | set      | cleared       | forgotten              |
//!
//! The failure count is the back-off ladder (`retry_delay`): it grows with each attempt that ended
//! without ever connecting and falls back to zero when a session connects or the target is a
//! different one. A restart of the *same* target, whichever path it takes (the root reloading the
//! bookmark, or the tab reusing its plan), therefore keeps climbing the ladder: reconnecting to a
//! host that keeps refusing must not be able to start over at the shortest wait just because the
//! request went through the root.

use crate::disconnect::{self, LetterGate};
use crate::pane_question::QuestionId;
use crate::reconnect::AutoReconnect;
use std::cell::Cell;
use std::time::Instant;

/// Which kind of start is about to happen (see the table in the module docs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartKind {
    /// The tab's first start.
    Fresh,
    /// The root re-planned the start (for example from the bookmark). `target_changed`: it points
    /// somewhere other than the previous attempt did, or the previous attempt was an edited one.
    Reconnect { target_changed: bool },
    /// Start again with the plan the tab already holds.
    RestartSame,
    /// The user edited the target in the banner's form ("Edit and retry").
    Edited,
}

/// The bookmark a tab belongs to: its own, unless the user retargeted the tab ("Edit and retry"),
/// which makes it a different place. The one rule for every remote view's `bookmark_id`.
pub fn bookmark_if_unedited(edited: bool, bookmark: Option<&str>) -> Option<&str> {
    if edited { None } else { bookmark }
}

/// The down-period state of one remote tab. `E` is the view's edit form.
pub struct Down<E> {
    /// The "edit and retry" form of the banner. Only meaningful while the session is down.
    pub edit: Option<E>,
    /// The quiet rule for the banner's letters; made when the banner first shows.
    pub gate: Option<LetterGate>,
    /// A reconnect was asked of the root at this time and has not started yet: the letters are inert.
    pub asked: Option<Instant>,
    /// The user set the banner aside with Esc in the window's dialog: the pane shows its mark until
    /// it is clicked.
    pub banner_aside: bool,
    /// The banner's Details is open. Per down period: a new attempt closes it.
    pub details_open: bool,
    /// The certificate Review window is open (a Remote Desktop tab whose certificate changed).
    /// Per down period, like the form.
    pub review_open: bool,
    /// The last banner or prompt question the user answered or cancelled themselves (never a
    /// security-key touch: the SSH view records that apart, `pane_question::Answered`).
    pub answered: Option<QuestionId>,
    /// The banner's question id for the current down period.
    question: Cell<Option<QuestionId>>,
    /// The tab was retargeted by "Edit and retry": R retries the edited target, not the bookmark.
    edited: bool,
    /// Attempts in a row that ended without ever connecting.
    failures: u32,
    /// A reconnect is allowed from this moment on.
    retry_at: Option<Instant>,
}

impl<E> Default for Down<E> {
    fn default() -> Self {
        Self::new()
    }
}

impl<E> Down<E> {
    pub fn new() -> Self {
        Down {
            edit: None,
            gate: None,
            asked: None,
            banner_aside: false,
            details_open: false,
            review_open: false,
            answered: None,
            question: Cell::new(None),
            edited: false,
            failures: 0,
            retry_at: None,
        }
    }

    /// The one reset, run by every start path before the new attempt begins. `auto` is the view's
    /// auto-reconnect state when it has one (SSH, telnet); it follows the same rules.
    pub fn reset_for(&mut self, kind: StartKind, auto: Option<&mut AutoReconnect>) {
        self.asked = None;
        self.banner_aside = false;
        self.details_open = false;
        self.review_open = false;
        self.question.set(None);
        self.gate = None;
        self.edit = None;
        self.retry_at = None;
        let new_target = match kind {
            StartKind::Fresh => {
                self.edited = false;
                true
            }
            StartKind::Reconnect { target_changed } => {
                self.edited = false;
                target_changed
            }
            StartKind::RestartSame => false,
            StartKind::Edited => {
                self.edited = true;
                true
            }
        };
        if new_target {
            self.failures = 0;
        }
        if let Some(auto) = auto {
            if new_target {
                auto.reset_for_new_target();
            } else if auto.is_counting_down() {
                auto.on_manual_reconnect();
            }
        }
    }

    /// The user edited the target. The tab counts as edited from now on and the old target's
    /// history is forgotten, but the down period goes on until a start actually happens: a refused
    /// restart must leave the banner, its question and the form as they were.
    pub fn retarget(&mut self, auto: Option<&mut AutoReconnect>) {
        self.edited = true;
        self.failures = 0;
        if let Some(auto) = auto {
            auto.reset_for_new_target();
        }
    }

    /// The tab was retargeted by the user.
    pub fn edited(&self) -> bool {
        self.edited
    }

    // --- the banner's question and quiet gate -------------------------------------------------

    /// The banner's question id while the session is down (`down`): one per down period.
    pub fn banner_id(&self, down: bool) -> Option<QuestionId> {
        if !down {
            return None;
        }
        let id = self.question.get().unwrap_or_else(QuestionId::alloc);
        self.question.set(Some(id));
        Some(id)
    }

    /// The user acted on the banner (Reconnect, retry, Close, edit submitted).
    pub fn answer_banner(&mut self, down: bool) {
        self.answered = self.banner_id(down);
    }

    /// The banner comes up now (in the pane or the window): the quiet rule counts from here.
    pub fn banner_shown(&mut self, down: bool, now: Instant) {
        if down && self.gate.is_none() {
            self.gate = Some(LetterGate::new(now));
        }
    }

    /// The banner is shown again (moved into the window's dialog, or back from "not now"): the
    /// quiet rule counts from now.
    pub fn banner_shown_again(&mut self, down: bool, now: Instant) {
        if !down {
            return;
        }
        match self.gate.as_mut() {
            Some(g) => g.restart(now),
            None => self.gate = Some(LetterGate::new(now)),
        }
    }

    /// Feed a key to the quiet rule. True when it counts as a deliberate press; never while the
    /// session is not down.
    pub fn press(&mut self, down: bool, now: Instant) -> bool {
        if !down {
            return false;
        }
        self.gate
            .get_or_insert_with(|| LetterGate::new(now))
            .press(now)
    }

    // --- asking the root to reconnect -------------------------------------------------------------

    /// A reconnect was asked of the root.
    pub fn ask(&mut self, now: Instant) {
        self.asked = Some(now);
    }

    /// The root's reply has not come yet and the wait is not over: the banner letters are inert.
    pub fn reconnecting(&self, now: Instant) -> bool {
        disconnect::reconnect_pending(self.asked, now)
    }

    // --- retry clock and failure count ----------------------------------------------------------

    /// An attempt ended. One that never connected climbs the back-off ladder; one that did connect
    /// puts the ladder back to the bottom. Either way a reconnect waits for the step's delay.
    pub fn attempt_ended(&mut self, was_connected: bool, now: Instant) {
        if was_connected {
            self.failures = 0;
        } else {
            self.failures = self.failures.saturating_add(1);
        }
        self.retry_at = Some(now + crate::streams::view::retry_delay(self.failures));
    }

    /// A session connected, or the user ended it themselves: no back-off applies.
    pub fn forgive(&mut self) {
        self.failures = 0;
        self.retry_at = None;
    }

    /// Attempts in a row that ended without ever connecting.
    pub fn failures(&self) -> u32 {
        self.failures
    }

    /// May a reconnect start now? (Back-off only; whether the session is down is the view's call.)
    pub fn may_retry(&self, now: Instant) -> bool {
        self.retry_at.is_none_or(|t| now >= t)
    }

    /// Whole seconds (at least one) until a reconnect is allowed, if it is not yet.
    pub fn wait_seconds(&self, now: Instant) -> Option<u64> {
        self.retry_at
            .and_then(|t| (t > now).then(|| (t - now).as_secs().max(1)))
    }

    /// The moment a reconnect is allowed from.
    pub fn retry_at(&self) -> Option<Instant> {
        self.retry_at
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn set_retry_at_for_test(&mut self, at: Option<Instant>) {
        self.retry_at = at;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disconnect::Reason;
    use crate::disconnect::Transport;
    use std::time::Duration;

    type D = Down<u8>;

    /// A `Down` in the middle of a down period: everything set.
    fn busy() -> D {
        let mut d = D::new();
        let now = Instant::now();
        d.edit = Some(7);
        d.gate = Some(LetterGate::new(now));
        d.asked = Some(now);
        d.banner_aside = true;
        d.banner_id(true);
        d.answered = Some(QuestionId::alloc());
        d.failures = 3;
        d.retry_at = Some(now + Duration::from_secs(5));
        d
    }

    fn assert_period_cleared(d: &D) {
        assert!(d.edit.is_none(), "edit form dropped");
        assert!(d.gate.is_none(), "quiet gate dropped");
        assert!(d.asked.is_none(), "reconnect wait dropped");
        assert!(!d.banner_aside, "banner no longer set aside");
        assert!(d.retry_at.is_none(), "retry clock dropped");
        assert!(
            d.question.get().is_none(),
            "the banner's question ends with the down period"
        );
    }

    #[test]
    fn every_kind_of_start_drops_what_belongs_to_one_down_period() {
        for kind in [
            StartKind::Fresh,
            StartKind::Reconnect {
                target_changed: false,
            },
            StartKind::Reconnect {
                target_changed: true,
            },
            StartKind::RestartSame,
            StartKind::Edited,
        ] {
            let mut d = busy();
            d.reset_for(kind, None);
            assert_period_cleared(&d);
        }
    }

    #[test]
    fn the_answered_question_survives_every_start() {
        for kind in [
            StartKind::Fresh,
            StartKind::Reconnect {
                target_changed: true,
            },
            StartKind::RestartSame,
            StartKind::Edited,
        ] {
            let mut d = busy();
            let id = d.answered;
            d.reset_for(kind, None);
            assert_eq!(d.answered, id, "{kind:?}: the dialog must find it answered");
        }
    }

    #[test]
    fn the_failure_count_is_kept_for_the_same_target_by_every_restart_path() {
        let mut same = busy();
        same.reset_for(
            StartKind::Reconnect {
                target_changed: false,
            },
            None,
        );
        assert_eq!(same.failures(), 3, "the root re-planning the same target");

        let mut again = busy();
        again.reset_for(StartKind::RestartSame, None);
        assert_eq!(again.failures(), 3, "the tab reusing its plan");
    }

    #[test]
    fn the_failure_count_starts_over_for_a_different_target() {
        for kind in [
            StartKind::Fresh,
            StartKind::Reconnect {
                target_changed: true,
            },
            StartKind::Edited,
        ] {
            let mut d = busy();
            d.reset_for(kind, None);
            assert_eq!(d.failures(), 0, "{kind:?}");
        }
    }

    #[test]
    fn the_edited_flag_follows_the_kind() {
        let mut d = busy();
        d.reset_for(StartKind::Edited, None);
        assert!(d.edited());
        d.reset_for(StartKind::RestartSame, None);
        assert!(
            d.edited(),
            "a restart of an edited tab keeps retrying the edit"
        );
        d.reset_for(
            StartKind::Reconnect {
                target_changed: false,
            },
            None,
        );
        assert!(!d.edited(), "the root re-planned from the bookmark");
        d.reset_for(StartKind::Edited, None);
        d.reset_for(StartKind::Fresh, None);
        assert!(!d.edited());
    }

    fn counting_down() -> AutoReconnect {
        let mut a = AutoReconnect::new();
        a.on_connected();
        let (_, _) = a
            .on_disconnect(
                Transport::Ssh,
                &Reason::ConnectionLost("drop".into()),
                true,
                false,
                Instant::now(),
            )
            .expect("armed");
        assert!(a.is_counting_down());
        a
    }

    #[test]
    fn auto_reconnect_forgets_history_for_a_new_target_only() {
        for (kind, forgets) in [
            (StartKind::Fresh, true),
            (StartKind::Edited, true),
            (
                StartKind::Reconnect {
                    target_changed: true,
                },
                true,
            ),
            (
                StartKind::Reconnect {
                    target_changed: false,
                },
                false,
            ),
            (StartKind::RestartSame, false),
        ] {
            let mut d = D::new();
            let mut a = counting_down();
            d.reset_for(kind, Some(&mut a));
            assert!(
                !a.is_counting_down(),
                "{kind:?}: a start stops the countdown"
            );
            assert_eq!(
                !a.ever_connected(),
                forgets,
                "{kind:?}: history is forgotten only for a new target"
            );
        }
    }

    #[test]
    fn retargeting_marks_the_tab_edited_without_ending_the_down_period() {
        let mut d = busy();
        let id = d.banner_id(true);
        let mut a = counting_down();
        d.retarget(Some(&mut a));
        assert!(d.edited());
        assert_eq!(d.failures(), 0, "the old target's failures do not count");
        assert!(!a.is_counting_down() && !a.ever_connected());
        assert!(d.edit.is_some(), "the form stays until a start happens");
        assert!(d.asked.is_some());
        assert!(d.gate.is_some());
        assert_eq!(d.banner_id(true), id, "the banner keeps its question id");
    }
    #[test]
    fn the_banner_id_is_one_per_down_period() {
        let mut d = D::new();
        assert_eq!(d.banner_id(false), None, "not down: no banner");
        let a = d.banner_id(true);
        assert!(a.is_some());
        assert_eq!(d.banner_id(true), a, "stable within a period");
        d.reset_for(StartKind::RestartSame, None);
        let b = d.banner_id(true);
        assert!(b.is_some() && b != a, "a new period has a new question");
    }

    #[test]
    fn answering_records_the_current_banner() {
        let mut d = D::new();
        d.answer_banner(false);
        assert_eq!(d.answered, None);
        d.answer_banner(true);
        assert_eq!(d.answered, d.banner_id(true));
    }

    #[test]
    fn back_off_climbs_on_unconnected_attempts_and_falls_on_a_connected_one() {
        let mut d = D::new();
        let t0 = Instant::now();
        d.attempt_ended(false, t0);
        assert_eq!(d.failures(), 1);
        assert!(!d.may_retry(t0));
        assert!(d.may_retry(t0 + Duration::from_secs(1)));
        d.attempt_ended(false, t0);
        d.attempt_ended(false, t0);
        d.attempt_ended(false, t0);
        assert_eq!(d.failures(), 4);
        assert!(!d.may_retry(t0 + Duration::from_secs(9)));
        assert!(d.may_retry(t0 + Duration::from_secs(10)));
        d.attempt_ended(true, t0);
        assert_eq!(
            d.failures(),
            0,
            "a session that connected resets the ladder"
        );
        assert!(!d.may_retry(t0), "but the short minimum wait still applies");
    }

    #[test]
    fn the_wait_is_shown_in_whole_seconds_and_ends() {
        let mut d = D::new();
        let t0 = Instant::now();
        assert_eq!(d.wait_seconds(t0), None);
        for _ in 0..4 {
            d.attempt_ended(false, t0);
        }
        assert_eq!(d.wait_seconds(t0), Some(10));
        assert_eq!(d.wait_seconds(t0 + Duration::from_millis(9_999)), Some(1));
        assert_eq!(d.wait_seconds(t0 + Duration::from_secs(10)), None);
    }

    #[test]
    fn forgive_clears_the_ladder_and_the_clock() {
        let mut d = busy();
        d.forgive();
        assert_eq!(d.failures(), 0);
        assert!(d.may_retry(Instant::now()));
    }

    #[test]
    fn the_quiet_gate_is_made_when_the_banner_first_shows_and_only_while_down() {
        let mut d = D::new();
        let t0 = Instant::now();
        d.banner_shown(false, t0);
        assert!(d.gate.is_none());
        assert!(!d.press(false, t0), "no key counts while the session is up");
        assert!(d.gate.is_none());
        d.banner_shown(true, t0);
        assert!(d.gate.is_some());
        assert!(
            !d.press(true, t0 + Duration::from_millis(10)),
            "a key right after the banner came up is too soon"
        );
    }

    #[test]
    fn showing_the_banner_again_restarts_the_quiet_period() {
        let mut d = D::new();
        let t0 = Instant::now();
        d.banner_shown(true, t0);
        let later = t0 + Duration::from_secs(5);
        assert!(d.press(true, later), "long after it came up, a key counts");
        d.banner_shown_again(true, later + Duration::from_secs(1));
        assert!(
            !d.press(
                true,
                later + Duration::from_secs(1) + Duration::from_millis(10)
            ),
            "back from not-now: quiet again"
        );
        let mut up = D::new();
        up.banner_shown_again(false, t0);
        assert!(up.gate.is_none());
    }

    #[test]
    fn an_edited_tab_belongs_to_no_bookmark() {
        assert_eq!(bookmark_if_unedited(false, Some("b1")), Some("b1"));
        assert_eq!(bookmark_if_unedited(true, Some("b1")), None);
        assert_eq!(bookmark_if_unedited(false, None), None);
    }

    /// Audit 3 P7: the RDP/VNC view answers `bookmark_id` through the same rule as the SSH view.
    #[test]
    fn both_views_answer_bookmark_id_through_the_one_rule() {
        for (name, src) in [
            ("ssh_view.rs", include_str!("ssh_view.rs")),
            (
                "remote_desktop_view.rs",
                include_str!("remote_desktop_view.rs"),
            ),
        ] {
            let at = src.find("pub fn bookmark_id(").expect(name);
            let body = &src[at..src.len().min(at + 300)];
            assert!(body.contains("bookmark_if_unedited"), "{name}: {body}");
        }
    }

    #[test]
    fn asking_makes_the_letters_inert_until_the_wait_is_over() {
        let mut d = D::new();
        let t0 = Instant::now();
        assert!(!d.reconnecting(t0));
        d.ask(t0);
        assert!(d.reconnecting(t0 + Duration::from_secs(1)));
        assert!(!d.reconnecting(t0 + disconnect::RECONNECT_WAIT));
        d.reset_for(StartKind::RestartSame, None);
        assert!(!d.reconnecting(t0 + Duration::from_secs(1)));
    }
}
