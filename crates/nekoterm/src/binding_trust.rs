//! First-use confirmation for keyboard shortcuts that do more than change the window.
//!
//! A stored keybinding can come from an imported settings file, so a binding for an action
//! whose kind is marked `external` in [`crate::actions::KINDS`] (today `open_bookmark`, which can
//! start a local program or connect to a host) does not run from the keyboard until the user has
//! confirmed that binding once. A confirmation is a record of three things:
//!
//! * the chord,
//! * the action's text form (which carries the bookmark id), and
//! * a fingerprint of what the bookmark does (its whole session description), so that a bookmark
//!   changed after the confirmation (by an import that overwrites it) asks again.
//!
//! The records live in the machine-local setting [`SETTING_KEY`]. It is a key of the store's
//! free-form `extra` map and is not in `PORTABLE_SETTINGS`, so it is neither exported nor
//! imported, and it needs no schema change. A binding the user makes in Settings counts as
//! confirmed (the record is written with the binding). Records of bindings that no longer exist
//! are dropped whenever the list is written.

use crate::actions::{Action, Chord, Keymap};
use nekoterm_store::{AppSettings, Bookmark, Session};

/// The machine-local setting holding the confirmation records (a JSON array of strings).
pub const SETTING_KEY: &str = "ui.confirmed_bindings";
/// Most records kept; the oldest go first.
pub const MAX_RECORDS: usize = 1024;

/// What the user is shown, and what a confirmation is bound to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BookmarkInfo {
    /// The bookmark's title (untrusted: sanitise before showing).
    pub title: String,
    /// What running it does, in words (untrusted: sanitise before showing).
    pub what: String,
    /// Changes whenever anything about how the bookmark connects or what it runs changes.
    pub fingerprint: String,
}

/// FNV-1a, 64 bit: a stable fingerprint (not a security boundary: it only has to change when the
/// bookmark does).
fn fnv1a(s: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// In words, what running this bookmark does.
pub fn describe(b: &Bookmark) -> BookmarkInfo {
    let what = match &b.session {
        Session::Local(l) => {
            let program = l.shell.as_deref().filter(|s| !s.is_empty());
            let mut t = match program {
                Some(p) => format!("starts the local program \"{p}\""),
                None => "starts your default shell".to_string(),
            };
            if !l.args.is_empty() {
                t.push_str(&format!(" with arguments {}", l.args.join(" ")));
            }
            if let Some(d) = l.start_directory.as_deref().filter(|s| !s.is_empty()) {
                t.push_str(&format!(" in {d}"));
            }
            if let Some(i) = l.startup_input.as_deref().filter(|s| !s.is_empty()) {
                t.push_str(&format!(" and types \"{i}\" into it"));
            }
            t
        }
        Session::Ssh(_) => format!(
            "connects over SSH to {}",
            nekoterm_store::secrets::describe_session_destination(&b.session)
        ),
        Session::Unknown(_) => "opens a session of a kind this version does not know".to_string(),
    };
    let fingerprint = fnv1a(&serde_json::to_string(&b.session).unwrap_or_else(|_| what.clone()));
    BookmarkInfo {
        title: b.title.clone(),
        what,
        fingerprint,
    }
}

/// The record that says "this chord may run this action for a bookmark that looks like this".
/// `fingerprint` is `"-"` when the bookmark is not known (a record that never matches).
pub fn record(chord: &Chord, action: &Action, fingerprint: &str) -> String {
    format!(
        "{} {} {}",
        chord.to_string_canonical(),
        action.text(),
        fingerprint
    )
}

/// The records in the settings (anything that is not a string is ignored).
pub fn records(s: &AppSettings) -> Vec<String> {
    s.extra
        .get(SETTING_KEY)
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .take(MAX_RECORDS)
                .collect()
        })
        .unwrap_or_default()
}

/// Add `add` to the records and drop those whose binding is gone from `s.keybindings`.
pub fn apply(s: &mut AppSettings, add: &[String]) {
    let keymap = Keymap::from_overrides(&s.keybindings);
    let mut all = records(s);
    for r in add {
        if !all.contains(r) {
            all.push(r.clone());
        }
    }
    all.retain(|r| still_bound(&keymap, r));
    let skip = all.len().saturating_sub(MAX_RECORDS);
    let all: Vec<_> = all.into_iter().skip(skip).collect();
    if all.is_empty() {
        s.extra.remove(SETTING_KEY);
    } else {
        s.extra.insert(SETTING_KEY.into(), serde_json::json!(all));
    }
}

fn still_bound(keymap: &Keymap, record: &str) -> bool {
    let mut it = record.splitn(3, ' ');
    let (Some(c), Some(a), Some(_)) = (it.next(), it.next(), it.next()) else {
        return false;
    };
    match (Chord::parse(c), crate::actions::parse(a)) {
        (Some(c), Ok(a)) => keymap.chords(&a).contains(&c),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_store::model::LocalSession;
    use std::collections::BTreeMap;

    fn local(shell: &str) -> Bookmark {
        Bookmark::new(
            "x",
            Session::Local(LocalSession {
                shell: Some(shell.into()),
                args: Vec::new(),
                start_directory: None,
                startup_input: None,
                env: BTreeMap::new(),
                extra: Default::default(),
            }),
        )
    }

    fn open(id: &str) -> Action {
        Action::OpenBookmark { id: id.into() }
    }

    #[test]
    fn the_fingerprint_changes_with_what_runs() {
        let a = describe(&local("/bin/sh"));
        assert_eq!(a, describe(&local("/bin/sh")));
        assert_ne!(a.fingerprint, describe(&local("/bin/evil")).fingerprint);
        assert!(a.what.contains("/bin/sh"), "{}", a.what);
        // A new title alone does not ask again.
        let mut t = local("/bin/sh");
        t.title = "renamed".into();
        assert_eq!(a.fingerprint, describe(&t).fingerprint);
    }

    #[test]
    fn records_are_kept_pruned_and_never_exported() {
        let c = Chord::parse("alt-1").expect("chord");
        let mut s = AppSettings {
            keybindings: BTreeMap::from([("open_bookmark:id=a".to_string(), "alt-1".to_string())]),
            ..AppSettings::default()
        };
        let r = record(&c, &open("a"), "00ff");
        apply(&mut s, std::slice::from_ref(&r));
        assert_eq!(records(&s), vec![r.clone()]);
        // Adding again does not duplicate.
        apply(&mut s, std::slice::from_ref(&r));
        assert_eq!(records(&s).len(), 1);
        // The binding goes away (changed chord): the record goes at the next write.
        s.keybindings = BTreeMap::from([("open_bookmark:id=a".to_string(), "alt-2".to_string())]);
        apply(&mut s, &[]);
        assert!(records(&s).is_empty());
        assert!(!s.extra.contains_key(SETTING_KEY));
        // It is not an allow-listed (exported) setting.
        assert!(!nekoterm_store::settings::PORTABLE_SETTINGS.contains(&SETTING_KEY));
    }
}
