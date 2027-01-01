//! Dragging between the local and the remote browser: what a drag carries and what a drop on
//! the other side means, as plain data. The window side (`files/rows.rs`, `files/local.rs`,
//! `files/mod.rs`) only forwards the payload and runs the plan on the existing transfer queue,
//! so a drop asks the same questions (conflicts, merging into a folder, names) as a button does.

use super::local::path_from_raw;
use nekoterm_core::ssh::sftp::{FileType, RemotePath};
use std::path::PathBuf;

/// A folder on one of the two sides.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    Local(PathBuf),
    Remote(RemotePath),
}

/// One dragged entry: its real name and what it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub raw: Vec<u8>,
    pub kind: FileType,
}

/// What a drop does.
#[derive(Debug, PartialEq, Eq)]
pub enum Plan {
    Upload {
        into: RemotePath,
        paths: Vec<PathBuf>,
    },
    Download {
        from: RemotePath,
        items: Vec<(Vec<u8>, FileType)>,
        into: PathBuf,
    },
    /// Remote browser A -> Remote browser B direct SFTP-to-SFTP copy.
    RemoteCopy {
        from: RemotePath,
        items: Vec<(Vec<u8>, FileType)>,
        into: RemotePath,
    },
    /// Nothing happens (same side, nothing dragged); the text is for a toast, or empty.
    Nothing(&'static str),
}

/// A name that may be joined onto a folder: not empty, not `.` or `..`, no separator, no NUL.
pub fn plain_name(raw: &[u8]) -> bool {
    !raw.is_empty()
        && raw != b"."
        && raw != b".."
        && !raw.iter().any(|b| matches!(b, b'/' | b'\\' | 0))
}

/// What dropping `items` dragged out of `from` onto the folder `onto` does.
pub fn plan(from: &Place, items: &[Item], onto: &Place) -> Plan {
    if items.is_empty() {
        return Plan::Nothing("");
    }
    match (from, onto) {
        (Place::Local(_), Place::Local(_)) | (Place::Remote(_), Place::Remote(_)) => Plan::Nothing(
            "Drop onto the other side to copy. Moving inside one side is not supported.",
        ),
        (Place::Local(dir), Place::Remote(into)) => {
            let paths: Vec<PathBuf> = items
                .iter()
                .filter(|i| plain_name(&i.raw))
                .map(|i| path_from_raw(dir, &i.raw))
                .collect();
            if paths.is_empty() {
                Plan::Nothing("Those names cannot be uploaded.")
            } else {
                Plan::Upload {
                    into: into.clone(),
                    paths,
                }
            }
        }
        (Place::Remote(dir), Place::Local(into)) => {
            let items: Vec<(Vec<u8>, FileType)> = items
                .iter()
                .filter(|i| plain_name(&i.raw))
                .map(|i| (i.raw.clone(), i.kind))
                .collect();
            if items.is_empty() {
                Plan::Nothing("Those names cannot be downloaded.")
            } else {
                Plan::Download {
                    from: dir.clone(),
                    items,
                    into: into.clone(),
                }
            }
        }
    }
}

/// Plan a drop between two remote file browsers identified by distinct `from_owner` / `onto_owner`.
/// Same-browser drops return `Plan::Nothing`; distinct browsers return `Plan::RemoteCopy`.
pub fn plan_remote_copy(
    from_owner: u64,
    from: &RemotePath,
    items: &[Item],
    onto_owner: u64,
    onto: &RemotePath,
) -> Plan {
    if items.is_empty() {
        return Plan::Nothing("");
    }
    if from_owner == onto_owner {
        return Plan::Nothing(
            "Drop onto another server's file browser or local folder to copy. Moving inside one browser is not supported.",
        );
    }
    let clean: Vec<(Vec<u8>, FileType)> = items
        .iter()
        .filter(|i| plain_name(&i.raw))
        .map(|i| (i.raw.clone(), i.kind))
        .collect();
    if clean.is_empty() {
        Plan::Nothing("Those names cannot be copied.")
    } else {
        Plan::RemoteCopy {
            from: from.clone(),
            items: clean,
            into: onto.clone(),
        }
    }
}

/// The folder a drop onto row `name` of `base` lands in: that folder when the row is one, else
/// the folder shown.
pub fn drop_folder(base: &Place, name: &[u8], kind: FileType) -> Place {
    if kind != FileType::Dir || !plain_name(name) {
        return base.clone();
    }
    match base {
        Place::Local(d) => Place::Local(path_from_raw(d, name)),
        Place::Remote(d) => Place::Remote(d.join(name)),
    }
}

/// The names a drag started on row `name` carries: the whole selection when the row is part of
/// it, else only that row.
#[cfg(test)]
pub fn dragged_names(selected: &[Vec<u8>], name: &[u8]) -> Vec<Vec<u8>> {
    if selected.iter().any(|s| s == name) {
        selected.to_vec()
    } else {
        vec![name.to_vec()]
    }
}

/// The items a drag started on `(anchor_raw, anchor_kind)` carries: every visible selected entry
/// in listing order when the anchor is part of the visible selection, else only the anchor.
pub fn items_for_drag(
    sel: &super::model::Selection,
    listing: &super::model::Listing,
    anchor_raw: &[u8],
    anchor_kind: FileType,
) -> Vec<Item> {
    if sel.is_selected(anchor_raw) {
        let entries = sel.entries_in_order(listing);
        if entries.iter().any(|e| e.raw.as_ref() == anchor_raw) {
            return entries
                .into_iter()
                .map(|e| Item {
                    raw: e.raw.to_vec(),
                    kind: e.kind,
                })
                .collect();
        }
    }
    vec![Item {
        raw: anchor_raw.to_vec(),
        kind: anchor_kind,
    }]
}

/// The one line the drag shows next to the pointer. `shown_first` is already drawn through the
/// name escaping, never raw.
pub fn label(shown_first: &str, count: usize) -> String {
    match count {
        0 => String::new(),
        1 => shown_first.to_string(),
        n => format!("{shown_first} and {} more", n - 1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn it(n: &str, k: FileType) -> Item {
        Item {
            raw: n.as_bytes().to_vec(),
            kind: k,
        }
    }
    fn lp(s: &str) -> Place {
        Place::Local(PathBuf::from(s))
    }
    fn rp(s: &str) -> Place {
        Place::Remote(RemotePath::new(s))
    }

    #[test]
    fn local_to_remote_uploads_the_named_paths_into_the_remote_folder() {
        let p = plan(
            &lp("work"),
            &[it("a.txt", FileType::File), it("sub", FileType::Dir)],
            &rp("/srv/in"),
        );
        assert_eq!(
            p,
            Plan::Upload {
                into: RemotePath::new("/srv/in"),
                paths: vec![
                    PathBuf::from("work").join("a.txt"),
                    PathBuf::from("work").join("sub")
                ],
            }
        );
    }

    #[test]
    fn remote_to_local_downloads_the_names_from_the_remote_folder() {
        let p = plan(&rp("/srv/out"), &[it("r.bin", FileType::File)], &lp("dl"));
        assert_eq!(
            p,
            Plan::Download {
                from: RemotePath::new("/srv/out"),
                items: vec![(b"r.bin".to_vec(), FileType::File)],
                into: PathBuf::from("dl"),
            }
        );
    }

    #[test]
    fn dropping_on_the_same_side_does_nothing() {
        assert!(matches!(
            plan(&lp("a"), &[it("x", FileType::File)], &lp("b")),
            Plan::Nothing(t) if !t.is_empty()
        ));
        assert!(matches!(
            plan(&rp("/a"), &[it("x", FileType::File)], &rp("/b")),
            Plan::Nothing(_)
        ));
        assert_eq!(plan(&lp("a"), &[], &rp("/b")), Plan::Nothing(""));
    }

    #[test]
    fn a_name_that_climbs_out_of_the_folder_is_dropped_from_the_plan() {
        for bad in ["..", ".", "", "a/b", "a\\b", "a\0b"] {
            assert!(!plain_name(bad.as_bytes()), "{bad:?}");
        }
        assert!(plain_name("..x".as_bytes()));
        let p = plan(
            &lp("w"),
            &[it("..", FileType::Dir), it("ok", FileType::File)],
            &rp("/r"),
        );
        assert_eq!(
            p,
            Plan::Upload {
                into: RemotePath::new("/r"),
                paths: vec![PathBuf::from("w").join("ok")]
            }
        );
        assert!(matches!(
            plan(&rp("/r"), &[it("../x", FileType::File)], &lp("d")),
            Plan::Nothing(_)
        ));
    }

    #[test]
    fn dropping_on_a_folder_row_goes_into_that_folder() {
        assert_eq!(drop_folder(&rp("/a"), b"sub", FileType::Dir), rp("/a/sub"));
        assert_eq!(
            drop_folder(&lp("a"), b"sub", FileType::Dir),
            Place::Local(PathBuf::from("a").join("sub"))
        );
        // A file or a link is not a folder: the drop goes to the folder shown.
        assert_eq!(drop_folder(&rp("/a"), b"f", FileType::File), rp("/a"));
        assert_eq!(drop_folder(&rp("/a"), b"l", FileType::Symlink), rp("/a"));
        assert_eq!(drop_folder(&rp("/a"), b"..", FileType::Dir), rp("/a"));
    }

    #[test]
    fn a_drag_carries_the_selection_when_it_starts_on_a_selected_row() {
        let sel = vec![b"a".to_vec(), b"b".to_vec()];
        assert_eq!(dragged_names(&sel, b"b"), sel);
        assert_eq!(dragged_names(&sel, b"c"), vec![b"c".to_vec()]);
        assert_eq!(dragged_names(&[], b"c"), vec![b"c".to_vec()]);
    }

    #[test]
    fn items_for_drag_uses_visible_selection_in_listing_order_or_anchor_only() {
        use super::super::model::{FileEntry, Listing, Mods, Selection};
        let mut l = Listing::default();
        let g = l.begin(false);
        l.batch(
            g,
            vec![
                FileEntry::new(b"sub".to_vec(), FileType::Dir, None, None, None),
                FileEntry::new(b"b.txt".to_vec(), FileType::File, Some(2), None, None),
                FileEntry::new(b"a.txt".to_vec(), FileType::File, Some(1), None, None),
                FileEntry::new(b".hidden".to_vec(), FileType::File, Some(1), None, None),
            ],
        );
        l.finish(g, 0);
        let mut sel = Selection::default();
        // Select sub (row 0) and b.txt (row 2).
        sel.click(0, Mods::None, &l);
        sel.click(2, Mods::Ctrl, &l);
        assert_eq!(
            items_for_drag(&sel, &l, b"b.txt", FileType::File),
            vec![it("sub", FileType::Dir), it("b.txt", FileType::File)]
        );
        // Dragging an unselected row drags only that row.
        assert_eq!(
            items_for_drag(&sel, &l, b"a.txt", FileType::File),
            vec![it("a.txt", FileType::File)]
        );
    }

    #[test]
    fn the_drag_label_counts_the_rest() {
        assert_eq!(label("a", 1), "a");
        assert_eq!(label("a", 3), "a and 2 more");
        assert_eq!(label("a", 0), "");
    }

    #[test]
    fn remote_to_remote_copy_requires_distinct_browsers_and_clean_names() {
        let same = plan_remote_copy(
            1,
            &RemotePath::new("/src"),
            &[it("a.txt", FileType::File)],
            1,
            &RemotePath::new("/dst"),
        );
        assert!(matches!(same, Plan::Nothing(t) if !t.is_empty()));

        let cross = plan_remote_copy(
            1,
            &RemotePath::new("/src"),
            &[it("..", FileType::Dir), it("a.txt", FileType::File)],
            2,
            &RemotePath::new("/dst"),
        );
        assert_eq!(
            cross,
            Plan::RemoteCopy {
                from: RemotePath::new("/src"),
                items: vec![(b"a.txt".to_vec(), FileType::File)],
                into: RemotePath::new("/dst"),
            }
        );
    }
}
