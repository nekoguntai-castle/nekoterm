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

/// Should the first-run Welcome tab open on this startup?
///
/// Returns `true` only on a genuinely fresh, non-temporary, interactive first launch when not
/// suppressed by the E2E test hook.
pub fn should_show(
    last_run_version: Option<&str>,
    profile_existed: bool,
    welcome_shown: bool,
    temporary: bool,
    asked_on_cli: bool,
    reopened_update: bool,
    suppressed_by_hook: bool,
) -> bool {
    if temporary
        || asked_on_cli
        || reopened_update
        || suppressed_by_hook
        || welcome_shown
        || profile_existed
    {
        return false;
    }
    last_run_version.map(str::trim).is_none_or(str::is_empty)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_interactive_start_shows_welcome() {
        assert!(should_show(None, false, false, false, false, false, false));
        assert!(should_show(
            Some("   "),
            false,
            false,
            false,
            false,
            false,
            false
        ));
    }

    #[test]
    fn every_suppression_flag_prevents_welcome() {
        assert!(!should_show(
            Some("0.1.0"),
            false,
            false,
            false,
            false,
            false,
            false
        ));
        assert!(!should_show(None, true, false, false, false, false, false));
        assert!(!should_show(None, false, true, false, false, false, false));
        assert!(!should_show(None, false, false, true, false, false, false));
        assert!(!should_show(None, false, false, false, true, false, false));
        assert!(!should_show(None, false, false, false, false, true, false));
        assert!(!should_show(None, false, false, false, false, false, true));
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
                    let w = should_show(last, existed, false, false, false, false, false);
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
