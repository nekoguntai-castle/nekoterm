//! The desktop's own unlock dialog dismissed by the user (the fake service's `dismiss` mode: the
//! keyring is alive, locked, and its prompt completes as "dismissed"). The keyring crate reports
//! that as "no storage access", which is not "there is no keychain": nothing may be persisted
//! (`Auto` used to fix the choice on the vault for good).

#![cfg(target_os = "linux")]

#[path = "support/bus.rs"]
mod bus;

use nekoterm_store::keychain::{self, Keychain};
use nekoterm_store::secrets::{SecretKey, SecretStore};
use nekoterm_store::settings::SecretBackendChoice;
use nekoterm_store::{Error, Store};

#[test]
fn a_dismissed_unlock_dialog_is_a_cancel_and_persists_nothing() {
    let Some(_fake) = bus::Fake::start("dismiss", None) else {
        return;
    };
    std::env::set_var("DBUS_SESSION_BUS_ADDRESS", &_fake.address);

    // The probe: liveness passes, the write meets the dismissed prompt.
    let r = Keychain::probe();
    assert!(matches!(r, Err(Error::KeychainCancelled)), "{r:?}");
    assert!(!keychain::not_answering());

    // An operation fails the same way.
    let kc = Keychain::with_service("nekoterm-dismiss-test");
    let key = SecretKey::new("owner", "password");
    let r = kc.set(&key, &"s".into());
    assert!(matches!(r, Err(Error::KeychainCancelled)), "{r:?}");
    // A read of an entry that does not exist needs no unlock. One that does exist is behind the
    // dismissed prompt: store it while the fake is unlocked, lock it again, then read it.
    assert!(matches!(kc.get(&key), Ok(None)));
    _fake.unlock_now();
    std::thread::sleep(std::time::Duration::from_millis(300));
    kc.set(&key, &"s".into()).unwrap();
    _fake.relock();
    std::thread::sleep(std::time::Duration::from_millis(300));
    let r = kc.get(&key);
    assert!(matches!(r, Err(Error::KeychainCancelled)), "{r:?}");

    // Automatic, nothing resolved: nothing is decided, nothing is written, and it can be asked
    // again.
    let store = Store::open_in_memory().unwrap();
    store
        .update_settings(|s| s.secret_backend = SecretBackendChoice::Auto)
        .unwrap();
    for _ in 0..2 {
        let r = store.secret_store().map(|h| h.kind());
        assert!(matches!(r, Err(Error::KeychainCancelled)), "{r:?}");
        assert_eq!(store.settings().unwrap().secret_backend_resolved, None);
    }
    assert!(!store.auto_choice_waiting_for_keychain());
}
