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
