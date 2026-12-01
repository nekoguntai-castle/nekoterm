//! Quick commands in an export and an import: the round trip, duplicates by name, bounds, and the
//! rule that an imported command is unreviewed (and one whose text a file changes becomes so).

use nekoterm_store::exchange::{Action, ExportOptions, ImportOptions, ImportReport, MergeStrategy};
use nekoterm_store::quick_commands::MAX_COMMANDS;
use nekoterm_store::{QuickCommandInput, Store};

fn input(name: &str, text: &str) -> QuickCommandInput {
    QuickCommandInput {
        name: name.into(),
        text: text.into(),
        ..Default::default()
    }
}

fn import(s: &Store, json: &str, strategy: MergeStrategy) -> ImportReport {
    s.import_json(
        json,
        &ImportOptions {
            strategy,
            ..Default::default()
        },
    )
    .unwrap()
}

#[test]
fn round_trip_keeps_content_order_and_two_commands_with_one_name() {
    let a = Store::open_in_memory().unwrap();
    a.create_quick_command(&QuickCommandInput {
        enter: true,
        description: "d".into(),
        ..input("same", "one\ntwo")
    })
    .unwrap();
    a.create_quick_command(&input("same", "other")).unwrap();
    a.create_quick_command(&input("last", "x")).unwrap();
    let json = a.export_json(&ExportOptions::default()).unwrap();
    assert!(!json.contains("reviewed"), "the mark is not part of a file");

    let b = Store::open_in_memory().unwrap();
    let r = import(&b, &json, MergeStrategy::Skip);
    assert_eq!(r.quick_commands.created, 3);
    let (la, lb) = (
        a.list_quick_commands().unwrap(),
        b.list_quick_commands().unwrap(),
    );
    assert_eq!(lb.len(), 3);
    for (x, y) in la.iter().zip(&lb) {
        assert_eq!(
            (&x.id, &x.name, &x.text, x.enter, &x.description),
            (&y.id, &y.name, &y.text, y.enter, &y.description)
        );
        assert!(
            x.reviewed && !y.reviewed,
            "imported commands are unreviewed"
        );
    }
    // Importing again with Skip changes nothing; the mark the user then gives stays.
    b.mark_quick_command_reviewed(&lb[0].id, &lb[0].fingerprint())
        .unwrap();
    let r = import(&b, &json, MergeStrategy::Skip);
    assert_eq!(r.quick_commands.skipped, 3);
    assert!(b.get_quick_command(&lb[0].id).unwrap().reviewed);
}

#[test]
fn overwrite_clears_the_mark_only_when_the_content_changed() {
    let s = Store::open_in_memory().unwrap();
    let keep = s.create_quick_command(&input("keep", "same text")).unwrap();
    let edit = s.create_quick_command(&input("edit", "old text")).unwrap();
    let mut doc = s.export(&ExportOptions::default()).unwrap();
    for q in &mut doc.quick_commands {
        if q.id == edit.id {
            q.text = "rm -rf /tmp/x".into();
        }
        if q.id == keep.id {
            q.name = "keep renamed".into();
        }
    }
    let json = serde_json::to_string(&doc).unwrap();
    let r = import(&s, &json, MergeStrategy::Overwrite);
    assert_eq!(r.quick_commands.updated, 2);
    let k = s.get_quick_command(&keep.id).unwrap();
    assert_eq!(k.name, "keep renamed");
    assert!(k.reviewed, "same text and Enter flag: still reviewed");
    let e = s.get_quick_command(&edit.id).unwrap();
    assert!(!e.reviewed, "a changed text is not reviewed");
    assert_eq!(e.sort_order, 1, "an overwrite keeps the place");
    assert!(r.warnings.iter().any(|w| w.contains("1 quick command")));
    // Only the Enter flag changed in a file: also unreviewed.
    let mut doc = s.export(&ExportOptions::default()).unwrap();
    doc.quick_commands[0].enter = true;
    let json = serde_json::to_string(&doc).unwrap();
    import(&s, &json, MergeStrategy::Overwrite);
    assert!(!s.get_quick_command(&keep.id).unwrap().reviewed);
}

#[test]
fn a_mark_written_in_a_file_is_ignored() {
    let s = Store::open_in_memory().unwrap();
    let json = r#"{"format":"nekoterm-export","version":2,"exported_at":1,"app":"x",
        "quick_commands":[{"id":"q1","name":"n","text":"ls","reviewed":true,"reviewed_fp":"abc"}]}"#;
    import(&s, json, MergeStrategy::Skip);
    assert!(!s.get_quick_command("q1").unwrap().reviewed);
}

#[test]
fn duplicate_strategy_makes_new_ids_and_copy_names() {
    let s = Store::open_in_memory().unwrap();
    let q = s.create_quick_command(&input("n", "ls")).unwrap();
    let json = s.export_json(&ExportOptions::default()).unwrap();
    let r = import(&s, &json, MergeStrategy::Duplicate);
    assert_eq!(r.quick_commands.duplicated, 1);
    let l = s.list_quick_commands().unwrap();
    assert_eq!(l.len(), 2);
    assert_ne!(l[1].id, q.id);
    assert_eq!(l[1].name, "n (copy)");
    assert!(l[0].reviewed && !l[1].reviewed);
}

#[test]
fn hostile_entries_are_skipped_with_a_warning_that_has_no_text() {
    let s = Store::open_in_memory().unwrap();
    let secret = "SECRET-TOKEN-123";
    let json = serde_json::json!({
        "format": "nekoterm-export", "version": 2, "exported_at": 1, "app": "x",
        "quick_commands": [
            {"id": "ok", "name": "fine", "text": "ls"},
            {"id": "esc", "name": "esc", "text": format!("{secret}\u{1b}[2J")},
            {"id": "big", "name": "big", "text": "x".repeat(20_000)},
            {"id": "noname", "name": "  ", "text": secret},
            {"id": "ok", "name": "repeated id", "text": secret},
            {"id": "", "name": "no id", "text": secret},
        ]
    })
    .to_string();
    let r = import(&s, &json, MergeStrategy::Skip);
    assert_eq!(r.quick_commands.created, 1);
    assert_eq!(r.quick_commands.skipped, 5);
    assert_eq!(s.list_quick_commands().unwrap().len(), 1);
    let all = format!("{:?}", r.warnings);
    assert!(!all.contains(secret) && !all.contains("xxxx"), "{all}");
    assert!(r
        .changes
        .iter()
        .any(|c| c.kind == "quick command" && c.action == Action::Invalid));
}

#[test]
fn an_import_cannot_exceed_the_count_limit() {
    let s = Store::open_in_memory().unwrap();
    let items: Vec<_> = (0..MAX_COMMANDS + 3)
        .map(|i| serde_json::json!({"id": format!("q{i}"), "name": format!("n{i}"), "text": "ls"}))
        .collect();
    let json = serde_json::json!({
        "format": "nekoterm-export", "version": 2, "exported_at": 1, "app": "x",
        "quick_commands": items
    })
    .to_string();
    let r = import(&s, &json, MergeStrategy::Skip);
    assert_eq!(s.list_quick_commands().unwrap().len(), MAX_COMMANDS);
    assert_eq!(r.quick_commands.created, MAX_COMMANDS);
    assert_eq!(r.quick_commands.skipped, 3);
}

#[test]
fn a_dry_run_changes_nothing_and_a_new_command_never_takes_a_deleted_id() {
    let s = Store::open_in_memory().unwrap();
    let q = s.create_quick_command(&input("n", "ls")).unwrap();
    let json = s.export_json(&ExportOptions::default()).unwrap();
    s.delete_quick_command(&q.id).unwrap();
    let r = s
        .import_json(
            &json,
            &ImportOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(r.quick_commands.created, 1);
    assert!(s.list_quick_commands().unwrap().is_empty());
    let n = s.create_quick_command(&input("n", "ls")).unwrap();
    assert_ne!(n.id, q.id);
}

#[test]
fn imported_ids_follow_the_action_id_rules() {
    let s = Store::open_in_memory().unwrap();
    let long = "i".repeat(129);
    let json = serde_json::json!({
        "format": "nekoterm-export", "version": 2, "exported_at": 1, "app": "x",
        "quick_commands": [
            {"id": "fine-1", "name": "a", "text": "ls"},
            {"id": "line\nbreak", "name": "b", "text": "ls"},
            {"id": "bidi\u{202e}id", "name": "c", "text": "ls"},
            {"id": "ctl\u{7}id", "name": "d", "text": "ls"},
            {"id": "zw\u{200b}id", "name": "e", "text": "ls"},
            {"id": "tag\u{e0041}id", "name": "f", "text": "ls"},
            {"id": long, "name": "g", "text": "ls"},
            {"id": "i".repeat(128), "name": "h", "text": "ls"},
        ]
    })
    .to_string();
    let r = import(&s, &json, MergeStrategy::Skip);
    assert_eq!(r.quick_commands.created, 2);
    assert_eq!(r.quick_commands.skipped, 6);
}

#[test]
fn the_unreviewed_count_is_what_is_really_unreviewed() {
    let s = Store::open_in_memory().unwrap();
    let same = s.create_quick_command(&input("same", "ls")).unwrap();
    let edit = s.create_quick_command(&input("edit", "pwd")).unwrap();
    let mut doc = s.export(&ExportOptions::default()).unwrap();
    for q in &mut doc.quick_commands {
        if q.id == edit.id {
            q.text = "rm x".into();
        }
    }
    doc.quick_commands.push(nekoterm_store::QuickCommand {
        id: "new1".into(),
        name: "new".into(),
        text: "id".into(),
        enter: false,
        description: String::new(),
        folder: String::new(),
        bookmark_id: None,
        sort_order: 0,
        reviewed: false,
    });
    let json = serde_json::to_string(&doc).unwrap();
    let r = import(&s, &json, MergeStrategy::Overwrite);
    // Written: 3. Unreviewed afterwards: the edited one and the new one, not the unchanged one.
    assert_eq!(
        r.quick_commands.created + r.quick_commands.updated,
        3,
        "{r:?}"
    );
    assert_eq!(r.quick_unreviewed, 2);
    assert!(r.warnings.iter().any(|w| w.starts_with("2 quick command")));
    assert!(s.get_quick_command(&same.id).unwrap().reviewed);
    // A file that only repeats a reviewed command asks for no review.
    let only_same = serde_json::json!({
        "format": "nekoterm-export", "version": 2, "exported_at": 1, "app": "x",
        "quick_commands": [{"id": same.id, "name": "same", "text": "ls"}]
    })
    .to_string();
    let r = import(&s, &only_same, MergeStrategy::Overwrite);
    assert_eq!(r.quick_unreviewed, 0);
    assert!(!r.warnings.iter().any(|w| w.contains("quick command(s)")));
}

#[test]
fn folder_and_bookmark_scope_round_trip_and_missing_bookmark_falls_back_to_global() {
    let a = Store::open_in_memory().unwrap();
    let mut bm = nekoterm_store::Bookmark::ssh("prod-1", "10.0.0.1", "ops");
    bm.id = "bm-prod".into();
    a.create_bookmark(bm).unwrap();

    let scoped = a
        .create_quick_command(&QuickCommandInput {
            name: "status".into(),
            text: "systemctl status app".into(),
            enter: true,
            description: "".into(),
            folder: "Deploy".into(),
            bookmark_id: Some("bm-prod".into()),
        })
        .unwrap();
    let json = a.export_json(&ExportOptions::default()).unwrap();

    // Fresh DB receives both bookmark and scoped quick command.
    let b = Store::open_in_memory().unwrap();
    let r = import(&b, &json, MergeStrategy::Skip);
    assert_eq!(r.quick_commands.created, 1);
    let got = b.get_quick_command(&scoped.id).unwrap();
    assert_eq!(got.folder, "Deploy");
    assert_eq!(got.bookmark_id.as_deref(), Some("bm-prod"));

    // Duplicate strategy creates a fresh bookmark id and remaps the quick command's scope to it.
    let r2 = import(&b, &json, MergeStrategy::Duplicate);
    assert_eq!(r2.bookmarks.duplicated, 1);
    assert_eq!(r2.quick_commands.duplicated, 1);
    let all = b.list_quick_commands().unwrap();
    assert_eq!(all.len(), 2);
    let dup_cmd = all.iter().find(|q| q.id != scoped.id).unwrap();
    assert_eq!(dup_cmd.folder, "Deploy");
    assert!(dup_cmd.bookmark_id.is_some());
    assert_ne!(dup_cmd.bookmark_id.as_deref(), Some("bm-prod"));

    // Missing bookmark in import falls back to global with a warning instead of failing.
    let orphan_json = serde_json::json!({
        "format": "nekoterm-export", "version": 3, "exported_at": 1, "app": "x",
        "quick_commands": [{
            "id": "q-orphan",
            "name": "orphan",
            "text": "ls",
            "folder": "Misc",
            "bookmark_id": "bm-does-not-exist"
        }]
    })
    .to_string();
    let c = Store::open_in_memory().unwrap();
    let r3 = import(&c, &orphan_json, MergeStrategy::Skip);
    assert_eq!(r3.quick_commands.created, 1);
    let orphan = c.get_quick_command("q-orphan").unwrap();
    assert_eq!(orphan.folder, "Misc");
    assert_eq!(orphan.bookmark_id, None);
    assert!(r3.warnings.iter().any(|w| w.contains("imported as global")));

    // Invalid bookmark id in import also falls back to global with a warning.
    let invalid_bm_json = serde_json::json!({
        "format": "nekoterm-export", "version": 3, "exported_at": 1, "app": "x",
        "quick_commands": [{
            "id": "q-invalid-bm",
            "name": "bad-bm",
            "text": "ls",
            "folder": "Misc",
            "bookmark_id": "bad\nbm"
        }]
    })
    .to_string();
    let d = Store::open_in_memory().unwrap();
    let r4 = import(&d, &invalid_bm_json, MergeStrategy::Skip);
    assert_eq!(r4.quick_commands.created, 1);
    let bad_bm = d.get_quick_command("q-invalid-bm").unwrap();
    assert_eq!(bad_bm.bookmark_id, None);
    assert!(r4.warnings.iter().any(|w| w.contains("imported as global")));
}
