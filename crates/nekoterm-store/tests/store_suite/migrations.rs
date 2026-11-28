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
    assert_eq!(MIGRATIONS.len(), 7);
    for (i, m) in MIGRATIONS.iter().enumerate() {
        assert_eq!(m.version, i as u32 + 1, "migration at index {i}");
    }
    assert_eq!(migrations::latest_version(), 7);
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
    assert_eq!(s.schema_version().unwrap(), 7);
    assert_eq!(user_version(&path), 7);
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
        assert_eq!(s.schema_version().unwrap(), 7);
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
    assert_eq!(Store::open(&path).unwrap().schema_version().unwrap(), 7);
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
                supported: 7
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
            "profiles",
            "quick_commands",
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

#[test]
fn migration_5_makes_old_telnet_and_serial_rows_first_class() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v4.db");
    {
        let mut c = Connection::open(&path).unwrap();
        migrations::migrate_to(&mut c, 4).unwrap();
        let ins = "INSERT INTO bookmarks(id, kind, title, host, username, search_text, created_at, updated_at, data) VALUES (?1, ?2, ?3, '', '', 'x', 1, 1, ?4)";
        let t = r#"{"id":"t","title":"router","session":{"type":"telnet","host":"R1.example","login":{"username":"admin"}}}"#;
        let s = r#"{"id":"s","title":"console","session":{"type":"serial","port":"/dev/ttyUSB1"}}"#;
        let odd = r#"{"id":"o","title":"odd","session":{"type":"telnet","host":"h","port":"x"}}"#;
        c.execute(ins, rusqlite::params!["t", "telnet", "router", t])
            .unwrap();
        c.execute(ins, rusqlite::params!["s", "serial", "console", s])
            .unwrap();
        c.execute(ins, rusqlite::params!["o", "telnet", "odd", odd])
            .unwrap();
        assert_eq!(user_version(&path), 4);
        // A telnet password the vault holds: the migration has neither its value nor the digest key.
        c.execute("INSERT INTO vault_secrets(owner, slot, nonce, ct, updated_at) VALUES ('t', 'password', x'00', x'00', 1)", []).unwrap();
    }
    let s = Store::open(&path).unwrap();
    assert_eq!(s.schema_version().unwrap(), 7);
    let sums = s.list_summaries().unwrap();
    let get = |id: &str| sums.iter().find(|b| b.id == id).unwrap().clone();
    assert_eq!(
        (get("t").host.as_str(), get("t").username.as_str()),
        ("R1.example", "admin")
    );
    assert_eq!(get("s").host, "/dev/ttyUSB1");
    assert_eq!(get("o").host, "", "a row that does not fit is left alone");
    assert_eq!(s.search_bookmarks("ttyusb1", None).unwrap().len(), 1);
    assert!(matches!(
        s.get_bookmark("t").unwrap().session,
        nekoterm_store::Session::Telnet(_)
    ));
    assert!(matches!(
        s.get_bookmark("o").unwrap().session,
        nekoterm_store::Session::Unknown(_)
    ));
    // Its binding row names the telnet destination and carries no digest, so it reads as
    // "enter it once more", never as a value.
    let c = Connection::open(&path).unwrap();
    let (dest, mac): (String, Option<Vec<u8>>) = c
        .query_row(
            "SELECT dest, mac FROM secret_bindings WHERE owner = 't' AND slot = 'password'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(
        dest.contains("telnet") && dest.contains("r1.example"),
        "{dest}"
    );
    assert!(mac.is_none());
    let m = Held(std::sync::Mutex::new(Some("pw".to_string())));
    let key = nekoterm_store::secrets::SecretKey::password("t");
    assert!(matches!(
        s.read_secret(&m, &key, None).unwrap(),
        nekoterm_store::SecretRead::Unrecorded
    ));
    // The other kinds of row get none.
    let n: i64 = c
        .query_row(
            "SELECT COUNT(*) FROM secret_bindings WHERE owner != 't'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 0);
}

/// A secret store holding one value whatever is asked.
#[derive(Debug)]
struct Held(std::sync::Mutex<Option<String>>);

impl nekoterm_store::secrets::SecretStore for Held {
    fn kind(&self) -> nekoterm_store::secrets::BackendKind {
        nekoterm_store::secrets::BackendKind::Keychain
    }
    fn state(&self) -> nekoterm_store::Result<nekoterm_store::secrets::BackendState> {
        Ok(nekoterm_store::secrets::BackendState::Ready)
    }
    fn set(
        &self,
        _: &nekoterm_store::secrets::SecretKey,
        v: &nekoterm_store::SecretString,
    ) -> nekoterm_store::Result<()> {
        *self.0.lock().unwrap() = Some(v.expose().to_string());
        Ok(())
    }
    fn get(
        &self,
        k: &nekoterm_store::secrets::SecretKey,
    ) -> nekoterm_store::Result<Option<nekoterm_store::SecretString>> {
        Ok(if k.slot == "password" {
            self.0
                .lock()
                .unwrap()
                .as_deref()
                .map(nekoterm_store::SecretString::new)
        } else {
            None
        })
    }
    fn delete(&self, _: &nekoterm_store::secrets::SecretKey) -> nekoterm_store::Result<bool> {
        Ok(self.0.lock().unwrap().take().is_some())
    }
}

/// A database written by the build before quick commands (schema 5) opens, keeps everything it
/// had, and gets an empty, working quick-commands table.
#[test]
fn migration_6_adds_quick_commands_to_a_version_5_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v5.db");
    {
        let mut c = Connection::open(&path).unwrap();
        migrations::migrate_to(&mut c, 5).unwrap();
        assert_eq!(user_version(&path), 5);
        let has: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'quick_commands'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has, 0, "the table is new in version 6");
        c.execute(
            "INSERT INTO settings(key, value, updated_at) VALUES ('font_size', '19.0', 1)",
            [],
        )
        .unwrap();
    }
    let s = Store::open(&path).unwrap();
    assert_eq!(s.schema_version().unwrap(), 7);
    assert_eq!(s.settings().unwrap().font_size, 19.0, "old data kept");
    assert!(s.list_quick_commands().unwrap().is_empty());
    let q = s
        .create_quick_command(&nekoterm_store::QuickCommandInput {
            name: "n".into(),
            text: "ls".into(),
            ..Default::default()
        })
        .unwrap();
    assert!(q.reviewed);
    drop(s);
    // Reopening changes nothing.
    let s = Store::open(&path).unwrap();
    assert_eq!(s.list_quick_commands().unwrap().len(), 1);
}
