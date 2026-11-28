//! The test overrides, in one place. A normal build has exactly [`Config::production`]: the
//! built-in key, GitHub, https. A build with the cargo feature `update-test-hooks` (never a
//! release build) reads the test server from the environment:
//!
//! * `NEKOTERM_UPDATE_TEST_BASE` — `http://127.0.0.1:<port>`, loopback only; every request goes there;
//! * `NEKOTERM_UPDATE_TEST_KEY` — an extra minisign public key (base64) trusted besides the built-in one.
//!
//! Setting the base also lets the automatic check run under `NEKOTERM_DATA_DIR` (a test asked for it).

use nekoterm_core::update::Config;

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
