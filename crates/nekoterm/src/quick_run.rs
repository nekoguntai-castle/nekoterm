//! Running a quick command: the decisions, as pure functions (the root gathers the facts and
//! acts on the answer).
//!
//! A run goes to the ACTIVE pane through the same path as a paste (`TerminalView::paste_text`:
//! the pane's own bracketed-paste mode applies), then Enter when the command says so. Under
//! broadcast it goes to the same receivers a paste would reach, after ONE question.
//!
//! [`decide`] answers "send, ask, or refuse" from what is known when the run starts:
//!
//! * A pane that is not ready refuses and nothing is sent: an ended or connecting pane, a pane
//!   showing a prompt of the app (password, passphrase, host key, keyboard-interactive, login
//!   automation), or a program that asked for a hidden answer (no echo). A snippet typed into a
//!   password prompt is a failed login at best.
//! * A command that was never reviewed (it came from an imported file, or its text was changed by
//!   one) asks first, showing the whole text, unless the user has just been shown exactly this
//!   text in another dialog (`shown`).
//! * A text with a line break asks once: each line break runs the line before it.
//! * With several receivers it asks once when the text has a line break or presses Enter (a run
//!   on several sessions): the question names the count. A one-line text without Enter goes to
//!   all without a question, as a one-line paste does.
//!
//! The question is asked once per run: when several reasons apply they are one dialog.
//!
//! After the question is answered [`answer_check`] decides whether what was shown is still what
//! would be sent: the command must still exist with the same content (otherwise nothing is sent
//! and the user is told; the text that was approved is never sent after an edit, and never a
//! changed text under an old approval) and the pane must still be the active one.
//!
//! Nothing here, and nothing built from it, carries the command's text into a message: messages
//! name the command and counts only. The text appears only in the confirmation dialog's lines
//! ([`detail_lines`]), which exist to show it.

use crate::binding_trust::{DetailLine, LINE_CAP, quote};
use crate::ui::display::display_text;

/// What state the active pane is in, for the purpose of receiving text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    /// Live, at its terminal, nothing hidden is being asked.
    Ready,
    /// The program in the pane asked for a hidden answer (no echo).
    Hidden,
    /// A prompt of the app is showing (password, passphrase, host key, keyboard-interactive).
    AppPrompt,
    /// Ended, still connecting, or waiting on login automation.
    NotAtTerminal,
}

/// Everything [`decide`] needs.
#[derive(Clone, Copy, Debug)]
pub struct Facts {
    pub gate: Gate,
    /// Receivers other than the active pane that will also get the text (already filtered for
    /// eligibility); 0 without broadcast.
    pub others: usize,
    pub has_break: bool,
    pub enter: bool,
    pub lines: usize,
    pub reviewed: bool,
    /// The user has just seen exactly this content in a dialog that asked for it to run.
    pub shown: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Hidden,
    AppPrompt,
    NotAtTerminal,
}

/// The one question of a run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Question {
    /// The command was never reviewed: the dialog is the review.
    pub review: bool,
    pub lines: usize,
    pub has_break: bool,
    pub enter: bool,
    /// Panes that get it, the active one included.
    pub panes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Send,
    Ask(Question),
    Refuse(Refusal),
}

pub fn decide(f: &Facts) -> Decision {
    match f.gate {
        Gate::Ready => {}
        Gate::Hidden => return Decision::Refuse(Refusal::Hidden),
        Gate::AppPrompt => return Decision::Refuse(Refusal::AppPrompt),
        Gate::NotAtTerminal => return Decision::Refuse(Refusal::NotAtTerminal),
    }
    let panes = f.others + 1;
    let review = !f.reviewed && !f.shown;
    let lines_question = f.has_break && !f.shown;
    let panes_question = f.others > 0 && (f.has_break || f.enter);
    if review || lines_question || panes_question {
        Decision::Ask(Question {
            review,
            lines: f.lines,
            has_break: f.has_break,
            enter: f.enter,
            panes,
        })
    } else {
        Decision::Send
    }
}

/// The toast for a refusal.
pub fn refusal_message(name: &str, r: Refusal) -> String {
    let name = display_text(name, 60);
    let why = match r {
        Refusal::Hidden => "the program in this pane is asking for a password",
        Refusal::AppPrompt => {
            "this pane is showing a prompt (password, host key or login) that needs an answer first"
        }
        Refusal::NotAtTerminal => "this pane has ended or is not at its terminal yet",
    };
    format!("Quick command \"{name}\" was not sent: {why}.")
}

/// Title of the question.
pub fn question_title(name: &str, q: &Question) -> String {
    let name = display_text(name, 60);
    if q.panes > 1 {
        format!("Run '{name}' in {} panes?", q.panes)
    } else if q.has_break {
        format!(
            "Run '{name}' ({} line{})?",
            q.lines,
            if q.lines == 1 { "" } else { "s" }
        )
    } else {
        format!("Run '{name}'?")
    }
}

/// Body of the question; the text itself is in the dialog's lines.
pub fn question_message(q: &Question) -> String {
    let mut parts: Vec<String> = Vec::new();
    if q.review {
        parts.push(
            "This quick command came from an imported file and has not been run here yet. Check the text below before it runs.".into(),
        );
    }
    if q.panes > 1 {
        parts.push(format!(
            "The text is sent to {} panes{}.",
            q.panes,
            if q.enter {
                " and Enter is pressed in each"
            } else {
                ""
            }
        ));
    } else if q.enter {
        parts.push("The text is sent to this pane and Enter is pressed.".into());
    } else {
        parts.push("The text is sent to this pane.".into());
    }
    if q.has_break {
        parts.push("Each line break runs the line before it.".into());
    }
    parts.join(" ")
}

/// The text as lines of the dialog, none dropped: a long line is cut by `quote` with a count,
/// and every line of the text is listed.
pub fn detail_lines(text: &str, enter: bool) -> Vec<DetailLine> {
    let mut out: Vec<DetailLine> = text
        .split('\n')
        .enumerate()
        .map(|(i, l)| DetailLine {
            label: format!("Line {}", i + 1),
            text: quote(l, LINE_CAP),
            danger: true,
        })
        .collect();
    if enter {
        out.push(DetailLine {
            label: "Then".into(),
            text: "press Enter".into(),
            danger: true,
        });
    }
    out
}

/// What the answer "yes" to a question leads to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Send,
    /// Deleted while the question was open.
    Gone,
    /// Edited (in Settings or by an import) while the question was open.
    Changed,
    /// Another pane was made active while the question was open.
    PaneChanged,
}

/// `shown`: fingerprint of the content the dialog showed. `now`: the fingerprint of the command as
/// it is when the answer arrives (`None`: deleted). `same_pane`: the pane the question was about is
/// still the active one.
pub fn answer_check(shown: &str, now: Option<&str>, same_pane: bool) -> Answer {
    match now {
        None => Answer::Gone,
        Some(n) if n != shown => Answer::Changed,
        Some(_) if !same_pane => Answer::PaneChanged,
        Some(_) => Answer::Send,
    }
}

pub fn answer_message(name: &str, a: Answer) -> Option<String> {
    let name = display_text(name, 60);
    match a {
        Answer::Send => None,
        Answer::Gone => Some(format!(
            "Quick command \"{name}\" no longer exists: nothing was sent."
        )),
        Answer::Changed => Some(format!(
            "Quick command \"{name}\" was changed while the question was open: nothing was sent. Run it again to see the new text."
        )),
        Answer::PaneChanged => Some(format!(
            "The active pane changed while the question was open: \"{name}\" was not sent."
        )),
    }
}

/// The toast for a command that does not exist any more (a binding or an old palette entry).
pub const GONE_MESSAGE: &str = "That quick command no longer exists.";

#[cfg(test)]
mod tests {
    use super::*;

    fn facts() -> Facts {
        Facts {
            gate: Gate::Ready,
            others: 0,
            has_break: false,
            enter: false,
            lines: 1,
            reviewed: true,
            shown: false,
        }
    }

    #[test]
    fn a_pane_that_is_not_ready_refuses_whatever_else_is_true() {
        for (g, r) in [
            (Gate::Hidden, Refusal::Hidden),
            (Gate::AppPrompt, Refusal::AppPrompt),
            (Gate::NotAtTerminal, Refusal::NotAtTerminal),
        ] {
            for others in [0, 2] {
                for reviewed in [true, false] {
                    for shown in [true, false] {
                        let f = Facts {
                            gate: g,
                            others,
                            reviewed,
                            shown,
                            has_break: true,
                            enter: true,
                            lines: 3,
                            ..facts()
                        };
                        assert_eq!(decide(&f), Decision::Refuse(r));
                    }
                }
            }
        }
    }

    #[test]
    fn one_reviewed_line_in_one_pane_just_goes() {
        assert_eq!(decide(&facts()), Decision::Send);
        assert_eq!(
            decide(&Facts {
                enter: true,
                ..facts()
            }),
            Decision::Send
        );
    }

    #[test]
    fn several_lines_ask_once_with_the_count() {
        let f = Facts {
            has_break: true,
            lines: 3,
            ..facts()
        };
        let Decision::Ask(q) = decide(&f) else {
            panic!("expected a question");
        };
        assert!(!q.review && q.lines == 3 && q.panes == 1);
        assert_eq!(question_title("deploy", &q), "Run 'deploy' (3 lines)?");
        assert!(question_message(&q).contains("Each line break runs the line"));
        // Just shown in a dialog that asked for this exact content: no second question.
        assert_eq!(decide(&Facts { shown: true, ..f }), Decision::Send);
    }

    #[test]
    fn an_unreviewed_command_asks_even_for_one_plain_line() {
        let f = Facts {
            reviewed: false,
            ..facts()
        };
        let Decision::Ask(q) = decide(&f) else {
            panic!("expected a question");
        };
        assert!(q.review);
        assert!(question_message(&q).contains("imported file"));
        assert_eq!(question_title("x", &q), "Run 'x'?");
        assert_eq!(decide(&Facts { shown: true, ..f }), Decision::Send);
    }

    #[test]
    fn broadcast_asks_once_naming_the_count_when_it_runs_something() {
        let base = Facts {
            others: 2,
            ..facts()
        };
        // A plain line without Enter is pasted into all without a question, like a paste.
        assert_eq!(decide(&base), Decision::Send);
        for f in [
            Facts {
                enter: true,
                ..base
            },
            Facts {
                has_break: true,
                lines: 2,
                ..base
            },
        ] {
            let Decision::Ask(q) = decide(&f) else {
                panic!("expected a question for {f:?}");
            };
            assert_eq!(q.panes, 3);
            assert_eq!(question_title("n", &q), "Run 'n' in 3 panes?");
            assert!(question_message(&q).contains("3 panes"));
        }
        // Shown in a dialog already: still one question about the panes, never two.
        let f = Facts {
            has_break: true,
            lines: 2,
            reviewed: false,
            shown: true,
            ..base
        };
        assert!(matches!(decide(&f), Decision::Ask(q) if !q.review));
    }

    #[test]
    fn every_reason_that_applies_is_one_question() {
        let f = Facts {
            others: 1,
            has_break: true,
            enter: true,
            lines: 4,
            reviewed: false,
            ..facts()
        };
        let Decision::Ask(q) = decide(&f) else {
            panic!("expected a question");
        };
        assert!(q.review && q.panes == 2 && q.lines == 4);
        let m = question_message(&q);
        assert!(m.contains("imported file") && m.contains("2 panes") && m.contains("line break"));
    }

    #[test]
    fn messages_name_the_command_and_never_its_text() {
        let secret = "hunter2";
        let q = Question {
            review: true,
            lines: 2,
            has_break: true,
            enter: true,
            panes: 2,
        };
        for m in [
            refusal_message("n\u{202e}x", Refusal::Hidden),
            refusal_message("n", Refusal::AppPrompt),
            refusal_message("n", Refusal::NotAtTerminal),
            question_title("n", &q),
            question_message(&q),
            answer_message("n", Answer::Changed).unwrap_or_default(),
            answer_message("n", Answer::Gone).unwrap_or_default(),
        ] {
            assert!(!m.contains(secret) && !m.contains('\u{202e}'), "{m}");
        }
        // The dialog's lines are where the text is, one per line, none dropped.
        let d = detail_lines(&format!("a\n{secret}\n\nlast"), true);
        assert_eq!(d.len(), 5);
        assert!(d[1].text.contains(secret) && d[4].text == "press Enter");
        assert!(d.iter().all(|l| l.danger));
    }

    #[test]
    fn a_long_text_is_listed_in_full_line_by_line() {
        let text = (0..300)
            .map(|i| format!("echo {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(detail_lines(&text, false).len(), 300);
    }

    #[test]
    fn the_answer_sends_only_what_was_shown_to_the_pane_it_was_about() {
        assert_eq!(answer_check("a", Some("a"), true), Answer::Send);
        assert_eq!(answer_check("a", Some("b"), true), Answer::Changed);
        assert_eq!(answer_check("a", None, true), Answer::Gone);
        assert_eq!(answer_check("a", Some("a"), false), Answer::PaneChanged);
        // Edited and the pane changed: the edit is what is reported.
        assert_eq!(answer_check("a", Some("b"), false), Answer::Changed);
        assert!(answer_message("n", Answer::Send).is_none());
        assert!(
            answer_message("n", Answer::Changed)
                .is_some_and(|m| m.contains("changed") && m.contains("nothing was sent"))
        );
    }
}
