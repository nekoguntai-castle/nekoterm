//! Importing into a profile whose secrets live in the OS keychain, driven through the same
//! wrapped handle the application uses (`Store::secret_store`'s `Resolved`), with a fake external
//! store that takes time. The earlier import called the store inside the database transaction, and
//! the wrapped handle takes the store's connection mutex again in its own check: a deadlock that a
//! test with a bare mock store could not see.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use nekoterm_store::crypto::KdfParams;
use nekoterm_store::exchange::{ExportDoc, ExportOptions, ImportOptions, MergeStrategy};
use nekoterm_store::secrets::{store_lock_held, BackendKind, BackendState, SecretKey, SecretStore};
use nekoterm_store::settings::SecretBackendChoice;
use nekoterm_store::{Bookmark, Error, SecretString, Store};

const W: KdfParams = KdfParams::weak_for_tests();

/// A keychain stand-in: every call takes a while and **fails the test** if the calling thread
/// holds the store's connection (that is what blocks every other store user for as long as the
/// keychain takes, or deadlocks through the wrapped handle).
#[derive(Debug, Default)]
struct SlowKeychain {
    data: Mutex<BTreeMap<SecretKey, String>>,
    calls: AtomicUsize,
}

impl SlowKeychain {
    fn call(&self) {
        assert!(
            !store_lock_held(),
            "a keychain call ran while the store's connection was held"
        );
        self.calls.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(30));
    }
}

impl SecretStore for SlowKeychain {
    fn kind(&self) -> BackendKind {
        BackendKind::Keychain
    }
    fn state(&self) -> nekoterm_store::Result<BackendState> {
        Ok(BackendState::Ready)
    }
    fn set(&self, k: &SecretKey, v: &SecretString) -> nekoterm_store::Result<()> {
        self.call();
        self.data
            .lock()
            .unwrap()
            .insert(k.clone(), v.expose().to_string());
        Ok(())
    }
    fn get(&self, k: &SecretKey) -> nekoterm_store::Result<Option<SecretString>> {
        self.call();
        Ok(self
            .data
            .lock()
            .unwrap()
            .get(k)
            .map(|s| SecretString::new(s.as_str())))
    }
    fn delete(&self, k: &SecretKey) -> nekoterm_store::Result<bool> {
        self.call();
        Ok(self.data.lock().unwrap().remove(k).is_some())
    }
}

fn keychain_profile() -> (Store, Arc<SlowKeychain>, Arc<dyn SecretStore>) {
    let s = Store::open_in_memory().unwrap();
    s.update_settings(|c| {
        c.secret_backend = SecretBackendChoice::Keychain;
        c.secret_backend_resolved = Some(BackendKind::Keychain);
    })
    .unwrap();
    let raw = Arc::new(SlowKeychain::default());
    let handle = s.wrap_secret_store_for_tests(raw.clone());
    (s, raw, handle)
}

/// A document of two bookmarks whose passwords are in it, at host `host`.
fn doc(host: &str) -> ExportDoc {
    let src = Store::open_in_memory().unwrap();
    let v = src.vault().with_params(W);
    v.init("m").unwrap();
    for (id, title) in [("e1", "one"), ("e2", "two")] {
        let mut b = Bookmark::ssh(title, host, "u");
        b.id = id.into();
        src.create_bookmark(b).unwrap();
        src.save_secret(
            &v,
            &SecretKey::password(id),
            &format!("pw-{id}").into(),
            None,
        )
        .unwrap();
    }
    src.export(&ExportOptions {
        secrets: Some((&v, "pp")),
        kdf: W,
    })
    .unwrap()
}

/// Run `f` on a thread and fail instead of hanging if it deadlocks.
fn within<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(Duration::from_secs(30))
        .expect("the import hung (a keychain call inside the database transaction?)")
}

#[test]
fn an_import_into_a_keychain_profile_through_the_wrapped_handle_finishes_and_writes_the_secrets() {
    let (s, raw, handle) = keychain_profile();
    let d = doc("h.example");
    let (r, s, raw, handle) = within(move || {
        let r = s.import(
            &d,
            &ImportOptions {
                secrets: Some(&*handle),
                passphrase: Some("pp"),
                strategy: MergeStrategy::Overwrite,
                ..Default::default()
            },
        );
        (r, s, raw, handle)
    });
    let report = r.unwrap();
    assert_eq!(report.secrets_imported, 2);
    assert_eq!(s.count_bookmarks().unwrap(), 2);
    assert_eq!(
        handle
            .get(&SecretKey::password("e1"))
            .unwrap()
            .unwrap()
            .expose(),
        "pw-e1"
    );
    assert!(raw.calls.load(Ordering::SeqCst) >= 4);
}

#[test]
fn the_dry_run_preview_and_the_real_run_agree_when_old_entries_are_orphaned_and_nothing_is_written_by_the_preview(
) {
    let (s, raw, handle) = keychain_profile();
    // The profile already has the two bookmarks at the old host, with passwords in the keychain.
    let first = doc("old.example");
    let (s, raw, handle) = within(move || {
        s.import(
            &first,
            &ImportOptions {
                secrets: Some(&*handle),
                passphrase: Some("pp"),
                strategy: MergeStrategy::Overwrite,
                ..Default::default()
            },
        )
        .unwrap();
        (s, raw, handle)
    });
    let before = raw.data.lock().unwrap().clone();
    assert!(before.len() >= 2, "{before:?}");
    // A file that moves them to another host and brings no secrets: the saved ones are orphaned.
    let mut moved = doc("new.example");
    moved.secrets = None;
    let calls_before = raw.calls.load(Ordering::SeqCst);
    let (s, raw, handle, moved, preview) = within(move || {
        let preview = s
            .import(
                &moved,
                &ImportOptions {
                    secrets: Some(&*handle),
                    dry_run: true,
                    strategy: MergeStrategy::Overwrite,
                    ..Default::default()
                },
            )
            .unwrap();
        (s, raw, handle, moved, preview)
    });
    assert_eq!(preview.secrets_dropped.len(), 2, "{preview:?}");
    assert_eq!(
        *raw.data.lock().unwrap(),
        before,
        "the preview deleted nothing"
    );
    assert!(raw.calls.load(Ordering::SeqCst) > calls_before, "it looked");
    let (real, raw) = within(move || {
        let real = s
            .import(
                &moved,
                &ImportOptions {
                    secrets: Some(&*handle),
                    strategy: MergeStrategy::Overwrite,
                    expect: Some(&preview),
                    ..Default::default()
                },
            )
            .unwrap();
        (real, raw)
    });
    assert_eq!(real.secrets_dropped.len(), 2);
    let password_slot = SecretKey::password("x").slot;
    assert!(
        !raw.data
            .lock()
            .unwrap()
            .keys()
            .any(|k| k.slot == password_slot),
        "the orphaned entries were removed after the commit"
    );
}

#[test]
fn a_failed_import_puts_the_keychain_back_and_says_what_it_could_not() {
    // The second imported write fails: the first is undone, the database is untouched.
    #[derive(Debug)]
    struct Failing(SlowKeychain, AtomicUsize);
    impl SecretStore for Failing {
        fn kind(&self) -> BackendKind {
            BackendKind::Keychain
        }
        fn state(&self) -> nekoterm_store::Result<BackendState> {
            Ok(BackendState::Ready)
        }
        fn set(&self, k: &SecretKey, v: &SecretString) -> nekoterm_store::Result<()> {
            // The first write is the key that signs the bindings.
            if self.1.fetch_add(1, Ordering::SeqCst) == 2 {
                return Err(Error::Keychain("platform failure".into()));
            }
            self.0.set(k, v)
        }
        fn get(&self, k: &SecretKey) -> nekoterm_store::Result<Option<SecretString>> {
            self.0.get(k)
        }
        fn delete(&self, k: &SecretKey) -> nekoterm_store::Result<bool> {
            self.0.delete(k)
        }
    }
    let s = Store::open_in_memory().unwrap();
    s.update_settings(|c| {
        c.secret_backend = SecretBackendChoice::Keychain;
        c.secret_backend_resolved = Some(BackendKind::Keychain);
    })
    .unwrap();
    let raw = Arc::new(Failing(SlowKeychain::default(), AtomicUsize::new(0)));
    let handle = s.wrap_secret_store_for_tests(raw.clone());
    let d = doc("h.example");
    let r = within(move || {
        let r = s.import(
            &d,
            &ImportOptions {
                secrets: Some(&*handle),
                passphrase: Some("pp"),
                strategy: MergeStrategy::Overwrite,
                ..Default::default()
            },
        );
        (r, s.count_bookmarks().unwrap())
    });
    assert!(matches!(r.0, Err(Error::Keychain(_))), "{:?}", r.0);
    assert_eq!(r.1, 0, "the database rolled back");
    let left = raw.0.data.lock().unwrap().clone();
    let password_slot = SecretKey::password("x").slot;
    assert!(
        !left.keys().any(|k| k.slot == password_slot),
        "no imported password stays behind: {left:?}"
    );
}

#[test]
fn a_secret_store_call_made_while_the_connection_is_held_is_refused_not_deadlocked() {
    let (s, _raw, handle) = keychain_profile();
    let outcome = Arc::new(Mutex::new(None));
    let o2 = outcome.clone();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        s.with_raw_for_tests(|_c| {
            *o2.lock().unwrap() = Some(handle.get(&SecretKey::password("x")).is_err());
            Ok(())
        })
    }));
    if cfg!(debug_assertions) {
        assert!(
            result.is_err(),
            "a debug build panics when the rule is broken"
        );
    } else {
        assert!(result.is_ok());
        assert_eq!(*outcome.lock().unwrap(), Some(true), "an error, not a hang");
    }
}

/// Import the document once with Overwrite (so every bookmark exists), then again with
/// Duplicate. Duplicate gives each colliding bookmark a fresh random id, which the two phases
/// around the keychain calls must agree on: it used to fail with `ImportChanged` every time.
fn duplicate_import_into_a_keychain_profile(dry: bool) {
    let (s, raw, handle) = keychain_profile();
    let d = doc("h.example");
    let (s, raw, handle) = within(move || {
        s.import(
            &d,
            &ImportOptions {
                secrets: Some(&*handle),
                passphrase: Some("pp"),
                strategy: MergeStrategy::Overwrite,
                ..Default::default()
            },
        )
        .unwrap();
        (s, raw, handle)
    });
    let d2 = doc("h.example");
    let (r, s, raw) = within(move || {
        let r = s.import(
            &d2,
            &ImportOptions {
                secrets: Some(&*handle),
                passphrase: Some("pp"),
                strategy: MergeStrategy::Duplicate,
                dry_run: dry,
                ..Default::default()
            },
        );
        (r, s, raw)
    });
    let r = r.expect("a Duplicate import into a keychain profile must succeed");
    assert_eq!(r.secrets_imported, 2);
    let slot = SecretKey::password("x").slot;
    let bookmarks = s.count_bookmarks().unwrap();
    let keys = raw
        .data
        .lock()
        .unwrap()
        .keys()
        .filter(|k| k.slot == slot)
        .count();
    if dry {
        assert_eq!((bookmarks, keys), (2, 2), "a dry run changes nothing");
    } else {
        assert_eq!(
            (bookmarks, keys),
            (4, 4),
            "the copies have their own passwords"
        );
    }
}

#[test]
fn a_duplicate_import_into_a_keychain_profile_previews() {
    duplicate_import_into_a_keychain_profile(true);
}

#[test]
fn a_duplicate_import_into_a_keychain_profile_applies() {
    duplicate_import_into_a_keychain_profile(false);
}
