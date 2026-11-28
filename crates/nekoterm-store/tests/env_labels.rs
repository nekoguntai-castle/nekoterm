//! Environment labels at the store's edges: the summary the sidebar reads, the folder setter,
//! export and import (key by key), and the profile value.

use nekoterm_store::env_label::{self, EXTRA_KEY, PROFILE_KEY, SETTING_KEY};
use nekoterm_store::exchange::{ExportOptions, ImportOptions, MergeStrategy};
use nekoterm_store::{Bookmark, Store};
use serde_json::{json, Map, Value};

fn export_text(doc: Value) -> String {
    let mut base = json!({"format": "nekoterm-export", "version": 3, "exported_at": 1, "app": "x"});
    for (k, v) in doc.as_object().cloned().unwrap_or_default() {
        base[k] = v;
    }
    base.to_string()
}

#[test]
fn a_bookmarks_label_reaches_the_summary_and_survives_an_edit() {
    let s = Store::open_in_memory().unwrap();
    let mut b = Bookmark::ssh("web", "h", "u");
    b.set_env_label(Some("production"));
    let b = s.create_bookmark(b).unwrap();
    let plain = s.create_bookmark(Bookmark::ssh("plain", "h", "u")).unwrap();
    let tree = s.tree().unwrap();
    let find = |id: &str| {
        tree.bookmarks
            .iter()
            .find(|x| x.id == id)
            .map(|x| x.env_label.clone())
    };
    assert_eq!(find(&b.id), Some(Some("production".into())));
    assert_eq!(find(&plain.id), Some(None));
    // Cleared again.
    let mut again = s.get_bookmark(&b.id).unwrap();
    assert_eq!(again.env_label(), Some("production"));
    again.set_env_label(None);
    s.update_bookmark(&again).unwrap();
    assert_eq!(s.tree().unwrap().bookmarks[0].env_label, None);
}

#[test]
fn a_folders_label_is_set_read_and_refused_when_malformed() {
    let s = Store::open_in_memory().unwrap();
    let g = s.create_group("prod hosts", None).unwrap();
    s.set_group_env_label(&g.id, Some("production")).unwrap();
    assert_eq!(s.get_group(&g.id).unwrap().env_label(), Some("production"));
    assert!(s.set_group_env_label(&g.id, Some("not valid")).is_err());
    assert_eq!(s.get_group(&g.id).unwrap().env_label(), Some("production"));
    s.set_group_env_label(&g.id, None).unwrap();
    assert_eq!(s.get_group(&g.id).unwrap().env_label(), None);
    assert!(s.set_group_env_label("missing", Some("staging")).is_err());
}

#[test]
fn labels_travel_in_an_export_and_come_back_checked() {
    let a = Store::open_in_memory().unwrap();
    let g = a.create_group("folder", None).unwrap();
    a.set_group_env_label(&g.id, Some("c-lab")).unwrap();
    let mut b = Bookmark::ssh("web", "h", "u");
    b.set_env_label(Some("staging"));
    a.create_bookmark(b).unwrap();
    a.update_settings(|c| {
        c.extra.insert(
            SETTING_KEY.into(),
            json!([{"id": "c-lab", "name": "Lab", "short": "LAB", "color": "#336699"}]),
        );
        c.extra.insert("ui.sidebar_width".into(), json!(300.0));
    })
    .unwrap();
    let text = a.export_json(&ExportOptions::default()).unwrap();
    let doc: Value = serde_json::from_str(&text).unwrap();
    assert!(doc["settings"].get(SETTING_KEY).is_some());
    assert!(
        doc["settings"].get("ui.sidebar_width").is_none(),
        "other ui keys stay home"
    );

    let c = Store::open_in_memory().unwrap();
    let report = c.import_json(&text, &ImportOptions::default()).unwrap();
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    assert_eq!(
        c.tree().unwrap().bookmarks[0].env_label.as_deref(),
        Some("staging")
    );
    let groups = c.list_groups().unwrap();
    assert_eq!(groups[0].env_label(), Some("c-lab"));
    let st = c.settings().unwrap();
    let all = env_label::labels(st.extra.get(SETTING_KEY));
    assert_eq!(env_label::find(&all, "c-lab").unwrap().name, "Lab");
}

#[test]
fn a_hostile_file_cannot_plant_a_bad_label_anywhere() {
    let doc = export_text(json!({
        "groups": [{"id": "g1", "name": "G", "env_label": {"x": 1}}],
        "bookmarks": [{
            "id": "b1", "title": "web", "env_label": "prod\u{202e}uction",
            "session": {"kind": "ssh", "host": "h", "username": "u"}
        }],
        "profiles": [{"id": "p1", "name": "P", "values": {PROFILE_KEY: "no good", "ui.tab_tint": "#112233"}}],
        "settings": {SETTING_KEY: [
            {"id": "c-ok", "name": "Fine", "short": "OK", "color": "#00aa00", "evil": 1},
            {"id": "c-bad", "name": "Bad", "color": "blue"},
            {"id": "production", "badge": false, "color": "#000000"}
        ]}
    }));
    let s = Store::open_in_memory().unwrap();
    let opts = ImportOptions {
        strategy: MergeStrategy::Overwrite,
        ..ImportOptions::default()
    };
    let r = s.import_json(&doc, &opts).unwrap();
    assert!(
        r.warnings.iter().any(|w| w.contains("environment label")),
        "{:?}",
        r.warnings
    );
    assert_eq!(s.get_bookmark("b1").unwrap().env_label(), None);
    assert!(!s.get_bookmark("b1").unwrap().extra.contains_key(EXTRA_KEY));
    assert_eq!(s.get_group("g1").unwrap().env_label(), None);
    let p = s.get_profile("p1").unwrap();
    assert!(!p.values.contains_key(PROFILE_KEY));
    assert_eq!(p.values.get("ui.tab_tint"), Some(&json!("#112233")));
    let stored = s
        .settings()
        .unwrap()
        .extra
        .get(SETTING_KEY)
        .cloned()
        .unwrap();
    // A file never changes a built-in's badge flag, so only the valid custom label is kept.
    assert_eq!(
        stored,
        json!([
            {"id": "c-ok", "name": "Fine", "short": "OK", "color": "#00aa00", "badge": true}
        ])
    );
}

#[test]
fn a_profile_keeps_a_good_label() {
    let s = Store::open_in_memory().unwrap();
    let mut v = Map::new();
    v.insert(PROFILE_KEY.into(), json!("development"));
    let p = s.create_profile("dev", v).unwrap();
    assert_eq!(
        s.get_profile(&p.id).unwrap().values.get(PROFILE_KEY),
        Some(&json!("development"))
    );
}

fn store_with_local_label() -> Store {
    let s = Store::open_in_memory().unwrap();
    s.update_settings(|c| {
        c.extra.insert(
            SETTING_KEY.into(),
            json!([
                {"id": "staging", "badge": false},
                {"id": "c-mine", "name": "Mine", "short": "MN", "color": "#112233", "badge": true}
            ]),
        );
    })
    .unwrap();
    let mut b = Bookmark::ssh("local host", "h", "u");
    b.set_env_label(Some("c-mine"));
    s.create_bookmark(b).unwrap();
    s
}

fn stored_labels(s: &Store) -> Vec<env_label::EnvLabel> {
    env_label::labels(s.settings().unwrap().extra.get(SETTING_KEY))
}

fn label_file() -> String {
    export_text(json!({
        "settings": {SETTING_KEY: [
            {"id": "staging", "badge": true},
            {"id": "production", "badge": false},
            {"id": "c-mine", "name": "Theirs", "short": "TH", "color": "#445566"},
            {"id": "c-new", "name": "New", "short": "NW", "color": "#778899"}
        ]}
    }))
}

#[test]
fn an_import_never_drops_or_rewrites_a_local_label() {
    for strategy in [
        MergeStrategy::Overwrite,
        MergeStrategy::Skip,
        MergeStrategy::Duplicate,
    ] {
        let s = store_with_local_label();
        let opts = ImportOptions {
            strategy,
            ..ImportOptions::default()
        };
        let r = s.import_json(&label_file(), &opts).unwrap();
        let all = stored_labels(&s);
        let mine = env_label::find(&all, "c-mine")
            .unwrap_or_else(|| panic!("{strategy:?}: the local label was dropped"));
        assert_eq!(mine.name, "Mine", "{strategy:?}: id collision keeps local");
        assert_eq!(
            env_label::find(&all, "c-new").map(|l| l.name.as_str()),
            Some("New"),
            "{strategy:?}: unknown label added"
        );
        assert!(
            !env_label::find(&all, "staging").unwrap().badge,
            "{strategy:?}: local badge flag"
        );
        assert!(
            env_label::find(&all, "production").unwrap().badge,
            "{strategy:?}: a file cannot switch a built-in's badge off"
        );
        assert!(
            r.warnings.iter().any(|w| w.contains("already exist")),
            "{strategy:?}: {:?}",
            r.warnings
        );
    }
}

#[test]
fn an_import_names_labels_that_nothing_defines() {
    let s = Store::open_in_memory().unwrap();
    let doc = export_text(json!({
        "groups": [{"id": "g1", "name": "G", "env_label": "c-gone"}],
        "bookmarks": [{
            "id": "b1", "title": "web", "env_label": "c-gone2",
            "session": {"kind": "ssh", "host": "h", "username": "u"}
        }],
        "profiles": [{"id": "p1", "name": "P", "values": {PROFILE_KEY: "c-gone3"}}],
    }));
    let r = s.import_json(&doc, &ImportOptions::default()).unwrap();
    let w = r
        .warnings
        .iter()
        .find(|w| w.contains("no definition"))
        .unwrap_or_else(|| panic!("no warning: {:?}", r.warnings));
    for id in ["c-gone", "c-gone2", "c-gone3"] {
        assert!(w.contains(id), "{w}");
    }
}

#[test]
fn the_summary_carries_the_bookmarks_profile_and_counts_label_uses() {
    let s = Store::open_in_memory().unwrap();
    let prof = s.create_profile("p", Map::new()).unwrap();
    let mut b = Bookmark::ssh("web", "h", "u");
    b.profile_id = Some(prof.id.clone());
    b.set_env_label(Some("c-lab"));
    s.create_bookmark(b).unwrap();
    s.create_bookmark(Bookmark::ssh("plain", "h", "u")).unwrap();
    let tree = s.tree().unwrap();
    let web = tree.bookmarks.iter().find(|b| b.title == "web").unwrap();
    let plain = tree.bookmarks.iter().find(|b| b.title == "plain").unwrap();
    assert_eq!(web.profile_id.as_deref(), Some(prof.id.as_str()));
    assert_eq!(plain.profile_id, None);

    let g = s.create_group("g", None).unwrap();
    s.set_group_env_label(&g.id, Some("c-lab")).unwrap();
    let mut v = Map::new();
    v.insert(PROFILE_KEY.into(), json!("c-lab"));
    s.create_profile("labelled", v).unwrap();
    assert_eq!(s.env_label_uses("c-lab").unwrap(), 3);
    assert_eq!(s.env_label_uses("c-other").unwrap(), 0);
}

#[test]
fn a_summary_ignores_a_label_or_profile_that_is_not_a_string() {
    let s = Store::open_in_memory().unwrap();
    for (i, bad) in [
        json!(7),
        json!({"x": 1}),
        json!(["production"]),
        json!(true),
    ]
    .into_iter()
    .enumerate()
    {
        let mut b = Bookmark::ssh(format!("odd{i}"), "h", "u");
        b.extra.insert(EXTRA_KEY.into(), bad);
        s.create_bookmark(b).unwrap();
    }
    let tree = s.tree().unwrap();
    assert_eq!(tree.bookmarks.len(), 4);
    for b in &tree.bookmarks {
        assert_eq!(b.env_label, None, "{}", b.title);
        assert_eq!(b.profile_id, None, "{}", b.title);
    }
}

#[test]
fn a_global_profile_level_label_counts_as_a_use() {
    let s = Store::open_in_memory().unwrap();
    s.update_settings(|c| {
        c.extra.insert(PROFILE_KEY.into(), json!("c-lab"));
    })
    .unwrap();
    assert_eq!(s.env_label_uses("c-lab").unwrap(), 1);
    assert_eq!(s.env_label_uses("c-other").unwrap(), 0);
}
