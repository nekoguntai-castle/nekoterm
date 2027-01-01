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
    assert_eq!(MIGRATIONS.len(), 15);
    for (i, m) in MIGRATIONS.iter().enumerate() {
        assert_eq!(m.version, i as u32 + 1, "migration at index {i}");
    }
    assert_eq!(migrations::latest_version(), 15);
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
    assert_eq!(s.schema_version().unwrap(), 15);
    assert_eq!(user_version(&path), 15);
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
        assert_eq!(s.schema_version().unwrap(), migrations::latest_version());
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
    assert_eq!(
        Store::open(&path).unwrap().schema_version().unwrap(),
        migrations::latest_version()
    );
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
    let latest = migrations::latest_version();
    assert!(
        matches!(
            err,
            nekoterm_store::Error::SchemaTooNew {
                found: 99,
                supported,
            } if supported == latest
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
            "ai_messages",
            "ai_threads",
            "bookmarks",
            "ext_secret_approvals",
            "groups",
            "history_connections",
            "history_quick_connect",
            "layouts",
            "pinned_paths",
            "profile_meta",
            "profiles",
            "quick_commands",
            "secret_bindings",
            "serial_macros",
            "settings",
            "themes",
            "transfer_ledger",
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
    assert_eq!(s.schema_version().unwrap(), migrations::latest_version());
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
    assert_eq!(s.schema_version().unwrap(), migrations::latest_version());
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

#[test]
fn migration_8_backfills_bookmark_summary_cols_and_creates_indexes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v7.db");
    {
        let mut c = Connection::open(&path).unwrap();
        migrations::migrate_to(&mut c, 7).unwrap();
        assert_eq!(user_version(&path), 7);
        let ins = "INSERT INTO bookmarks(id, kind, title, host, username, tags, sort_order, created_at, updated_at, use_count, search_text, data)
                   VALUES (?1, 'ssh', ?1, 'h', 'u', '', 0, 1, 1, 0, ?1, ?2)";
        // 1. Valid env_label (built-in and custom) and valid profile_id
        c.execute(
            ins,
            rusqlite::params![
                "both",
                r#"{"id":"both","title":"both","env_label":"production","profile_id":"prof-1","session":{"type":"ssh","host":"h"}}"#
            ],
        )
        .unwrap();
        c.execute(
            ins,
            rusqlite::params![
                "custom-label",
                r#"{"id":"custom-label","title":"custom-label","env_label":"c-lab1","session":{"type":"ssh","host":"h"}}"#
            ],
        )
        .unwrap();
        // 2. Non-string or invalid env_label / profile_id should be ignored (remain NULL)
        c.execute(
            ins,
            rusqlite::params![
                "bad-vals",
                r#"{"id":"bad-vals","title":"bad-vals","env_label":123,"profile_id":"bad\u200bid","session":{"type":"ssh","host":"h"}}"#
            ],
        )
        .unwrap();
        c.execute(
            ins,
            rusqlite::params![
                "bad-label-str",
                r#"{"id":"bad-label-str","title":"bad-label-str","env_label":"not_valid!","profile_id":["arr"],"session":{"type":"ssh","host":"h"}}"#
            ],
        )
        .unwrap();
        // 3. Malformed JSON and non-object JSON mentioning the keys should be skipped cleanly
        c.execute(
            ins,
            rusqlite::params!["malformed", "{\"env_label\": \"production\", broken"],
        )
        .unwrap();
        c.execute(
            ins,
            rusqlite::params!["non-obj", "[\"env_label\", \"profile_id\"]"],
        )
        .unwrap();
        // 4. Plain row without either key
        c.execute(
            ins,
            rusqlite::params![
                "plain",
                r#"{"id":"plain","title":"plain","session":{"type":"ssh","host":"h"}}"#
            ],
        )
        .unwrap();
        // 5. Legacy row whose title contains a newline
        c.execute(
            "INSERT INTO bookmarks(id, kind, title, host, username, tags, sort_order, created_at, updated_at, use_count, search_text, data)
             VALUES ('multiline', 'ssh', ?1, 'h', 'u', '', 0, 1, 1, 0, ?2, ?3)",
            rusqlite::params![
                "Prod\nAlpha",
                "prod\nalpha\nh\nu\n",
                r#"{"id":"multiline","title":"Prod\nAlpha","session":{"type":"ssh","host":"h"}}"#
            ],
        )
        .unwrap();
    }

    let s = Store::open(&path).unwrap();
    assert_eq!(s.schema_version().unwrap(), migrations::latest_version());
    assert_eq!(user_version(&path), migrations::latest_version());

    // Check summary columns via Store API and raw SQL columns.
    let sums = s.list_summaries().unwrap();
    let get = |id: &str| sums.iter().find(|b| b.id == id).unwrap().clone();
    assert_eq!(get("both").env_label.as_deref(), Some("production"));
    assert_eq!(get("both").profile_id.as_deref(), Some("prof-1"));
    assert_eq!(get("custom-label").env_label.as_deref(), Some("c-lab1"));
    assert_eq!(get("custom-label").profile_id, None);
    assert_eq!(get("bad-vals").env_label, None);
    assert_eq!(get("bad-vals").profile_id, None);
    assert_eq!(get("bad-label-str").env_label, None);
    assert_eq!(get("bad-label-str").profile_id, None);
    assert_eq!(get("malformed").env_label, None);
    assert_eq!(get("non-obj").env_label, None);
    assert_eq!(get("plain").env_label, None);
    assert_eq!(s.env_label_uses("production").unwrap(), 1);
    assert_eq!(s.env_label_uses("c-lab1").unwrap(), 1);

    // Verify all 7 new indexes exist and redundant v1 indexes were dropped.
    let c = Connection::open(&path).unwrap();
    for idx in [
        "bookmarks_group_order",
        "bookmarks_last_used_present",
        "bookmarks_profile",
        "bookmarks_env_label",
        "groups_parent_order",
        "history_connections_bookmark",
        "history_quick_connect_used",
    ] {
        let count: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                [idx],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "missing index {idx}");
    }
    for dropped in [
        "bookmarks_group",
        "bookmarks_last_used",
        "groups_parent",
        "history_connections_at",
    ] {
        let count: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                [dropped],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0, "redundant index {dropped} should be dropped");
    }
    let ml_search: String = c
        .query_row(
            "SELECT search_text FROM bookmarks WHERE id = 'multiline'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        ml_search.starts_with("prod alpha\n"),
        "expected normalised multiline title in search_text, got {ml_search:?}"
    );

    // Reopening at the latest version is a fast no-op and keeps foreign_keys enabled.
    drop(c);
    drop(s);
    let s2 = Store::open(&path).unwrap();
    assert_eq!(s2.schema_version().unwrap(), migrations::latest_version());
    s2.with_raw_for_tests(|c| {
        let fk: i64 = c.query_row("PRAGMA foreign_keys", [], |r| r.get(0))?;
        assert_eq!(fk, 1);
        Ok(())
    })
    .unwrap();
}

#[test]
fn migration_9_adds_folders_and_bookmark_scope_to_version_8_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v8.db");
    {
        let mut c = Connection::open(&path).unwrap();
        migrations::migrate_to(&mut c, 8).unwrap();
        assert_eq!(user_version(&path), 8);
        c.execute(
            "INSERT INTO quick_commands(id, name, text, enter, description, sort_order, reviewed_fp, created_at, updated_at)
             VALUES ('q-old', 'legacy', 'uname -a', 1, 'desc', 0, NULL, 1, 1)",
            [],
        )
        .unwrap();
    }
    let s = Store::open(&path).unwrap();
    assert_eq!(s.schema_version().unwrap(), migrations::latest_version());
    let q = s.get_quick_command("q-old").unwrap();
    assert_eq!(q.folder, "");
    assert_eq!(q.bookmark_id, None);
    assert_eq!(q.text, "uname -a");
    assert!(q.enter);
}

#[test]
fn migration_10_adds_layouts_to_a_version_9_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v9.db");
    {
        let mut c = Connection::open(&path).unwrap();
        migrations::migrate_to(&mut c, 9).unwrap();
        assert_eq!(user_version(&path), 9);
        let has: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'layouts'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has, 0, "the table is new in version 10");
        c.execute(
            "INSERT INTO settings(key, value, updated_at) VALUES ('font_size', '18.0', 1)",
            [],
        )
        .unwrap();
    }
    let s = Store::open(&path).unwrap();
    assert_eq!(s.schema_version().unwrap(), migrations::latest_version());
    assert_eq!(s.settings().unwrap().font_size, 18.0, "old data kept");
    assert!(s.list_layouts().unwrap().is_empty());
    let saved = s
        .create_layout(
            "dev",
            nekoterm_store::LayoutNode::Leaf(nekoterm_store::PaneTemplate::local(None, None)),
        )
        .unwrap();
    assert!(saved.reviewed);
    drop(s);
    let s = Store::open(&path).unwrap();
    assert_eq!(s.list_layouts().unwrap().len(), 1);
}

#[test]
fn migration_11_adds_pinned_paths_to_a_version_10_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v10.db");
    {
        let mut c = Connection::open(&path).unwrap();
        migrations::migrate_to(&mut c, 10).unwrap();
        assert_eq!(user_version(&path), 10);
        let has: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'pinned_paths'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has, 0, "the table is new in version 11");
        c.execute(
            "INSERT INTO settings(key, value, updated_at) VALUES ('font_size', '18.0', 1)",
            [],
        )
        .unwrap();
    }
    let s = Store::open(&path).unwrap();
    assert_eq!(s.schema_version().unwrap(), migrations::latest_version());
    assert_eq!(s.settings().unwrap().font_size, 18.0, "old data kept");
    let key = nekoterm_store::pinned_paths::host_key_for_target("alice", "example.com", 22);
    assert!(s.list_pinned_paths(&key).unwrap().is_empty());
    let pin = s.add_pinned_path(&key, "/var/log", "Logs").unwrap();
    assert_eq!(pin.path, "/var/log");
    drop(s);
    let s = Store::open(&path).unwrap();
    assert_eq!(s.list_pinned_paths(&key).unwrap().len(), 1);
}

#[test]
fn migration_12_adds_transfer_ledger_to_a_version_11_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v11.db");
    {
        let mut c = Connection::open(&path).unwrap();
        migrations::migrate_to(&mut c, 11).unwrap();
        assert_eq!(user_version(&path), 11);
        let has: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'transfer_ledger'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has, 0, "the table is new in version 12");
        c.execute(
            "INSERT INTO settings(key, value, updated_at) VALUES ('font_size', '18.0', 1)",
            [],
        )
        .unwrap();
    }
    let s = Store::open(&path).unwrap();
    assert_eq!(s.schema_version().unwrap(), migrations::latest_version());
    assert_eq!(s.settings().unwrap().font_size, 18.0, "old data kept");
    assert!(s.list_transfers(10).unwrap().is_empty());
    let entry = nekoterm_store::TransferLedgerEntry {
        id: "sftp:mig12".into(),
        protocol: nekoterm_store::TransferProtocol::Sftp,
        direction: nekoterm_store::TransferDirection::Download,
        host_key: "host:alice@example.com:22".into(),
        host_label: "example.com".into(),
        name: "release.tar.gz".into(),
        local_path: "/tmp/release.tar.gz".into(),
        remote_path: "/srv/release.tar.gz".into(),
        total_bytes: Some(4096),
        done_bytes: 1024,
        checkpoint_acked: 1024,
        is_dir: false,
        status: nekoterm_store::TransferStatus::Active,
        error_text: String::new(),
        partial_name: ".release.tar.gz.0123456789abcdef.nekopart".into(),
        local_dev: Some(1),
        local_ino: Some(2),
        write_seq: 1,
        created_at: 1000,
        updated_at: 1000,
    };
    s.upsert_transfer(&entry).unwrap();
    let key1 = s.sftp_resume_key().unwrap();
    drop(s);

    let s = Store::open(&path).unwrap();
    assert_eq!(s.sftp_resume_key().unwrap(), key1);
    assert_eq!(s.mark_interrupted_transfers().unwrap(), 1);
    let rows = s.list_transfers(10).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, nekoterm_store::TransferStatus::Interrupted);
}

#[test]
fn migration_13_adds_ai_threads_to_a_version_12_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v12.db");
    {
        let mut c = Connection::open(&path).unwrap();
        migrations::migrate_to(&mut c, 12).unwrap();
        assert_eq!(user_version(&path), 12);
        let has: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('ai_threads', 'ai_messages')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has, 0, "ai tables are new in version 13");
        c.execute(
            "INSERT INTO settings(key, value, updated_at) VALUES ('font_size', '18.0', 1)",
            [],
        )
        .unwrap();
    }
    let s = Store::open(&path).unwrap();
    assert_eq!(s.schema_version().unwrap(), migrations::latest_version());
    assert_eq!(s.settings().unwrap().font_size, 18.0, "old data kept");
    assert!(s.list_ai_threads(20).unwrap().is_empty());
    let thread = s
        .create_ai_thread(
            "SSH triage",
            "openai_compat",
            "http://localhost:11434/v1",
            "llama3.2",
        )
        .unwrap();
    s.append_ai_message(
        &thread.id,
        &nekoterm_store::NewAiMessage {
            role: "user".into(),
            content: "Why did ssh fail?".into(),
            user_text: "Why did ssh fail?".into(),
            had_context: false,
            provider: "openai_compat".into(),
            endpoint: "http://localhost:11434/v1".into(),
            model: "llama3.2".into(),
            tool_calls_json: None,
            tool_result_json: None,
        },
    )
    .unwrap();
    drop(s);

    let s = Store::open(&path).unwrap();
    assert_eq!(s.list_ai_threads(20).unwrap().len(), 1);
    assert_eq!(s.load_ai_messages(&thread.id, 20).unwrap().len(), 1);
}

#[test]
fn migration_14_adds_serial_macros_to_a_version_13_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v13.db");
    {
        let mut c = Connection::open(&path).unwrap();
        migrations::migrate_to(&mut c, 13).unwrap();
        assert_eq!(user_version(&path), 13);
        let has: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'serial_macros'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has, 0, "serial_macros is new in version 14");
        c.execute(
            "INSERT INTO settings(key, value, updated_at) VALUES ('font_size', '18.0', 1)",
            [],
        )
        .unwrap();
    }
    let s = Store::open(&path).unwrap();
    assert_eq!(s.schema_version().unwrap(), migrations::latest_version());
    assert_eq!(s.settings().unwrap().font_size, 18.0, "old data kept");
    assert!(s.list_serial_macros(None).unwrap().is_empty());
    let created = s
        .create_serial_macro(&nekoterm_store::SerialMacroInput {
            name: "Modbus Read".into(),
            kind: nekoterm_store::SerialMacroKind::Hex,
            payload: "01 03 00 00 00 0A".into(),
            suffix: nekoterm_store::SerialMacroSuffix::Crc16Modbus,
            bookmark_id: None,
            sort_order: 0,
        })
        .unwrap();
    assert_eq!(created.name, "Modbus Read");
    drop(s);

    let s = Store::open(&path).unwrap();
    assert_eq!(s.list_serial_macros(None).unwrap().len(), 1);
}
