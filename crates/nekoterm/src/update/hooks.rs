//! The test overrides, in one place. A normal build has exactly [`Config::production`]: the
//! built-in key, GitHub, https. A build with the cargo feature `update-test-hooks` (never a
//! release build) reads the test server from the environment:
//!
//! * `NEKOTERM_UPDATE_TEST_BASE` — `http://127.0.0.1:<port>`, loopback only; every request goes there;
//! * `NEKOTERM_UPDATE_TEST_KEY` — an extra minisign public key (base64) trusted besides the built-in one.
//!
//! Setting the base also lets the automatic check run under `NEKOTERM_DATA_DIR` (a test asked for it).

use nekoterm_core::update::{Config, Target};
use std::time::Duration;

/// The configuration, and whether a test asked for the automatic check.
#[cfg(feature = "update-test-hooks")]
pub fn config() -> (Config, bool) {
    if let Ok(base) = std::env::var("NEKOTERM_UPDATE_TEST_BASE") {
        let key = std::env::var("NEKOTERM_UPDATE_TEST_KEY").ok();
        match Config::for_test(&base, key.as_deref()) {
            Ok(c) => return (c, true),
            Err(e) => eprintln!("nekoterm: update test hooks: {e}"),
        }
    }
    (Config::production(), false)
}

#[cfg(not(feature = "update-test-hooks"))]
pub fn config() -> (Config, bool) {
    (Config::production(), false)
}

/// Said in `--version` and once in the log: this build can talk to a test server.
pub fn banner() -> Option<&'static str> {
    if nekoterm_core::update::TEST_HOOKS {
        Some("update test hooks ON (this is not a release build)")
    } else if cfg!(feature = "test-hooks") {
        Some("test hooks ON (this is not a release build)")
    } else {
        None
    }
}

/// The system the check chooses an installer for. A test build may pretend to be Windows x64
/// (`NEKOTERM_UPDATE_TEST_TARGET=windows-x64`) so the Install path can be driven on Linux.
#[cfg(feature = "update-test-hooks")]
pub fn target() -> Target {
    use nekoterm_core::update::{Arch, Os};
    match std::env::var("NEKOTERM_UPDATE_TEST_TARGET").as_deref() {
        Ok("windows-x64") => Target {
            os: Os::Windows,
            arch: Arch::X64,
        },
        _ => Target::current(),
    }
}

#[cfg(not(feature = "update-test-hooks"))]
pub fn target() -> Target {
    Target::current()
}

/// How long after start-up the first automatic check waits (a test build may shorten it with
/// `NEKOTERM_UPDATE_TEST_DELAY_MS`).
#[cfg(feature = "update-test-hooks")]
pub fn start_delay() -> Duration {
    std::env::var("NEKOTERM_UPDATE_TEST_DELAY_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(super::state::START_DELAY)
}

#[cfg(not(feature = "update-test-hooks"))]
pub fn start_delay() -> Duration {
    super::state::START_DELAY
}

// The end-to-end overrides that are not about updating (cargo feature `test-hooks`, which
// `update-test-hooks` includes). A normal build ignores the variables.

/// `NEKOTERM_FILES_RATE_LIMIT`: bytes per second for every Files transfer, so one lasts long
/// enough to be paused and cancelled.
pub fn files_rate_limit() -> Option<u64> {
    #[cfg(feature = "test-hooks")]
    {
        std::env::var("NEKOTERM_FILES_RATE_LIMIT")
            .ok()
            .and_then(|v| v.parse().ok())
    }
    #[cfg(not(feature = "test-hooks"))]
    {
        None
    }
}

/// `NEKOTERM_OFFER_SECONDS`: the countdown of the "save password?" offer.
pub fn offer_seconds() -> Option<u64> {
    #[cfg(feature = "test-hooks")]
    {
        std::env::var("NEKOTERM_OFFER_SECONDS")
            .ok()
            .and_then(|v| v.parse().ok())
    }
    #[cfg(not(feature = "test-hooks"))]
    {
        None
    }
}

/// `NEKOTERM_NO_SHELL_HINT`: no shell integration toast (it would cover the top of screenshots).
pub fn no_shell_hint() -> bool {
    #[cfg(feature = "test-hooks")]
    {
        std::env::var_os("NEKOTERM_NO_SHELL_HINT").is_some()
    }
    #[cfg(not(feature = "test-hooks"))]
    {
        false
    }
}

/// `NEKOTERM_NO_WELCOME`: suppress the first-run Welcome tab (used by unseeded E2E scripts).
pub fn no_welcome() -> bool {
    #[cfg(feature = "test-hooks")]
    {
        std::env::var_os("NEKOTERM_NO_WELCOME").is_some_and(|v| v != "0" && !v.is_empty())
    }
    #[cfg(not(feature = "test-hooks"))]
    {
        false
    }
}

/// `NEKOTERM_AUTOLOCK_SECONDS`: override the vault auto-lock idle duration in seconds (when
/// `auto_lock_minutes > 0`), so end-to-end tests do not wait full minutes.
pub fn autolock_seconds() -> Option<u64> {
    #[cfg(feature = "test-hooks")]
    {
        parse_positive_u64(std::env::var("NEKOTERM_AUTOLOCK_SECONDS").ok().as_deref())
    }
    #[cfg(not(feature = "test-hooks"))]
    {
        None
    }
}

#[cfg(feature = "test-hooks")]
fn parse_positive_u64(raw: Option<&str>) -> Option<u64> {
    raw.and_then(|v| v.parse::<u64>().ok()).filter(|&n| n >= 1)
}

// Verifies the default-build hook functions themselves; Cargo feature-unification leaks
// across workspace crates are caught by `scripts/ci/check-no-test-hooks.sh --check-features`.
#[cfg(all(test, not(any(feature = "test-hooks", feature = "update-test-hooks"))))]
mod tests {
    use super::*;

    #[test]
    fn default_build_disables_all_test_hooks() {
        assert!(banner().is_none());
        assert!(files_rate_limit().is_none());
        assert!(offer_seconds().is_none());
        assert!(autolock_seconds().is_none());
        assert!(!no_shell_hint());
        assert!(!no_welcome());
    }
}

#[cfg(all(test, feature = "test-hooks"))]
mod hook_tests {
    use super::*;

    #[test]
    fn autolock_seconds_parses_positive_values_only() {
        assert_eq!(parse_positive_u64(Some("5")), Some(5));
        assert_eq!(parse_positive_u64(Some("1")), Some(1));
        assert_eq!(
            parse_positive_u64(Some("18446744073709551615")),
            Some(u64::MAX)
        );
        assert_eq!(parse_positive_u64(Some("18446744073709551616")), None);
        assert_eq!(parse_positive_u64(Some("0")), None);
        assert_eq!(parse_positive_u64(Some("")), None);
        assert_eq!(parse_positive_u64(Some("abc")), None);
        assert_eq!(parse_positive_u64(Some("-1")), None);
        assert_eq!(parse_positive_u64(Some(" 5 ")), None);
        assert_eq!(parse_positive_u64(None), None);
    }
}
