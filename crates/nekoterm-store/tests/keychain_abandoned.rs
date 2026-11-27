//! After a Cancel the keyring's unlock dialog is still open and the abandoned call still holds the
//! keyring crate's call lock. Nothing else may queue behind it: every new call returns
//! `KeychainStillWaiting` at once (no thread, no wait shown), "Try again" says the keychain is still
//! waiting and trips nothing, and when the dialog finishes calls work again. Uses the fake
//! service in `unlock-delay` mode on a private bus.

#![cfg(target_os = "linux")]

#[path = "support/bus.rs"]
mod bus;

use std::time::{Duration, Instant};

use nekoterm_store::keychain::{self, Keychain};
use nekoterm_store::secrets::{SecretKey, SecretStore};
use nekoterm_store::Error;

fn keychain_threads() -> usize {
    let Ok(rd) = std::fs::read_dir("/proc/self/task") else {
        return 0;
    };
    rd.filter_map(|e| std::fs::read_to_string(e.ok()?.path().join("comm")).ok())
        .filter(|c| c.starts_with("nekoterm-keycha"))
        .count()
}

#[test]
fn after_a_cancel_nothing_queues_behind_the_open_dialog_and_try_again_trips_nothing() {
    let Some(fake) = bus::Fake::start("unlock-delay", Some("6")) else {
        return;
    };
    std::env::set_var("DBUS_SESSION_BUS_ADDRESS", &fake.address);
    let kc = Keychain::with_service("nekoterm-abandoned-test");
    let key = SecretKey::new("owner", "password");

    // The first call waits for the (locked) keyring's dialog; the user cancels it.
    let canceller = std::thread::spawn(|| {
        let t = Instant::now();
        while keychain::waiting_for().is_none() && t.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(20));
        }
        keychain::cancel_waiting();
    });
    // (A write: a read of an entry that does not exist never needs the unlock.)
    let r = kc.set(&key, &"first".into());
    canceller.join().unwrap();
    assert!(matches!(r, Err(Error::KeychainCancelled)), "{r:?}");
    assert!(keychain::still_waiting_for_dialog());
    let before = keychain_threads();
    assert_eq!(before, 1, "exactly the abandoned call is outstanding");

    // Every later call, whatever it is, returns at once with no thread and no bar.
    for _ in 0..3 {
        let t = Instant::now();
        assert!(matches!(kc.get(&key), Err(Error::KeychainStillWaiting)));
        assert!(matches!(
            kc.set(&key, &"x".into()),
            Err(Error::KeychainStillWaiting)
        ));
        assert!(matches!(kc.delete(&key), Err(Error::KeychainStillWaiting)));
        assert!(
            t.elapsed() < Duration::from_millis(500),
            "{:?}",
            t.elapsed()
        );
        assert!(
            keychain::waiting_for().is_none(),
            "no bar for refused calls"
        );
    }
    assert_eq!(keychain_threads(), before, "no thread was started");

    // Try again: still waiting for the dialog, and nothing is marked broken.
    let r = Keychain::retry_probe();
    assert!(matches!(r, Err(Error::KeychainStillWaiting)), "{r:?}");
    assert!(!keychain::not_answering());

    // When the dialog finishes (the fake unlocks after 6 s) calls work again.
    let t = Instant::now();
    while keychain::still_waiting_for_dialog() && t.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(!keychain::still_waiting_for_dialog());
    // The abandoned write landed when the dialog finished and was taken back, with a notice.
    let t = Instant::now();
    let mut notices = Vec::new();
    while notices.is_empty() && t.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(50));
        notices = keychain::take_late_notices();
    }
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(kc.get(&key).unwrap().is_none());
    kc.set(&key, &"after".into()).unwrap();
    assert_eq!(kc.get(&key).unwrap().unwrap().expose(), "after");
    assert!(Keychain::retry_probe().is_ok());
}
