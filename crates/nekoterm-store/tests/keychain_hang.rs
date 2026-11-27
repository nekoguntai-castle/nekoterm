//! Regression test for a desktop secret service that is running but never answers (seen with a
//! wedged gnome-keyring): every keychain call used to block for ever. This test starts its own
//! private session bus and a fake service on it (`tests/support/fake_secret_service.py`, mode
//! `silent`), so the real keyring is never touched. It is skipped, with a message, where
//! `dbus-daemon` or the Python D-Bus bindings are missing, **except** when `CI` is set, where it
//! fails instead; and on non-Linux systems.

#![cfg(target_os = "linux")]

#[path = "support/bus.rs"]
mod bus;

use std::time::{Duration, Instant};

use nekoterm_store::keychain::{self, Keychain, PROBE_TIMEOUT};
use nekoterm_store::secrets::{BackendKind, SecretKey, SecretStore};
use nekoterm_store::settings::SecretBackendChoice;
use nekoterm_store::{Error, Store};

#[test]
fn a_silent_secret_service_ends_within_the_timeout_with_a_distinct_error() {
    let Some(fake) = bus::Fake::start("silent", None) else {
        return;
    };
    // This test file holds only this test, so setting the process environment is safe.
    std::env::set_var("DBUS_SESSION_BUS_ADDRESS", &fake.address);

    // The liveness call (which never prompts) ends at its deadline with the distinct error.
    let t = Instant::now();
    let r = Keychain::probe();
    let took = t.elapsed();
    assert!(matches!(r, Err(Error::KeychainNotAnswering)), "{r:?}");
    assert!(
        took >= PROBE_TIMEOUT - Duration::from_millis(200) && took < PROBE_TIMEOUT * 3,
        "probe took {took:?}"
    );
    assert!(keychain::not_answering());

    // Circuit breaker: every later call fails at once, with no new waiting thread.
    let kc = Keychain::new();
    let key = SecretKey::new("owner", "password");
    let t = Instant::now();
    assert!(matches!(kc.get(&key), Err(Error::KeychainNotAnswering)));
    assert!(matches!(
        kc.set(&key, &"x".into()),
        Err(Error::KeychainNotAnswering)
    ));
    assert!(matches!(kc.delete(&key), Err(Error::KeychainNotAnswering)));
    assert!(t.elapsed() < Duration::from_millis(500));

    // A store with the keychain chosen reports it instead of handing out a handle.
    let store = Store::open_in_memory().unwrap();
    store
        .update_settings(|s| s.secret_backend = SecretBackendChoice::Keychain)
        .unwrap();
    assert!(matches!(
        store.secret_store(),
        Err(Error::KeychainNotAnswering)
    ));
    // Automatic uses the vault meanwhile; the choice is fixed when the vault is created.
    store
        .update_settings(|s| s.secret_backend = SecretBackendChoice::Auto)
        .unwrap();
    let handle = store.secret_store().unwrap();
    assert_eq!(handle.kind(), BackendKind::Vault);
    assert_eq!(store.settings().unwrap().secret_backend_resolved, None);
    assert!(store.auto_choice_waiting_for_keychain());
    store.vault().init("master").unwrap();
    assert_eq!(
        store.settings().unwrap().secret_backend_resolved,
        Some(BackendKind::Vault),
        "creating the vault fixes the choice, without another resolution"
    );
    assert!(!store.auto_choice_waiting_for_keychain());
    assert_eq!(store.secret_store().unwrap().kind(), BackendKind::Vault);
    // The vault is not affected.
    store
        .update_settings(|s| s.secret_backend = SecretBackendChoice::Vault)
        .unwrap();
    assert!(store.secret_store().is_ok());

    // The explicit retry closes the breaker, asks again on a fresh connection, and (the service
    // still silent) trips it again within the deadline.
    let t = Instant::now();
    let r = Keychain::retry_probe();
    assert!(matches!(r, Err(Error::KeychainNotAnswering)), "{r:?}");
    assert!(t.elapsed() < PROBE_TIMEOUT * 3);
    assert!(keychain::not_answering());
}
