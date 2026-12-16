//! The "folder checks are stuck" state.
//!
//! Folder checks run on helper threads that can hang on a dead network share
//! (`nekoterm_core::stuck_checks_full`). While the list of stuck helpers is full no new check is
//! started, so start folders fall back to the home folder (each such tab says so itself, see
//! `CwdFallback`). That is a state of the whole app, not of one tab: it is a lasting entry
//! (`lasting_status::Kind::StuckFolders`) for as long as it stands, shown in the window the person
//! is in and closed for every window at once. The decision is `Entries::set_condition`; this file
//! holds the words.

/// What the entry says.
pub const TEXT: &str = "Folder checks are stuck on unreachable locations (a network share that does not answer), so new tabs start in the home folder instead of their start folder until the stuck checks end or NekoTerm is restarted.";

/// How often the lasting entry asks again whether the checks are still stuck.
pub const RECHECK: std::time::Duration = std::time::Duration::from_secs(5);

/// Is `text` the core's warning that a tab started in another folder than the one asked for
/// (`nekoterm_core::CwdFallback::notice_text`)? Every wording starts the same way.
pub fn is_start_folder_notice(text: &str) -> bool {
    text.starts_with("The start folder ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_core::{CwdFallback, DirCheck};
    use std::path::PathBuf;

    #[test]
    fn every_start_folder_wording_is_recognised_and_other_text_is_not() {
        for reason in [DirCheck::Hung, DirCheck::NotDir, DirCheck::Unknown] {
            for used in [None, Some(PathBuf::from("/home/x"))] {
                let text = CwdFallback {
                    folder: PathBuf::from("/mnt/gone"),
                    reason,
                    used,
                }
                .notice_text();
                assert!(is_start_folder_notice(&text), "{text}");
            }
        }
        assert!(!is_start_folder_notice("Log file could not be written."));
        assert!(!is_start_folder_notice(TEXT));
    }
}
