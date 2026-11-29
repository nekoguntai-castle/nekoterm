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

/// What "close and continue" does on a given question.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseRequest {
    /// Ask the app's windows to close.
    Post,
    /// Only look again: the app was already asked, and may be waiting for the user's answer to its own question
    /// (unsaved work); asking again would cancel that question.
    RecheckOnly,
}

/// The first time the app is asked; after that, "Try again" only looks again.
pub fn close_request(prompt: Prompt) -> CloseRequest {
    match prompt {
        Prompt::AskToClose => CloseRequest::Post,
        Prompt::DidNotClose => CloseRequest::RecheckOnly,
    }
}

/// What a running process of this install is for the "still running" check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// A nekoterm.exe whose image path is in the install folder: its windows may be asked to close.
    Closable,
    /// An OpenConsole.exe (the user's shells; it ends with the app) or a nekoterm.exe whose path cannot be read:
    /// counted as running, never sent anything.
    StillRunningOnly,
}

pub fn role(is_nekoterm: bool, path_known: bool) -> Role {
    if is_nekoterm && path_known {
        Role::Closable
    } else {
        Role::StillRunningOnly
    }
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
            body: "NekoTerm did not close. It may be waiting for an answer in its own window, or still saving.\n\nAnswer it there, or close it yourself, then choose Try again."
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
    close: &mut dyn FnMut(CloseRequest),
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
        close(close_request(prompt));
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

    /// A scripted world: the app exits after `posts_needed` close requests were posted, or once the scripted user has
    /// answered in its window (`user_closes_after` of waiting).
    struct World {
        running: bool,
        posts: u32,
        rechecks: u32,
        asked: Vec<Prompt>,
        slept: Duration,
        answers: Vec<Answer>,
        posts_needed: u32,
        user_closes_after: Option<Duration>,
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
            &mut |r| {
                let mut w = w.borrow_mut();
                match r {
                    CloseRequest::Post => {
                        w.posts += 1;
                        if w.posts >= w.posts_needed {
                            w.running = false;
                        }
                    }
                    CloseRequest::RecheckOnly => w.rechecks += 1,
                }
            },
            &mut |d| {
                let mut w = w.borrow_mut();
                w.slept += d;
                if w.user_closes_after.is_some_and(|t| w.slept >= t) {
                    w.running = false;
                }
            },
        )
    }

    fn world(running: bool, answers: Vec<Answer>, posts_needed: u32) -> World {
        World {
            running,
            posts: 0,
            rechecks: 0,
            asked: vec![],
            slept: Duration::ZERO,
            answers,
            posts_needed,
            user_closes_after: None,
        }
    }

    #[test]
    fn not_running_goes_on_without_a_question() {
        for silent in [false, true] {
            let mut w = world(false, vec![], 1);
            assert_eq!(run(silent, &mut w), Outcome::Clear);
            assert!(w.asked.is_empty());
            assert_eq!(w.posts, 0);
        }
    }

    #[test]
    fn silent_mode_refuses_and_never_closes_the_app() {
        let mut w = world(true, vec![Answer::Primary], 1);
        assert_eq!(run(true, &mut w), Outcome::Refused);
        assert!(w.asked.is_empty());
        assert_eq!(w.posts, 0);
        assert!(w.running);
    }

    #[test]
    fn cancel_leaves_the_app_alone() {
        let mut w = world(true, vec![Answer::Cancel], 1);
        assert_eq!(run(false, &mut w), Outcome::Cancelled);
        assert_eq!(w.posts, 0);
        assert!(w.running);
    }

    #[test]
    fn close_and_continue_closes_once_then_goes_on() {
        let mut w = world(true, vec![Answer::Primary], 1);
        assert_eq!(run(false, &mut w), Outcome::Clear);
        assert_eq!(w.asked, vec![Prompt::AskToClose]);
        assert_eq!(w.posts, 1);
    }

    #[test]
    fn an_app_that_stays_gets_a_second_question_and_is_not_asked_again() {
        // The first request is posted and the wait runs out (the app is asking its own question). "Try again" only
        // looks again; the user answers in the app's window and it exits.
        let mut w = world(true, vec![Answer::Primary, Answer::Primary], 99);
        w.user_closes_after = Some(CLOSE_WAIT + Duration::from_secs(3));
        assert_eq!(run(false, &mut w), Outcome::Clear);
        assert_eq!(w.asked, vec![Prompt::AskToClose, Prompt::DidNotClose]);
        assert_eq!(w.posts, 1, "a retry must not post a second close request");
        assert_eq!(w.rechecks, 1);
        assert!(w.slept >= CLOSE_WAIT, "{:?}", w.slept);
    }

    #[test]
    fn only_the_first_question_posts_a_close_request() {
        assert_eq!(close_request(Prompt::AskToClose), CloseRequest::Post);
        assert_eq!(
            close_request(Prompt::DidNotClose),
            CloseRequest::RecheckOnly
        );
    }

    #[test]
    fn only_a_nekoterm_from_the_install_folder_is_asked_to_close() {
        // nekoterm.exe with a known path inside the install folder.
        assert_eq!(role(true, true), Role::Closable);
        // OpenConsole.exe (the user's shells), a nekoterm.exe whose path is unreadable: counted, never asked.
        assert_eq!(role(false, true), Role::StillRunningOnly);
        assert_eq!(role(true, false), Role::StillRunningOnly);
        assert_eq!(role(false, false), Role::StillRunningOnly);
    }

    #[test]
    fn cancel_at_the_second_question_stops_without_killing() {
        let mut w = world(true, vec![Answer::Primary, Answer::Cancel], 99);
        assert_eq!(run(false, &mut w), Outcome::Cancelled);
        assert_eq!(w.asked, vec![Prompt::AskToClose, Prompt::DidNotClose]);
        assert_eq!(w.posts, 1);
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
