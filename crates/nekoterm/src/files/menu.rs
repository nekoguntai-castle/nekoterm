//! The right-click menu of a file row: which entries it has for what is selected, and the text of
//! "Properties". Plain data; the window side (`files/mod.rs`, `root/left.rs`) draws it.
//!
//! Every name shown here is a name from the server or the disk: it goes through `safe_text`.

use super::model::{FileEntry, format_mode, format_mtime, format_size, kind_label, safe_text};
use crate::ui::menu::MenuItem;
use nekoterm_core::ssh::sftp::FileType;
use std::rc::Rc;

/// What a menu answer is handed to.
pub type Choose = Rc<dyn Fn(&str, &mut gpui::App)>;

/// A browser asks the window to open its row menu at `at`; `choose` carries the answer back.
#[derive(Clone)]
pub struct MenuRequest {
    pub items: Vec<MenuItem>,
    pub at: gpui::Point<gpui::Pixels>,
    pub choose: Choose,
}

/// What a menu entry does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    /// A folder: go into it.
    Open,
    Download,
    Rename,
    Delete,
    CopyPath,
    Properties,
}

impl Choice {
    pub fn id(self) -> &'static str {
        match self {
            Choice::Open => "open",
            Choice::Download => "download",
            Choice::Rename => "rename",
            Choice::Delete => "delete",
            Choice::CopyPath => "copy",
            Choice::Properties => "props",
        }
    }

    pub fn parse(id: &str) -> Option<Choice> {
        [
            Choice::Open,
            Choice::Download,
            Choice::Rename,
            Choice::Delete,
            Choice::CopyPath,
            Choice::Properties,
        ]
        .into_iter()
        .find(|c| c.id() == id)
    }
}

/// The entries of the remote browser's row menu. `picked` is how many rows are selected (the
/// row clicked included), `kind` what the clicked row is, `connected` whether the server is
/// reachable (only Copy path works offline).
pub fn remote_items(kind: FileType, picked: usize, connected: bool) -> Vec<MenuItem> {
    let one = picked == 1;
    let mut v = Vec::new();
    if one && kind == FileType::Dir {
        v.push(MenuItem::new(Choice::Open.id(), "Open").enabled(connected));
    }
    v.push(MenuItem::new(Choice::Download.id(), "Download...").enabled(connected));
    v.push(
        MenuItem::new(Choice::Rename.id(), "Rename")
            .shortcut("F2")
            .enabled(connected && one)
            .separator(),
    );
    v.push(
        MenuItem::new(Choice::Delete.id(), "Delete...")
            .shortcut("Delete")
            .enabled(connected)
            .danger(),
    );
    v.push(MenuItem::new(Choice::CopyPath.id(), "Copy path").separator());
    v.push(MenuItem::new(Choice::Properties.id(), "Properties").enabled(one));
    v
}

/// The entries of the local browser's row menu (nothing there renames or deletes: the local side
/// only looks and drags).
pub fn local_items(kind: FileType, picked: usize) -> Vec<MenuItem> {
    let one = picked == 1;
    let mut v = Vec::new();
    if one && kind == FileType::Dir {
        v.push(MenuItem::new(Choice::Open.id(), "Open"));
    }
    v.push(MenuItem::new(Choice::CopyPath.id(), "Copy path"));
    v.push(
        MenuItem::new(Choice::Properties.id(), "Properties")
            .enabled(one)
            .separator(),
    );
    v
}

/// The lines of the Properties dialog for one entry whose full path is `path_text` (already
/// drawn through the escaping): label and text.
pub fn properties(e: &FileEntry, path_text: &str) -> Vec<(String, String)> {
    let mut v = vec![
        ("Name".to_string(), safe_text(&e.raw)),
        ("Path".to_string(), path_text.to_string()),
        ("Type".to_string(), kind_label(e.kind).to_string()),
    ];
    if e.kind != FileType::Dir {
        v.push((
            "Size".to_string(),
            e.size.map_or("unknown".into(), format_size),
        ));
    }
    v.push(("Modified (UTC)".to_string(), format_mtime(e.mtime)));
    if e.mode.is_some() {
        v.push(("Mode".to_string(), format_mode(e.kind, e.mode)));
    }
    if e.altered {
        v.push((
            "Note".to_string(),
            "The name has unusual characters; they are drawn as visible marks.".to_string(),
        ));
    }
    v
}

/// The same lines as the confirmation dialog draws them.
pub fn detail_lines(v: Vec<(String, String)>) -> Vec<crate::binding_trust::DetailLine> {
    v.into_iter()
        .map(|(label, text)| crate::binding_trust::DetailLine {
            label,
            text,
            danger: false,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(v: &[MenuItem]) -> Vec<&str> {
        v.iter().map(|i| i.id.as_str()).collect()
    }
    fn enabled(v: &[MenuItem], id: &str) -> bool {
        v.iter().find(|i| i.id == id).is_some_and(|i| i.enabled)
    }

    #[test]
    fn one_file_gets_download_rename_delete_copy_and_properties() {
        let v = remote_items(FileType::File, 1, true);
        assert_eq!(ids(&v), ["download", "rename", "delete", "copy", "props"]);
        assert!(v.iter().all(|i| i.enabled));
    }

    #[test]
    fn a_folder_also_gets_open() {
        let v = remote_items(FileType::Dir, 1, true);
        assert_eq!(ids(&v)[0], "open");
        assert_eq!(v.len(), 6);
    }

    #[test]
    fn several_rows_cannot_be_renamed_or_inspected_and_do_not_offer_open() {
        let v = remote_items(FileType::Dir, 3, true);
        assert!(!ids(&v).contains(&"open"));
        assert!(!enabled(&v, "rename"));
        assert!(!enabled(&v, "props"));
        assert!(enabled(&v, "download") && enabled(&v, "delete") && enabled(&v, "copy"));
    }

    #[test]
    fn offline_only_copy_path_and_properties_of_what_is_listed_remain() {
        let v = remote_items(FileType::File, 1, false);
        assert!(!enabled(&v, "download"));
        assert!(!enabled(&v, "rename"));
        assert!(!enabled(&v, "delete"));
        assert!(enabled(&v, "copy"));
        assert!(enabled(&v, "props"));
    }

    #[test]
    fn delete_is_marked_dangerous_and_has_its_key_shown() {
        let v = remote_items(FileType::File, 1, true);
        let d = v.iter().find(|i| i.id == "delete").expect("delete");
        assert!(d.danger);
        assert_eq!(d.shortcut.as_deref(), Some("Delete"));
    }

    #[test]
    fn the_local_menu_never_offers_to_change_files() {
        let v = local_items(FileType::File, 1);
        assert_eq!(ids(&v), ["copy", "props"]);
        let v = local_items(FileType::Dir, 1);
        assert_eq!(ids(&v), ["open", "copy", "props"]);
        assert!(!enabled(&local_items(FileType::File, 2), "props"));
    }

    #[test]
    fn every_entry_id_parses_back() {
        for i in remote_items(FileType::Dir, 1, true)
            .iter()
            .chain(local_items(FileType::Dir, 1).iter())
        {
            assert!(Choice::parse(&i.id).is_some(), "{}", i.id);
        }
        assert_eq!(Choice::parse("zzz"), None);
    }

    #[test]
    fn properties_draw_a_hostile_name_harmlessly_and_say_so() {
        let e = FileEntry::new(
            b"a\x1b[31m\xe2\x80\xaeb".to_vec(),
            FileType::File,
            Some(1500),
            Some(0),
            Some(0o100644),
        );
        let lines = properties(&e, "/srv/x");
        assert_eq!(lines[0].0, "Name");
        assert!(
            lines
                .iter()
                .all(|(_, t)| !t.contains('\u{1b}') && !t.contains('\u{202e}'))
        );
        assert!(
            lines
                .iter()
                .any(|(l, t)| l == "Size" && t.starts_with("1.5 KB")),
            "{lines:?}"
        );
        assert!(
            lines
                .last()
                .is_some_and(|(_, t)| t.contains("unusual characters"))
        );
    }

    #[test]
    fn a_folder_has_no_size_line() {
        let e = FileEntry::new(b"d".to_vec(), FileType::Dir, None, None, None);
        let lines = properties(&e, "/d");
        assert!(!lines.iter().any(|(l, _)| l == "Size"));
        assert!(!lines.iter().any(|(l, _)| l == "Mode"));
    }
}
