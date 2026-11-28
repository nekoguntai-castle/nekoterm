//! An import report lists the stored keybindings it changes one by one.

use std::collections::BTreeMap;

use nekoterm_store::exchange::{
    Action, ExportDoc, ImportOptions, ImportReport, MergeStrategy, KEYBINDING_REMOVED,
};
use nekoterm_store::Store;

fn doc() -> ExportDoc {
    let mut doc = ExportDoc::empty();
    doc.settings.insert(
        "keybindings".into(),
        serde_json::json!({"open_bookmark:id=x": "alt-1", "new_tab": "ctrl-shift-j", "same": "alt-2"}),
    );
    doc
}

fn store_with_local_bindings() -> Store {
    let s = Store::open_in_memory().unwrap();
    s.update_settings(|c| {
        c.keybindings = BTreeMap::from([
            ("new_tab".to_string(), "ctrl-shift-k".to_string()),
            ("same".to_string(), "alt-2".to_string()),
            ("gone".to_string(), "alt-3".to_string()),
        ]);
    })
    .unwrap();
    s
}

fn lines(r: &ImportReport) -> Vec<(String, String, Action)> {
    let mut v: Vec<_> = r
        .changes
        .iter()
        .filter(|c| c.kind == "keybinding")
        .map(|c| (c.id.clone(), c.name.clone(), c.action))
        .collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

#[test]
fn nothing_stored_yet_every_line_is_new() {
    let s = Store::open_in_memory().unwrap();
    let r = s
        .import(
            &doc(),
            &ImportOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        r.settings.created, 1,
        "detail lines do not enter the counts"
    );
    assert_eq!(lines(&r).len(), 3);
    assert!(lines(&r).iter().all(|l| l.2 == Action::Created));
}

#[test]
fn overwrite_tells_new_changed_unchanged_and_dropped_apart() {
    let s = store_with_local_bindings();
    let opts = |dry_run| ImportOptions {
        strategy: MergeStrategy::Overwrite,
        dry_run,
        ..Default::default()
    };
    let preview = s.import(&doc(), &opts(true)).unwrap();
    assert_eq!(
        lines(&preview),
        vec![
            ("gone".into(), KEYBINDING_REMOVED.into(), Action::Updated),
            ("new_tab".into(), "ctrl-shift-j".into(), Action::Updated),
            ("open_bookmark:id=x".into(), "alt-1".into(), Action::Created),
            ("same".into(), "alt-2".into(), Action::Skipped),
        ]
    );
    // The real run reports the same lines (a confirmed preview must equal what is applied).
    let done = s
        .import(
            &doc(),
            &ImportOptions {
                expect: Some(&preview),
                ..opts(false)
            },
        )
        .unwrap();
    assert_eq!(lines(&done), lines(&preview));
    assert_eq!(s.settings().unwrap().keybindings.len(), 3);
}

#[test]
fn skip_with_a_stored_value_writes_nothing_and_says_so() {
    let s = store_with_local_bindings();
    let r = s.import(&doc(), &ImportOptions::default()).unwrap();
    assert!(lines(&r).iter().all(|l| l.2 == Action::Skipped));
    assert_eq!(s.settings().unwrap().keybindings.len(), 3);
}
