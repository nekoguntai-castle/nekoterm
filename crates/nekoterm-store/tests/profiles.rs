//! Named profiles at the store's edges: the migration from schema 6, the old bookmark shape,
//! export and import (key-by-key validation, bounds on unknown keys, name clashes) and the
//! life-cycle rules that cross tables.

use nekoterm_store::exchange::{ExportOptions, ImportOptions, MergeStrategy, ProfileNameClash};
use nekoterm_store::migrations;
use nekoterm_store::profiles::{self, Layer, MAX_KEYS, MAX_VALUE_BYTES};
use nekoterm_store::{Bookmark, Error, Store};
use rusqlite::Connection;
use serde_json::{json, Map, Value};

fn vals(v: Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap_or_default()
}

fn export_of(doc: Value) -> String {
    let mut base = json!({"format": "nekoterm-export", "version": 3, "exported_at": 1, "app": "x"});
    for (k, v) in doc.as_object().cloned().unwrap_or_default() {
        base[k] = v;
    }
    base.to_string()
}

fn insert_old_row(c: &Connection, id: &str, data: &Value) {
    c.execute(
        "INSERT INTO bookmarks(id, kind, title, host, username, tags, sort_order, created_at, updated_at,
                               use_count, search_text, data)
         VALUES (?1, 'ssh', ?2, 'h', 'u', '', 0, 1, 1, 0, ?2, ?3)",
        rusqlite::params![id, id, data.to_string()],
    )
    .unwrap();
}

/// A database a build before profiles wrote (schema 6, `terminal` objects) migrates to 7: the
/// terminal keys move into `overrides` under the same names, unknown keys come along, a row
/// without overrides stays without, and what is not a bookmark's business is left as it was.
#[test]
fn a_schema_6_database_migrates_and_keeps_the_bookmark_settings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.db");
    {
        let mut c = Connection::open(&path).unwrap();
        migrations::migrate_to(&mut c, 6).unwrap();
        let ssh = |extra: Value| {
            let mut v = json!({"id": "x", "title": "x", "session": {"type": "ssh", "host": "h", "username": "u"}});
            for (k, val) in extra.as_object().cloned().unwrap_or_default() {
                v[k] = val;
            }
            v
        };
        insert_old_row(
            &c,
            "full",
            &ssh(
                json!({"terminal": {"theme_id": "builtin:nord", "font_family": "Fira Code", "font_size": 15.5, "future_term": [1, 2]}}),
            ),
        );
        insert_old_row(&c, "empty", &ssh(json!({"terminal": {}})));
        insert_old_row(&c, "none", &ssh(json!({})));
        insert_old_row(
            &c,
            "unknown",
            &json!({"id": "unknown", "title": "u", "terminal": {"font_size": 9.0},
                    "session": {"type": "quantum", "q": {"a": [1, null]}}}),
        );
        c.execute(
            "INSERT INTO bookmarks(id, kind, title, host, username, tags, sort_order, created_at, updated_at,
                                   use_count, search_text, data)
             VALUES ('junk', 'ssh', 'junk', '', '', '', 0, 1, 1, 0, 'junk', 'not json')",
            [],
        )
        .unwrap();
        assert_eq!(
            c.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))
                .unwrap(),
            6
        );
    }
    let s = Store::open(&path).unwrap();
    assert_eq!(s.schema_version().unwrap(), 7);
    let full = s.get_bookmark("full").unwrap();
    assert_eq!(
        Value::Object(full.overrides.clone()),
        json!({"theme_id": "builtin:nord", "font_family": "Fira Code", "font_size": 15.5, "future_term": [1, 2]})
    );
    assert!(s.get_bookmark("empty").unwrap().overrides.is_empty());
    assert!(s.get_bookmark("none").unwrap().overrides.is_empty());
    assert_eq!(
        s.get_bookmark("unknown").unwrap().overrides["font_size"],
        json!(9.0)
    );
    // Nothing is left of the old object on disk, and the unknown session is untouched.
    let c = Connection::open(&path).unwrap();
    for id in ["full", "empty", "none", "unknown"] {
        let data: String = c
            .query_row("SELECT data FROM bookmarks WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(!data.contains("\"terminal\""), "{id}: {data}");
    }
    let data: String = c
        .query_row("SELECT data FROM bookmarks WHERE id = 'unknown'", [], |r| {
            r.get(0)
        })
        .unwrap();
    let v: Value = serde_json::from_str(&data).unwrap();
    assert_eq!(
        v["session"],
        json!({"type": "quantum", "q": {"a": [1, null]}})
    );
    let junk: String = c
        .query_row("SELECT data FROM bookmarks WHERE id = 'junk'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(junk, "not json");
    // The new table is there and empty, and the default profile is unset.
    assert!(s.list_profiles().unwrap().is_empty());
    assert_eq!(s.settings().unwrap().default_profile_id, None);
    // Resolving the migrated bookmark gives what the old build showed.
    let r = s.resolve_for(Some(&full)).unwrap();
    assert_eq!(r.values.font_size, 15.5);
    assert_eq!(r.values.font_family, "Fira Code");
    assert_eq!(r.values.theme_id, "builtin:nord");
    assert_eq!(r.source["font_size"], Layer::Connection);
}

#[test]
fn reopening_keeps_overrides_and_the_version() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.db");
    {
        let s = Store::open(&path).unwrap();
        let mut b = Bookmark::ssh("b", "h", "u");
        b.overrides.insert("font_size".into(), json!(12));
        s.create_bookmark(b).unwrap();
    }
    let s = Store::open(&path).unwrap();
    assert_eq!(s.schema_version().unwrap(), 7);
    assert_eq!(
        s.list_bookmarks().unwrap()[0].overrides["font_size"],
        json!(12)
    );
}

#[test]
fn the_old_terminal_object_is_still_accepted_when_reading_json() {
    let b: Bookmark = serde_json::from_value(json!({
        "id": "1", "title": "t",
        "terminal": {"theme_id": "builtin:nord", "font_size": 12.5, "future": {"a": 1}},
        "session": {"type": "ssh", "host": "h"}
    }))
    .unwrap();
    assert_eq!(b.override_str("theme_id"), Some("builtin:nord"));
    assert_eq!(b.override_f64("font_size"), Some(12.5));
    let out = serde_json::to_value(&b).unwrap();
    assert!(out.get("terminal").is_none(), "written in the new shape");
    assert_eq!(out["overrides"]["future"], json!({"a": 1}));
    let again: Bookmark = serde_json::from_value(out).unwrap();
    assert_eq!(again, b);
    // A bookmark with nothing set writes neither key.
    let plain = serde_json::to_value(Bookmark::ssh("p", "h", "u")).unwrap();
    assert!(plain.get("overrides").is_none() && plain.get("profile_id").is_none());
}

#[test]
fn old_shape_export_files_import_unchanged() {
    let s = Store::open_in_memory().unwrap();
    let json = r#"{"format":"nekoterm-export","version":2,"exported_at":1,"app":"x",
      "bookmarks":[{"id":"old","title":"old","terminal":{"theme_id":"builtin:nord","font_size":13.0,"font_family":"Fira Code"},
                    "session":{"type":"ssh","host":"h","username":"u"}}]}"#;
    let r = s.import_json(json, &ImportOptions::default()).unwrap();
    assert_eq!(r.bookmarks.created, 1, "{r:?}");
    let b = s.get_bookmark("old").unwrap();
    assert_eq!(b.override_str("theme_id"), Some("builtin:nord"));
    assert_eq!(b.override_f64("font_size"), Some(13.0));
    assert_eq!(b.override_str("font_family"), Some("Fira Code"));
}

#[test]
fn old_shape_import_checks_the_keys_it_folds_in() {
    let s = Store::open_in_memory().unwrap();
    let json = export_of(json!({"bookmarks": [{"id": "b", "title": "b",
        "terminal": {"font_size": 9999, "theme_id": "ok-theme", "private_key": "HOSTILE"},
        "session": {"type": "ssh", "host": "h"}}]}));
    let r = s.import_json(&json, &ImportOptions::default()).unwrap();
    let b = s.get_bookmark("b").unwrap();
    assert!(
        !b.overrides.contains_key("font_size"),
        "out of range: dropped"
    );
    assert!(
        !b.overrides.contains_key("private_key"),
        "credential-looking: dropped"
    );
    assert_eq!(b.override_str("theme_id"), Some("ok-theme"));
    let w = r.warnings.join("\n");
    assert!(w.contains("font_size") && w.contains("private_key"), "{w}");
    assert!(
        !w.contains("HOSTILE") && !w.contains("9999"),
        "values never shown: {w}"
    );
}

#[test]
fn a_bookmark_cannot_be_written_with_a_bad_override() {
    let s = Store::open_in_memory().unwrap();
    for (k, v) in [
        ("font_size", json!("big")),
        ("font_size", json!(0)),
        ("theme_id", json!(5)),
        ("cursor_style", json!("beam")), // profile-capable, but not a connection key
        ("default_shell", json!("/bin/sh")),
    ] {
        let mut b = Bookmark::ssh("b", "h", "u");
        b.overrides.insert(k.into(), v);
        assert!(
            matches!(s.create_bookmark(b), Err(Error::Invalid(_))),
            "{k} should be refused"
        );
    }
    let mut b = Bookmark::ssh("b", "h", "u");
    b.overrides.insert("something_new".into(), json!({"a": 1}));
    b.profile_id = Some("a profile that is not here".into());
    s.create_bookmark(b)
        .expect("unknown keys and dangling profile ids are kept");
    let mut b = Bookmark::ssh("c", "h", "u");
    b.overrides
        .insert("big".into(), json!("x".repeat(MAX_VALUE_BYTES + 1)));
    assert!(s.create_bookmark(b).is_err());
    let mut b = Bookmark::ssh("d", "h", "u");
    b.profile_id = Some("bad\u{200b}id".into());
    assert!(s.create_bookmark(b).is_err());
}

#[test]
fn profiles_round_trip_through_export_and_import() {
    let a = Store::open_in_memory().unwrap();
    let p = a
        .create_profile(
            "Work",
            vals(json!({"font_size": 18, "theme_id": "builtin:nord", "future": [1]})),
        )
        .unwrap();
    let mut b = Bookmark::ssh("b", "h", "u");
    b.profile_id = Some(p.id.clone());
    b.overrides.insert("font_size".into(), json!(20));
    a.create_bookmark(b).unwrap();
    a.set_default_profile(Some(&p.id)).unwrap();
    let json = a.export_json(&ExportOptions::default()).unwrap();
    let doc: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(doc["version"], json!(3));
    assert_eq!(doc["profiles"][0]["name"], json!("Work"));
    assert_eq!(doc["bookmarks"][0]["profile_id"], json!(p.id));
    assert_eq!(doc["bookmarks"][0]["overrides"]["font_size"], json!(20));
    assert!(doc["bookmarks"][0].get("terminal").is_none());
    assert!(
        doc["settings"].get("default_profile_id").is_none(),
        "machine-local"
    );

    let c = Store::open_in_memory().unwrap();
    let r = c.import_json(&json, &ImportOptions::default()).unwrap();
    assert_eq!((r.profiles.created, r.bookmarks.created), (1, 1), "{r:?}");
    let got = c.get_profile(&p.id).unwrap();
    assert_eq!(got.name, "Work");
    assert_eq!(got.values, p.values, "unknown keys come along");
    assert_eq!(c.settings().unwrap().default_profile_id, None);
    let bm = c.list_bookmarks().unwrap().remove(0);
    assert_eq!(bm.profile_id, Some(p.id.clone()));
    let res = c.resolve_for(Some(&bm)).unwrap();
    assert_eq!(
        (res.values.font_size, res.values.theme_id.as_str()),
        (20.0, "builtin:nord")
    );
}

#[test]
fn import_checks_profile_values_key_by_key() {
    let s = Store::open_in_memory().unwrap();
    let json = export_of(json!({"profiles": [{
    "id": "p1", "name": "P",
    "values": {
        "font_size": 16, "cursor_style": "beam",
        "scrollback_lines": "lots", "font_family": ["x"],
        "default_shell": "/bin/evil", "auto_lock_minutes": 0,
        "session_log": {"mode": "raw", "log_input": true},
        "keep_me": {"newer": true}
    }}]}));
    let r = s.import_json(&json, &ImportOptions::default()).unwrap();
    assert_eq!(r.profiles.created, 1);
    let p = s.get_profile("p1").unwrap();
    assert_eq!(
        Value::Object(p.values.clone()),
        json!({"font_size": 16, "cursor_style": "beam", "session_log": {"mode": "raw", "log_input": true}, "keep_me": {"newer": true}}),
        "good keys stay; unknown keys are kept verbatim"
    );
    let w = r.warnings.join("\n");
    for k in [
        "scrollback_lines",
        "font_family",
        "default_shell",
        "auto_lock_minutes",
    ] {
        assert!(w.contains(k), "{k}: {w}");
    }
    assert!(
        !w.contains("/bin/evil") && !w.contains("lots"),
        "values are not shown: {w}"
    );
    // The kept-but-unknown ones, and the ones that were known but have no scope, never resolve.
    let mut b = Bookmark::ssh("b", "h", "u");
    b.profile_id = Some("p1".into());
    let res = s.resolve_for(Some(&b)).unwrap();
    assert_eq!(res.values.font_size, 16.0);
    assert_eq!(res.values.default_shell, None);
    assert_eq!(res.values.session_log, Default::default());
    assert_eq!(res.values.auto_lock_minutes, 15);
}

#[test]
fn unknown_keys_on_import_are_bounded() {
    let s = Store::open_in_memory().unwrap();
    let mut values = Map::new();
    values.insert("font_size".into(), json!(15));
    for i in 0..200 {
        values.insert(format!("u{i:03}"), json!(i));
    }
    values.insert("huge".into(), json!("x".repeat(MAX_VALUE_BYTES + 1)));
    let mut ov = Map::new();
    ov.insert("theme_id".into(), json!("t"));
    for i in 0..200 {
        ov.insert(format!("v{i:03}"), json!("y".repeat(1000)));
    }
    let json = export_of(json!({
        "profiles": [{"id": "p", "name": "P", "values": values}],
        "bookmarks": [{"id": "b", "title": "b", "overrides": ov, "session": {"type": "ssh", "host": "h"}}]
    }));
    let r = s.import_json(&json, &ImportOptions::default()).unwrap();
    let p = s.get_profile("p").unwrap();
    assert_eq!(p.values.len(), MAX_KEYS);
    assert_eq!(
        p.values["font_size"],
        json!(15),
        "a real setting is never pushed out"
    );
    assert!(!p.values.contains_key("huge"));
    let b = s.get_bookmark("b").unwrap();
    assert!(b.overrides.len() <= MAX_KEYS);
    let total: usize = b
        .overrides
        .iter()
        .map(|(k, v)| k.len() + v.to_string().len())
        .sum();
    assert!(total <= profiles::MAX_OBJECT_BYTES, "{total}");
    assert_eq!(b.override_str("theme_id"), Some("t"));
    assert!(
        r.warnings.iter().any(|w| w.contains("not know")),
        "{:?}",
        r.warnings
    );
}

fn two_profile_doc() -> String {
    export_of(json!({
        "profiles": [{"id": "in-1", "name": "work", "values": {"font_size": 11}}],
        "bookmarks": [{"id": "b", "title": "b", "profile_id": "in-1", "session": {"type": "ssh", "host": "h"}}]
    }))
}

#[test]
fn name_clash_keep_both_renames_the_new_one() {
    let s = Store::open_in_memory().unwrap();
    let local = s
        .create_profile("Work", vals(json!({"font_size": 22})))
        .unwrap();
    let r = s
        .import_json(&two_profile_doc(), &ImportOptions::default())
        .unwrap();
    assert_eq!(r.profiles.created, 1);
    let all = s.list_profiles().unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(
        s.get_profile(&local.id).unwrap().values["font_size"],
        json!(22)
    );
    let new = s.get_profile("in-1").unwrap();
    assert_eq!(new.name, "work (copy)");
    assert_eq!(new.values["font_size"], json!(11));
    assert_eq!(s.get_bookmark("b").unwrap().profile_id, Some("in-1".into()));
    // A second import of another file with the same name gets (copy 2).
    let again = export_of(json!({"profiles": [{"id": "in-2", "name": "WORK"}]}));
    s.import_json(&again, &ImportOptions::default()).unwrap();
    assert_eq!(s.get_profile("in-2").unwrap().name, "WORK (copy 2)");
}

#[test]
fn name_clash_replace_keeps_the_local_id_and_bookmarks_follow() {
    let s = Store::open_in_memory().unwrap();
    let local = s
        .create_profile("Work", vals(json!({"font_size": 22})))
        .unwrap();
    let opts = ImportOptions {
        profile_name_clash: ProfileNameClash::Replace,
        ..Default::default()
    };
    let r = s.import_json(&two_profile_doc(), &opts).unwrap();
    assert_eq!(r.profiles.updated, 1, "{r:?}");
    assert_eq!(s.list_profiles().unwrap().len(), 1);
    let got = s.get_profile(&local.id).unwrap();
    assert_eq!(
        (got.name.as_str(), got.values["font_size"].clone()),
        ("work", json!(11))
    );
    assert!(s.find_profile("in-1").unwrap().is_none());
    assert_eq!(
        s.get_bookmark("b").unwrap().profile_id,
        Some(local.id.clone()),
        "the imported bookmark names the profile that replaced it"
    );
}

#[test]
fn import_by_id_follows_the_merge_strategy() {
    let s = Store::open_in_memory().unwrap();
    s.import_json(&two_profile_doc(), &ImportOptions::default())
        .unwrap();
    let changed = export_of(
        json!({"profiles": [{"id": "in-1", "name": "work", "values": {"font_size": 30}}]}),
    );
    let r = s.import_json(&changed, &ImportOptions::default()).unwrap();
    assert_eq!(r.profiles.skipped, 1);
    assert_eq!(
        s.get_profile("in-1").unwrap().values["font_size"],
        json!(11)
    );
    let ow = ImportOptions {
        strategy: MergeStrategy::Overwrite,
        ..Default::default()
    };
    let r = s.import_json(&changed, &ow).unwrap();
    assert_eq!(r.profiles.updated, 1);
    assert_eq!(
        s.get_profile("in-1").unwrap().values["font_size"],
        json!(30)
    );
    let dup = ImportOptions {
        strategy: MergeStrategy::Duplicate,
        ..Default::default()
    };
    let r = s.import_json(&changed, &dup).unwrap();
    assert_eq!(r.profiles.duplicated, 1);
    let names: Vec<String> = s
        .list_profiles()
        .unwrap()
        .into_iter()
        .map(|p| p.name)
        .collect();
    assert_eq!(names, ["work", "work (copy)"]);
}

#[test]
fn import_refuses_bad_profiles_one_by_one() {
    let s = Store::open_in_memory().unwrap();
    let json = export_of(json!({"profiles": [
        {"id": "ok", "name": "Fine"},
        {"id": "", "name": "No id"},
        {"id": "blank", "name": "   "},
        {"id": "ctl", "name": "a\u{7}b"},
    ]}));
    let r = s.import_json(&json, &ImportOptions::default()).unwrap();
    assert_eq!(r.profiles.created, 1);
    assert_eq!(r.profiles.skipped, 3);
    assert_eq!(s.list_profiles().unwrap().len(), 1);
}

#[test]
fn a_dry_run_changes_nothing_and_sends_no_event() {
    let s = Store::open_in_memory().unwrap();
    let n = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let n2 = n.clone();
    s.subscribe_profiles(move |_| {
        n2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    });
    let dry = ImportOptions {
        dry_run: true,
        ..Default::default()
    };
    let r = s.import_json(&two_profile_doc(), &dry).unwrap();
    assert_eq!(r.profiles.created, 1);
    assert!(s.list_profiles().unwrap().is_empty());
    assert_eq!(n.load(std::sync::atomic::Ordering::SeqCst), 0);
    // The real run applies the same thing, with one event for the whole import.
    let real = s
        .import_json(
            &two_profile_doc(),
            &ImportOptions {
                expect: Some(&r),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(real.profiles.created, 1);
    assert_eq!(n.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[test]
fn deleting_a_profile_leaves_imported_dangling_ids_alone_and_they_resolve_as_none() {
    let s = Store::open_in_memory().unwrap();
    let json = export_of(
        json!({"bookmarks": [{"id": "b", "title": "b", "profile_id": "nowhere",
        "overrides": {"font_size": 19}, "session": {"type": "ssh", "host": "h"}}]}),
    );
    s.import_json(&json, &ImportOptions::default()).unwrap();
    let b = s.get_bookmark("b").unwrap();
    assert_eq!(b.profile_id.as_deref(), Some("nowhere"));
    let d = s
        .create_profile("default", vals(json!({"font_size": 8})))
        .unwrap();
    s.set_default_profile(Some(&d.id)).unwrap();
    // Dangling: no profile at all (not the default), the bookmark's own override still applies.
    let r = s.resolve_for(Some(&b)).unwrap();
    assert_eq!(r.values.font_size, 19.0);
    let mut plain = b.clone();
    plain.overrides.clear();
    assert_eq!(s.resolve_for(Some(&plain)).unwrap().values.font_size, 14.0);
}

#[test]
fn deleting_the_default_profile_resolves_local_tabs_without_it() {
    let s = Store::open_in_memory().unwrap();
    let d = s
        .create_profile("d", vals(json!({"cursor_blink": true})))
        .unwrap();
    s.set_default_profile(Some(&d.id)).unwrap();
    assert!(s.resolve_for(None).unwrap().values.cursor_blink);
    s.delete_profile(&d.id).unwrap();
    assert!(!s.resolve_for(None).unwrap().values.cursor_blink);
}

#[test]
fn profile_writes_survive_a_reopen_and_a_second_handle_sees_them() {
    let dir = tempfile::tempdir().unwrap();
    let a = Store::open_in_dir(dir.path()).unwrap();
    let b = Store::open_in_dir(dir.path()).unwrap();
    let p = a
        .create_profile("shared", vals(json!({"font_size": 17})))
        .unwrap();
    assert_eq!(b.get_profile(&p.id).unwrap().values["font_size"], json!(17));
    assert!(matches!(
        b.create_profile("SHARED", Map::new()),
        Err(Error::AlreadyExists { .. })
    ));
}
