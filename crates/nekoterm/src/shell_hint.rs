//! The one-time hint that points a new user at shell integration.
//!
//! Prompt marks, the jumps between prompts, the sticky prompt header, "Copy the output of the
//! last command" and the idle check of the close question all need shell integration, which is
//! off until the user adds a few lines to their shell's start-up file (NekoTerm never edits it;
//! see `shell_ui.rs`). Nothing pointed at it until a prompt action failed. So, once ever: when a
//! local shell has been the active pane for two checks in a row ([`POLL`] apart) and has sent no
//! prompt mark, a toast says so with a "Set up" button that opens the existing setup dialog.
//!
//! The decision is pure ([`step`]); `Root` polls and shows. The "shown" flag is a generic `ui.*`
//! settings key (absent means not yet shown), written the moment the toast is shown, so another
//! window or the next start never shows it again. A temporary profile never shows it (nothing
//! there is saved, so it would come back every time).

use nekoterm_store::settings::AppSettings;
use std::time::Duration;

/// Stored under the generic `ui.*` settings keys: `true` once the hint was shown.
pub const KEY: &str = "ui.shell_integration_hint_shown";

/// The toast's button; also the label the toast event carries back to `Root`.
pub const ACTION: &str = "Set up";

/// What the toast says.
pub const TEXT: &str = "Jump between commands: set up shell integration.";

/// The first check, after the window opened; then every [`POLL`].
pub const FIRST_CHECK: Duration = Duration::from_secs(20);
pub const POLL: Duration = Duration::from_secs(10);

/// Set by the end-to-end scripts (a `test-hooks` build only): the toast would cover the top of their screenshots.
pub fn off_by_env() -> bool {
    crate::update::hooks::no_shell_hint()
}

/// Has the hint been shown already? (Absent or unreadable: no.)
pub fn shown(s: &AppSettings) -> bool {
    s.extra.get(KEY).and_then(|v| v.as_bool()).unwrap_or(false)
}

/// Record that the hint was shown.
pub fn mark_shown(s: &mut AppSettings) {
    s.extra.insert(KEY.to_string(), true.into());
}

/// What a check sees of the active pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Look<Id> {
    pub id: Id,
    /// A local shell (not SSH, telnet, serial, remote desktop or a notice).
    pub local: bool,
    /// Its program is still running.
    pub live: bool,
    /// It has sent a shell-integration prompt mark at least once.
    pub marks: bool,
}

/// What else a check needs to know, worked out by `Root`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    /// Stop checking: a local shell in this window has shown integration (so the user has it),
    /// or [`MAX_CHECKS`] checks were made (no timer runs for the life of a window).
    Done,
    /// Not now, and the two checks in a row start over: the window is not the active one, a
    /// dialog is open, or the settings store is not ready (the flag could not be saved).
    NotNow,
    /// Nothing in the way.
    Open,
}

/// Checks per window before giving up (10 minutes at [`POLL`]).
pub const MAX_CHECKS: u32 = 60;

/// How long the hint stays on screen unless dismissed or used.
pub const SHOWN_FOR: Duration = Duration::from_secs(30);

/// Has the toast that came up at `shown_at` run out by `now`? Nothing tells the owner when a toast
/// expires, so the checks ask. Only then (or when it is closed or used) is the hint recorded as
/// shown: a dialog that takes it back early does not count.
pub fn toast_over(shown_at: std::time::Instant, now: std::time::Instant) -> bool {
    now.saturating_duration_since(shown_at) >= SHOWN_FOR
}

/// What a check decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step<Id> {
    /// Nothing more to do: the hint was shown, or must never be (a temporary profile).
    Stop,
    /// Check again later; `candidate` is the pane that qualified this time, if one did.
    Wait { candidate: Option<Id> },
    /// Show the hint now (and stop).
    Show,
}

/// One check. `candidate` is the pane that qualified at the previous check: the same pane must
/// qualify twice in a row, so a shell that has just started (and whose first prompt, with its
/// mark, may still be on its way) is never taken for one without integration.
pub fn step<Id: PartialEq + Copy>(
    already_shown: bool,
    temporary: bool,
    gate: Gate,
    candidate: Option<Id>,
    active: Option<Look<Id>>,
) -> Step<Id> {
    if already_shown || temporary || gate == Gate::Done {
        return Step::Stop;
    }
    if gate == Gate::NotNow {
        return Step::Wait { candidate: None };
    }
    let now = active
        .filter(|l| l.local && l.live && !l.marks)
        .map(|l| l.id);
    match now {
        Some(id) if candidate == Some(id) => Step::Show,
        _ => Step::Wait { candidate: now },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local(id: u32, marks: bool) -> Option<Look<u32>> {
        Some(Look {
            id,
            local: true,
            live: true,
            marks,
        })
    }

    #[test]
    fn the_toast_is_over_only_once_its_time_is_up() {
        let t0 = std::time::Instant::now();
        assert!(!toast_over(t0, t0));
        assert!(!toast_over(t0, t0 + SHOWN_FOR - Duration::from_millis(1)));
        assert!(toast_over(t0, t0 + SHOWN_FOR));
        // A clock that reads earlier than the start is not "over".
        assert!(!toast_over(t0 + SHOWN_FOR, t0));
    }

    #[test]
    fn a_local_shell_without_marks_twice_in_a_row_shows_the_hint() {
        assert_eq!(
            step(false, false, Gate::Open, None, local(1, false)),
            Step::Wait { candidate: Some(1) }
        );
        assert_eq!(
            step(false, false, Gate::Open, Some(1), local(1, false)),
            Step::Show
        );
    }

    #[test]
    fn a_different_pane_at_the_second_check_starts_over() {
        assert_eq!(
            step(false, false, Gate::Open, Some(1), local(2, false)),
            Step::Wait { candidate: Some(2) }
        );
    }

    #[test]
    fn marks_remote_panes_and_ended_shells_never_show_it() {
        assert_eq!(
            step(false, false, Gate::Open, Some(1), local(1, true)),
            Step::Wait { candidate: None }
        );
        let remote = Some(Look {
            id: 1,
            local: false,
            live: true,
            marks: false,
        });
        assert_eq!(
            step(false, false, Gate::Open, Some(1), remote),
            Step::Wait { candidate: None }
        );
        let ended = Some(Look {
            id: 1,
            local: true,
            live: false,
            marks: false,
        });
        assert_eq!(
            step(false, false, Gate::Open, Some(1), ended),
            Step::Wait { candidate: None }
        );
        assert_eq!(
            step::<u32>(false, false, Gate::Open, Some(1), None),
            Step::Wait { candidate: None }
        );
    }

    #[test]
    fn once_shown_or_in_a_temporary_profile_it_stops() {
        assert_eq!(
            step(true, false, Gate::Open, Some(1), local(1, false)),
            Step::Stop
        );
        assert_eq!(
            step(false, true, Gate::Open, Some(1), local(1, false)),
            Step::Stop
        );
    }

    #[test]
    fn an_inactive_window_or_an_open_dialog_waits_and_starts_over() {
        assert_eq!(
            step(false, false, Gate::NotNow, Some(1), local(1, false)),
            Step::Wait { candidate: None }
        );
        assert_eq!(
            step(false, false, Gate::Open, None, local(1, false)),
            Step::Wait { candidate: Some(1) },
            "two checks in a row again after the pause"
        );
    }

    #[test]
    fn integration_seen_or_the_check_limit_stops() {
        assert_eq!(
            step(false, false, Gate::Done, Some(1), local(1, false)),
            Step::Stop
        );
    }

    #[test]
    fn the_flag_is_absent_until_shown() {
        let mut s = AppSettings::default();
        assert!(!shown(&s));
        mark_shown(&mut s);
        assert!(shown(&s));
        s.extra.insert(KEY.to_string(), "yes".into());
        assert!(!shown(&s), "an unreadable value means not shown");
    }
}
