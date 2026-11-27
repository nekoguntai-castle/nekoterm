//! A locked keyring shows its own unlock dialog and the call blocks until the user is done: that
//! must neither trip the breaker nor be mistaken for a silent service. Uses the fake secret
//! service in `unlock-delay` mode on a private bus (see `tests/support/bus.rs` for when it is
//! skipped and when that is a failure).

#![cfg(target_os = "linux")]

#[path = "support/bus.rs"]
mod bus;

use std::time::{Duration, Instant};

use nekoterm_store::keychain::{self, Keychain};
use nekoterm_store::secrets::{BackendKind, SecretKey, SecretStore};
use nekoterm_store::settings::SecretBackendChoice;
use nekoterm_store::{Error, Store};

const DELAY: u64 = 4;

/// Run `f` and, from another thread, cancel the wait as soon as it has been visible.
fn with_cancel<T>(f: impl FnOnce() -> T) -> (T, bool) {
    let canceller = std::thread::spawn(|| {
        let t = Instant::now();
        while keychain::waiting_for().is_none() && t.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let shown = keychain::waiting_for().is_some();
        keychain::cancel_waiting();
        shown
    });
    let r = f();
    (r, canceller.join().unwrap())
}

#[test]
fn an_unlock_that_takes_seconds_succeeds_and_never_trips_the_breaker() {
    let Some(fake) = bus::Fake::start("unlock-delay", Some(&DELAY.to_string())) else {
        return;
    };
    std::env::set_var("DBUS_SESSION_BUS_ADDRESS", &fake.address);

    // 1. The probe: the service answers the liveness call at once, then the write waits for the
    //    unlock (longer than the 3 s probe deadline) and succeeds.
    let observer = std::thread::spawn(|| {
        let t = Instant::now();
        while keychain::waiting_for().is_none() && t.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(20));
        }
        keychain::waiting_for().is_some()
    });
    let t = Instant::now();
    let r = Keychain::probe();
    let took = t.elapsed();
    assert!(r.is_ok(), "{r:?}");
    assert!(
        took >= Duration::from_secs(DELAY - 1) && took < Duration::from_secs(DELAY + 10),
        "probe took {took:?}"
    );
    assert!(
        observer.join().unwrap(),
        "the wait was visible after a second"
    );
    assert!(!keychain::not_answering(), "the breaker stays closed");
    assert!(keychain::waiting_for().is_none());

    // 2. A normal round trip afterwards.
    let kc = Keychain::with_service("nekoterm-unlock-test");
    let key = SecretKey::new("owner", "password");
    kc.set(&key, &"s3cret".into()).unwrap();
    assert_eq!(kc.get(&key).unwrap().unwrap().expose(), "s3cret");

    // 3. The keyring locks again; the user cancels the wait: Cancelled, not "not answering".
    fake.relock();
    std::thread::sleep(Duration::from_millis(300));
    let key2 = SecretKey::new("owner", "other");
    let (r, shown) = with_cancel(|| kc.set(&key2, &"late-value".into()));
    assert!(matches!(r, Err(Error::KeychainCancelled)), "{r:?}");
    assert!(shown, "the cancel came from the visible wait");
    assert!(
        !keychain::not_answering(),
        "cancelling does not mark it broken"
    );

    // 4. The abandoned write finishes when the unlock does; it is taken back and reported, so
    //    the password the user was told failed is not there.
    let t = Instant::now();
    let mut notices = Vec::new();
    while notices.is_empty() && t.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(100));
        notices = keychain::take_late_notices();
    }
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].key, key2);
    assert!(!notices[0].unverified);
    assert!(kc.get(&key2).unwrap().is_none(), "removed again");
    assert_eq!(
        kc.get(&key).unwrap().unwrap().expose(),
        "s3cret",
        "others untouched"
    );

    // 5. Automatic choice, nothing resolved, keyring locked: a cancelled unlock decides nothing.
    fake.relock();
    std::thread::sleep(Duration::from_millis(300));
    let store = Store::open_in_memory().unwrap();
    store
        .update_settings(|s| s.secret_backend = SecretBackendChoice::Auto)
        .unwrap();
    let (r, _) = with_cancel(|| store.secret_store().map(|h| h.kind()));
    assert!(matches!(r, Err(Error::KeychainCancelled)), "{r:?}");
    assert_eq!(store.settings().unwrap().secret_backend_resolved, None);
    assert!(!keychain::not_answering());
    // Asked again at once, without waiting for the abandoned call: the dialog is still open, so
    // the answer is immediate (no new thread, no second wait to cancel) and decides nothing.
    assert_eq!(
        Keychain::stuck_calls(),
        1,
        "the abandoned call is outstanding"
    );
    let t = Instant::now();
    let r = store.secret_store().map(|h| h.kind());
    assert!(matches!(r, Err(Error::KeychainStillWaiting)), "{r:?}");
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    assert!(keychain::waiting_for().is_none(), "no wait is shown for it");
    assert_eq!(store.settings().unwrap().secret_backend_resolved, None);
    // Try again says the keychain is still waiting, and trips nothing.
    assert!(matches!(
        Keychain::retry_probe(),
        Err(Error::KeychainStillWaiting)
    ));
    assert!(!keychain::not_answering());
    // When the dialog is done, the user waits the next one out and the keychain is chosen.
    let t = Instant::now();
    while Keychain::stuck_calls() > 0 && t.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(100));
    }
    fake.relock();
    std::thread::sleep(Duration::from_millis(300));
    let h = store.secret_store().unwrap();
    assert_eq!(h.kind(), BackendKind::Keychain);
    assert_eq!(
        store.settings().unwrap().secret_backend_resolved,
        Some(BackendKind::Keychain)
    );
}
