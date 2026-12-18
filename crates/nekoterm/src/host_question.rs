//! The pure parts of the questions an SSH connection asks in its tab: which kind of answer a
//! host-key question takes, how its keys behave (with the quiet period of
//! [`crate::confirm::QuietGate`], so the Enter that started the connection cannot answer it), and
//! how a user name typed in the tab becomes part of a quick-connect address.
//!
//! Both host-key questions (a new host, a changed key) are two buttons, Trust and Cancel, and
//! Cancel is the default: Enter and Esc cancel, nothing is typed. Trusting takes a click on the
//! Trust button (and, for a new host only, the Y key after a pause).

use crate::confirm::QuietGate;
use std::time::Instant;

/// How a host-key question is answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnswerStyle {
    /// Trust by the button or the Y key: a host seen for the first time.
    KeyOrClick,
    /// Trust only by a click on the button: a key that CHANGED, possibly an attack. No key
    /// trusts it.
    ClickOnly,
}

/// What Enter does to a host-key question: it presses the default button, which cancels.
pub const DEFAULT_ANSWER: Verdict = Verdict::No;

// The words of the two questions. Plain language: what a fingerprint is, what to compare it with,
// what to do when unsure. Pinned by a test (no OpenSSH jargon, the advice is there).

/// The default button of both questions.
pub const CANCEL_LABEL: &str = "Cancel";
/// The other button of a new host.
pub const TRUST_LABEL: &str = "Trust and continue";
/// The other button of a changed key.
pub const TRUST_CHANGED_LABEL: &str = "Trust new key";
/// A new host: what a fingerprint is.
pub const NEW_INTRO: &str = "A fingerprint is a short code for this server:";
/// A new host: what to do with the fingerprint.
pub const NEW_ADVICE: &str = "Compare it with the server's own code, or ask its administrator.";
/// A new host: what is safe so far. Said once; the questions below do not repeat it.
pub const NEW_NO_PASSWORD: &str = "No password was sent to this server.";
/// A new host: what the buttons do (remembered).
pub const NEW_REMEMBER: &str = "Trust and remember it?";
/// A new host in a Private tab.
pub const NEW_TAB_ONLY: &str = "Trust for this tab only?";
/// The hint line of a new host.
pub const NEW_HINT: &str = "Click Trust, or press Y. Enter or Esc cancels.";
/// A changed key: what happened.
pub const CHANGED_INTRO: &str = "This server now shows a different fingerprint from the one saved earlier. That happens after a reinstall, but it can also mean someone is intercepting the connection. No password was sent.";
/// A changed key: what to do.
pub const CHANGED_ADVICE: &str = "Trust the new key only if the server's administrator confirms that it changed. If you are unsure, cancel.";
/// The hint line of a changed key.
pub const CHANGED_HINT: &str = "Click Trust new key to continue. Enter or Esc cancels.";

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
            AnswerStyle::ClickOnly
        } else {
            AnswerStyle::KeyOrClick
        },
        tab_only: session_only,
    }
}

/// What a key press or click did to a host-key question (Trust or Cancel).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Yes,
    No,
    /// Yes was pressed before the quiet period was over: not an answer.
    TooSoon,
    /// Not a key of this question.
    Ignored,
}

/// The keys of a host-key question. Esc and N say no at once. Enter presses the default button
/// ([`DEFAULT_ANSWER`], cancel) after the quiet period; before it the Enter that started the
/// connection does nothing. Y says yes after the quiet period, for a new host only
/// ([`AnswerStyle::KeyOrClick`]).
pub struct YesNoKeys {
    gate: QuietGate,
    style: AnswerStyle,
}

impl YesNoKeys {
    pub fn new(opened: Instant, style: AnswerStyle) -> YesNoKeys {
        YesNoKeys {
            gate: QuietGate::new(true, opened),
            style,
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
            "enter" if quiet_before => DEFAULT_ANSWER,
            "y" | "Y" if self.style == AnswerStyle::ClickOnly => Verdict::Ignored,
            "y" | "Y" if quiet_before => Verdict::Yes,
            "y" | "Y" => Verdict::TooSoon,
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

/// Does a click on the Trust button count? A click that came from the keyboard (Enter or Space on
/// the focused button) never trusts a changed key; the pointer does. A new host takes either.
pub fn click_trusts(style: AnswerStyle, from_keyboard: bool) -> bool {
    !(style == AnswerStyle::ClickOnly && from_keyboard)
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
    fn a_new_host_takes_the_y_key_and_a_changed_key_only_a_click() {
        for (changed, private, style) in [
            (false, false, AnswerStyle::KeyOrClick),
            (false, true, AnswerStyle::KeyOrClick),
            (true, false, AnswerStyle::ClickOnly),
            (true, true, AnswerStyle::ClickOnly),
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
    fn no_password_is_said_once_per_question() {
        // New host: the fact has its own line; the question and the other lines do not repeat it.
        let new_host = [NEW_INTRO, NEW_ADVICE, NEW_REMEMBER, NEW_TAB_ONLY, NEW_HINT];
        for t in new_host {
            assert!(!t.contains("No password"), "repeated in {t}");
        }
        assert!(NEW_NO_PASSWORD.contains("No password was sent"));
        // Changed key: only the intro says it.
        for t in [CHANGED_ADVICE, CHANGED_HINT] {
            assert!(!t.contains("No password"), "repeated in {t}");
        }
        assert_eq!(CHANGED_INTRO.matches("No password").count(), 1);
    }

    #[test]
    fn the_questions_use_plain_words_and_say_what_to_do() {
        let all = [
            NEW_INTRO,
            NEW_ADVICE,
            NEW_NO_PASSWORD,
            NEW_REMEMBER,
            NEW_TAB_ONLY,
            NEW_HINT,
            CHANGED_INTRO,
            CHANGED_ADVICE,
            CHANGED_HINT,
        ];
        for t in all {
            for jargon in [
                "known_hosts",
                "authenticity",
                "man-in-the-middle",
                "established",
            ] {
                assert!(!t.contains(jargon), "{jargon:?} in {t}");
            }
        }
        assert!(NEW_INTRO.contains("fingerprint is a short code"));
        assert!(NEW_ADVICE.contains("administrator") && NEW_ADVICE.contains("Compare"));
        assert!(CHANGED_ADVICE.contains("administrator") && CHANGED_ADVICE.contains("cancel"));
        // The hint names what Enter and Esc do: cancel.
        for h in [NEW_HINT, CHANGED_HINT] {
            assert!(h.contains("Enter or Esc cancels"), "{h}");
        }
    }

    #[test]
    fn a_keyboard_click_never_trusts_a_changed_key() {
        assert!(!click_trusts(AnswerStyle::ClickOnly, true));
        assert!(click_trusts(AnswerStyle::ClickOnly, false));
        assert!(click_trusts(AnswerStyle::KeyOrClick, true));
        assert!(click_trusts(AnswerStyle::KeyOrClick, false));
    }

    #[test]
    fn enter_never_trusts_a_host_it_is_the_default_cancel() {
        let t0 = Instant::now();
        // After the quiet period Enter presses the default button, which is Cancel.
        let mut k = YesNoKeys::new(t0, AnswerStyle::KeyOrClick);
        assert_eq!(
            k.key("enter", true, t0 + Duration::from_secs(2)),
            Verdict::No
        );
        // Before it, Enter (the one that started the connection) does nothing at all.
        let mut k = YesNoKeys::new(t0, AnswerStyle::KeyOrClick);
        assert_eq!(
            k.key("enter", true, t0 + Duration::from_millis(200)),
            Verdict::Ignored
        );
        assert_eq!(DEFAULT_ANSWER, Verdict::No);
    }

    #[test]
    fn yes_waits_for_the_quiet_period_and_no_never_does() {
        let t0 = Instant::now();
        let mut k = YesNoKeys::new(t0, AnswerStyle::KeyOrClick);
        let soon = t0 + Duration::from_millis(200);
        // The Enter that started the connection, or a key still being typed.
        assert_eq!(k.key("enter", true, soon), Verdict::Ignored);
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
    fn after_a_pause_y_answers_yes_and_typing_never_gets_through() {
        let t0 = Instant::now();
        let mut k = YesNoKeys::new(t0, AnswerStyle::KeyOrClick);
        assert_eq!(k.key("y", true, t0 + Duration::from_secs(2)), Verdict::Yes);
        let mut k = YesNoKeys::new(t0, AnswerStyle::KeyOrClick);
        assert_eq!(k.key("Y", true, t0 + Duration::from_secs(2)), Verdict::Yes);
        // Keys arriving every 400 ms for ten seconds: never a yes, and Enter never answers.
        let mut k = YesNoKeys::new(t0, AnswerStyle::KeyOrClick);
        for i in 1..25u64 {
            let v = k.key("y", true, t0 + Duration::from_millis(400 * i));
            assert_eq!(v, Verdict::TooSoon, "key {i}");
            let v = k.key("enter", true, t0 + Duration::from_millis(400 * i + 100));
            assert_eq!(v, Verdict::Ignored, "enter {i}");
        }
        // A click after a pause works.
        let k = YesNoKeys::new(t0, AnswerStyle::KeyOrClick);
        assert_eq!(k.click_yes(t0 + Duration::from_secs(2)), Verdict::Yes);
    }

    #[test]
    fn a_word_typed_before_enter_does_not_answer_yes() {
        let t0 = Instant::now();
        let mut k = YesNoKeys::new(t0, AnswerStyle::KeyOrClick);
        assert_eq!(
            k.key("a", true, t0 + Duration::from_secs(2)),
            Verdict::Ignored
        );
        assert_eq!(
            k.key("enter", true, t0 + Duration::from_millis(2100)),
            Verdict::Ignored
        );
        // The same for a click right after typing.
        let mut k = YesNoKeys::new(t0, AnswerStyle::KeyOrClick);
        k.key("l", true, t0 + Duration::from_secs(2));
        assert_eq!(
            k.click_yes(t0 + Duration::from_millis(2100)),
            Verdict::TooSoon
        );
        // y alone after a pause is yes, n is no.
        let mut k = YesNoKeys::new(t0, AnswerStyle::KeyOrClick);
        assert_eq!(k.key("y", true, t0 + Duration::from_secs(2)), Verdict::Yes);
        let mut k = YesNoKeys::new(t0, AnswerStyle::KeyOrClick);
        assert_eq!(k.key("n", true, t0 + Duration::from_secs(2)), Verdict::No);
    }

    #[test]
    fn a_changed_key_is_trusted_by_a_click_alone_and_every_key_cancels_or_does_nothing() {
        let t0 = Instant::now();
        let late = t0 + Duration::from_secs(5);
        for key in ["y", "Y", "yes", "enter", "space"] {
            let mut k = YesNoKeys::new(t0, AnswerStyle::ClickOnly);
            let v = k.key(key, true, late);
            assert!(
                matches!(v, Verdict::No | Verdict::Ignored),
                "{key} must not trust a changed key: {v:?}"
            );
        }
        // Esc is a plain cancel, at once, also in the quiet period.
        let mut k = YesNoKeys::new(t0, AnswerStyle::ClickOnly);
        assert_eq!(
            k.key("escape", true, t0 + Duration::from_millis(10)),
            Verdict::No
        );
        let mut k = YesNoKeys::new(t0, AnswerStyle::ClickOnly);
        assert_eq!(k.key("n", true, late), Verdict::No);
        // The button works after the pause, not before.
        let k = YesNoKeys::new(t0, AnswerStyle::ClickOnly);
        assert_eq!(k.click_yes(late), Verdict::Yes);
        assert_eq!(
            k.click_yes(t0 + Duration::from_millis(100)),
            Verdict::TooSoon
        );
    }

    #[test]
    fn the_wait_restarts_when_the_question_becomes_visible() {
        let t0 = Instant::now();
        // Created in a background tab, shown 30 s later: y at once is not an answer.
        let shown = t0 + Duration::from_secs(30);
        let mut k = YesNoKeys::new(t0, AnswerStyle::KeyOrClick);
        k.restart(shown);
        assert_eq!(
            k.key("y", true, shown + Duration::from_millis(300)),
            Verdict::TooSoon
        );
        let mut k = YesNoKeys::new(t0, AnswerStyle::KeyOrClick);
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
        let mut k = YesNoKeys::new(t0, AnswerStyle::KeyOrClick);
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
