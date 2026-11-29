//! The pure parts of the questions an SSH connection asks in its tab: which kind of answer a
//! host-key question takes, how the Yes / No keys behave (with the quiet period of
//! [`crate::confirm::QuietGate`], so the Enter that started the connection cannot answer it), and
//! how a user name typed in the tab becomes part of a quick-connect address.

use crate::confirm::QuietGate;
use std::time::Instant;

/// How a host-key question is answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnswerStyle {
    /// A simple Yes / No (buttons, Y / N, Enter / Esc): a host seen for the first time.
    YesNo,
    /// The word `yes` typed out: a key that CHANGED, possibly an attack.
    TypedYes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostKeyQuestion {
    pub style: AnswerStyle,
    /// The answer holds for this tab only and nothing is written to `known_hosts` (a Private tab).
    pub tab_only: bool,
}

/// What kind of question a host key raises. `changed`: the key differs from the one on record.
pub fn host_key_question(changed: bool, session_only: bool) -> HostKeyQuestion {
    HostKeyQuestion {
        style: if changed {
            AnswerStyle::TypedYes
        } else {
            AnswerStyle::YesNo
        },
        tab_only: session_only,
    }
}

/// What a key press or click did to a Yes / No question.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Yes,
    No,
    /// Yes was pressed before the quiet period was over: not an answer.
    TooSoon,
    /// Not a key of this question.
    Ignored,
}

/// The keys of a Yes / No question. Y and Enter say yes, N and Esc say no. Yes is gated by the
/// quiet period; No always works at once.
pub struct YesNoKeys {
    gate: QuietGate,
}

impl YesNoKeys {
    pub fn new(opened: Instant) -> YesNoKeys {
        YesNoKeys {
            gate: QuietGate::new(true, opened),
        }
    }

    /// A key press (every key restarts the wait, whether or not it means anything here).
    pub fn key(&mut self, key: &str, plain: bool, now: Instant) -> Verdict {
        // The pause is judged BEFORE this key is recorded, and by this key alone: a word typed
        // earlier ("ls", then Enter) must not have armed the question for the Enter after it.
        let quiet_before = self.gate.quiet_now(now);
        self.gate.key(now);
        if !plain {
            return Verdict::Ignored;
        }
        match key {
            "n" | "N" | "escape" => Verdict::No,
            "y" | "Y" | "enter" if quiet_before => Verdict::Yes,
            "y" | "Y" | "enter" => Verdict::TooSoon,
            _ => Verdict::Ignored,
        }
    }

    /// The question has just become visible to the user (its tab came to the front, or the
    /// keyboard came to it): the quiet period counts from now.
    pub fn restart(&mut self, now: Instant) {
        self.gate.restart(now);
    }

    /// A click on the Yes button: needs a pause since the last key, nothing else.
    pub fn click_yes(&self, now: Instant) -> Verdict {
        if self.gate.quiet_now(now) {
            Verdict::Yes
        } else {
            Verdict::TooSoon
        }
    }
}

/// The quick-connect address `text` with `user` in front, for the history once the user name is
/// known. An address that already names a user is left alone.
pub fn address_with_user(text: &str, user: &str) -> String {
    let text = text.trim();
    if text.contains('@') {
        text.to_string()
    } else {
        format!("{user}@{text}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_new_host_is_a_yes_no_question_and_a_changed_key_is_typed() {
        for (changed, private, style) in [
            (false, false, AnswerStyle::YesNo),
            (false, true, AnswerStyle::YesNo),
            (true, false, AnswerStyle::TypedYes),
            (true, true, AnswerStyle::TypedYes),
        ] {
            let q = host_key_question(changed, private);
            assert_eq!(
                (q.style, q.tab_only),
                (style, private),
                "{changed} {private}"
            );
        }
    }

    #[test]
    fn yes_waits_for_the_quiet_period_and_no_never_does() {
        let t0 = Instant::now();
        let mut k = YesNoKeys::new(t0);
        let soon = t0 + Duration::from_millis(200);
        // The Enter that started the connection, or a key still being typed.
        assert_eq!(k.key("enter", true, soon), Verdict::TooSoon);
        assert_eq!(
            k.key("y", true, soon + Duration::from_millis(300)),
            Verdict::TooSoon
        );
        assert_eq!(
            k.click_yes(soon + Duration::from_millis(400)),
            Verdict::TooSoon
        );
        // No answers at once, even in the quiet period.
        assert_eq!(
            k.key("n", true, soon + Duration::from_millis(500)),
            Verdict::No
        );
        assert_eq!(
            k.key("escape", true, soon + Duration::from_millis(600)),
            Verdict::No
        );
    }

    #[test]
    fn after_a_pause_enter_and_y_answer_yes_and_typing_never_gets_through() {
        let t0 = Instant::now();
        let mut k = YesNoKeys::new(t0);
        assert_eq!(
            k.key("enter", true, t0 + Duration::from_secs(2)),
            Verdict::Yes
        );
        let mut k = YesNoKeys::new(t0);
        assert_eq!(k.key("y", true, t0 + Duration::from_secs(2)), Verdict::Yes);
        let mut k = YesNoKeys::new(t0);
        assert_eq!(k.key("Y", true, t0 + Duration::from_secs(2)), Verdict::Yes);
        // Keys arriving every 400 ms for ten seconds: never a yes.
        let mut k = YesNoKeys::new(t0);
        for i in 1..25u64 {
            let v = k.key("enter", true, t0 + Duration::from_millis(400 * i));
            assert_eq!(v, Verdict::TooSoon, "key {i}");
        }
        // A click after a pause works.
        let k = YesNoKeys::new(t0);
        assert_eq!(k.click_yes(t0 + Duration::from_secs(2)), Verdict::Yes);
    }

    #[test]
    fn a_word_typed_before_enter_does_not_answer_yes() {
        let t0 = Instant::now();
        let mut k = YesNoKeys::new(t0);
        assert_eq!(
            k.key("a", true, t0 + Duration::from_secs(2)),
            Verdict::Ignored
        );
        assert_eq!(
            k.key("enter", true, t0 + Duration::from_millis(2100)),
            Verdict::TooSoon
        );
        // The same for a click right after typing.
        let mut k = YesNoKeys::new(t0);
        k.key("l", true, t0 + Duration::from_secs(2));
        assert_eq!(
            k.click_yes(t0 + Duration::from_millis(2100)),
            Verdict::TooSoon
        );
        // y alone after a pause is yes, n is no.
        let mut k = YesNoKeys::new(t0);
        assert_eq!(k.key("y", true, t0 + Duration::from_secs(2)), Verdict::Yes);
        let mut k = YesNoKeys::new(t0);
        assert_eq!(k.key("n", true, t0 + Duration::from_secs(2)), Verdict::No);
    }

    #[test]
    fn the_wait_restarts_when_the_question_becomes_visible() {
        let t0 = Instant::now();
        // Created in a background tab, shown 30 s later: y at once is not an answer.
        let shown = t0 + Duration::from_secs(30);
        let mut k = YesNoKeys::new(t0);
        k.restart(shown);
        assert_eq!(
            k.key("y", true, shown + Duration::from_millis(300)),
            Verdict::TooSoon
        );
        let mut k = YesNoKeys::new(t0);
        k.restart(shown);
        assert_eq!(
            k.click_yes(shown + Duration::from_millis(900)),
            Verdict::TooSoon
        );
        assert_eq!(
            k.key("y", true, shown + Duration::from_millis(1500)),
            Verdict::Yes
        );
    }

    #[test]
    fn other_keys_and_modified_keys_mean_nothing() {
        let t0 = Instant::now();
        let mut k = YesNoKeys::new(t0);
        let later = t0 + Duration::from_secs(5);
        assert_eq!(k.key("a", true, later), Verdict::Ignored);
        assert_eq!(
            k.key("space", true, later + Duration::from_secs(2)),
            Verdict::Ignored
        );
        assert_eq!(
            k.key("y", false, later + Duration::from_secs(4)),
            Verdict::Ignored
        );
        assert_eq!(
            k.key("n", false, later + Duration::from_secs(6)),
            Verdict::Ignored
        );
    }

    #[test]
    fn the_typed_user_name_joins_the_address_once() {
        assert_eq!(address_with_user("host", "alice"), "alice@host");
        assert_eq!(address_with_user("host:2222", "alice"), "alice@host:2222");
        assert_eq!(address_with_user(" [::1]:22 ", "alice"), "alice@[::1]:22");
        assert_eq!(address_with_user("bob@host", "alice"), "bob@host");
    }
}
