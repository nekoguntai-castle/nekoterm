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
    Preview,
    QuickEdit,
    Edit,
    Download,
    CopyToServer,
    CompressTarGz,
    ExtractArchive,
    Permissions,
    CreateSymlink,
    Rename,
    Delete,
    CopyPath,
    Properties,
}

impl Choice {
    pub fn id(self) -> &'static str {
        match self {
            Choice::Open => "open",
            Choice::Preview => "preview",
            Choice::QuickEdit => "quick_edit",
            Choice::Edit => "edit",
            Choice::Download => "download",
            Choice::CopyToServer => "copy_to_server",
            Choice::CompressTarGz => "compress_targz",
            Choice::ExtractArchive => "extract_archive",
            Choice::Permissions => "permissions",
            Choice::CreateSymlink => "symlink",
            Choice::Rename => "rename",
            Choice::Delete => "delete",
            Choice::CopyPath => "copy",
            Choice::Properties => "props",
        }
    }

    pub fn parse(id: &str) -> Option<Choice> {
        [
            Choice::Open,
            Choice::Preview,
            Choice::QuickEdit,
            Choice::Edit,
            Choice::Download,
            Choice::CopyToServer,
            Choice::CompressTarGz,
            Choice::ExtractArchive,
            Choice::Permissions,
            Choice::CreateSymlink,
            Choice::Rename,
            Choice::Delete,
            Choice::CopyPath,
            Choice::Properties,
        ]
        .into_iter()
        .find(|c| c.id() == id)
    }
}

/// The entries of the remote browser's row menu (non-archive convenience wrapper).
#[cfg(test)]
pub fn remote_items(
    kind: FileType,
    picked: usize,
    connected: bool,
    allow_edit: bool,
) -> Vec<MenuItem> {
    remote_items_for_name(kind, b"", picked, connected, allow_edit)
}

/// The entries of the remote browser's row menu, capped to at most 12 rows for any selection.
/// `picked` is how many rows are selected (the clicked row included), `kind` is the clicked row's
/// type, `name` is its raw filename (used to offer archive extraction for `.tar.gz`/`.tgz`/`.tar`),
/// `connected` is whether the server is reachable, and `allow_edit` is whether external local
/// editing is permitted (disabled in Private tabs; built-in editing stays available).
pub fn remote_items_for_name(
    kind: FileType,
    name: &[u8],
    picked: usize,
    connected: bool,
    allow_edit: bool,
) -> Vec<MenuItem> {
    let one = picked == 1;
    let is_archive =
        one && kind == FileType::File && nekoterm_core::ssh::sftp::is_archive_name(name);
    let mut v = Vec::new();
    if one && kind == FileType::Dir {
        v.push(MenuItem::new(Choice::Open.id(), "Open").enabled(connected));
    }
    if one && matches!(kind, FileType::File | FileType::Symlink) {
        v.push(
            MenuItem::new(Choice::Preview.id(), "Quick Preview")
                .shortcut("Space")
                .enabled(connected),
        );
    }
    if is_archive {
        v.push(MenuItem::new(Choice::ExtractArchive.id(), "Extract here...").enabled(connected));
    } else if one && kind == FileType::File {
        v.push(MenuItem::new(Choice::QuickEdit.id(), "Edit in NekoTerm...").enabled(connected));
        v.push(
            MenuItem::new(Choice::Edit.id(), "Edit in local editor")
                .enabled(connected && allow_edit),
        );
    }
    v.push(MenuItem::new(Choice::Download.id(), "Download...").enabled(connected));
    v.push(
        MenuItem::new(Choice::CopyToServer.id(), "Copy to another server...")
            .enabled(connected && picked > 0),
    );
    if !is_archive && (picked > 1 || matches!(kind, FileType::File | FileType::Dir)) {
        v.push(
            MenuItem::new(Choice::CompressTarGz.id(), "Compress to .tar.gz...")
                .enabled(connected && picked > 0),
        );
    }
    v.push(
        MenuItem::new(Choice::Permissions.id(), "Permissions...")
            .enabled(connected && one && matches!(kind, FileType::File | FileType::Dir)),
    );
    v.push(
        MenuItem::new(Choice::CreateSymlink.id(), "Create symlink...").enabled(connected && one),
    );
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
    debug_assert!(v.len() <= 12, "remote menu exceeded 12 rows: {}", v.len());
    v
}

/// The entries of the local browser's row menu. `writable` is false at the Windows drives list.
pub fn local_items(kind: FileType, picked: usize, writable: bool) -> Vec<MenuItem> {
    let one = picked == 1;
    let mut v = Vec::new();
    if one && kind == FileType::Dir {
        v.push(MenuItem::new(Choice::Open.id(), "Open"));
    }
    v.push(
        MenuItem::new(Choice::Rename.id(), "Rename")
            .shortcut("F2")
            .enabled(writable && one),
    );
    v.push(
        MenuItem::new(Choice::Delete.id(), "Delete...")
            .shortcut("Delete")
            .enabled(writable)
            .danger(),
    );
    v.push(MenuItem::new(Choice::CopyPath.id(), "Copy path").separator());
    v.push(MenuItem::new(Choice::Properties.id(), "Properties").enabled(one));
    v
}

/// The lines of the Properties dialog for one entry whose full path is `path_text` (already
/// drawn through the escaping): label and text.
pub fn properties(e: &FileEntry, path_text: &str) -> Vec<(String, String)> {
    properties_with_target(e, path_text, None)
}

/// Like [`properties`], with an optional symlink target (`Ok(raw_bytes)` or `Err(())` when
/// `readlink` failed) to display on symlinks.
pub fn properties_with_target(
    e: &FileEntry,
    path_text: &str,
    symlink_target: Option<Result<&[u8], ()>>,
) -> Vec<(String, String)> {
    let mut v = vec![
        ("Name".to_string(), safe_text(&e.raw)),
        ("Path".to_string(), path_text.to_string()),
        ("Type".to_string(), kind_label(e.kind).to_string()),
    ];
    let mut target_altered = false;
    if e.kind == FileType::Symlink
        && let Some(res) = symlink_target
    {
        let text = match res {
            Ok(raw) => {
                let s = super::model::safe_name(raw);
                target_altered = s.altered;
                s.text
            }
            Err(()) => "Could not read target".to_string(),
        };
        v.push(("Target".to_string(), text));
    }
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
    if e.altered || target_altered {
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
    fn one_file_gets_preview_edit_download_permissions_rename_delete_copy_and_properties() {
        let v = remote_items(FileType::File, 1, true, true);
        assert!(v.len() <= 12, "len={}", v.len());
        assert_eq!(
            ids(&v),
            [
                "preview",
                "quick_edit",
                "edit",
                "download",
                "copy_to_server",
                "compress_targz",
                "permissions",
                "symlink",
                "rename",
                "delete",
                "copy",
                "props"
            ]
        );
        assert!(v.iter().all(|i| i.enabled));
        let preview_item = v.iter().find(|i| i.id == "preview").expect("preview");
        assert_eq!(preview_item.shortcut.as_deref(), Some("Space"));

        // Private mode disables local editing (writes temp files), but keeps Quick Preview and
        // in-memory built-in editing enabled.
        let priv_v = remote_items(FileType::File, 1, true, false);
        assert!(enabled(&priv_v, "preview"));
        assert!(enabled(&priv_v, "quick_edit"));
        assert!(!enabled(&priv_v, "edit"));

        // Archive file offers Extract here... instead of text editors, staying <= 12 rows.
        let arch = remote_items_for_name(FileType::File, b"release.tar.gz", 1, true, true);
        assert!(arch.len() <= 12, "arch len={}", arch.len());
        assert!(enabled(&arch, "extract_archive"));
        assert!(!ids(&arch).contains(&"quick_edit"));
        assert!(!ids(&arch).contains(&"edit"));
    }

    #[test]
    fn a_folder_gets_open_and_permissions_without_preview_or_edit() {
        let v = remote_items(FileType::Dir, 1, true, true);
        assert!(v.len() <= 12, "len={}", v.len());
        assert_eq!(ids(&v)[0], "open");
        assert!(!ids(&v).contains(&"preview"));
        assert!(!ids(&v).contains(&"edit"));
        assert!(enabled(&v, "copy_to_server"));
        assert!(enabled(&v, "compress_targz"));
        assert!(enabled(&v, "permissions"));
        assert!(enabled(&v, "symlink"));
        assert_eq!(v.len(), 10);
    }

    #[test]
    fn a_symlink_offers_preview_without_edit_and_disables_permissions() {
        let v = remote_items(FileType::Symlink, 1, true, true);
        assert!(enabled(&v, "preview"));
        assert!(!ids(&v).contains(&"edit"));
        assert!(!enabled(&v, "permissions"));
        assert!(enabled(&v, "symlink"));
        assert!(enabled(&v, "download") && enabled(&v, "rename") && enabled(&v, "delete"));
        // Also enabled in Private mode for symlinks.
        let priv_v = remote_items(FileType::Symlink, 1, true, false);
        assert!(enabled(&priv_v, "preview"));
    }

    #[test]
    fn several_rows_cannot_be_previewed_renamed_edited_chmodded_or_inspected_and_do_not_offer_open()
    {
        let v = remote_items(FileType::Dir, 3, true, true);
        assert!(!ids(&v).contains(&"open"));
        assert!(!ids(&v).contains(&"preview"));
        assert!(!ids(&v).contains(&"edit"));
        assert!(!enabled(&v, "permissions"));
        assert!(!enabled(&v, "symlink"));
        assert!(!enabled(&v, "rename"));
        assert!(!enabled(&v, "props"));
        assert!(enabled(&v, "download") && enabled(&v, "delete") && enabled(&v, "copy"));

        let multi_files = remote_items(FileType::File, 2, true, true);
        assert!(!ids(&multi_files).contains(&"preview"));
    }

    #[test]
    fn offline_only_copy_path_and_properties_of_what_is_listed_remain() {
        let v = remote_items(FileType::File, 1, false, true);
        assert!(!enabled(&v, "preview"));
        assert!(!enabled(&v, "edit"));
        assert!(!enabled(&v, "download"));
        assert!(!enabled(&v, "permissions"));
        assert!(!enabled(&v, "symlink"));
        assert!(!enabled(&v, "rename"));
        assert!(!enabled(&v, "delete"));
        assert!(enabled(&v, "copy"));
        assert!(enabled(&v, "props"));
    }

    #[test]
    fn delete_is_marked_dangerous_and_has_its_key_shown() {
        let v = remote_items(FileType::File, 1, true, true);
        let d = v.iter().find(|i| i.id == "delete").expect("delete");
        assert!(d.danger);
        assert_eq!(d.shortcut.as_deref(), Some("Delete"));
    }

    #[test]
    fn the_local_menu_offers_rename_delete_copy_and_properties() {
        let v = local_items(FileType::File, 1, true);
        assert_eq!(ids(&v), ["rename", "delete", "copy", "props"]);
        assert!(v.iter().all(|i| i.enabled));

        let v = local_items(FileType::Dir, 1, true);
        assert_eq!(ids(&v), ["open", "rename", "delete", "copy", "props"]);
        assert!(!enabled(&local_items(FileType::File, 2, true), "props"));
        assert!(!enabled(&local_items(FileType::File, 2, true), "rename"));
        assert!(enabled(&local_items(FileType::File, 2, true), "delete"));

        // Drives list is not writable.
        let ro = local_items(FileType::Dir, 1, false);
        assert!(!enabled(&ro, "rename"));
        assert!(!enabled(&ro, "delete"));
        assert!(enabled(&ro, "open") && enabled(&ro, "copy") && enabled(&ro, "props"));
    }

    #[test]
    fn every_entry_id_parses_back() {
        for i in remote_items(FileType::Dir, 1, true, true)
            .iter()
            .chain(remote_items(FileType::File, 1, true, true).iter())
            .chain(remote_items_for_name(FileType::File, b"a.tar.gz", 1, true, true).iter())
            .chain(local_items(FileType::Dir, 1, true).iter())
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
    fn properties_display_sanitized_symlink_target_or_error_fallback() {
        let e = FileEntry::new(
            b"mylink".to_vec(),
            FileType::Symlink,
            Some(12),
            Some(0),
            Some(0o120777),
        );
        let lines = properties_with_target(
            &e,
            "/srv/mylink",
            Some(Ok(b"../evil\x1b[31m\xe2\x80\xaetarget")),
        );
        let target_line = lines
            .iter()
            .find(|(l, _)| l == "Target")
            .expect("Target line");
        assert!(!target_line.1.contains('\u{1b}'));
        assert!(!target_line.1.contains('\u{202e}'));
        assert!(target_line.1.contains("ESC"));
        assert!(
            lines
                .last()
                .is_some_and(|(_, t)| t.contains("unusual characters"))
        );

        let err_lines = properties_with_target(&e, "/srv/mylink", Some(Err(())));
        assert_eq!(
            err_lines
                .iter()
                .find(|(l, _)| l == "Target")
                .map(|(_, v)| v.as_str()),
            Some("Could not read target")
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
