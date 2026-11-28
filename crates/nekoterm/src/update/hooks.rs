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
    nekoterm_core::update::TEST_HOOKS
        .then_some("update test hooks ON (this is not a release build)")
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
