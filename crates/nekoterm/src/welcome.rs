//! First-run Welcome tab decision logic (pure, UI-free).
//!
//! Shown once on a brand-new profile when NekoTerm is started interactively with no CLI target
//! and no update-restore tabs. Mutually exclusive with [`crate::whats_new`]: existing profiles
//! upgrading from an older build see What's New, never Welcome; fresh profiles see Welcome,
//! never What's New.
//!
//! Persists the machine-local flag `ui.welcome_shown` so development builds (where
//! `last_run_version` stays unset) also show it at most once.

use nekoterm_store::settings::AppSettings;

/// Machine-local setting key (`settings.extra`) recording that the Welcome tab was shown.
pub const SETTING_KEY: &str = "ui.welcome_shown";

/// Whether `ui.welcome_shown` is already recorded as `true` in `settings`.
pub fn welcome_shown(settings: &AppSettings) -> bool {
    settings
        .extra
        .get(SETTING_KEY)
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// Inputs to [`should_show`] deciding whether the first-run Welcome tab should open.
#[derive(Clone, Copy, Debug, Default)]
pub struct StartState<'a> {
    pub last_run_version: Option<&'a str>,
    pub profile_existed: bool,
    pub welcome_shown: bool,
    pub temporary: bool,
    pub asked_on_cli: bool,
    pub reopened_update: bool,
    /// True for headless/automated runs (`--selftest`, automated tests) where an extra Welcome
    /// tab must never open in front of the default shell.
    pub non_interactive: bool,
    pub suppressed_by_hook: bool,
}

/// Should the first-run Welcome tab open on this startup?
///
/// Returns `true` only on a genuinely fresh, non-temporary, interactive first launch when not
/// suppressed by `--selftest` or the E2E test hook.
pub fn should_show(state: StartState<'_>) -> bool {
    if state.temporary
        || state.asked_on_cli
        || state.reopened_update
        || state.non_interactive
        || state.suppressed_by_hook
        || state.welcome_shown
        || state.profile_existed
    {
        return false;
    }
    state
        .last_run_version
        .map(str::trim)
        .is_none_or(str::is_empty)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_interactive_start_shows_welcome() {
        assert!(should_show(StartState::default()));
        assert!(should_show(StartState {
            last_run_version: Some("   "),
            ..StartState::default()
        }));
    }

    #[test]
    fn every_suppression_flag_prevents_welcome() {
        assert!(!should_show(StartState {
            last_run_version: Some("0.1.0"),
            ..StartState::default()
        }));
        assert!(!should_show(StartState {
            profile_existed: true,
            ..StartState::default()
        }));
        assert!(!should_show(StartState {
            welcome_shown: true,
            ..StartState::default()
        }));
        assert!(!should_show(StartState {
            temporary: true,
            ..StartState::default()
        }));
        assert!(!should_show(StartState {
            asked_on_cli: true,
            ..StartState::default()
        }));
        assert!(!should_show(StartState {
            reopened_update: true,
            ..StartState::default()
        }));
        assert!(!should_show(StartState {
            non_interactive: true,
            ..StartState::default()
        }));
        assert!(!should_show(StartState {
            suppressed_by_hook: true,
            ..StartState::default()
        }));
    }

    #[test]
    fn selftest_never_shows_welcome_even_without_test_hook_env() {
        // Regression test: `--selftest` runs a release binary against a wiped profile without
        // `test-hooks` or `NEKOTERM_NO_WELCOME`, and must never open the Welcome tab.
        assert!(!should_show(StartState {
            last_run_version: None,
            profile_existed: false,
            welcome_shown: false,
            temporary: false,
            asked_on_cli: false,
            reopened_update: false,
            non_interactive: true,
            suppressed_by_hook: false,
        }));
    }

    #[test]
    fn welcome_and_whats_new_are_strictly_mutually_exclusive() {
        let lasts = [
            None,
            Some(""),
            Some("garbage"),
            Some("0.0.9"),
            Some("0.1.0"),
        ];
        let runnings = ["0.1.0", "0.1.1", "dev"];
        for last in lasts {
            for running in runnings {
                for existed in [false, true] {
                    let w = should_show(StartState {
                        last_run_version: last,
                        profile_existed: existed,
                        ..StartState::default()
                    });
                    let wn = crate::whats_new::should_show(last, running, existed);
                    assert!(
                        !(w && wn),
                        "both Welcome and What's New fired for last={last:?}, running={running:?}, existed={existed}"
                    );
                }
            }
        }
    }

    #[test]
    fn welcome_shown_reads_extra_bool() {
        let mut s = AppSettings::default();
        assert!(!welcome_shown(&s));
        s.extra
            .insert(SETTING_KEY.into(), serde_json::Value::Bool(true));
        assert!(welcome_shown(&s));
        s.extra
            .insert(SETTING_KEY.into(), serde_json::Value::Bool(false));
        assert!(!welcome_shown(&s));
    }
}
