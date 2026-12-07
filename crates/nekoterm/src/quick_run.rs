//! Running a quick command: the decisions, as pure functions (the root gathers the facts and
//! acts on the answer).
//!
//! **The property this feature promises: what the question shows is exactly what is sent, all of
//! it.** It rests on four things, each with tests:
//!
//! 1. The question lists the whole text: every line, every character, long lines wrapped and
//!    never cut, every invisible character written out, the line and character counts stated
//!    (`quick_review`; the property test there decodes the rows back to the text).
//! 2. What is sent is what was listed: the answer is checked against the fingerprint of what was
//!    shown ([`answer_check`]) and the text is read again, validated again ([`Facts::damaged`])
//!    and sent as it is, minus control characters the store never lets in
//!    (`view::quick_text_bytes`).
//! 3. It goes where it was promised: the same active pane, the same session in it, a pane that
//!    is still ready, and under broadcast only receivers that were promised it and still receive
//!    ([`finish`]).
//! 4. One press is one run: a held key never repeats it (`actions::key_press`).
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
//! * A text with a line break asks once: in most shells each line runs as it is sent.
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

use crate::binding_trust::DetailLine;
use crate::quick_review;
use crate::ui::display::display_text;
use crate::ui::panes::PaneId;

/// What state the active pane is in, for the purpose of receiving text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    /// Live, at its terminal, nothing hidden is being asked.
    Ready,
    /// The program in the pane asked for a hidden answer (no echo).
    Hidden,
    /// A prompt of the app is showing (password, passphrase, host key, keyboard-interactive).
    AppPrompt,
    /// The pane is in Observe mode (read-only lock).
    ObserveMode,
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
    pub chars: usize,
    pub reviewed: bool,
    /// The user has just seen exactly this content in a dialog that asked for it to run.
    pub shown: bool,
    /// The text read from the database breaks the rules the store enforces (a control character,
    /// too long): damaged, never sent.
    pub damaged: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The stored text is damaged.
    Damaged,
    Hidden,
    AppPrompt,
    ObserveMode,
    NotAtTerminal,
}

/// The one question of a run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Question {
    /// The command was never reviewed: the dialog is the review.
    pub review: bool,
    pub lines: usize,
    /// Characters of the whole text.
    pub chars: usize,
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
    if f.damaged {
        return Decision::Refuse(Refusal::Damaged);
    }
    match f.gate {
        Gate::Ready => {}
        Gate::Hidden => return Decision::Refuse(Refusal::Hidden),
        Gate::AppPrompt => return Decision::Refuse(Refusal::AppPrompt),
        Gate::ObserveMode => return Decision::Refuse(Refusal::ObserveMode),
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
            chars: f.chars,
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
        Refusal::Damaged => {
            "this quick command's text is damaged (it holds characters that cannot be sent); edit it in Settings"
        }
        Refusal::Hidden => "the program in this pane is asking for a password",
        Refusal::AppPrompt => {
            "this pane is showing a prompt (password, host key or login) that needs an answer first"
        }
        Refusal::ObserveMode => "this pane is in Observe mode (read-only)",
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
        parts.push("In most shells each line runs as it is sent.".into());
    }
    parts.push(format!(
        "The whole text is listed below ({}); scroll to read all of it.",
        quick_review::summary_counts(q.lines, q.chars)
    ));
    parts.join(" ")
}

/// The text as the rows of the dialog, none dropped and none cut (`quick_review::detail_rows`).
pub fn detail_lines(text: &str, enter: bool) -> Vec<DetailLine> {
    quick_review::detail_rows(text, enter)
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
    /// The pane's session was replaced while the question was open (a reconnect, a serial device
    /// plugged back in): the question was about the old one.
    SessionChanged,
}

/// `shown`: fingerprint of the content the dialog showed. `now`: the fingerprint of the command as
/// it is when the answer arrives (`None`: deleted). `same_pane`: the pane the question was about is
/// still the active one. `same_session`: the session in it is the one the question was about.
pub fn answer_check(shown: &str, now: Option<&str>, same_pane: bool, same_session: bool) -> Answer {
    match now {
        None => Answer::Gone,
        Some(n) if n != shown => Answer::Changed,
        Some(_) if !same_pane => Answer::PaneChanged,
        Some(_) if !same_session => Answer::SessionChanged,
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
        Answer::SessionChanged => Some(format!(
            "The session in this pane was replaced while the question was open: \"{name}\" was not sent."
        )),
    }
}

/// Why a pane in this gate cannot receive text, if it cannot.
pub fn gate_refusal(g: Gate) -> Option<Refusal> {
    match g {
        Gate::Ready => None,
        Gate::Hidden => Some(Refusal::Hidden),
        Gate::AppPrompt => Some(Refusal::AppPrompt),
        Gate::ObserveMode => Some(Refusal::ObserveMode),
        Gate::NotAtTerminal => Some(Refusal::NotAtTerminal),
    }
}

/// Everything known when the question is answered "Run".
pub struct FinishFacts<'a> {
    /// Fingerprint of what the question showed.
    pub shown: &'a str,
    /// Fingerprint of the command now (`None`: deleted).
    pub now: Option<&'a str>,
    /// The text now breaks the store's rules.
    pub damaged: bool,
    /// The pane the question was about, and the active pane now.
    pub src: PaneId,
    pub active: Option<PaneId>,
    /// The session token of `src` when the question was shown, and now (`None`: no terminal).
    pub session_then: u64,
    pub session_now: Option<u64>,
    /// The state of `src` now.
    pub src_gate: Gate,
    /// The panes promised the text (`src` first) and receivers already left out when it was
    /// asked.
    pub planned: &'a [PaneId],
    pub skipped: usize,
    /// Who receives broadcast now.
    pub broadcast_now: &'a [PaneId],
    /// The state of any pane now.
    pub gate_of: &'a dyn Fn(PaneId) -> Gate,
}

/// What to do with the answer "Run".
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Send to these panes (`src` first); `skipped` receivers did not get it.
    Send { panes: Vec<PaneId>, skipped: usize },
    /// The question no longer describes what would be sent: nothing is sent, say why.
    Stop(Answer),
    /// A pane that cannot receive: nothing is sent, say why.
    Refuse(Refusal),
}

/// The checks between "Run" and the send, in one place: the content is what was shown, the pane
/// and the session in it are what the question was about, the text is not damaged, the pane is
/// still ready (no prompt appeared, no hidden answer asked), and under broadcast only panes that
/// were promised the text, still receive broadcast and are still ready get it. When the source
/// itself left the broadcast it gets the text alone, and every other receiver counts as skipped.
pub fn finish(f: &FinishFacts) -> Outcome {
    let same_session = f.session_now == Some(f.session_then);
    let a = answer_check(f.shown, f.now, f.active == Some(f.src), same_session);
    if a != Answer::Send {
        return Outcome::Stop(a);
    }
    if f.damaged {
        return Outcome::Refuse(Refusal::Damaged);
    }
    if let Some(r) = gate_refusal(f.src_gate) {
        return Outcome::Refuse(r);
    }
    let mut panes = vec![f.src];
    let mut skipped = f.skipped;
    if f.planned.len() > 1 {
        for p in f.planned.iter().filter(|p| **p != f.src) {
            if f.broadcast_now.contains(p) && (f.gate_of)(*p) == Gate::Ready {
                panes.push(*p);
            } else {
                skipped += 1;
            }
        }
        if !f.broadcast_now.contains(&f.src) {
            // The source left the broadcast: the others were promised a broadcast.
            skipped += panes.len() - 1;
            panes.truncate(1);
        }
    }
    Outcome::Send { panes, skipped }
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
            chars: 2,
            reviewed: true,
            shown: false,
            damaged: false,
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
                            chars: 5,
                            damaged: false,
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
        let m = question_message(&q);
        assert!(
            m.contains("In most shells each line runs as it is sent"),
            "{m}"
        );
        assert!(!m.contains("Each line break runs"));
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
        assert!(
            m.contains("imported file") && m.contains("2 panes") && m.contains("each line runs")
        );
    }

    #[test]
    fn messages_name_the_command_and_never_its_text() {
        let secret = "hunter2";
        let q = Question {
            review: true,
            lines: 2,
            chars: 9,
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
        let text = (0..200)
            .map(|i| format!("echo {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(detail_lines(&text, false).len(), 200);
    }

    #[test]
    fn the_question_states_how_much_there_is_and_the_title_matches_the_rows() {
        let text = "ls\n\n\n";
        let rows = detail_lines(text, false);
        assert_eq!(rows.len(), 4, "ls and three empty lines are all listed");
        let f = Facts {
            has_break: true,
            lines: quick_review::line_total(text),
            chars: text.chars().count(),
            ..facts()
        };
        let Decision::Ask(q) = decide(&f) else {
            panic!("expected a question");
        };
        assert_eq!(question_title("n", &q), "Run 'n' (4 lines)?");
        assert!(question_message(&q).contains("4 lines, 5 characters"));
    }

    #[test]
    fn a_damaged_text_is_refused_before_anything_else() {
        for gate in [Gate::Ready, Gate::Hidden] {
            let f = Facts {
                damaged: true,
                gate,
                reviewed: false,
                ..facts()
            };
            assert_eq!(decide(&f), Decision::Refuse(Refusal::Damaged));
        }
        let m = refusal_message("n", Refusal::Damaged);
        assert!(m.contains("text is damaged") && !m.contains("hunter2"));
    }

    // ---- the checks between "Run" and the send

    fn pane(n: u64) -> PaneId {
        static IDS: std::sync::OnceLock<Vec<PaneId>> = std::sync::OnceLock::new();
        let ids = IDS.get_or_init(|| (0..10).map(|_| PaneId::alloc()).collect());
        ids[n as usize]
    }

    struct Case {
        now: Option<&'static str>,
        damaged: bool,
        active: Option<PaneId>,
        session_now: Option<u64>,
        src_gate: Gate,
        planned: Vec<PaneId>,
        broadcast_now: Vec<PaneId>,
        gates: Vec<(PaneId, Gate)>,
    }

    fn base() -> Case {
        Case {
            now: Some("fp"),
            damaged: false,
            active: Some(pane(1)),
            session_now: Some(7),
            src_gate: Gate::Ready,
            planned: vec![pane(1)],
            broadcast_now: vec![],
            gates: vec![],
        }
    }

    fn run(c: &Case) -> Outcome {
        let gate_of = |p: PaneId| {
            c.gates
                .iter()
                .find(|(q, _)| *q == p)
                .map_or(Gate::Ready, |(_, g)| *g)
        };
        finish(&FinishFacts {
            shown: "fp",
            now: c.now,
            damaged: c.damaged,
            src: pane(1),
            active: c.active,
            session_then: 7,
            session_now: c.session_now,
            src_gate: c.src_gate,
            planned: &c.planned,
            skipped: 0,
            broadcast_now: &c.broadcast_now,
            gate_of: &gate_of,
        })
    }

    #[test]
    fn the_run_goes_through_when_nothing_changed() {
        assert_eq!(
            run(&base()),
            Outcome::Send {
                panes: vec![pane(1)],
                skipped: 0
            }
        );
    }

    #[test]
    fn nothing_is_sent_when_what_was_shown_is_no_longer_true() {
        // Edited, deleted.
        let c = Case {
            now: Some("other"),
            ..base()
        };
        assert_eq!(run(&c), Outcome::Stop(Answer::Changed));
        let c = Case {
            now: None,
            ..base()
        };
        assert_eq!(run(&c), Outcome::Stop(Answer::Gone));
        // The active pane changed before the answer.
        let c = Case {
            active: Some(pane(2)),
            ..base()
        };
        assert_eq!(run(&c), Outcome::Stop(Answer::PaneChanged));
        let c = Case {
            active: None,
            ..base()
        };
        assert_eq!(run(&c), Outcome::Stop(Answer::PaneChanged));
        // The session in the pane was replaced, or is gone.
        for s in [Some(8), None] {
            let c = Case {
                session_now: s,
                ..base()
            };
            assert_eq!(run(&c), Outcome::Stop(Answer::SessionChanged));
        }
        // The text became damaged.
        let c = Case {
            damaged: true,
            ..base()
        };
        assert_eq!(run(&c), Outcome::Refuse(Refusal::Damaged));
    }

    #[test]
    fn a_prompt_or_a_hidden_answer_that_appeared_meanwhile_sends_nothing() {
        for (g, r) in [
            (Gate::AppPrompt, Refusal::AppPrompt),
            (Gate::Hidden, Refusal::Hidden),
            (Gate::NotAtTerminal, Refusal::NotAtTerminal),
        ] {
            let c = Case {
                src_gate: g,
                ..base()
            };
            assert_eq!(run(&c), Outcome::Refuse(r));
        }
    }

    #[test]
    fn under_broadcast_only_promised_ready_receivers_get_it_and_the_rest_are_counted() {
        let b = Case {
            planned: vec![pane(1), pane(2), pane(3), pane(4)],
            broadcast_now: vec![pane(1), pane(2), pane(3), pane(4)],
            ..base()
        };
        assert_eq!(
            run(&b),
            Outcome::Send {
                panes: vec![pane(1), pane(2), pane(3), pane(4)],
                skipped: 0
            }
        );
        // A receiver left the broadcast, another one now shows a prompt, another asks for a
        // hidden answer.
        let c = Case {
            broadcast_now: vec![pane(1), pane(3), pane(4)],
            gates: vec![(pane(3), Gate::AppPrompt), (pane(4), Gate::Hidden)],
            ..b
        };
        assert_eq!(
            run(&c),
            Outcome::Send {
                panes: vec![pane(1)],
                skipped: 3
            }
        );
        // A pane that joined the broadcast after the question was not promised the text.
        let c = Case {
            planned: vec![pane(1), pane(2)],
            broadcast_now: vec![pane(1), pane(2), pane(9)],
            ..base()
        };
        assert_eq!(
            run(&c),
            Outcome::Send {
                panes: vec![pane(1), pane(2)],
                skipped: 0
            }
        );
    }

    #[test]
    fn when_the_source_left_the_broadcast_every_dropped_receiver_is_counted() {
        let c = Case {
            planned: vec![pane(1), pane(2), pane(3)],
            // Broadcast changed: the source is out, the others are still in.
            broadcast_now: vec![pane(2), pane(3)],
            ..base()
        };
        assert_eq!(
            run(&c),
            Outcome::Send {
                panes: vec![pane(1)],
                skipped: 2
            }
        );
        // Broadcast ended altogether: the same.
        let c = Case {
            planned: vec![pane(1), pane(2), pane(3)],
            broadcast_now: vec![],
            ..base()
        };
        assert_eq!(
            run(&c),
            Outcome::Send {
                panes: vec![pane(1)],
                skipped: 2
            }
        );
    }

    #[test]
    fn the_answer_sends_only_what_was_shown_to_the_pane_it_was_about() {
        assert_eq!(answer_check("a", Some("a"), true, true), Answer::Send);
        assert_eq!(answer_check("a", Some("b"), true, true), Answer::Changed);
        assert_eq!(answer_check("a", None, true, true), Answer::Gone);
        assert_eq!(
            answer_check("a", Some("a"), false, true),
            Answer::PaneChanged
        );
        // The pane is the same but its session was replaced (serial replug, reconnect).
        assert_eq!(
            answer_check("a", Some("a"), true, false),
            Answer::SessionChanged
        );
        // Edited and the pane changed: the edit is what is reported.
        assert_eq!(answer_check("a", Some("b"), false, true), Answer::Changed);
        assert!(answer_message("n", Answer::Send).is_none());
        assert!(
            answer_message("n", Answer::Changed)
                .is_some_and(|m| m.contains("changed") && m.contains("nothing was sent"))
        );
    }

    #[test]
    fn observe_mode_refuses_source_and_skips_broadcast_receivers() {
        assert_eq!(gate_refusal(Gate::ObserveMode), Some(Refusal::ObserveMode));
        assert!(refusal_message("deploy", Refusal::ObserveMode).contains("Observe"));

        let c = Case {
            src_gate: Gate::ObserveMode,
            ..base()
        };
        assert_eq!(run(&c), Outcome::Refuse(Refusal::ObserveMode));

        let c = Case {
            planned: vec![pane(1), pane(2)],
            broadcast_now: vec![pane(1), pane(2)],
            gates: vec![(pane(2), Gate::ObserveMode)],
            ..base()
        };
        assert_eq!(
            run(&c),
            Outcome::Send {
                panes: vec![pane(1)],
                skipped: 1
            }
        );
    }
}
