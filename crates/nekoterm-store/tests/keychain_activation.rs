//! A keyring that the bus starts on demand (D-Bus activation), as most desktops have it. The
//! private test bus has ONE service directory, inside the test's temp dir, whose activation file
//! runs the FAKE service (see `tests/support/bus.rs`; the real keyring can never be started).
//! Each case runs in a process of its own on its own bus (`bus::in_own_process`): the bus address,
//! the keyring's connection and the probe outcome are process-wide. They still take a lock, one
//! case at a time, so the timing checks do not compete.

#![cfg(target_os = "linux")]

#[path = "support/bus.rs"]
mod bus;

use std::sync::Mutex;
use std::time::{Duration, Instant};

use nekoterm_store::keychain::{self, Keychain};
use nekoterm_store::secrets::{BackendKind, SecretKey};
use nekoterm_store::settings::SecretBackendChoice;
use nekoterm_store::{Error, Store};

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn auto_store() -> Store {
    let store = Store::open_in_memory().unwrap();
    store
        .update_settings(|s| s.secret_backend = SecretBackendChoice::Auto)
        .unwrap();
    store
}

#[test]
fn an_activatable_keyring_that_starts_is_used_by_auto() {
    let _g = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    if !bus::in_own_process("an_activatable_keyring_that_starts_is_used_by_auto", || {
        bus::Fake::start_activatable(0.5)
    }) {
        return;
    }
    keychain::set_activation_timeout_for_tests(Duration::from_secs(8));

    let r = Keychain::probe();
    assert!(r.is_ok(), "{r:?}");
    assert!(!keychain::activation_pending());
    assert!(!keychain::not_answering());

    let store = auto_store();
    let h = store.secret_store().unwrap();
    assert_eq!(h.kind(), BackendKind::Keychain);
    assert_eq!(
        store.settings().unwrap().secret_backend_resolved,
        Some(BackendKind::Keychain)
    );
}

#[test]
fn an_activatable_keyring_that_is_too_slow_pins_nothing_until_the_vault_exists() {
    let _g = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    if !bus::in_own_process(
        "an_activatable_keyring_that_is_too_slow_pins_nothing_until_the_vault_exists",
        || bus::Fake::start_activatable(30.0),
    ) {
        return;
    }
    keychain::set_activation_timeout_for_tests(Duration::from_secs(2));

    let t = Instant::now();
    let r = Keychain::probe();
    assert!(matches!(r, Err(Error::KeychainNotRunning)), "{r:?}");
    assert!(t.elapsed() >= Duration::from_secs(2), "{:?}", t.elapsed());
    assert!(t.elapsed() < Duration::from_secs(6), "{:?}", t.elapsed());
    assert!(keychain::activation_pending());
    assert!(!keychain::not_answering(), "a slow start trips nothing");

    let store = auto_store();
    let h = store.secret_store().unwrap();
    assert_eq!(h.kind(), BackendKind::Vault);
    assert_eq!(
        store.settings().unwrap().secret_backend_resolved,
        None,
        "no vault yet: nothing is pinned"
    );
    // A second handle in the same state does not pin either.
    let h2 = store.secret_store().unwrap();
    assert_eq!(h2.kind(), BackendKind::Vault);
    assert_eq!(store.settings().unwrap().secret_backend_resolved, None);

    // The vault is created: from now on it is pinned, slow keyring or not.
    store.vault().init("a master password").unwrap();
    assert_eq!(
        store.settings().unwrap().secret_backend_resolved,
        Some(BackendKind::Vault),
        "the vault exists: it is pinned"
    );
    h.set(&SecretKey::new("o", "password"), &"s3cret".into())
        .unwrap();
    assert_eq!(
        store.settings().unwrap().secret_backend_resolved,
        Some(BackendKind::Vault)
    );
}

#[test]
fn a_keyring_the_bus_cannot_start_is_not_running_at_once_and_the_vault_pins_as_before() {
    let _g = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    if !bus::in_own_process(
        "a_keyring_the_bus_cannot_start_is_not_running_at_once_and_the_vault_pins_as_before",
        || bus::Fake::start("none", None),
    ) {
        return;
    }
    keychain::set_activation_timeout_for_tests(Duration::from_secs(10));

    let t = Instant::now();
    let r = Keychain::probe();
    assert!(matches!(r, Err(Error::KeychainNotRunning)), "{r:?}");
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    assert!(!keychain::activation_pending());

    let store = auto_store();
    let h = store.secret_store().unwrap();
    assert_eq!(h.kind(), BackendKind::Vault);
    assert_eq!(store.settings().unwrap().secret_backend_resolved, None);
    store.vault().init("a master password").unwrap();
    h.set(&SecretKey::new("o", "password"), &"s3cret".into())
        .unwrap();
    assert_eq!(
        store.settings().unwrap().secret_backend_resolved,
        Some(BackendKind::Vault)
    );
}
