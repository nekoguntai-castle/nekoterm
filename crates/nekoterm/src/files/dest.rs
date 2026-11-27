//! What may be written where on this computer before a download starts. The engine asks about a
//! file that already exists, but it does not know what the user's own folder holds: a name that is
//! a link to somewhere else would have the server's files written into the link's target, and a
//! name that is a folder would be merged into without a word. Both are decided here, from what is
//! really at the name (`symlink_metadata`: the link itself, never what it points to).

use nekoterm_core::ssh::sftp::FileType;
use std::path::Path;

/// What is at a local name now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalKind {
    Absent,
    File,
    Dir,
    /// A link, whatever it points to (also a link to nothing).
    Symlink,
    /// Something that could not be looked at (permission, a name too long, ...): the reason.
    Unknown(String),
}

pub fn inspect(path: &Path) -> LocalKind {
    match std::fs::symlink_metadata(path) {
        Ok(m) => {
            let t = m.file_type();
            if t.is_symlink() {
                LocalKind::Symlink
            } else if t.is_dir() {
                LocalKind::Dir
            } else {
                LocalKind::File
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => LocalKind::Absent,
        Err(e) => LocalKind::Unknown(e.kind().to_string()),
    }
}

/// What to do with one top-level item of a download.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Plan {
    /// Queue it (an existing file is the engine's own conflict question).
    Proceed,
    /// A folder is going into an existing folder: ask once.
    AskMerge,
    /// Do not start it; the text says why, in plain words (`name` is drawn safely already).
    Refuse(String),
}

/// The decision: the kind of the remote item and what is at the local name.
pub fn plan_download(remote: FileType, local: &LocalKind, name: &str) -> Plan {
    match (remote, local) {
        (_, LocalKind::Symlink) => Plan::Refuse(format!(
            "\"{name}\" is a link in the folder you chose, so \"{name}\" from the server was not downloaded (it would be written wherever the link points). Remove the link or choose another folder."
        )),
        (_, LocalKind::Unknown(why)) => Plan::Refuse(format!(
            "\"{name}\" could not be checked in the folder you chose ({why}), so it was not downloaded."
        )),
        (FileType::Dir, LocalKind::Dir) => Plan::AskMerge,
        (FileType::Dir, _) => Plan::Proceed,
        (_, LocalKind::Dir) => Plan::Refuse(format!(
            "A folder named \"{name}\" is already there, so the file \"{name}\" was not downloaded."
        )),
        (_, _) => Plan::Proceed,
    }
}

/// The question for folders that would be merged into existing ones.
pub fn merge_question(names: &[String]) -> (String, String) {
    match names {
        [one] => (
            "Folder already there".to_string(),
            format!("A folder named {one} is already there. Put the files into it?"),
        ),
        many => (
            "Folders already there".to_string(),
            format!(
                "{} folders are already there ({}). Put the files into them?",
                many.len(),
                many.iter()
                    .take(5)
                    .map(|n| format!("\"{n}\""))
                    .collect::<Vec<_>>()
                    .join(", ")
                    + if many.len() > 5 { ", ..." } else { "" }
            ),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(remote: FileType, local: LocalKind) -> Plan {
        plan_download(remote, &local, "x")
    }

    #[test]
    fn a_link_is_refused_for_every_kind_of_item() {
        for k in [
            FileType::Dir,
            FileType::File,
            FileType::Symlink,
            FileType::Unknown,
        ] {
            let Plan::Refuse(why) = plan(k, LocalKind::Symlink) else {
                panic!("{k:?} onto a link must be refused");
            };
            assert!(why.contains("\"x\" is a link"), "{why}");
        }
    }

    #[test]
    fn an_existing_folder_is_asked_about_only_for_a_folder() {
        assert_eq!(plan(FileType::Dir, LocalKind::Dir), Plan::AskMerge);
        assert_eq!(plan(FileType::Dir, LocalKind::Absent), Plan::Proceed);
        // A folder onto a file: the engine's own question.
        assert_eq!(plan(FileType::Dir, LocalKind::File), Plan::Proceed);
        assert!(matches!(
            plan(FileType::File, LocalKind::Dir),
            Plan::Refuse(_)
        ));
        assert!(matches!(
            plan(FileType::Symlink, LocalKind::Dir),
            Plan::Refuse(_)
        ));
    }

    #[test]
    fn a_file_onto_a_file_is_the_engines_conflict_question() {
        assert_eq!(plan(FileType::File, LocalKind::File), Plan::Proceed);
        assert_eq!(plan(FileType::File, LocalKind::Absent), Plan::Proceed);
    }

    #[test]
    fn something_that_cannot_be_looked_at_is_not_written_to() {
        assert!(matches!(
            plan(
                FileType::File,
                LocalKind::Unknown("permission denied".into())
            ),
            Plan::Refuse(_)
        ));
    }

    #[test]
    fn the_merge_question_is_one_for_all_the_folders() {
        let (_, one) = merge_question(&["data".to_string()]);
        assert_eq!(
            one,
            "A folder named data is already there. Put the files into it?"
        );
        let (_, many) = merge_question(&["a".to_string(), "b".to_string()]);
        assert!(
            many.starts_with("2 folders are already there (\"a\", \"b\")"),
            "{many}"
        );
    }

    #[test]
    fn inspect_sees_the_name_and_not_where_a_link_points() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(inspect(&d.path().join("nothing")), LocalKind::Absent);
        std::fs::write(d.path().join("f"), b"1").unwrap();
        assert_eq!(inspect(&d.path().join("f")), LocalKind::File);
        std::fs::create_dir(d.path().join("sub")).unwrap();
        assert_eq!(inspect(&d.path().join("sub")), LocalKind::Dir);
    }

    /// The reviewer's probe: `Downloads/evil` is a link to another folder, and a remote folder
    /// `evil` is downloaded into `Downloads`. Before the check, the server's file landed in the
    /// link's target without a question; now the item is refused and nothing is queued.
    #[cfg(unix)]
    #[test]
    fn a_folder_downloaded_onto_a_local_link_is_refused_and_nothing_is_written() {
        let d = tempfile::tempdir().unwrap();
        let chosen = d.path().join("Downloads");
        let elsewhere = d.path().join("dotssh");
        std::fs::create_dir_all(&chosen).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, chosen.join("evil")).unwrap();
        // A link to nothing is a link too.
        std::os::unix::fs::symlink(d.path().join("gone"), chosen.join("dangling")).unwrap();
        for name in ["evil", "dangling"] {
            let local = inspect(&chosen.join(name));
            assert_eq!(local, LocalKind::Symlink, "{name}");
            assert!(matches!(
                plan_download(FileType::Dir, &local, name),
                Plan::Refuse(_)
            ));
        }
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    }
}
