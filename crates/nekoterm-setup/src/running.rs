//! "NekoTerm is still running": the wording and the decisions, as pure functions (portable, unit-tested).
//! The Windows glue (finding the processes, asking them to close, the dialog) is in `install.rs` and `sys.rs`.

#![cfg_attr(not(windows), allow(dead_code))]

use std::time::Duration;

/// How long Setup waits for the app to exit after asking it to close. The app may ask its own questions
/// (unsaved work, running sessions), so this is not short.
pub const CLOSE_WAIT: Duration = Duration::from_secs(15);
pub const POLL: Duration = Duration::from_millis(200);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Task {
    Install,
    Uninstall,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prompt {
    /// First question: NekoTerm is running; close it and go on?
    AskToClose,
    /// It was asked to close and is still there after the wait.
    DidNotClose,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dialog {
    pub title: &'static str,
    pub body: String,
    pub primary: &'static str,
    pub cancel: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Primary,
    Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing from this install is running (any more): carry on.
    Clear,
    /// The user chose Cancel.
    Cancelled,
    /// Silent mode and NekoTerm is running: refuse (exit code 3), never close it.
    Refused,
}

pub fn dialog(prompt: Prompt, task: Task) -> Dialog {
    match prompt {
        Prompt::AskToClose => Dialog {
            title: "NekoTerm is still running",
            body: format!(
                "NekoTerm has to be closed before it can be {}.\n\nIf you have unsaved work, NekoTerm will ask about it first.",
                match task {
                    Task::Install => "installed",
                    Task::Uninstall => "uninstalled",
                }
            ),
            primary: "Close NekoTerm and continue",
            cancel: "Cancel",
        },
        Prompt::DidNotClose => Dialog {
            title: "NekoTerm is still running",
            body: "NekoTerm did not close. It may be waiting for an answer in its own window, or still saving.\n\nAnswer it there or close it yourself, then choose Try again."
                .into(),
            primary: "Try again",
            cancel: "Cancel",
        },
    }
}

/// The text of the refusal in silent mode (it goes to the log and, with the exit code 3, to the caller).
/// No process ids: those go to the log on their own line.
pub fn refusal() -> String {
    "NekoTerm is running. Close it and run Setup again.".into()
}

/// The whole decision flow. `is_running` asks whether NekoTerm from this install is running, `ask` shows
/// the dialog, `close` asks the app to exit the way it does when its window is closed, `sleep` waits.
/// Nothing here ends a process: if the app stays, the user is asked again.
pub fn resolve(
    silent: bool,
    task: Task,
    is_running: &mut dyn FnMut() -> bool,
    ask: &mut dyn FnMut(&Dialog) -> Answer,
    close: &mut dyn FnMut(),
    sleep: &mut dyn FnMut(Duration),
) -> Outcome {
    if !is_running() {
        return Outcome::Clear;
    }
    if silent {
        return Outcome::Refused;
    }
    let mut prompt = Prompt::AskToClose;
    loop {
        if ask(&dialog(prompt, task)) == Answer::Cancel {
            return Outcome::Cancelled;
        }
        close();
        if wait_until_clear(CLOSE_WAIT, POLL, is_running, sleep) {
            return Outcome::Clear;
        }
        prompt = Prompt::DidNotClose;
    }
}

/// Polls `is_running` every `poll` for up to `timeout`; true once it is no longer running.
pub fn wait_until_clear(
    timeout: Duration,
    poll: Duration,
    is_running: &mut dyn FnMut() -> bool,
    sleep: &mut dyn FnMut(Duration),
) -> bool {
    let mut waited = Duration::ZERO;
    loop {
        if !is_running() {
            return true;
        }
        if waited >= timeout {
            return false;
        }
        sleep(poll);
        waited += poll;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts() -> Vec<String> {
        let mut v = vec![refusal()];
        for p in [Prompt::AskToClose, Prompt::DidNotClose] {
            for t in [Task::Install, Task::Uninstall] {
                let d = dialog(p, t);
                v.push(d.title.into());
                v.push(d.body);
                v.push(d.primary.into());
                v.push(d.cancel.into());
            }
        }
        v
    }

    #[test]
    fn no_text_shows_a_process_id_or_an_error_code() {
        for t in texts() {
            assert!(!t.chars().any(|c| c.is_ascii_digit()), "digits in {t:?}");
            let l = t.to_lowercase();
            for bad in ["process", "pid", "error", "code", "0x"] {
                assert!(!l.contains(bad), "{bad:?} in {t:?}");
            }
        }
    }

    #[test]
    fn the_first_dialog_is_worded_as_asked() {
        for t in [Task::Install, Task::Uninstall] {
            let d = dialog(Prompt::AskToClose, t);
            assert_eq!(d.title, "NekoTerm is still running");
            assert_eq!(d.primary, "Close NekoTerm and continue");
            assert_eq!(d.cancel, "Cancel");
        }
    }

    #[test]
    fn the_second_dialog_offers_try_again_or_cancel() {
        let d = dialog(Prompt::DidNotClose, Task::Uninstall);
        assert_eq!(d.primary, "Try again");
        assert_eq!(d.cancel, "Cancel");
        assert!(d.body.contains("did not close"), "{}", d.body);
    }

    /// A scripted world: the app is "running" for the first `exits_after` polls once `close` was called
    /// `closes_needed` times.
    struct World {
        running: bool,
        closes: u32,
        asked: Vec<Prompt>,
        slept: Duration,
        answers: Vec<Answer>,
        closes_needed: u32,
    }

    fn run(silent: bool, w: &mut World) -> Outcome {
        let w = std::cell::RefCell::new(w);
        resolve(
            silent,
            Task::Uninstall,
            &mut || w.borrow().running,
            &mut |d: &Dialog| {
                let mut w = w.borrow_mut();
                w.asked.push(if d.primary == "Try again" {
                    Prompt::DidNotClose
                } else {
                    Prompt::AskToClose
                });
                if w.answers.is_empty() {
                    Answer::Cancel
                } else {
                    w.answers.remove(0)
                }
            },
            &mut || {
                let mut w = w.borrow_mut();
                w.closes += 1;
                if w.closes >= w.closes_needed {
                    w.running = false;
                }
            },
            &mut |d| w.borrow_mut().slept += d,
        )
    }

    fn world(running: bool, answers: Vec<Answer>, closes_needed: u32) -> World {
        World {
            running,
            closes: 0,
            asked: vec![],
            slept: Duration::ZERO,
            answers,
            closes_needed,
        }
    }

    #[test]
    fn not_running_goes_on_without_a_question() {
        for silent in [false, true] {
            let mut w = world(false, vec![], 1);
            assert_eq!(run(silent, &mut w), Outcome::Clear);
            assert!(w.asked.is_empty());
            assert_eq!(w.closes, 0);
        }
    }

    #[test]
    fn silent_mode_refuses_and_never_closes_the_app() {
        let mut w = world(true, vec![Answer::Primary], 1);
        assert_eq!(run(true, &mut w), Outcome::Refused);
        assert!(w.asked.is_empty());
        assert_eq!(w.closes, 0);
        assert!(w.running);
    }

    #[test]
    fn cancel_leaves_the_app_alone() {
        let mut w = world(true, vec![Answer::Cancel], 1);
        assert_eq!(run(false, &mut w), Outcome::Cancelled);
        assert_eq!(w.closes, 0);
        assert!(w.running);
    }

    #[test]
    fn close_and_continue_closes_once_then_goes_on() {
        let mut w = world(true, vec![Answer::Primary], 1);
        assert_eq!(run(false, &mut w), Outcome::Clear);
        assert_eq!(w.asked, vec![Prompt::AskToClose]);
        assert_eq!(w.closes, 1);
    }

    #[test]
    fn an_app_that_stays_gets_a_second_question_after_the_full_wait() {
        // Needs two close requests: the first wait runs out, the user says try again, the second works.
        let mut w = world(true, vec![Answer::Primary, Answer::Primary], 2);
        assert_eq!(run(false, &mut w), Outcome::Clear);
        assert_eq!(w.asked, vec![Prompt::AskToClose, Prompt::DidNotClose]);
        assert_eq!(w.closes, 2);
        assert!(w.slept >= CLOSE_WAIT, "{:?}", w.slept);
    }

    #[test]
    fn cancel_at_the_second_question_stops_without_killing() {
        let mut w = world(true, vec![Answer::Primary, Answer::Cancel], 99);
        assert_eq!(run(false, &mut w), Outcome::Cancelled);
        assert_eq!(w.asked, vec![Prompt::AskToClose, Prompt::DidNotClose]);
        assert_eq!(w.closes, 1);
        assert!(w.running);
    }

    #[test]
    fn the_wait_stops_as_soon_as_the_app_has_gone() {
        let mut n = 0;
        let mut slept = Duration::ZERO;
        let ok = wait_until_clear(
            CLOSE_WAIT,
            POLL,
            &mut || {
                n += 1;
                n < 4
            },
            &mut |d| slept += d,
        );
        assert!(ok);
        assert_eq!(slept, POLL * 3);
    }

    #[test]
    fn the_wait_gives_up_after_the_timeout() {
        let mut slept = Duration::ZERO;
        let ok = wait_until_clear(CLOSE_WAIT, POLL, &mut || true, &mut |d| slept += d);
        assert!(!ok);
        assert!(
            slept >= CLOSE_WAIT && slept < CLOSE_WAIT + POLL * 2,
            "{slept:?}"
        );
    }
}
