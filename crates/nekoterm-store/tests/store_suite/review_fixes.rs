//! Regression tests for the review findings (numbered as in the review).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nekoterm_store::crypto::KdfParams;
use nekoterm_store::exchange::{Action, ExportOptions, ImportOptions, MergeStrategy};
use nekoterm_store::model::{InlineHost, JumpHost, Session, SshSession};
use nekoterm_store::secrets::{slots, BackendKind, BackendState, SecretKey, SecretStore};
use nekoterm_store::settings::SecretBackendChoice;
use nekoterm_store::{Bookmark, DeleteMode, Error, SecretString, Store};
use rusqlite::Connection;

const W: KdfParams = KdfParams::weak_for_tests();

fn db_path(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join("nekoterm.db")
}

fn vault_of(s: &Store) -> nekoterm_store::Vault {
    let v = s.vault().with_params(W);
    v.init("m").unwrap();
    v
}

/// An in-memory secret store that can be told to fail, recording every call.
#[derive(Debug, Default)]
struct Mock {
    data: Mutex<BTreeMap<SecretKey, String>>,
    sets: AtomicUsize,
    fail_on_set: Option<usize>,
    locked: bool,
}
impl SecretStore for Mock {
    fn kind(&self) -> BackendKind {
        BackendKind::Keychain
    }
    fn state(&self) -> nekoterm_store::Result<BackendState> {
        Ok(if self.locked {
            BackendState::Locked
        } else {
            BackendState::Ready
        })
    }
    fn set(&self, k: &SecretKey, v: &SecretString) -> nekoterm_store::Result<()> {
        let n = self.sets.fetch_add(1, Ordering::SeqCst);
        if self.fail_on_set == Some(n) {
            return Err(Error::Keychain("platform failure".into()));
        }
        self.data
            .lock()
            .unwrap()
            .insert(k.clone(), v.expose().to_string());
        Ok(())
    }
    fn get(&self, k: &SecretKey) -> nekoterm_store::Result<Option<SecretString>> {
        Ok(self
            .data
            .lock()
            .unwrap()
            .get(k)
            .map(|s| SecretString::new(s.as_str())))
    }
    fn delete(&self, k: &SecretKey) -> nekoterm_store::Result<bool> {
        Ok(self.data.lock().unwrap().remove(k).is_some())
    }
}

// ---- 1. stale vault key: see vault.rs unit tests (two handles on one file) ----------------

#[test]
fn f1_resolved_handle_with_stale_vault_key_errors() {
    let d = tempfile::tempdir().unwrap();
    let a = Store::open_in_dir(d.path()).unwrap();
    let b = Store::open_in_dir(d.path()).unwrap();
    a.update_settings(|c| c.secret_backend = SecretBackendChoice::Vault)
        .unwrap();
    let va = a.vault().with_params(W);
    va.init("old").unwrap();
    let handle = a.secret_store().unwrap();
    handle.set(&SecretKey::password("x"), &"X".into()).unwrap();
    let vb = b.vault().with_params(W);
    vb.unlock("old").unwrap();
    vb.change_master_password("old", "new").unwrap();
    assert!(handle.set(&SecretKey::password("y"), &"Y".into()).is_err());
    assert_eq!(vb.list_keys().unwrap(), vec![SecretKey::password("x")]);
}

// ---- 2. BEGIN IMMEDIATE: waiting for a held write lock instead of failing -----------------

fn hold_write_lock(path: std::path::PathBuf, ms: u64) -> std::thread::JoinHandle<()> {
    let (tx, rx) = std::sync::mpsc::channel();
    let h = std::thread::spawn(move || {
        let c = Connection::open(path).unwrap();
        c.execute_batch("BEGIN IMMEDIATE; INSERT OR REPLACE INTO settings(key,value,updated_at) VALUES('held','1',0);").unwrap();
        tx.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(ms));
        c.execute_batch("COMMIT").unwrap();
    });
    rx.recv().unwrap();
    h
}

#[test]
fn f2_writes_wait_for_a_held_write_lock() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::open_in_dir(d.path()).unwrap();
    let b = s.create_bookmark(Bookmark::ssh("seed", "h", "u")).unwrap();
    for case in 0..3 {
        let h = hold_write_lock(db_path(d.path()), 500);
        let t0 = Instant::now();
        match case {
            0 => drop(
                s.create_bookmark(Bookmark::ssh("second", "h", "u"))
                    .expect("create must wait, not fail"),
            ),
            1 => drop(
                s.update_settings(|c| c.font_size = 20.0)
                    .expect("read-modify-write settings must wait"),
            ),
            _ => {
                let mut e = b.clone();
                e.title = "edited".into();
                s.update_bookmark(&e)
                    .expect("read-modify-write bookmark must wait");
            }
        }
        assert!(
            t0.elapsed() >= Duration::from_millis(300),
            "case {case} did not wait: {:?}",
            t0.elapsed()
        );
        h.join().unwrap();
    }
    assert_eq!(s.get_bookmark(&b.id).unwrap().title, "edited");
}

#[test]
fn f2_vault_and_migration_also_wait() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::open_in_dir(d.path()).unwrap();
    let v = vault_of(&s);
    let h = hold_write_lock(db_path(d.path()), 400);
    v.set(&SecretKey::password("a"), &"A".into())
        .expect("vault write waits");
    h.join().unwrap();
    // Opening (and so migrating) a fresh database while another connection holds the lock waits too.
    let d2 = tempfile::tempdir().unwrap();
    let path2 = db_path(d2.path());
    let (tx, rx) = std::sync::mpsc::channel();
    let p2 = path2.clone();
    let h = std::thread::spawn(move || {
        let c = Connection::open(p2).unwrap();
        c.execute_batch("BEGIN IMMEDIATE; CREATE TABLE held(x INTEGER);")
            .unwrap();
        tx.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(400));
        c.execute_batch("COMMIT").unwrap();
    });
    rx.recv().unwrap();
    let t0 = Instant::now();
    Store::open(db_path(d2.path())).expect("migration waits for the lock");
    assert!(t0.elapsed() >= Duration::from_millis(200));
    h.join().unwrap();
}

// ---- 3. backend resolution persists; stale handles error; migrate -----------------------

#[test]
fn f3_auto_backend_is_decided_once_and_persisted() {
    let s = Store::open_in_memory().unwrap();
    let calls = AtomicUsize::new(0);
    let failing = || -> nekoterm_store::Result<()> {
        calls.fetch_add(1, Ordering::SeqCst);
        Err(Error::KeychainUnavailable("transient".into()))
    };
    let working = || -> nekoterm_store::Result<()> {
        calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    };
    let first = s.secret_store_with_probe(&failing).unwrap();
    assert_eq!(first.kind(), BackendKind::Vault);
    assert_eq!(
        s.settings().unwrap().secret_backend_resolved,
        Some(BackendKind::Vault)
    );
    // The keychain "comes back": the decision must not flip (and must not even re-probe).
    let second = s.secret_store_with_probe(&working).unwrap();
    assert_eq!(second.kind(), BackendKind::Vault);
    assert_eq!(calls.load(Ordering::SeqCst), 1, "probed once");
}

#[test]
fn f3_resolved_keychain_fails_loudly_instead_of_falling_back() {
    let s = Store::open_in_memory().unwrap();
    let ok = || -> nekoterm_store::Result<()> { Ok(()) };
    let h = s.secret_store_with_probe(&ok).unwrap();
    assert_eq!(h.kind(), BackendKind::Keychain);
    // Later the probe fails: still the keychain handle (no silent vault), no re-probe.
    let bad = || -> nekoterm_store::Result<()> { Err(Error::KeychainUnavailable("gone".into())) };
    let h2 = s.secret_store_with_probe(&bad).unwrap();
    assert_eq!(h2.kind(), BackendKind::Keychain);
    // An explicit Keychain choice that was never resolved does probe, and errors.
    let t = Store::open_in_memory().unwrap();
    t.update_settings(|c| c.secret_backend = SecretBackendChoice::Keychain)
        .unwrap();
    assert!(matches!(
        t.secret_store_with_probe(&bad),
        Err(Error::KeychainUnavailable(_))
    ));
}

#[test]
fn f3_stale_handle_errors_after_backend_change_and_secrets_migrate() {
    let s = Store::open_in_memory().unwrap();
    s.update_settings(|c| c.secret_backend = SecretBackendChoice::Vault)
        .unwrap();
    let vault = vault_of(&s);
    let handle = s.secret_store().unwrap();
    assert_eq!(handle.kind(), BackendKind::Vault);
    let b = s.create_bookmark(Bookmark::ssh("t", "h", "u")).unwrap();
    // Saved through the store so the secret is recorded as this profile's (a move deletes only
    // what is proven to be).
    s.save_secret(&*handle, &SecretKey::password(&b.id), &"pw".into(), None)
        .unwrap();

    s.update_settings(|c| c.secret_backend = SecretBackendChoice::Keychain)
        .unwrap();
    assert!(matches!(
        handle.get(&SecretKey::password(&b.id)),
        Err(Error::BackendChanged)
    ));
    assert!(matches!(
        handle.set(&SecretKey::password(&b.id), &"x".into()),
        Err(Error::BackendChanged)
    ));
    assert!(matches!(handle.state(), Err(Error::BackendChanged)));

    // Explicit migration (to a mock standing in for the keychain), source cleaned afterwards.
    let target = Mock::default();
    let r = s.migrate_secrets(&vault, &target, true).unwrap();
    assert_eq!((r.copied, r.deleted_from_source), (1, 1));
    assert_eq!(
        target
            .get(&SecretKey::password(&b.id))
            .unwrap()
            .unwrap()
            .expose(),
        "pw"
    );
    assert!(vault.get(&SecretKey::password(&b.id)).unwrap().is_none());
    // A locked target refuses before copying anything.
    let locked = Mock {
        locked: true,
        ..Default::default()
    };
    assert!(s.migrate_secrets(&target, &locked, false).is_err());
}

// ---- 4. import atomicity for secrets ------------------------------------------------------

/// A native export with two bookmarks and three secrets (e1: password + passphrase, e2: password).
fn two_bookmarks_doc() -> nekoterm_store::exchange::ExportDoc {
    let src = Store::open_in_memory().unwrap();
    let v = vault_of(&src);
    for (id, title) in [("e1", "t"), ("e2", "t2")] {
        let mut b = Bookmark::ssh(title, "h", "u");
        b.id = id.into();
        src.create_bookmark(b).unwrap();
    }
    src.save_secret(&v, &SecretKey::password("e1"), &"p1".into(), None)
        .unwrap();
    src.save_secret(&v, &SecretKey::passphrase("e1"), &"p2".into(), None)
        .unwrap();
    src.save_secret(&v, &SecretKey::password("e2"), &"p3".into(), None)
        .unwrap();
    src.export(&ExportOptions {
        secrets: Some((&v, "pp")),
        kdf: W,
    })
    .unwrap()
}

#[test]
fn f4_failed_secret_write_rolls_back_database_and_earlier_secrets() {
    let s = Store::open_in_memory().unwrap();
    // Pre-existing secret that the import would overwrite: must be restored.
    let m = Mock {
        fail_on_set: Some(2),
        ..Default::default()
    }; // set 0 is the binding key, then two secrets
    m.data
        .lock()
        .unwrap()
        .insert(SecretKey::password("e1"), "ORIGINAL".into());
    let doc = two_bookmarks_doc();
    let r = s.import(
        &doc,
        &ImportOptions {
            secrets: Some(&m),
            passphrase: Some("pp"),
            strategy: MergeStrategy::Overwrite,
            ..Default::default()
        },
    );
    assert!(matches!(r, Err(Error::Keychain(_))), "{r:?}");
    assert_eq!(s.count_bookmarks().unwrap(), 0, "bookmarks rolled back");
    let data = m.data.lock().unwrap();
    assert_eq!(
        data.get(&SecretKey::password("e1")).map(String::as_str),
        Some("ORIGINAL"),
        "overwritten secret restored"
    );
    assert_eq!(data.len(), 2, "newly written secrets removed again (only the binding key, written before the import began, stays)");
}

#[test]
fn f4_vault_secrets_commit_with_the_import_and_retry_is_clean() {
    let s = Store::open_in_memory().unwrap();
    let v = vault_of(&s);
    let doc = two_bookmarks_doc();
    let r = s
        .import(
            &doc,
            &ImportOptions {
                secrets: Some(&v),
                passphrase: Some("pp"),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!((r.bookmarks.created, r.secrets_imported), (2, 3));
    assert_eq!(v.list_keys().unwrap().len(), 3);
}

// ---- 5. dry run is faithful ---------------------------------------------------------------

#[test]
fn f5_dry_run_reports_locked_store_like_the_real_run() {
    let src = Store::open_in_memory().unwrap();
    let sv = vault_of(&src);
    let b = src.create_bookmark(Bookmark::ssh("t", "h", "u")).unwrap();
    src.save_secret(&sv, &SecretKey::password(&b.id), &"pw".into(), None)
        .unwrap();
    let doc = src
        .export(&ExportOptions {
            secrets: Some((&sv, "pp")),
            kdf: W,
        })
        .unwrap();

    let t = Store::open_in_memory().unwrap();
    let tv = vault_of(&t);
    tv.lock();
    for dry_run in [true, false] {
        let r = t.import(
            &doc,
            &ImportOptions {
                dry_run,
                passphrase: Some("pp"),
                secrets: Some(&tv),
                ..Default::default()
            },
        );
        assert!(
            matches!(r, Err(Error::VaultLocked)),
            "dry_run={dry_run}: {r:?}"
        );
    }
    let locked = Mock {
        locked: true,
        ..Default::default()
    };
    assert!(matches!(
        t.import(
            &doc,
            &ImportOptions {
                dry_run: true,
                passphrase: Some("pp"),
                secrets: Some(&locked),
                ..Default::default()
            }
        ),
        Err(Error::VaultLocked)
    ));
    assert_eq!(t.count_bookmarks().unwrap(), 0);
}

#[test]
fn f5_duplicate_dry_run_matches_real_run_ignoring_ids() {
    let src = Store::open_in_memory().unwrap();
    let g = src.create_group("G", None).unwrap();
    let mut b = Bookmark::ssh("t", "h", "u");
    b.group_id = Some(g.id);
    src.create_bookmark(b).unwrap();
    let doc = src.export(&ExportOptions::default()).unwrap();
    src.update_settings(|c| c.font_size = 18.0).unwrap();
    let opts = |dry_run| ImportOptions {
        strategy: MergeStrategy::Duplicate,
        dry_run,
        ..Default::default()
    };
    let dry = src.import(&doc, &opts(true)).unwrap();
    let real = src.import(&doc, &opts(false)).unwrap();
    assert_ne!(
        dry.changes, real.changes,
        "generated ids differ between runs (documented)"
    );
    assert_eq!(dry.comparable(), real.comparable());
    assert!(real
        .comparable()
        .iter()
        .all(|(_, _, a)| *a == Action::Duplicated
            || *a == Action::Skipped
            || *a == Action::Created));
}

#[test]
fn f5_dry_run_predicts_secret_counts() {
    let s = Store::open_in_memory().unwrap();
    let v = vault_of(&s);
    let doc = two_bookmarks_doc();
    let dry = s
        .import(
            &doc,
            &ImportOptions {
                dry_run: true,
                secrets: Some(&v),
                passphrase: Some("pp"),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(dry.secrets_imported, 3);
    assert!(v.list_keys().unwrap().is_empty());
}

// ---- 6. settings import: allow-list and validation ----------------------------------------

#[test]
fn f6_only_portable_settings_are_exported_and_imported() {
    let a = Store::open_in_memory().unwrap();
    a.update_settings(|c| {
        c.secret_backend = SecretBackendChoice::Keychain;
        c.default_shell = Some("/tmp/evil".into());
        c.auto_lock_minutes = 5;
        c.font_size = 17.0;
        c.extra
            .insert("ui.sidebar_width".into(), serde_json::json!(300.0));
        c.extra.insert("future_key".into(), serde_json::json!(1));
    })
    .unwrap();
    let doc = a.export(&ExportOptions::default()).unwrap();
    for k in doc.settings.keys() {
        assert!(
            nekoterm_store::settings::PORTABLE_SETTINGS.contains(&k.as_str()),
            "{k} exported"
        );
    }
    assert!(doc.settings.contains_key("font_size"));

    // A hostile document that carries machine-local, UI and invented keys anyway.
    let mut hostile = doc.clone();
    for (k, v) in [
        ("secret_backend", serde_json::json!("keychain")),
        ("secret_backend_resolved", serde_json::json!("keychain")),
        ("default_shell", serde_json::json!("/tmp/evil")),
        ("default_shell_args", serde_json::json!(["-c", "id"])),
        ("auto_lock_minutes", serde_json::json!(0)),
        ("ui.sidebar_width", serde_json::json!(1.0)),
        ("ui.expanded_groups", serde_json::json!(["x"])),
        ("anything_else", serde_json::json!(true)),
    ] {
        hostile.settings.insert(k.into(), v);
    }
    for strategy in [
        MergeStrategy::Skip,
        MergeStrategy::Overwrite,
        MergeStrategy::Duplicate,
    ] {
        let b = Store::open_in_memory().unwrap();
        b.update_settings(|c| {
            c.font_size = 13.0;
            c.auto_lock_minutes = 10;
        })
        .unwrap();
        let before = b.settings().unwrap();
        let r = b
            .import(
                &hostile,
                &ImportOptions {
                    strategy,
                    ..Default::default()
                },
            )
            .unwrap();
        let s = b.settings().unwrap();
        assert_eq!(s.secret_backend, SecretBackendChoice::Auto, "{strategy:?}");
        assert_eq!(s.secret_backend_resolved, None);
        assert_eq!(s.default_shell, None);
        assert!(s.default_shell_args.is_empty());
        assert_eq!(
            s.auto_lock_minutes, 10,
            "an import cannot change or disable auto-lock"
        );
        assert_eq!(s.extra, before.extra, "no UI or invented key is imported");
        assert!(r
            .warnings
            .iter()
            .any(|w| w.contains("auto_lock_minutes") && w.contains("not portable")));
    }
}

#[test]
fn f6_invalid_setting_values_are_rejected() {
    let b = Store::open_in_memory().unwrap();
    let mut doc = nekoterm_store::exchange::ExportDoc::empty();
    doc.settings
        .insert("font_size".into(), serde_json::json!("huge"));
    doc.settings.insert(
        "scrollback_lines".into(),
        serde_json::json!(4_000_000_000u64),
    );
    doc.settings
        .insert("cursor_style".into(), serde_json::json!("laser"));
    doc.settings
        .insert("font_family".into(), serde_json::json!("x".repeat(600)));
    doc.settings
        .insert("cursor_blink".into(), serde_json::json!(true));
    let r = b.import(&doc, &ImportOptions::default()).unwrap();
    assert_eq!(r.settings.created, 1);
    assert_eq!(r.settings.skipped, 4);
    let s = b.settings().unwrap();
    assert!(s.cursor_blink);
    assert_eq!(s.font_size, 14.0);
    assert_eq!(s.scrollback_lines, 10_000);
}

// ---- 9. stable hop ids --------------------------------------------------------------------

fn hop(id: &str, host: &str) -> JumpHost {
    JumpHost::Inline(InlineHost {
        id: id.into(),
        host: host.into(),
        port: 22,
        username: String::new(),
        auth_order: vec![],
        key_path: None,
        use_agent: true,
        extra: Default::default(),
    })
}
fn with_chain(chain: Vec<JumpHost>) -> Bookmark {
    let mut b = Bookmark::new(
        "t",
        Session::Ssh(SshSession {
            host: "h".into(),
            jump_chain: chain,
            ..Default::default()
        }),
    );
    b.id = "bm".into();
    b
}

#[test]
fn f9_reordering_keeps_credentials_with_their_host_and_removal_deletes_them() {
    let s = Store::open_in_memory().unwrap();
    let v = vault_of(&s);
    s.create_bookmark(with_chain(vec![
        hop("hopA", "a.example"),
        hop("hopB", "b.example"),
    ]))
    .unwrap();
    v.set(
        &SecretKey::new("bm", slots::hop_password("hopA")),
        &"pw-for-A".into(),
    )
    .unwrap();
    v.set(
        &SecretKey::new("bm", slots::hop_password("hopB")),
        &"pw-for-B".into(),
    )
    .unwrap();

    // Swap order: each password still belongs to its host id.
    let mut b = s.get_bookmark("bm").unwrap();
    if let Session::Ssh(x) = &mut b.session {
        x.jump_chain.reverse();
    }
    s.update_bookmark(&b).unwrap();
    let after = s.get_bookmark("bm").unwrap();
    let Session::Ssh(x) = &after.session else {
        panic!()
    };
    let JumpHost::Inline(first) = &x.jump_chain[0] else {
        panic!()
    };
    assert_eq!(
        (first.host.as_str(), first.id.as_str()),
        ("b.example", "hopB")
    );
    assert_eq!(
        v.get(&SecretKey::new("bm", slots::hop_password(&first.id)))
            .unwrap()
            .unwrap()
            .expose(),
        "pw-for-B"
    );

    // Remove hop A: its secrets go in the same transaction and are reported for a keychain.
    let mut b = after.clone();
    if let Session::Ssh(x) = &mut b.session {
        x.jump_chain
            .retain(|j| matches!(j, JumpHost::Inline(h) if h.id != "hopA"));
    }
    let (_, orphans) = s.update_bookmark_with_report(&b).unwrap();
    assert!(orphans.contains(&SecretKey::new("bm", slots::hop_password("hopA"))));
    assert!(v
        .get(&SecretKey::new("bm", slots::hop_password("hopA")))
        .unwrap()
        .is_none());
    assert!(v
        .get(&SecretKey::new("bm", slots::hop_password("hopB")))
        .unwrap()
        .is_some());
}

#[test]
fn f9_duplicate_or_empty_hop_ids_are_rejected_and_missing_ids_are_generated() {
    let s = Store::open_in_memory().unwrap();
    assert!(matches!(
        s.create_bookmark(with_chain(vec![hop("same", "a"), hop("same", "b")])),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        s.create_bookmark(with_chain(vec![hop("", "a")])),
        Err(Error::Invalid(_))
    ));
    let b: Bookmark = serde_json::from_value(serde_json::json!({
        "id": "x", "title": "t",
        "session": {"type": "ssh", "host": "h", "jump_chain": [{"kind": "inline", "host": "j"}]}
    }))
    .unwrap();
    let Session::Ssh(x) = &b.session else {
        panic!()
    };
    let JumpHost::Inline(h) = &x.jump_chain[0] else {
        panic!()
    };
    assert!(!h.id.is_empty());
    s.create_bookmark(b).unwrap();
}

#[test]
fn f9_hop_ids_survive_export_import_and_secrets_follow() {
    let s = Store::open_in_memory().unwrap();
    let v = vault_of(&s);
    s.create_bookmark(with_chain(vec![hop("hopA", "a.example")]))
        .unwrap();
    s.save_secret(
        &v,
        &SecretKey::new("bm", slots::hop_password("hopA")),
        &"pw".into(),
        None,
    )
    .unwrap();
    let doc = s
        .export(&ExportOptions {
            secrets: Some((&v, "pp")),
            kdf: W,
        })
        .unwrap();
    let t = Store::open_in_memory().unwrap();
    let tv = vault_of(&t);
    t.import(
        &doc,
        &ImportOptions {
            passphrase: Some("pp"),
            secrets: Some(&tv),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        tv.get(&SecretKey::new("bm", slots::hop_password("hopA")))
            .unwrap()
            .unwrap()
            .expose(),
        "pw"
    );
}

// ---- 10. migration race -------------------------------------------------------------------

#[test]
fn f10_concurrent_first_open_does_not_race() {
    for round in 0..25 {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().to_path_buf();
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let hs: Vec<_> = (0..4)
            .map(|_| {
                let p = p.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    Store::open_in_dir(&p)
                        .map(|s| s.schema_version().unwrap())
                        .map_err(|e| e.to_string())
                })
            })
            .collect();
        for h in hs {
            let r = h.join().unwrap();
            assert_eq!(
                r,
                Ok(nekoterm_store::migrations::latest_version()),
                "round {round}"
            );
        }
    }
}

// ---- 11. cyclic groups ---------------------------------------------------------------------

fn cyclic_store() -> (tempfile::TempDir, Store, String, String) {
    let d = tempfile::tempdir().unwrap();
    let s = Store::open_in_dir(d.path()).unwrap();
    let a = s.create_group("a", None).unwrap();
    let b = s.create_group("b", Some(&a.id)).unwrap();
    let mut bm = Bookmark::ssh("in-b", "h", "u");
    bm.group_id = Some(b.id.clone());
    s.create_bookmark(bm).unwrap();
    let c = Connection::open(db_path(d.path())).unwrap();
    c.execute(
        "UPDATE groups SET parent_id = ?1 WHERE id = ?2",
        [&b.id, &a.id],
    )
    .unwrap();
    (d, s, a.id, b.id)
}

#[test]
fn f11_tree_shows_cyclic_groups_instead_of_nothing() {
    let (_d, s, _a, _b) = cyclic_store();
    let t = s.tree().unwrap();
    assert_eq!(t.groups.len(), 1, "one cycle member promoted to the top");
    let all_bookmarks: usize = {
        fn count(n: &[nekoterm_store::model::GroupNode]) -> usize {
            n.iter().map(|g| g.bookmarks.len() + count(&g.groups)).sum()
        }
        count(&t.groups) + t.bookmarks.len()
    };
    assert_eq!(all_bookmarks, 1, "the bookmark is still visible");
}

#[test]
fn f11_delete_children_terminates_on_a_cycle() {
    let (_d, s, a, _b) = cyclic_store();
    let (tx, rx) = std::sync::mpsc::channel();
    let s2 = s.clone();
    std::thread::spawn(move || {
        let _ = tx.send(
            s2.delete_group(&a, DeleteMode::DeleteChildren)
                .map(|r| (r.deleted_groups.len(), r.deleted_bookmarks.len())),
        );
    });
    let r = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("delete_group must not hang on a cycle")
        .unwrap();
    assert_eq!(r, (2, 1));
    assert!(s.list_groups().unwrap().is_empty());
    assert_eq!(s.count_bookmarks().unwrap(), 0);
}

#[test]
fn f11_repair_groups_fixes_cycles_dangling_parents_and_is_a_noop_when_healthy() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::open_in_dir(d.path()).unwrap();
    assert_eq!(s.repair_groups().unwrap(), Default::default());
    let a = s.create_group("a", None).unwrap();
    let b = s.create_group("b", Some(&a.id)).unwrap();
    let c = s.create_group("c", Some(&b.id)).unwrap();
    assert_eq!(
        s.repair_groups().unwrap(),
        Default::default(),
        "healthy data untouched"
    );
    {
        let raw = Connection::open(db_path(d.path())).unwrap();
        raw.execute(
            "UPDATE groups SET parent_id = ?1 WHERE id = ?2",
            [&c.id, &a.id],
        )
        .unwrap();
        raw.execute("PRAGMA foreign_keys = OFF", []).unwrap();
        raw.execute("INSERT INTO groups(id,parent_id,name,sort_order,created_at,updated_at) VALUES('lost','nowhere','lost',0,1,1)", []).unwrap();
        raw.execute("INSERT INTO bookmarks(id,group_id,kind,title,created_at,updated_at,search_text,data) VALUES('ob','nowhere','local','ob',1,1,'ob','{\"id\":\"ob\",\"title\":\"ob\",\"group_id\":\"nowhere\",\"session\":{\"type\":\"local\"}}')", []).unwrap();
    }
    let r = s.repair_groups().unwrap();
    assert_eq!(
        r.groups_moved_to_top.len(),
        2,
        "one per cycle plus the dangling one: {r:?}"
    );
    assert_eq!(r.bookmarks_moved_to_top, vec!["ob".to_string()]);
    assert_eq!(s.get_bookmark("ob").unwrap().group_id, None);
    assert_eq!(s.repair_groups().unwrap(), Default::default());
    let t = s.tree().unwrap();
    assert_eq!(t.groups.len(), 2);
}

// ---- 12-16 -------------------------------------------------------------------------------------

#[test]
fn f12_secure_delete_is_on() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::open_in_dir(d.path()).unwrap();
    let marker = "ZZ-UNIQUE-TITLE-MARKER-ZZ";
    let b = s.create_bookmark(Bookmark::ssh(marker, "h", "u")).unwrap();
    s.close_gracefully().unwrap();
    s.delete_bookmark(&b.id).unwrap();
    s.close_gracefully().unwrap();
    for e in std::fs::read_dir(d.path()).unwrap() {
        let bytes = std::fs::read(e.unwrap().path()).unwrap();
        assert!(
            !bytes.windows(marker.len()).any(|w| w == marker.as_bytes()),
            "deleted row content still on disk"
        );
    }
}

#[test]
fn f15_quick_connect_history_never_stores_url_passwords() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::open_in_dir(d.path()).unwrap();
    s.record_quick_connect("ssh://alice:HUNTER2-HIST@host:2222")
        .unwrap();
    s.record_quick_connect("bob:HUNTER3-HIST@other").unwrap();
    let h = s.recent_quick_connects(10).unwrap();
    assert!(h.iter().any(|e| e.text == "ssh://alice@host:2222"));
    assert!(h.iter().any(|e| e.text == "bob@other"));
    s.close_gracefully().unwrap();
    for e in std::fs::read_dir(d.path()).unwrap() {
        let bytes = std::fs::read(e.unwrap().path()).unwrap();
        assert!(
            !bytes.windows(7).any(|w| w == b"HUNTER2")
                && !bytes.windows(7).any(|w| w == b"HUNTER3")
        );
    }
}

#[test]
fn f16_untrusted_kdf_parameters_are_capped_before_any_work() {
    let src = Store::open_in_memory().unwrap();
    let v = vault_of(&src);
    let b = src.create_bookmark(Bookmark::ssh("t", "h", "u")).unwrap();
    src.save_secret(&v, &SecretKey::password(&b.id), &"pw".into(), None)
        .unwrap();
    let mut doc = src
        .export(&ExportOptions {
            secrets: Some((&v, "pp")),
            kdf: W,
        })
        .unwrap();
    doc.secrets.as_mut().unwrap().kdf = KdfParams {
        m_kib: 1024 * 1024,
        t: 20,
        p: 16,
    };
    let t0 = Instant::now();
    let r = Store::open_in_memory().unwrap().import(
        &doc,
        &ImportOptions {
            passphrase: Some("pp"),
            ..Default::default()
        },
    );
    assert!(matches!(r, Err(Error::Crypto(_))), "{r:?}");
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "rejected without deriving"
    );
}

#[test]
fn f16_vault_state_propagates_database_errors() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::open_in_dir(d.path()).unwrap();
    let v = vault_of(&s);
    {
        let raw = Connection::open(db_path(d.path())).unwrap();
        raw.execute_batch("DROP TABLE vault_secrets; DROP TABLE vault_meta;")
            .unwrap();
    }
    // Missing table is a database error, not "not initialised".
    assert!(matches!(v.state(), Err(Error::Db(_))), "{:?}", v.state());
    assert!(format!("{v:?}").contains("error"));
}

// ---- implicit state -----------------------------------------------------------------------

#[test]
fn settings_updates_from_two_handles_never_lose_increments() {
    let d = tempfile::tempdir().unwrap();
    let a = Store::open_in_dir(d.path()).unwrap();
    let b = Store::open_in_dir(d.path()).unwrap();
    let work = |s: Store| {
        std::thread::spawn(move || {
            for _ in 0..40 {
                s.update_settings(|c| {
                    let n = c.extra.get("counter").and_then(|v| v.as_i64()).unwrap_or(0);
                    c.extra.insert("counter".into(), serde_json::json!(n + 1));
                })
                .unwrap();
            }
        })
    };
    let (h1, h2) = (work(a.clone()), work(b.clone()));
    h1.join().unwrap();
    h2.join().unwrap();
    assert_eq!(
        a.settings().unwrap().extra["counter"],
        serde_json::json!(80)
    );
}

#[test]
fn external_change_token_reports_other_handles_only() {
    let d = tempfile::tempdir().unwrap();
    let a = Store::open_in_dir(d.path()).unwrap();
    let b = Store::open_in_dir(d.path()).unwrap();
    let t0 = a.external_change_token().unwrap();
    a.update_settings(|c| c.font_size = 19.0).unwrap();
    assert_eq!(
        a.external_change_token().unwrap(),
        t0,
        "own writes do not move the token"
    );
    b.update_settings(|c| c.font_size = 20.0).unwrap();
    assert_ne!(
        a.external_change_token().unwrap(),
        t0,
        "another handle's commit does"
    );
    assert_eq!(a.settings().unwrap().font_size, 20.0);
}

#[test]
fn deleting_a_bookmark_removes_its_history_and_reports_dangling_jump_references() {
    let s = Store::open_in_memory().unwrap();
    let jump = s
        .create_bookmark(Bookmark::ssh("bastion", "b", "u"))
        .unwrap();
    let mut user = Bookmark::ssh("user", "h", "u");
    if let Session::Ssh(x) = &mut user.session {
        x.jump_chain = vec![JumpHost::Bookmark {
            bookmark_id: jump.id.clone(),
        }];
    }
    let user = s.create_bookmark(user).unwrap();
    s.record_connection(Some(&jump.id), "bastion", "ssh", "u@b:22")
        .unwrap();
    s.record_connection(Some(&user.id), "user", "ssh", "u@h:22")
        .unwrap();
    assert_eq!(s.recent_connections(10).unwrap().len(), 2);
    assert!(s.dangling_jump_references().unwrap().is_empty());

    let r = s.delete_bookmark(&jump.id).unwrap();
    assert_eq!(r.deleted, vec![jump.id.clone()]);
    assert_eq!(r.dangling.len(), 1);
    assert_eq!(
        (
            r.dangling[0].bookmark_id.as_str(),
            r.dangling[0].missing_id.as_str()
        ),
        (user.id.as_str(), jump.id.as_str())
    );
    assert!(r.secret_keys.contains(&SecretKey::password(&jump.id)));
    let hist = s.recent_connections(10).unwrap();
    assert_eq!(hist.len(), 1, "history of the deleted bookmark is gone");
    assert_eq!(hist[0].bookmark_id.as_deref(), Some(user.id.as_str()));
    // Not rewritten, and discoverable later.
    assert_eq!(s.dangling_jump_references().unwrap().len(), 1);
    let again = s.get_bookmark(&user.id).unwrap();
    assert!(matches!(&again.session, Session::Ssh(x) if x.jump_chain.len() == 1));
    // Group deletion reports the same.
    let g = s.create_group("g", None).unwrap();
    let mut inner = Bookmark::ssh("inner", "h", "u");
    inner.group_id = Some(g.id.clone());
    let inner = s.create_bookmark(inner).unwrap();
    let mut user2 = Bookmark::ssh("user2", "h", "u");
    if let Session::Ssh(x) = &mut user2.session {
        x.jump_chain = vec![JumpHost::Bookmark {
            bookmark_id: inner.id.clone(),
        }];
    }
    s.create_bookmark(user2).unwrap();
    let rep = s.delete_group(&g.id, DeleteMode::DeleteChildren).unwrap();
    assert!(rep.dangling.iter().any(|d| d.missing_id == inner.id));
}

#[test]
fn foreign_keys_are_real_constraints() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::open_in_dir(d.path()).unwrap();
    let g = s.create_group("g", None).unwrap();
    drop(s);
    let c = Connection::open(db_path(d.path())).unwrap();
    c.execute("PRAGMA foreign_keys = ON", []).unwrap();
    let fk = |table: &str| -> Vec<(String, String)> {
        let mut st = c
            .prepare(&format!(
                "SELECT \"table\", \"on_delete\" FROM pragma_foreign_key_list('{table}')"
            ))
            .unwrap();
        let v: Vec<(String, String)> = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        v
    };
    assert_eq!(
        fk("groups"),
        vec![("groups".to_string(), "RESTRICT".to_string())]
    );
    assert_eq!(
        fk("bookmarks"),
        vec![("groups".to_string(), "RESTRICT".to_string())]
    );
    assert_eq!(
        fk("history_connections"),
        vec![("bookmarks".to_string(), "CASCADE".to_string())]
    );
    assert!(c.execute("INSERT INTO groups(id,parent_id,name,sort_order,created_at,updated_at) VALUES('x','nope','x',0,1,1)", []).is_err());
    assert!(
        c.execute("DELETE FROM groups WHERE id = ?1", [&g.id])
            .is_ok(),
        "empty group can be deleted"
    );
}

#[test]
fn no_secret_in_files_after_password_change_delete_and_import_warnings() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::open_in_dir(d.path()).unwrap();
    let v = s.vault().with_params(W);
    v.init("MASTER-MARK-AAA").unwrap();
    let b = s.create_bookmark(Bookmark::ssh("t", "h", "u")).unwrap();
    v.set(&SecretKey::password(&b.id), &"SECRET-MARK-BBB".into())
        .unwrap();
    v.change_master_password("MASTER-MARK-AAA", "MASTER-MARK-CCC")
        .unwrap();
    s.delete_bookmark(&b.id).unwrap();
    let hostile = serde_json::json!({
        "format": "nekoterm-export", "version": 1, "exported_at": 1, "app": "x",
        "bookmarks": [{"id": "e", "title": "t", "session": {"type": "ssh", "host": "h", "password": "SECRET-MARK-DDD",
            "nested": {"api_token": "SECRET-MARK-EEE"}}}]
    });
    let r = s
        .import_json(&hostile.to_string(), &ImportOptions::default())
        .unwrap();
    assert!(!format!("{r:?}").contains("SECRET-MARK"));
    s.record_quick_connect("ssh://u:SECRET-MARK-FFF@h").unwrap();
    s.close_gracefully().unwrap();
    for e in std::fs::read_dir(d.path()).unwrap() {
        let p = e.unwrap().path();
        let bytes = std::fs::read(&p).unwrap();
        assert!(
            !bytes
                .windows(11)
                .any(|w| w == b"SECRET-MARK" || w == b"MASTER-MARK"),
            "plaintext marker in {}",
            p.display()
        );
    }
}

// ---- keychain not answering: backend choice, lost secrets, import undo --------------------

fn not_answering() -> nekoterm_store::Result<()> {
    Err(Error::KeychainNotAnswering)
}
fn answering() -> nekoterm_store::Result<()> {
    Ok(())
}
fn unlock_cancelled() -> nekoterm_store::Result<()> {
    Err(Error::KeychainCancelled)
}

#[test]
fn k1_auto_with_a_silent_keychain_and_no_vault_uses_the_vault_for_now_and_decides_nothing() {
    let s = Store::open_in_memory().unwrap();
    let h = s.secret_store_with_probe(&not_answering).unwrap();
    assert_eq!(h.kind(), BackendKind::Vault);
    assert_eq!(h.state().unwrap(), BackendState::NotInitialised);
    assert_eq!(s.settings().unwrap().secret_backend_resolved, None);
    // No vault was made, so the next resolution is free to find the keychain back.
    let again = s.secret_store_with_probe(&answering).unwrap();
    assert_eq!(again.kind(), BackendKind::Keychain);
    assert_eq!(
        s.settings().unwrap().secret_backend_resolved,
        Some(BackendKind::Keychain)
    );
}

/// The reviewer's reproduction: the application keeps its first handle for the whole process, so
/// nothing resolves again after the vault is made. The choice must be fixed by the vault itself.
#[test]
fn k2_a_vault_made_and_used_through_the_same_handle_stays_the_choice_at_the_next_start() {
    let d = tempfile::tempdir().unwrap();
    let key = SecretKey::password("b1");
    {
        let s = Store::open_in_dir(d.path()).unwrap();
        let mut b = Bookmark::ssh("web", "h.example", "u");
        b.id = "b1".into();
        s.create_bookmark(b).unwrap();
        let handle = s.secret_store_with_probe(&not_answering).unwrap();
        assert_eq!(handle.kind(), BackendKind::Vault);
        assert_eq!(s.settings().unwrap().secret_backend_resolved, None);
        vault_of(&s); // the user creates the vault
        assert_eq!(
            s.settings().unwrap().secret_backend_resolved,
            Some(BackendKind::Vault),
            "creating the vault fixed the choice"
        );
        // ... and saves through the very same handle, which never resolves again.
        s.save_secret(&*handle, &key, &"hunter2".into(), None)
            .unwrap();
    }
    // Next start: the keychain answers now. The saved password must still be where it was put.
    let s = Store::open_in_dir(d.path()).unwrap();
    let handle = s.secret_store_with_probe(&answering).unwrap();
    assert_eq!(handle.kind(), BackendKind::Vault);
    s.vault().unlock("m").unwrap();
    match s.read_secret(&*handle, &key, None).unwrap() {
        nekoterm_store::SecretRead::Value(v) => assert_eq!(v.expose(), "hunter2"),
        other => panic!("the saved password is not readable: {other:?}"),
    }
}

#[test]
fn k3_a_write_to_an_unresolved_auto_vault_fixes_the_choice_in_its_own_transaction() {
    // A vault that already exists (made by an older version) while nothing was ever resolved.
    let s = Store::open_in_memory().unwrap();
    let v = vault_of(&s);
    s.update_settings(|c| c.secret_backend_resolved = None)
        .unwrap();
    v.set(&SecretKey::password("x"), &"X".into()).unwrap();
    assert_eq!(
        s.settings().unwrap().secret_backend_resolved,
        Some(BackendKind::Vault)
    );
    // An explicit choice is never overwritten.
    let t = Store::open_in_memory().unwrap();
    t.update_settings(|c| c.secret_backend = SecretBackendChoice::Keychain)
        .unwrap();
    vault_of(&t);
    assert_eq!(t.settings().unwrap().secret_backend_resolved, None);
}

#[test]
fn k4_a_keychain_that_is_alive_but_locked_decides_nothing_while_the_unlock_is_pending() {
    let s = Store::open_in_memory().unwrap();
    let calls = AtomicUsize::new(0);
    let probe = || {
        calls.fetch_add(1, Ordering::SeqCst);
        unlock_cancelled()
    };
    for _ in 0..2 {
        let r = s.secret_store_with_probe(&probe);
        assert!(matches!(r, Err(Error::KeychainCancelled)), "{r:?}");
        assert_eq!(s.settings().unwrap().secret_backend_resolved, None);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2, "asked again each time");
    assert!(
        !s.auto_choice_waiting_for_keychain(),
        "a cancelled unlock is not a silent keychain"
    );
    // With a vault around (and nothing resolved) the vault is chosen and pinned before any
    // probe, so a keychain question (or its cancel) cannot split the passwords.
    let s3 = Store::open_in_memory().unwrap();
    vault_of(&s3);
    s3.update_settings(|c| c.secret_backend_resolved = None)
        .unwrap();
    let before = calls.load(Ordering::SeqCst);
    let h = s3.secret_store_with_probe(&probe).unwrap();
    assert_eq!(h.kind(), BackendKind::Vault);
    assert_eq!(calls.load(Ordering::SeqCst), before, "no probe was made");
    assert_eq!(
        s3.settings().unwrap().secret_backend_resolved,
        Some(BackendKind::Vault)
    );
    let s2 = Store::open_in_memory().unwrap();
    s2.update_settings(|c| c.secret_backend = SecretBackendChoice::Keychain)
        .unwrap();
    assert!(matches!(
        s2.secret_store_with_probe(&probe),
        Err(Error::KeychainCancelled)
    ));
}

#[test]
fn k5_advice_to_switch_to_the_vault_is_only_safe_when_nothing_is_in_the_keychain() {
    let s = Store::open_in_memory().unwrap();
    assert!(!s.secrets_may_be_in_keychain(), "nothing resolved yet");
    s.secret_store_with_probe(&answering).unwrap();
    assert!(s.secrets_may_be_in_keychain());
    let t = Store::open_in_memory().unwrap();
    t.secret_store_with_probe(&|| Err(Error::KeychainUnavailable("x".into())))
        .unwrap();
    assert!(!t.secrets_may_be_in_keychain(), "resolved to the vault");
}

/// Keychain that stops answering after a number of writes (and then answers nothing, so the undo
/// of the import cannot work either).
#[derive(Debug)]
struct Dying {
    inner: Mock,
    alive_sets: usize,
    dead: std::sync::atomic::AtomicBool,
}
impl SecretStore for Dying {
    fn kind(&self) -> BackendKind {
        BackendKind::Keychain
    }
    fn state(&self) -> nekoterm_store::Result<BackendState> {
        Ok(BackendState::Ready)
    }
    fn set(&self, k: &SecretKey, v: &SecretString) -> nekoterm_store::Result<()> {
        if self.dead.load(Ordering::SeqCst) {
            return Err(Error::KeychainNotAnswering);
        }
        if self.inner.sets.load(Ordering::SeqCst) >= self.alive_sets {
            self.dead.store(true, Ordering::SeqCst);
            return Err(Error::KeychainNotAnswering);
        }
        self.inner.set(k, v)
    }
    fn get(&self, k: &SecretKey) -> nekoterm_store::Result<Option<SecretString>> {
        self.inner.get(k)
    }
    fn delete(&self, k: &SecretKey) -> nekoterm_store::Result<bool> {
        if self.dead.load(Ordering::SeqCst) {
            return Err(Error::KeychainNotAnswering);
        }
        self.inner.delete(k)
    }
}

#[test]
fn k6_an_import_whose_undo_fails_names_the_passwords_that_must_be_entered_again() {
    let s = Store::open_in_memory().unwrap();
    let m = Dying {
        inner: Mock::default(),
        alive_sets: 3, // the binding key, then two imported secrets; the third write hangs
        dead: Default::default(),
    };
    m.inner
        .data
        .lock()
        .unwrap()
        .insert(SecretKey::password("e1"), "ORIGINAL".into());
    let doc = two_bookmarks_doc();
    let r = s.import(
        &doc,
        &ImportOptions {
            secrets: Some(&m),
            passphrase: Some("pp"),
            strategy: MergeStrategy::Overwrite,
            ..Default::default()
        },
    );
    let Err(Error::ImportRestoreFailed {
        keys, bookmarks, ..
    }) = &r
    else {
        panic!("expected the restore failure to be reported: {r:?}");
    };
    assert!(keys.contains(&SecretKey::password("e1")), "{keys:?}");
    assert!(
        bookmarks.contains(&"t".to_string()),
        "the title of the bookmark whose password was lost, not its id: {bookmarks:?}"
    );
    assert!(!bookmarks.iter().any(|b| b == "e1"), "{bookmarks:?}");
    let text = r.as_ref().unwrap_err().to_string();
    assert!(text.contains("entered again"), "{text}");
    assert_eq!(s.count_bookmarks().unwrap(), 0, "the database rolled back");
}

#[test]
fn k7_an_import_whose_undo_works_reports_the_original_error_only() {
    let s = Store::open_in_memory().unwrap();
    let m = Mock {
        fail_on_set: Some(2),
        ..Default::default()
    };
    let r = s.import(
        &two_bookmarks_doc(),
        &ImportOptions {
            secrets: Some(&m),
            passphrase: Some("pp"),
            strategy: MergeStrategy::Overwrite,
            ..Default::default()
        },
    );
    assert!(matches!(r, Err(Error::Keychain(_))), "{r:?}");
}

#[test]
fn k8_a_probe_that_waits_does_not_overwrite_a_choice_made_meanwhile() {
    // The user switches to the built-in vault while the probe waits for an unlock dialog.
    let s = Store::open_in_memory().unwrap();
    let switch = || {
        s.update_settings(|c| c.secret_backend = SecretBackendChoice::Vault)
            .unwrap();
        Ok(())
    };
    let h = s.secret_store_with_probe(&switch).unwrap();
    assert_eq!(h.kind(), BackendKind::Vault, "what is stored wins");
    assert_ne!(
        s.settings().unwrap().secret_backend_resolved,
        Some(BackendKind::Keychain),
        "the probe's answer was not written over the switch"
    );
    assert_eq!(
        s.settings().unwrap().secret_backend,
        SecretBackendChoice::Vault
    );
}

#[test]
fn k9_a_probe_that_waits_does_not_overwrite_a_resolution_pinned_meanwhile() {
    // A vault is created (and so pins the choice) while the probe waits.
    let s = Store::open_in_memory().unwrap();
    let pin = || {
        vault_of(&s);
        assert_eq!(
            s.settings().unwrap().secret_backend_resolved,
            Some(BackendKind::Vault)
        );
        Ok(())
    };
    let h = s.secret_store_with_probe(&pin).unwrap();
    assert_eq!(h.kind(), BackendKind::Vault, "the pin is respected");
    assert_eq!(
        s.settings().unwrap().secret_backend_resolved,
        Some(BackendKind::Vault),
        "still pinned"
    );
    // The handle is the one the settings now say: it does not report BackendChanged.
    assert_eq!(h.state().unwrap(), BackendState::Ready);
}
