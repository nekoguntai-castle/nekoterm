//! A session bus with no secret service on it, and none that could be started (the private test
//! bus has no service directories; the support code asserts it). The liveness call carries the
//! no-auto-start flag, so "nobody owns the name" is answered at once, never by starting a keyring
//! daemon, and in `Auto` it decides nothing for good.

#![cfg(target_os = "linux")]

#[path = "support/bus.rs"]
mod bus;

use std::time::{Duration, Instant};

use nekoterm_store::keychain::{self, Keychain};
use nekoterm_store::secrets::{BackendKind, SecretKey, SecretStore};
use nekoterm_store::settings::SecretBackendChoice;
use nekoterm_store::{Error, Store};

#[test]
fn no_owner_on_the_bus_is_an_instant_not_running_that_starts_nothing_and_decides_nothing() {
    let Some(fake) = bus::Fake::start("none", None) else {
        return;
    };
    assert!(
        fake.activatable_names()
            .iter()
            .all(|n| !n.contains("secrets")),
        "the test bus cannot start a keyring"
    );
    std::env::set_var("DBUS_SESSION_BUS_ADDRESS", &fake.address);

    let t = Instant::now();
    let r = Keychain::probe();
    assert!(matches!(r, Err(Error::KeychainNotRunning)), "{r:?}");
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    assert!(!keychain::not_answering(), "nothing was wedged");

    let kc = Keychain::new();
    let r = kc.get(&SecretKey::new("o", "password"));
    assert!(matches!(r, Err(Error::KeychainNotRunning)), "{r:?}");

    // Automatic: the vault for now, nothing persisted, and the keychain is found when it starts.
    let store = Store::open_in_memory().unwrap();
    store
        .update_settings(|s| s.secret_backend = SecretBackendChoice::Auto)
        .unwrap();
    let h = store.secret_store().unwrap();
    assert_eq!(h.kind(), BackendKind::Vault);
    assert_eq!(store.settings().unwrap().secret_backend_resolved, None);

    // An explicit choice of the keychain says it is not running.
    store
        .update_settings(|s| s.secret_backend = SecretBackendChoice::Keychain)
        .unwrap();
    let r = store.secret_store().map(|h| h.kind());
    assert!(matches!(r, Err(Error::KeychainNotRunning)), "{r:?}");

    // "Try again" may ask the bus to start it; nothing can be started here, and the answer is
    // still quick and clear.
    let t = Instant::now();
    let r = Keychain::retry_probe();
    assert!(
        matches!(r, Err(Error::KeychainUnavailable(_))),
        "nothing installed to start: {r:?}"
    );
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());

    // Nothing was started by any of the above: no owner of the name, nothing activatable.
    assert_eq!(
        fake.name_has_owner("org.freedesktop.secrets"),
        Some(false),
        "no keyring was started"
    );
    assert!(fake
        .activatable_names()
        .iter()
        .all(|n| !n.contains("secrets")));
}
