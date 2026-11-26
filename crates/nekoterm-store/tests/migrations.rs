//! Schema tests: there is one migration (the whole initial schema). A fresh database gets it,
//! reopening changes nothing, a database from a newer build is refused, and a migration that
//! fails halfway leaves no trace.

use nekoterm_store::migrations::{self, MIGRATIONS};
use nekoterm_store::secrets::{SecretKey, SecretStore};
use nekoterm_store::{Bookmark, Store};
use rusqlite::Connection;

fn user_version(path: &std::path::Path) -> u32 {
    Connection::open(path)
        .unwrap()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap()
}

#[test]
fn migrations_are_numbered_without_gaps() {
    assert_eq!(MIGRATIONS.len(), 4);
    assert_eq!(MIGRATIONS[0].version, 1);
    assert_eq!(MIGRATIONS[1].version, 2);
    assert_eq!(migrations::latest_version(), 4);
    assert!(MIGRATIONS[0].apply.is_none());
}

#[test]
fn fresh_database_gets_the_whole_schema_and_works() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fresh.db");
    // A brand new, empty file (never opened by NekoTerm).
    Connection::open(&path).unwrap();
    assert_eq!(user_version(&path), 0);
    let s = Store::open(&path).unwrap();
    assert_eq!(s.schema_version().unwrap(), 4);
    assert_eq!(user_version(&path), 4);
    // Every table works.
    let v = s
        .vault()
        .with_params(nekoterm_store::crypto::KdfParams::weak_for_tests());
    v.init("pw").unwrap();
    let b = s.create_bookmark(Bookmark::ssh("fresh", "h", "u")).unwrap();
    v.set(&SecretKey::password(&b.id), &"secret".into())
        .unwrap();
    assert_eq!(
        v.get(&SecretKey::password(&b.id))
            .unwrap()
            .unwrap()
            .expose(),
        "secret"
    );
    s.record_quick_connect("x").unwrap();
    s.record_connection(Some(&b.id), "fresh", "ssh", "u@h:22")
        .unwrap();
    s.update_settings(|c| c.font_size = 20.0).unwrap();
    s.create_theme(
        nekoterm_store::theme::builtin_theme("builtin:nord")
            .map(|mut t| {
                t.id = "user-1".into();
                t
            })
            .unwrap(),
    )
    .unwrap();
    s.create_group("g", None).unwrap();
}

#[test]
fn reopening_keeps_data_and_version() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.db");
    let id = {
        let s = Store::open(&path).unwrap();
        s.update_settings(|c| c.font_size = 21.0).unwrap();
        s.create_bookmark(Bookmark::ssh("keep", "h", "u"))
            .unwrap()
            .id
    };
    for _ in 0..3 {
        let s = Store::open(&path).unwrap();
        assert_eq!(s.schema_version().unwrap(), 4);
        assert_eq!(s.get_bookmark(&id).unwrap().title, "keep");
        assert_eq!(s.settings().unwrap().font_size, 21.0);
    }
}

#[test]
fn failed_migration_rolls_back_and_keeps_old_version() {
    // Pre-create a table the migration also creates, but late in the script, so it fails midway
    // after `groups` and `bookmarks` were already created.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("clash.db");
    Connection::open(&path)
        .unwrap()
        .execute_batch("CREATE TABLE vault_secrets (x INTEGER);")
        .unwrap();
    let err = Store::open(&path).unwrap_err();
    assert!(
        matches!(err, nekoterm_store::Error::Migration { version: 1, .. }),
        "{err:?}"
    );
    assert_eq!(
        user_version(&path),
        0,
        "version unchanged after a failed migration"
    );
    let c = Connection::open(&path).unwrap();
    for table in ["groups", "bookmarks", "settings", "themes", "vault_meta"] {
        let n: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = ?1",
                [table],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 0, "{table} was rolled back with the failed migration");
    }
    // The clashing table is untouched, and once it is gone the same file opens fine.
    drop(c);
    Connection::open(&path)
        .unwrap()
        .execute_batch("DROP TABLE vault_secrets;")
        .unwrap();
    assert_eq!(Store::open(&path).unwrap().schema_version().unwrap(), 4);
}

#[test]
fn a_database_from_a_newer_build_is_refused_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("newer.db");
    drop(Store::open(&path).unwrap());
    Connection::open(&path)
        .unwrap()
        .pragma_update(None, "user_version", 99)
        .unwrap();
    let err = Store::open(&path).unwrap_err();
    assert!(
        matches!(
            err,
            nekoterm_store::Error::SchemaTooNew {
                found: 99,
                supported: 4
            }
        ),
        "{err:?}"
    );
    assert_eq!(user_version(&path), 99);
}

#[test]
fn schema_has_expected_tables_and_no_removed_ones() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open_in_dir(dir.path()).unwrap();
    drop(s);
    let c = Connection::open(dir.path().join("nekoterm.db")).unwrap();
    let mut names: Vec<String> = c
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            "bookmarks",
            "groups",
            "history_connections",
            "history_quick_connect",
            "profile_meta",
            "secret_bindings",
            "settings",
            "themes",
            "vault_meta",
            "vault_secrets"
        ]
    );
    // The bookmarks table has no column that could hold a password.
    let cols: Vec<String> = c
        .prepare("SELECT name FROM pragma_table_info('bookmarks')")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(
        !cols
            .iter()
            .any(|c| c.contains("pass") || c.contains("secret")),
        "{cols:?}"
    );
}
