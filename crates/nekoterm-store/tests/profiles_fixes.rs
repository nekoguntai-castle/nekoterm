//! Regression tests for the review of the profiles store layer (each one failed before its fix).

use nekoterm_store::exchange::{ImportOptions, MergeStrategy, ProfileNameClash};
use nekoterm_store::migrations;
use nekoterm_store::profiles::MAX_KEYS;
use nekoterm_store::{Bookmark, Store};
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
         VALUES (?1, 'ssh', ?1, 'h', 'u', '', 0, 1, 1, 0, ?1, ?2)",
        rusqlite::params![id, data.to_string()],
    )
    .unwrap();
}

/// Old builds stored whatever the editor sent: a font size of 0 or 300, any number of extra keys,
/// any size. Migration output must pass the same validation a write applies, or the first touch,
/// move or bulk edit of such a bookmark would fail for good.
#[test]
fn migrated_bookmarks_pass_the_validation_every_later_write_applies() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.db");
    let mut many = Map::new();
    for i in 0..70 {
        many.insert(format!("extra{i:02}"), json!(i));
    }
    many.insert("theme_id".into(), json!("builtin:nord"));
    {
        let mut c = Connection::open(&path).unwrap();
        migrations::migrate_to(&mut c, 6).unwrap();
        let row = |id: &str, terminal: Value| {
            json!({"id": id, "title": id, "terminal": terminal,
                   "session": {"type": "ssh", "host": "h", "username": "u"}})
        };
        insert_old_row(
            &c,
            "zero",
            &row("zero", json!({"font_size": 0, "theme_id": "builtin:nord"})),
        );
        insert_old_row(
            &c,
            "big",
            &row(
                "big",
                json!({"font_size": 300, "huge": "x".repeat(5000), "keep": 1}),
            ),
        );
        insert_old_row(&c, "many", &row("many", Value::Object(many)));
    }
    let s = Store::open(&path).unwrap();
    let ids: Vec<String> = ["zero", "big", "many"].map(String::from).to_vec();
    for id in &ids {
        s.touch_bookmark(id)
            .unwrap_or_else(|e| panic!("touch {id}: {e}"));
    }
    s.bulk_move(&ids, None).unwrap();
    s.bulk_update(&ids, |b| b.description = "edited".into())
        .unwrap();
    let zero = s.get_bookmark("zero").unwrap();
    assert!(!zero.overrides.contains_key("font_size"));
    assert_eq!(zero.override_str("theme_id"), Some("builtin:nord"));
    let big = s.get_bookmark("big").unwrap();
    assert!(!big.overrides.contains_key("font_size") && !big.overrides.contains_key("huge"));
    assert_eq!(big.overrides["keep"], json!(1));
    assert!(s.get_bookmark("many").unwrap().overrides.len() <= MAX_KEYS);
}

/// Duplicate means a copy. With the name-clash choice Replace it used to overwrite the original,
/// because the clash lookup found the very profile being duplicated.
#[test]
fn duplicate_makes_a_copy_and_leaves_the_original_alone() {
    let s = Store::open_in_memory().unwrap();
    let local = s
        .create_profile("Work", vals(json!({"font_size": 22})))
        .unwrap();
    let json = export_of(json!({"profiles": [
        {"id": local.id, "name": "Work", "values": {"font_size": 11}}]}));
    for clash in [ProfileNameClash::Replace, ProfileNameClash::KeepBoth] {
        let opts = ImportOptions {
            strategy: MergeStrategy::Duplicate,
            profile_name_clash: clash,
            ..Default::default()
        };
        let r = s.import_json(&json, &opts).unwrap();
        assert_eq!(r.profiles.duplicated, 1, "{clash:?}: {r:?}");
        assert_eq!(r.profiles.updated, 0, "{clash:?}");
        let orig = s.get_profile(&local.id).unwrap();
        assert_eq!(orig.values["font_size"], json!(22), "{clash:?}");
        assert_eq!(orig.name, "Work");
    }
    let names: Vec<String> = s
        .list_profiles()
        .unwrap()
        .into_iter()
        .map(|p| p.name)
        .collect();
    assert_eq!(names, ["Work", "Work (copy)", "Work (copy 2)"]);
}

/// Updating a profile by id never renames it to "(copy)": a name another profile has is simply
/// not taken, the values still update, and a warning says so.
#[test]
fn updating_by_id_under_keep_both_never_renames_to_copy() {
    let s = Store::open_in_memory().unwrap();
    let a = s.create_profile("Work", Map::new()).unwrap();
    let _b = s.create_profile("Other", Map::new()).unwrap();
    let json = export_of(json!({"profiles": [
        {"id": a.id, "name": "other", "values": {"font_size": 12}}]}));
    let opts = ImportOptions {
        strategy: MergeStrategy::Overwrite,
        ..Default::default()
    };
    let r = s.import_json(&json, &opts).unwrap();
    let got = s.get_profile(&a.id).unwrap();
    assert_eq!(got.name, "Work", "{r:?}");
    assert_eq!(got.values["font_size"], json!(12));
    assert!(
        r.warnings.iter().any(|w| w.contains("name")),
        "{:?}",
        r.warnings
    );
    assert_eq!(s.list_profiles().unwrap().len(), 2);
}

/// An import that changes nothing about a profile is not an update and sends no event.
#[test]
fn an_unchanged_profile_in_an_overwrite_import_is_skipped_and_silent() {
    let s = Store::open_in_memory().unwrap();
    let p = s
        .create_profile("Work", vals(json!({"font_size": 12})))
        .unwrap();
    let n = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let n2 = n.clone();
    s.subscribe_profiles(move |_| {
        n2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    });
    let json = export_of(json!({"profiles": [
        {"id": p.id, "name": "Work", "values": {"font_size": 12}}]}));
    let opts = ImportOptions {
        strategy: MergeStrategy::Overwrite,
        ..Default::default()
    };
    let r = s.import_json(&json, &opts).unwrap();
    assert_eq!((r.profiles.updated, r.profiles.skipped), (0, 1), "{r:?}");
    assert_eq!(n.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(s.get_profile(&p.id).unwrap().updated_at, p.updated_at);
}

/// A newer build may write a key this build does not allow at a layer, or a value outside this
/// build's range. Unchanged keys are kept verbatim and never block a write; a new bad key does.
#[test]
fn a_key_written_by_a_newer_build_does_not_make_the_row_unwritable() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open_in_dir(dir.path()).unwrap();
    let b = s.create_bookmark(Bookmark::ssh("b", "h", "u")).unwrap();
    let p = s.create_profile("p", Map::new()).unwrap();
    {
        let c = Connection::open(dir.path().join("nekoterm.db")).unwrap();
        let data: String = c
            .query_row("SELECT data FROM bookmarks WHERE id = ?1", [&b.id], |r| {
                r.get(0)
            })
            .unwrap();
        let mut v: Value = serde_json::from_str(&data).unwrap();
        v["overrides"] = json!({"cursor_style": "beam", "font_size": 9999, "future": {"a": 1}});
        c.execute(
            "UPDATE bookmarks SET data = ?2 WHERE id = ?1",
            rusqlite::params![b.id, v.to_string()],
        )
        .unwrap();
        c.execute(
            "UPDATE profiles SET data = ?2 WHERE id = ?1",
            rusqlite::params![
                p.id,
                json!({"font_size": 9999, "default_shell": "x"}).to_string()
            ],
        )
        .unwrap();
    }
    s.touch_bookmark(&b.id).unwrap();
    s.bulk_move(std::slice::from_ref(&b.id), None).unwrap();
    let mut edited = s.get_bookmark(&b.id).unwrap();
    edited.description = "d".into();
    edited.overrides.insert("theme_id".into(), json!("t"));
    let saved = s.update_bookmark(&edited).unwrap();
    assert_eq!(
        saved.overrides["cursor_style"],
        json!("beam"),
        "kept verbatim"
    );
    assert_eq!(saved.overrides["font_size"], json!(9999));
    // The resolver still skips them.
    let r = s.resolve_for(Some(&saved)).unwrap();
    assert_eq!(r.values.font_size, 14.0);
    assert_eq!(r.values.cursor_style, Default::default());
    // A new bad value is refused.
    let mut bad = saved.clone();
    bad.overrides.insert("font_size".into(), json!(9998));
    assert!(s.update_bookmark(&bad).is_err());
    // The same for a profile: unrelated edits work, a new bad value does not.
    s.set_profile_value(&p.id, "cursor_blink", Some(json!(true)))
        .unwrap();
    let kept = s.get_profile(&p.id).unwrap();
    assert_eq!(kept.values["font_size"], json!(9999));
    assert_eq!(kept.values["default_shell"], json!("x"));
    assert!(s
        .set_profile_value(&p.id, "scrollback_lines", Some(json!(-1)))
        .is_err());
}

/// A bookmark naming a profile that is not there (an import, a sync) uses the default profile,
/// exactly as one that names none (`docs/profiles-proposal.md`, sections 2 and 5).
#[test]
fn a_dangling_profile_id_resolves_as_the_default_profile() {
    let s = Store::open_in_memory().unwrap();
    let json = export_of(
        json!({"bookmarks": [{"id": "b", "title": "b", "profile_id": "nowhere",
        "overrides": {"font_size": 19}, "session": {"type": "ssh", "host": "h"}}]}),
    );
    s.import_json(&json, &ImportOptions::default()).unwrap();
    let b = s.get_bookmark("b").unwrap();
    assert_eq!(b.profile_id.as_deref(), Some("nowhere"));
    let d = s
        .create_profile(
            "default",
            vals(json!({"font_size": 8, "cursor_blink": true})),
        )
        .unwrap();
    s.set_default_profile(Some(&d.id)).unwrap();
    let r = s.resolve_for(Some(&b)).unwrap();
    assert_eq!(r.values.font_size, 19.0, "the bookmark's own override wins");
    assert!(
        r.values.cursor_blink,
        "and the rest comes from the default profile"
    );
    let mut plain = b.clone();
    plain.overrides.clear();
    assert_eq!(s.resolve_for(Some(&plain)).unwrap().values.font_size, 8.0);
}

/// Deleting the default profile: the settings cache (root) and anything holding the setting must
/// hear it. A revert of the settings window never writes `default_profile_id`: it has no control.
#[test]
fn deleting_the_default_profile_tells_settings_subscribers() {
    let s = Store::open_in_memory().unwrap();
    let p = s.create_profile("p", Map::new()).unwrap();
    s.set_default_profile(Some(&p.id)).unwrap();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Vec<String>>::new()));
    let s2 = seen.clone();
    s.subscribe_settings(move |c| s2.lock().unwrap().push(c.keys.clone()));
    s.delete_profile(&p.id).unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        vec![vec!["default_profile_id".to_string()]]
    );
    // Deleting a profile that is not the default sends no settings event.
    let q = s.create_profile("q", Map::new()).unwrap();
    s.delete_profile(&q.id).unwrap();
    assert_eq!(seen.lock().unwrap().len(), 1);
    // The settings window's revert cannot write the id back.
    let info = nekoterm_store::settings_registry::find("default_profile_id").unwrap();
    assert!(!info.is_resettable());
    let mut before = s.settings().unwrap();
    before.default_profile_id = Some(p.id.clone());
    let now = s.settings().unwrap();
    assert!(
        nekoterm_store::settings_registry::changed_between(&before, &now)
            .iter()
            .all(|i| i.key != "default_profile_id")
    );
}

/// The picture path of a profile is machine-local: it is not exported, and an import that updates
/// the profile must not delete the one on this machine.
#[test]
fn updating_a_profile_by_import_keeps_its_local_picture_path() {
    let s = Store::open_in_memory().unwrap();
    let p = s
        .create_profile(
            "Work",
            vals(json!({"font_size": 12, "ui.bg_image": "/pics/a.png"})),
        )
        .unwrap();
    let json = s.export_json(&Default::default()).unwrap();
    let mut doc: Value = serde_json::from_str(&json).unwrap();
    assert!(doc["profiles"][0]["values"].get("ui.bg_image").is_none());
    doc["profiles"][0]["values"]["font_size"] = json!(20);
    let opts = ImportOptions {
        strategy: MergeStrategy::Overwrite,
        profile_name_clash: ProfileNameClash::Replace,
        ..Default::default()
    };
    let r = s.import_json(&doc.to_string(), &opts).unwrap();
    assert_eq!(r.profiles.updated, 1, "{r:?}");
    let got = s.get_profile(&p.id).unwrap();
    assert_eq!(got.values.get("font_size"), Some(&json!(20)));
    assert_eq!(got.values.get("ui.bg_image"), Some(&json!("/pics/a.png")));
}

/// "No picture" (an empty value) is a choice that says "not the Settings picture"; it travels
/// with the profile, and it is not a path, so it is not machine-local.
#[test]
fn an_explicit_no_picture_survives_export_and_import() {
    let a = Store::open_in_memory().unwrap();
    let p = a
        .create_profile("Plain", vals(json!({"ui.bg_image": ""})))
        .unwrap();
    let json = a.export_json(&Default::default()).unwrap();
    let doc: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(doc["profiles"][0]["values"]["ui.bg_image"], json!(""));
    let b = Store::open_in_memory().unwrap();
    let r = b.import_json(&json, &ImportOptions::default()).unwrap();
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    assert_eq!(
        b.get_profile(&p.id).unwrap().values.get("ui.bg_image"),
        Some(&json!(""))
    );
    // Updating by import: the explicit "no picture" replaces a local path.
    let c = Store::open_in_memory().unwrap();
    let q = c
        .create_profile("Plain", vals(json!({"ui.bg_image": "/pics/a.png"})))
        .unwrap();
    let mut doc = doc;
    doc["profiles"][0]["id"] = json!(q.id);
    let opts = ImportOptions {
        strategy: MergeStrategy::Overwrite,
        ..Default::default()
    };
    c.import_json(&doc.to_string(), &opts).unwrap();
    assert_eq!(
        c.get_profile(&q.id).unwrap().values.get("ui.bg_image"),
        Some(&json!(""))
    );
}
