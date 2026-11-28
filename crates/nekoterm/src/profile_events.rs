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
        ProfileChangeKind::Deleted => Redo::ReadBookmarkThenResolve,
        ProfileChangeKind::Created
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
    fn deleting_the_default_reaches_every_pane_that_followed_it() {
        // `default_profile_id` as the root knows it may still be the old one, or already None:
        // `default_cleared` covers both.
        let c = change(ProfileChangeKind::Deleted, &["a"], true);
        assert_eq!(redo_for(&c, None, None), Redo::ReadBookmarkThenResolve);
        assert_eq!(redo_for(&c, None, Some("a")), Redo::ReadBookmarkThenResolve);
        assert_eq!(redo_for(&c, Some("b"), None), Redo::ReadBookmarkThenResolve);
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
