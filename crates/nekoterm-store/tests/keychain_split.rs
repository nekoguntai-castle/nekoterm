//! Auto must never split a profile's passwords between the vault and the keychain: once a vault
//! exists (or is written to) it is the backend, whatever a later probe finds. Kept apart from
//! `keychain_activation.rs` because the `keyring` crate fixes its bus connection per process, and
//! these cases must not share one with the tests that really use the fake keyring. For the same
//! reason each case here runs in a process of its own on its own bus (`bus::in_own_process`).

#![cfg(target_os = "linux")]

#[path = "support/bus.rs"]
mod bus;

use std::sync::Mutex;
use std::time::Duration;

use nekoterm_store::crypto::KdfParams;
use nekoterm_store::keychain;
use nekoterm_store::secrets::{BackendKind, SecretKey};
use nekoterm_store::settings::SecretBackendChoice;
use nekoterm_store::Store;

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn auto_store() -> Store {
    let store = Store::open_in_memory().unwrap();
    store
        .update_settings(|s| s.secret_backend = SecretBackendChoice::Auto)
        .unwrap();
    store
}

fn temp_db(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("nekoterm-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("db.sqlite")
}

/// Regression: a slow-to-start keyring, passwords saved in the vault meanwhile, and a later probe
/// that finds the keyring must not move the profile to the keychain (the passwords would vanish).
#[test]
fn a_keyring_that_wakes_up_later_does_not_take_over_from_a_vault_with_passwords_next_start() {
    let _g = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    if !bus::in_own_process(
        "a_keyring_that_wakes_up_later_does_not_take_over_from_a_vault_with_passwords_next_start",
        || bus::Fake::start_activatable(3.0),
    ) {
        return;
    }
    keychain::set_activation_timeout_for_tests(Duration::from_secs(1));
    let db = temp_db("split-next");
    {
        let store = Store::open(&db).unwrap();
        store
            .update_settings(|s| s.secret_backend = SecretBackendChoice::Auto)
            .unwrap();
        let h = store.secret_store().unwrap();
        assert_eq!(h.kind(), BackendKind::Vault);
        store
            .vault()
            .with_params(KdfParams::weak_for_tests())
            .init("master")
            .unwrap();
        h.set(&SecretKey::new("o", "password"), &"s3cret".into())
            .unwrap();
    }
    // The activation the probe asked for completes in the background.
    std::thread::sleep(Duration::from_secs(5));
    let store = Store::open(&db).unwrap();
    let h = store.secret_store().unwrap();
    assert_eq!(
        h.kind(),
        BackendKind::Vault,
        "the vault holds the passwords"
    );
    store.vault().unlock("master").unwrap();
    assert!(h.get(&SecretKey::new("o", "password")).unwrap().is_some());
    assert_eq!(
        store.settings().unwrap().secret_backend_resolved,
        Some(BackendKind::Vault)
    );
}

/// The same inside one run: a handle obtained after the keyring woke up.
#[test]
fn a_keyring_that_wakes_up_later_does_not_take_over_from_a_vault_with_passwords_same_run() {
    let _g = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    if !bus::in_own_process(
        "a_keyring_that_wakes_up_later_does_not_take_over_from_a_vault_with_passwords_same_run",
        || bus::Fake::start_activatable(3.0),
    ) {
        return;
    }
    keychain::set_activation_timeout_for_tests(Duration::from_secs(1));
    let store = auto_store();
    let h = store.secret_store().unwrap();
    assert_eq!(h.kind(), BackendKind::Vault);
    store
        .vault()
        .with_params(KdfParams::weak_for_tests())
        .init("master")
        .unwrap();
    h.set(&SecretKey::new("o", "password"), &"s3cret".into())
        .unwrap();
    std::thread::sleep(Duration::from_secs(5));
    let h2 = store.secret_store().unwrap();
    assert_eq!(h2.kind(), BackendKind::Vault);
    assert!(h2.get(&SecretKey::new("o", "password")).unwrap().is_some());
}

/// A vault that already exists while `Auto` is unresolved (made under the vault choice, or by an
/// older version): resolved to the vault before any probe, even with a live keyring.
#[test]
fn an_existing_vault_is_chosen_before_any_probe() {
    let _g = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    if !bus::in_own_process("an_existing_vault_is_chosen_before_any_probe", || {
        bus::Fake::start_activatable(0.2)
    }) {
        return;
    }
    keychain::set_activation_timeout_for_tests(Duration::from_secs(8));
    let store = Store::open_in_memory().unwrap();
    store
        .update_settings(|s| s.secret_backend = SecretBackendChoice::Vault)
        .unwrap();
    store
        .vault()
        .with_params(KdfParams::weak_for_tests())
        .init("master")
        .unwrap();
    store
        .update_settings(|s| {
            s.secret_backend = SecretBackendChoice::Auto;
            s.secret_backend_resolved = None;
        })
        .unwrap();
    let h = store.secret_store().unwrap();
    assert_eq!(h.kind(), BackendKind::Vault);
    assert_eq!(
        store.settings().unwrap().secret_backend_resolved,
        Some(BackendKind::Vault)
    );
}
