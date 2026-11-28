//! What an open pane does when the store reports a profile change (`ProfileChange`, store
//! README "Events"). Pure rules, so "which panes re-resolve on which event" is tested without a
//! window. The root applies them (`Root::on_profile_change`).
//!
//! A pane never keeps resolved values past an event: it records the id of the profile its
//! bookmark named when it opened, and every look is worked out again from that id, the current
//! settings and the current profiles.

use nekoterm_store::profiles::{ProfileChange, ProfileChangeKind};

/// What one pane must do for one event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Redo {
    /// Nothing: the event does not touch this pane's values.
    Nothing,
    /// Resolve again with the profile id it has.
    Resolve,
    /// The profile was deleted: read the bookmark again (the delete cleared its `profile_id`),
    /// record what it names now (never the deleted id), then resolve again.
    ReadBookmarkThenResolve,
}

/// The rule for one pane. `tab_profile_id` is what the pane recorded when it opened,
/// `default_profile_id` the default profile now.
pub fn redo_for(
    change: &ProfileChange,
    tab_profile_id: Option<&str>,
    default_profile_id: Option<&str>,
) -> Redo {
    if !change.affects(tab_profile_id, default_profile_id) {
        return Redo::Nothing;
    }
    match change.kind {
        // Only a pane that recorded the deleted id has to read its bookmark again (the delete
        // cleared the bookmark's `profile_id`). A pane on another profile that still exists, or
        // one that only followed the default, resolves again with what it has.
        ProfileChangeKind::Deleted
            if tab_profile_id.is_some_and(|t| change.ids.iter().any(|i| i == t)) =>
        {
            Redo::ReadBookmarkThenResolve
        }
        ProfileChangeKind::Deleted
        | ProfileChangeKind::Created
        | ProfileChangeKind::ValuesChanged
        | ProfileChangeKind::Imported => Redo::Resolve,
        // `affects` is already false for these.
        ProfileChangeKind::Renamed | ProfileChangeKind::Reordered => Redo::Nothing,
    }
}

/// The panes (any key `K`) that must do something, with what.
pub fn panes_to_redo<'a, K: Copy>(
    change: &ProfileChange,
    default_profile_id: Option<&str>,
    panes: impl IntoIterator<Item = (K, Option<&'a str>)>,
) -> Vec<(K, Redo)> {
    panes
        .into_iter()
        .filter_map(|(k, tab)| match redo_for(change, tab, default_profile_id) {
            Redo::Nothing => None,
            r => Some((k, r)),
        })
        .collect()
}

/// The ordering rule for reads of the store: results apply in the order the reads started. A
/// result is accepted only when no read that started later has been applied already; accepting
/// records its generation. (Generations count up from 1 as reads start.)
pub fn accept_read(applied: &mut u64, generation: u64) -> bool {
    if generation > *applied {
        *applied = generation;
        true
    } else {
        false
    }
}

/// Say once per process that the profile list could not be read (the app keeps the list it has).
pub fn log_read_failure(e: &nekoterm_store::Error) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::Relaxed) {
        eprintln!("nekoterm: the profiles could not be read, the list in use is kept: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(kind: ProfileChangeKind, ids: &[&str], default_cleared: bool) -> ProfileChange {
        ProfileChange {
            kind,
            ids: ids.iter().map(|s| s.to_string()).collect(),
            default_cleared,
            bookmarks_cleared: 0,
        }
    }

    #[test]
    fn a_value_change_reaches_panes_that_name_the_profile() {
        let c = change(ProfileChangeKind::ValuesChanged, &["a"], false);
        assert_eq!(redo_for(&c, Some("a"), None), Redo::Resolve);
        assert_eq!(redo_for(&c, Some("b"), None), Redo::Nothing);
        assert_eq!(redo_for(&c, None, None), Redo::Nothing);
    }

    #[test]
    fn local_panes_and_unnamed_bookmarks_follow_the_default_profile() {
        let c = change(ProfileChangeKind::ValuesChanged, &["a"], false);
        assert_eq!(redo_for(&c, None, Some("a")), Redo::Resolve);
        assert_eq!(redo_for(&c, None, Some("b")), Redo::Nothing);
        // A pane that recorded an id that names nothing follows the default too.
        assert_eq!(redo_for(&c, Some("gone"), Some("a")), Redo::Resolve);
    }

    #[test]
    fn a_rename_or_a_reorder_changes_no_pane() {
        for k in [ProfileChangeKind::Renamed, ProfileChangeKind::Reordered] {
            let c = change(k, &["a"], false);
            assert_eq!(redo_for(&c, Some("a"), Some("a")), Redo::Nothing);
        }
    }

    #[test]
    fn a_delete_makes_the_panes_read_their_bookmark_again() {
        let c = change(ProfileChangeKind::Deleted, &["a"], false);
        assert_eq!(redo_for(&c, Some("a"), None), Redo::ReadBookmarkThenResolve);
        assert_eq!(redo_for(&c, Some("b"), None), Redo::Nothing);
    }

    #[test]
    fn deleting_the_default_re_reads_only_the_panes_that_named_it() {
        // `default_profile_id` as the root knows it may still be the old one, or already None:
        // `default_cleared` makes every pane resolve again either way.
        let c = change(ProfileChangeKind::Deleted, &["a"], true);
        assert_eq!(redo_for(&c, None, None), Redo::Resolve);
        assert_eq!(redo_for(&c, None, Some("a")), Redo::Resolve);
        // A tab on another profile that still exists keeps it: no bookmark read.
        assert_eq!(redo_for(&c, Some("b"), None), Redo::Resolve);
        // Only a tab that recorded the deleted id reads its bookmark again.
        assert_eq!(redo_for(&c, Some("a"), None), Redo::ReadBookmarkThenResolve);
    }

    #[test]
    fn created_and_imported_resolve_the_panes_that_can_use_them() {
        for k in [ProfileChangeKind::Created, ProfileChangeKind::Imported] {
            let c = change(k, &["n"], false);
            // A pane whose bookmark named "n" before it existed (a sync brought the id).
            assert_eq!(redo_for(&c, Some("n"), None), Redo::Resolve);
            assert_eq!(redo_for(&c, Some("x"), None), Redo::Nothing);
        }
    }

    #[test]
    fn an_older_read_never_replaces_a_newer_one() {
        let mut applied = 0;
        // Reads 1, 2 and 3 start in that order and finish as 2, 3, 1.
        assert!(accept_read(&mut applied, 2));
        assert!(accept_read(&mut applied, 3));
        assert!(
            !accept_read(&mut applied, 1),
            "read 1 started first and finished last"
        );
        assert_eq!(applied, 3);
        // The same generation twice is not applied twice.
        assert!(!accept_read(&mut applied, 3));
        // In order, every one applies.
        let mut applied = 0;
        assert!(accept_read(&mut applied, 1));
        assert!(accept_read(&mut applied, 2));
    }
    #[test]
    fn the_pane_list_is_filtered_by_the_rule() {
        let c = change(ProfileChangeKind::ValuesChanged, &["a"], false);
        let panes = [(1, Some("a")), (2, Some("b")), (3, None), (4, Some("a"))];
        assert_eq!(
            panes_to_redo(&c, None, panes),
            vec![(1, Redo::Resolve), (4, Redo::Resolve)]
        );
        assert_eq!(
            panes_to_redo(&c, Some("a"), panes).len(),
            4,
            "the store's rule is generous: with `a` as default every pane is told"
        );
    }
}
