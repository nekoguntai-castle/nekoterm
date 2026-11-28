//! Secrets must never reach the bookmarks table, the database file in
//! plaintext, `Debug` output, error messages or export documents.

use nekoterm_store::crypto::KdfParams;
use nekoterm_store::exchange::{ExportOptions, ImportOptions};
use nekoterm_store::secrets::{BackendKind, BackendState, SecretKey, SecretStore, SecretString};
use nekoterm_store::settings::SecretBackendChoice;
use nekoterm_store::{Bookmark, Error, Store};

const MARKERS: [&str; 5] = [
    "PWMARK-correct-horse-9f3a",
    "PPMARK-key-passphrase-77c1",
    "PXMARK-proxy-secret-2b8d",
    "MPMARK-master-password-51e0",
    "EXMARK-export-passphrase-c4d7",
];

fn contains_marker(s: &str) -> Option<&'static str> {
    MARKERS.iter().copied().find(|m| s.contains(m))
}

fn bytes_contain_marker(b: &[u8]) -> Option<&'static str> {
    MARKERS
        .iter()
        .copied()
        .find(|m| b.windows(m.len()).any(|w| w == m.as_bytes()))
}

#[test]
fn nothing_leaks_anywhere() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open_in_dir(dir.path()).unwrap();
    let v = s.vault().with_params(KdfParams::weak_for_tests());
    v.init(MARKERS[3]).unwrap();

    let mut b = Bookmark::ssh("server", "host.example.com", "alice");
    if let nekoterm_store::Session::Ssh(x) = &mut b.session {
        x.proxy = Some(nekoterm_store::model::Proxy::Http {
            host: "p".into(),
            port: 3128,
            username: Some("pu".into()),
        });
    }
    let b = s.create_bookmark(b).unwrap();
    v.set(&SecretKey::password(&b.id), &SecretString::new(MARKERS[0]))
        .unwrap();
    v.set(
        &SecretKey::passphrase(&b.id),
        &SecretString::new(MARKERS[1]),
    )
    .unwrap();
    v.set(
        &SecretKey::proxy_password(&b.id),
        &SecretString::new(MARKERS[2]),
    )
    .unwrap();

    // 1. Debug output of every handle and value.
    let secret_value = v.get(&SecretKey::password(&b.id)).unwrap().unwrap();
    let debug = format!(
        "{s:?}\n{v:?}\n{secret_value:?}\n{:?}\n{:?}",
        v.list_keys().unwrap(),
        s.get_bookmark(&b.id).unwrap()
    );
    assert_eq!(contains_marker(&debug), None, "Debug output leaked");
    let dyn_store: std::sync::Arc<dyn SecretStore> = std::sync::Arc::new(v.clone());
    assert_eq!(contains_marker(&format!("{dyn_store:?}")), None);

    // 2. Error messages (wrong master password, locked vault, wrong export passphrase).
    v.lock();
    let errs: Vec<Error> = vec![
        v.unlock(MARKERS[4]).unwrap_err(),
        v.get(&SecretKey::password(&b.id)).unwrap_err(),
        v.set(&SecretKey::password(&b.id), &SecretString::new(MARKERS[0]))
            .unwrap_err(),
        v.change_master_password(MARKERS[4], MARKERS[3])
            .unwrap_err(),
    ];
    for e in &errs {
        assert_eq!(
            contains_marker(&format!("{e} | {e:?}")),
            None,
            "error message leaked: {e}"
        );
    }
    v.unlock(MARKERS[3]).unwrap();

    // 3. Export documents: without secrets nothing; with secrets only ciphertext.
    let plain = s
        .export_json(&ExportOptions {
            secrets: None,
            kdf: KdfParams::weak_for_tests(),
        })
        .unwrap();
    assert_eq!(contains_marker(&plain), None, "plain export leaked");
    let enc = s
        .export_json(&ExportOptions {
            secrets: Some((&v, MARKERS[4])),
            kdf: KdfParams::weak_for_tests(),
        })
        .unwrap();
    assert_eq!(
        contains_marker(&enc),
        None,
        "encrypted export leaked plaintext"
    );
    assert!(enc.contains("\"secrets\""));
    let doc = s
        .export(&ExportOptions {
            secrets: Some((&v, MARKERS[4])),
            kdf: KdfParams::weak_for_tests(),
        })
        .unwrap();
    assert_eq!(
        contains_marker(&format!("{doc:?}")),
        None,
        "export Debug leaked"
    );

    // 4. Import errors and reports.
    let other = Store::open_in_memory().unwrap();
    let wrong = other
        .import_json(
            &enc,
            &ImportOptions {
                passphrase: Some(MARKERS[3]),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert_eq!(contains_marker(&format!("{wrong} {wrong:?}")), None);
    assert!(matches!(wrong, Error::WrongPassword));

    // 5. The database files: the bookmarks table and the raw bytes (db, wal, shm).
    s.close_gracefully().unwrap();
    let rows: Vec<String> = s
        .list_bookmarks()
        .unwrap()
        .iter()
        .map(|b| serde_json::to_string(b).unwrap())
        .collect();
    for r in rows {
        assert_eq!(contains_marker(&r), None);
    }
    for e in std::fs::read_dir(dir.path()).unwrap() {
        let p = e.unwrap().path();
        let bytes = std::fs::read(&p).unwrap();
        assert_eq!(
            bytes_contain_marker(&bytes),
            None,
            "plaintext secret found in {}",
            p.display()
        );
    }
}

#[test]
fn bookmark_json_has_no_secret_fields_even_with_hostile_input() {
    // A document that tries to smuggle credentials into a bookmark: unknown keys are kept for
    // forward compatibility, so the importer scrubs credential-looking ones at every depth.
    let s = Store::open_in_memory().unwrap();
    let json = serde_json::json!({
        "format": "nekoterm-export", "version": 1, "exported_at": 1, "app": "x",
        "bookmarks": [{
            "id": "e1", "title": "t", "password": MARKERS[0],
            "terminal": {"token": MARKERS[1]},
            "session": {"type": "ssh", "host": "h", "username": "u", "password": MARKERS[0], "passphrase": MARKERS[1],
                        "deep": {"list": [{"proxy_secret": MARKERS[2]}]}}
        }]
    })
    .to_string();
    let report = s.import_json(&json, &ImportOptions::default()).unwrap();
    assert_eq!(report.secrets_imported, 0);
    let stored = serde_json::to_string(&s.get_bookmark("e1").unwrap()).unwrap();
    assert_eq!(contains_marker(&stored), None, "{stored}");
    assert_eq!(
        contains_marker(&format!("{report:?}")),
        None,
        "warnings name keys, never values"
    );
    assert!(report.warnings.iter().any(|w| w.contains("password")));
}

#[test]
fn backend_choice_setting_and_automatic_fallback() {
    let s = Store::open_in_memory().unwrap();
    // Forced vault.
    s.update_settings(|c| c.secret_backend = SecretBackendChoice::Vault)
        .unwrap();
    let st = s.secret_store().unwrap();
    assert_eq!(st.kind(), BackendKind::Vault);
    assert_eq!(st.state().unwrap(), BackendState::NotInitialised);

    // The rest talks to the real OS keychain: only on request (see CLAUDE.md).
    if !nekoterm_store::keychain::real_keychain_tests_enabled() {
        eprintln!("SKIPPED real keychain part: set NEKOTERM_REAL_KEYCHAIN_TESTS=1 to run it");
        return;
    }
    // Automatic: keychain exactly when a real probe works, otherwise the vault.
    s.update_settings(|c| c.secret_backend = SecretBackendChoice::Auto)
        .unwrap();
    let probe_ok = nekoterm_store::keychain::Keychain::probe().is_ok();
    let auto = s.secret_store().unwrap();
    assert_eq!(auto.kind() == BackendKind::Keychain, probe_ok);
    eprintln!(
        "auto backend on this machine: {:?} (keychain probe ok: {probe_ok})",
        auto.kind()
    );

    // Forced keychain fails loudly when unavailable instead of silently downgrading.
    s.update_settings(|c| c.secret_backend = SecretBackendChoice::Keychain)
        .unwrap();
    match s.secret_store() {
        Ok(k) => assert!(probe_ok && k.kind() == BackendKind::Keychain),
        Err(e) => {
            assert!(!probe_ok);
            assert!(
                matches!(e, Error::KeychainUnavailable(_) | Error::Keychain(_)),
                "{e:?}"
            );
        }
    }
}
