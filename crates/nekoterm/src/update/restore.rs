//! What survives an update restart, and the rules for using it once.
//!
//! Right before the installer starts, the window writes one small file in the profile data
//! folder: the version being installed and the tabs that were open (kind, bookmark id or
//! quick-connect text, title). The next start reads it, deletes it, and, only if it is fresh and
//! for exactly the version now running, reopens the tabs as Reconnect tabs. Nothing here
//! connects to anything and nothing secret is stored: a
//! bookmark is its id, a quick connect is the text the Recent list already keeps (a password in an
//! address is refused before it gets that far), and a Private quick connect is never recorded.
//!
//! Everything that decides is a pure function ([`Snapshot::build`], [`parse`], [`decide`]); the
//! file functions at the end only move bytes.

use crate::pane_origin::RestoreTarget;
use nekoterm_core::update::{Version, text};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::Path;

/// The file's name in the data folder.
pub const FILE: &str = "update-restore.json";
/// A snapshot older than this (seconds) is ignored: the restart did not follow the update.
pub const MAX_AGE_SECS: u64 = 24 * 60 * 60;
/// A creation time this far ahead of the clock (seconds) is not believed.
const MAX_FUTURE_SECS: u64 = 60 * 60;
const FORMAT: u32 = 1;
/// The file is never read past this many bytes.
pub const MAX_FILE_BYTES: u64 = 256 * 1024;
/// Most tabs kept.
pub const MAX_TABS: usize = 30;
const TITLE_MAX: usize = 120;
const ID_MAX: usize = 200;
const QUICK_MAX: usize = 512;

/// What a tab was.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TabKind {
    /// A local shell: it starts fresh (no connection, no secret, no prompt).
    Local,
    /// A saved bookmark (any protocol), by id.
    Bookmark { id: String },
    /// A quick connect, by the text that opens it again.
    Quick { text: String },
    /// A container, discovered host or shell-list shell: structured names and ids, never a
    /// command line. It comes back as a placeholder whose Reconnect rebuilds it through the
    /// usual validators.
    Target { target: RestoreTarget },
    /// A kind from a newer build: the record is dropped when the file is read.
    #[serde(other)]
    Unknown,
}

/// One tab (one session).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabRecord {
    pub kind: TabKind,
    pub title: String,
    /// The name the user gave the tab ("Rename tab"), if any. Cleaned like a title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl TabRecord {
    /// A record with bounded, single-line text; None when it carries nothing usable (an empty id
    /// or text).
    pub fn new(kind: TabKind, title: &str) -> Option<TabRecord> {
        let kind = match kind {
            TabKind::Local => TabKind::Local,
            TabKind::Bookmark { id } if !id.is_empty() && id.chars().count() <= ID_MAX => {
                TabKind::Bookmark { id }
            }
            TabKind::Quick { text }
                if !text.trim().is_empty() && text.chars().count() <= QUICK_MAX =>
            {
                TabKind::Quick { text }
            }
            TabKind::Target { target } => TabKind::Target { target },
            _ => return None,
        };
        Some(TabRecord {
            kind,
            title: text::title(title, TITLE_MAX),
            name: None,
        })
    }

    /// The same record with the name the user gave the tab (cleaned; empty or none: no name).
    pub fn with_name(mut self, name: Option<&str>) -> TabRecord {
        self.name = name.and_then(crate::tab_label::clean_name);
        self
    }
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// The file's content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    format: u32,
    /// Seconds since the epoch when it was written.
    created: u64,
    /// The version the installer was started for.
    version: String,
    tabs: Vec<TabRecord>,
    /// Tabs over [`MAX_TABS`] that [`Snapshot::build`] could not keep (written, so the next start can say so).
    #[serde(default, skip_serializing_if = "is_zero")]
    dropped: usize,
    /// Records the file held that a read did not bring back (never written; set by [`parse`]).
    #[serde(skip)]
    left_out: usize,
    /// The titles of the first few records not brought back (never written; set by [`parse`]).
    #[serde(skip)]
    left_out_titles: Vec<String>,
}

impl Snapshot {
    /// The snapshot to write: the version being installed and the tabs. Record titles are cleaned
    /// here and again when read. No release title or notes (server text) is kept.
    pub fn build(version: &str, tabs: Vec<TabRecord>, now: u64) -> Snapshot {
        let dropped = tabs.len().saturating_sub(MAX_TABS);
        Snapshot {
            format: FORMAT,
            created: now,
            version: version.to_string(),
            tabs: tabs.into_iter().take(MAX_TABS).collect(),
            dropped,
            left_out: 0,
            left_out_titles: Vec::new(),
        }
    }

    pub fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    /// Seconds since the epoch when the quit wrote the file.
    pub fn created(&self) -> u64 {
        self.created
    }

    /// The titles of the first few records not brought back (see [`left_out`](Self::left_out)).
    pub fn left_out_titles(&self) -> &[String] {
        &self.left_out_titles
    }

    /// How many of the file's records were not brought back (over the limit of [`MAX_TABS`], or
    /// a record that did not pass the checks).
    pub fn left_out(&self) -> usize {
        self.left_out
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }
}

/// Why a file was not used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reject {
    /// Not JSON of ours, an unknown format, or values that make no sense.
    Malformed,
    /// Older than [`MAX_AGE_SECS`] (or from the future).
    Stale,
    /// For another version than the one running now (the update did not happen, or another one did).
    OtherVersion,
}

impl Reject {
    /// Why the saved tabs were not reopened, in words for the person.
    pub fn message(self) -> &'static str {
        match self {
            Reject::Malformed => "the saved tabs could not be read",
            Reject::Stale => "the saved tabs were too old",
            Reject::OtherVersion => "the saved tabs were for another version",
        }
    }
}

/// The line to show when `n` saved tabs were not reopened after an update (None for 0).
pub fn left_out_message(n: usize, titles: &[String]) -> Option<String> {
    (n > 0).then(|| {
        let mut line = format!(
            "{n} {} from before the update {} not reopened (over the limit of {MAX_TABS}, or no longer valid).",
            if n == 1 { "tab" } else { "tabs" },
            if n == 1 { "was" } else { "were" },
        );
        if let Some(named) = crate::session_restore::left_out_titles_clause(titles, n) {
            line.push(' ');
            line.push_str(&named);
        }
        line
    })
}

/// Read a snapshot. `running` is this build's version.
pub fn parse(bytes: &[u8], now: u64, running: &str) -> Result<Snapshot, Reject> {
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(Reject::Malformed);
    }
    let mut s: Snapshot = serde_json::from_slice(bytes).map_err(|_| Reject::Malformed)?;
    if s.format != FORMAT {
        return Err(Reject::Malformed);
    }
    if s.created > now.saturating_add(MAX_FUTURE_SECS)
        || now.saturating_sub(s.created) > MAX_AGE_SECS
    {
        return Err(Reject::Stale);
    }
    match (Version::parse(&s.version), Version::parse(running)) {
        (Some(a), Some(b)) if a == b => {}
        (Some(_), Some(_)) => return Err(Reject::OtherVersion),
        _ => return Err(Reject::Malformed),
    }
    // Defence in depth: what was written is cleaned again, and re-checked tab by tab.
    let held = s.tabs.len();
    let mut titles = Vec::new();
    let mut kept = Vec::new();
    for (i, t) in std::mem::take(&mut s.tabs).into_iter().enumerate() {
        let usable = (i < MAX_TABS)
            .then(|| TabRecord::new(t.kind.clone(), &t.title))
            .flatten();
        match usable {
            Some(r) => kept.push(r.with_name(t.name.as_deref())),
            None => crate::session_restore::note_left_out(&mut titles, t.name.as_deref(), &t.title),
        }
    }
    s.tabs = kept;
    s.left_out_titles = titles;
    s.left_out = held.saturating_sub(s.tabs.len()).saturating_add(s.dropped);
    Ok(s)
}

/// The tabs to reopen: those of a usable snapshot, and only when the setting "Bring my tabs back
/// after an update" is on. Anything else opens nothing. (The What's new tab does not depend on the
/// snapshot: see `whats_new`.)
pub fn decide(read: Result<Snapshot, Reject>, reopen_tabs: bool) -> Vec<TabRecord> {
    match read {
        Ok(s) if reopen_tabs => s.tabs,
        _ => Vec::new(),
    }
}

/// The records of one window for the restart file: none while the window is closing (it already
/// shut its tmux gateways down, so its tmux panes would read as plain shells, and the saved session
/// leaves a closing window out too).
pub fn records_of_window(closing: bool, live: impl FnOnce() -> Vec<TabRecord>) -> Vec<TabRecord> {
    if closing { Vec::new() } else { live() }
}

/// What the live pane of a tab shows about itself, for [`record_for`]. Only things the person or
/// the program chose at the start: never a title a program set afterwards (a terminal title can
/// hold a command line, with a password in it).
#[derive(Debug, Clone, Copy, Default)]
pub struct LivePane<'a> {
    pub private: bool,
    /// A Files (SFTP) pane.
    pub files: bool,
    /// A local shell that was not opened from a bookmark.
    pub plain_local: bool,
    pub bookmark_id: Option<&'a str>,
    /// The text a (non-private) quick connect was opened from.
    pub quick_text: Option<&'a str>,
    /// A container, discovered host or shell-list shell.
    pub target: Option<&'a RestoreTarget>,
    /// The bookmark's title, or the quick connect's host: what the tab was called when it opened.
    pub label: &'a str,
    /// The name the user gave the tab, carried by its origin pane only (each pane comes back as
    /// its own tab, and the name belongs to one of them).
    pub name: Option<&'a str>,
}

/// The record one live pane leaves, or None (a Private tab, a Files pane, a session with no
/// address to open again).
pub fn record_for(p: &LivePane) -> Option<TabRecord> {
    record_for_unnamed(p).map(|r| r.with_name(p.name))
}

fn record_for_unnamed(p: &LivePane) -> Option<TabRecord> {
    if p.private || p.files {
        return None;
    }
    if p.plain_local {
        return TabRecord::new(TabKind::Local, "");
    }
    if let Some(t) = p.target {
        return TabRecord::new(TabKind::Target { target: t.clone() }, p.label);
    }
    match (p.bookmark_id, p.quick_text) {
        (Some(id), _) => TabRecord::new(TabKind::Bookmark { id: id.to_string() }, p.label),
        (None, Some(t)) => TabRecord::new(
            TabKind::Quick {
                text: t.to_string(),
            },
            p.label,
        ),
        _ => None,
    }
}

/// Make the file match what the next start should find: write `snap`, or with None remove an
/// older one (a leftover from an update that did not happen must not apply to a later one).
pub fn sync_file(dir: &Path, snap: Option<&Snapshot>) -> std::io::Result<()> {
    match snap {
        Some(s) => write(dir, s),
        None => match std::fs::remove_file(dir.join(FILE)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
    }
}

/// What the quit did about the restart file, recorded in the pending-update row before the
/// installer starts, so the next start can tell "nothing was meant to be saved" from "it was saved"
/// and from "the write failed".
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RestartFile {
    /// No file was meant to be written (the setting is off, or a temporary profile).
    NotWanted,
    /// A file with this many tabs reached the disk.
    Written(usize),
    /// The write failed (or the data folder was unknown): the reason, bounded.
    Failed(String),
}

/// Longest reason kept in the row and shown in a notice.
const REASON_MAX: usize = 160;

/// A write error as the row and a notice keep it: one line, at most [`REASON_MAX`] characters.
pub fn bound_reason(text: &str) -> String {
    let one: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let one = one.trim();
    if one.chars().count() <= REASON_MAX {
        one.to_string()
    } else {
        let cut: String = one.chars().take(REASON_MAX).collect();
        format!("{cut}...")
    }
}

impl RestartFile {
    /// The outcome of the quit's restart-file step: `tab_count` is the tabs of the snapshot that
    /// was meant to be written (None: none was meant, the step only removed an older file) and
    /// `written` how the file step ended. A failure to remove an older file is not a lost tab.
    pub fn after_write(tab_count: Option<usize>, written: Result<(), String>) -> RestartFile {
        match (tab_count, written) {
            (None, _) => RestartFile::NotWanted,
            (Some(n), Ok(())) => RestartFile::Written(n),
            (Some(_), Err(why)) => RestartFile::Failed(bound_reason(&why)),
        }
    }

    /// The row field: `{"written": n}` or `{"failed": "<reason>"}`; nothing for `NotWanted`.
    pub fn to_value(&self) -> Option<serde_json::Value> {
        match self {
            RestartFile::NotWanted => None,
            RestartFile::Written(n) => Some(serde_json::json!({ "written": n })),
            RestartFile::Failed(why) => Some(serde_json::json!({ "failed": bound_reason(why) })),
        }
    }

    /// What a stored row says (a row from before this field, or an unreadable one: `NotWanted`).
    pub fn from_row(row: &serde_json::Value) -> RestartFile {
        let Some(f) = row.get(ROW_FIELD).and_then(|v| v.as_object()) else {
            return RestartFile::NotWanted;
        };
        if let Some(why) = f.get("failed").and_then(|v| v.as_str()) {
            return RestartFile::Failed(bound_reason(why));
        }
        match f.get("written").and_then(|v| v.as_u64()) {
            Some(n) => RestartFile::Written(usize::try_from(n).unwrap_or(usize::MAX)),
            None => RestartFile::NotWanted,
        }
    }
}

/// The pending-row field that holds a [`RestartFile`].
pub const ROW_FIELD: &str = "restart_file";

/// The warning for the start after an install quit, or None when nothing is wrong. `expected` is
/// what the quit recorded; `taken` is what this start found on disk.
pub fn restart_report(expected: &RestartFile, taken: &Taken) -> Option<String> {
    match expected {
        RestartFile::NotWanted => None,
        RestartFile::Failed(why) => Some(format!(
            "The tabs could not be saved before the update, so they were not reopened: {why}."
        )),
        RestartFile::Written(n) if *n > 0 && matches!(taken, Taken::NoFile) => Some(format!(
            "NekoTerm saved {n} tab(s) before the update but could not find them now, so they were not reopened."
        )),
        RestartFile::Written(_) => None,
    }
}

/// What a start found.
#[derive(Debug, PartialEq, Eq)]
pub enum Taken {
    NoFile,
    Rejected(Reject),
    Found(Box<Snapshot>),
}

/// Write the snapshot: to a new file in the same folder, flushed, then renamed over the real
/// name, so a reader sees all of it or none of it.
pub fn write(dir: &Path, s: &Snapshot) -> std::io::Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("{FILE}.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let res = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(&s.to_bytes())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, dir.join(FILE))
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Remove the file (also a leftover temporary one of this process). Missing is fine.
pub fn remove(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(FILE));
}

/// Read the file without deleting it (`take` deletes immediately; `Root` peeks on the background
/// store-open thread and calls `remove` off-thread once the window actually consumes it).
pub fn peek(dir: &Path, now: u64, running: &str) -> Taken {
    let path = dir.join(FILE);
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(_) => return Taken::NoFile,
    };
    let result = if meta.is_file() {
        let mut buf = Vec::new();
        match std::fs::File::open(&path)
            .and_then(|f| f.take(MAX_FILE_BYTES + 1).read_to_end(&mut buf))
        {
            Ok(_) => parse(&buf, now, running),
            Err(_) => Err(Reject::Malformed),
        }
    } else {
        Err(Reject::Malformed)
    };
    match result {
        Ok(s) => Taken::Found(Box::new(s)),
        Err(r) => Taken::Rejected(r),
    }
}

/// Read the file once: whatever it holds (usable or not) it is deleted, so it can never apply
/// twice or linger.
#[cfg(test)]
pub fn take(dir: &Path, now: u64, running: &str) -> Taken {
    let taken = peek(dir, now, running);
    if taken != Taken::NoFile {
        remove(dir);
    }
    taken
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    fn rec(kind: TabKind, t: &str) -> TabRecord {
        TabRecord::new(kind, t).unwrap()
    }

    fn sample(version: &str, tabs: Vec<TabRecord>) -> Snapshot {
        Snapshot::build(version, tabs, NOW)
    }

    fn tabs3() -> Vec<TabRecord> {
        vec![
            rec(TabKind::Local, "shell"),
            rec(TabKind::Bookmark { id: "b1".into() }, "prod"),
            rec(
                TabKind::Quick {
                    text: "me@host:2222".into(),
                },
                "me@host",
            ),
        ]
    }

    #[test]
    fn a_snapshot_round_trips() {
        let s = sample("0.1.0-rc.3", tabs3());
        let back = parse(&s.to_bytes(), NOW + 60, "0.1.0-rc.3").unwrap();
        assert_eq!(back, s);
        assert_eq!(back.tabs.len(), 3);
    }

    #[test]
    fn no_secret_field_exists_in_the_file() {
        let text = String::from_utf8(sample("0.1.0", tabs3()).to_bytes()).unwrap();
        for word in ["password", "passphrase", "secret", "token"] {
            assert!(!text.to_lowercase().contains(word), "{word} in {text}");
        }
    }

    #[test]
    fn stale_for_age_future_and_version() {
        let s = sample("0.1.0", tabs3()).to_bytes();
        assert!(parse(&s, NOW + MAX_AGE_SECS, "0.1.0").is_ok());
        assert_eq!(
            parse(&s, NOW + MAX_AGE_SECS + 1, "0.1.0"),
            Err(Reject::Stale)
        );
        // Written "in the future" by more than the allowed skew.
        assert_eq!(
            parse(&s, NOW - MAX_FUTURE_SECS - 1, "0.1.0"),
            Err(Reject::Stale)
        );
        assert!(parse(&s, NOW - 10, "0.1.0").is_ok());
        // The running build is not the version that was installed.
        assert_eq!(parse(&s, NOW, "0.1.0-rc.2"), Err(Reject::OtherVersion));
        assert_eq!(parse(&s, NOW, "0.1.1"), Err(Reject::OtherVersion));
        // A build whose version does not parse never matches.
        assert_eq!(parse(&s, NOW, "dev"), Err(Reject::Malformed));
    }

    #[test]
    fn malformed_files_are_refused() {
        for bad in [
            &b""[..],
            b"not json",
            b"{}",
            b"[1,2]",
            br#"{"format":2,"created":1800000000,"version":"0.1.0","title":"","notes":"","tabs":[]}"#,
            br#"{"format":1,"created":"x","version":"0.1.0","title":"","notes":"","tabs":[]}"#,
            br#"{"format":1,"created":1800000000,"version":"nope","title":"","notes":"","tabs":[]}"#,
        ] {
            assert_eq!(parse(bad, NOW, "0.1.0"), Err(Reject::Malformed), "{bad:?}");
        }
        let big = vec![b' '; MAX_FILE_BYTES as usize + 1];
        assert_eq!(parse(&big, NOW, "0.1.0"), Err(Reject::Malformed));
    }

    #[test]
    fn a_read_counts_the_records_it_did_not_bring_back() {
        let mut s = sample("0.1.0", Vec::new());
        s.tabs = (0..MAX_TABS + 4)
            .map(|i| TabRecord {
                kind: TabKind::Bookmark {
                    id: format!("b{i}"),
                },
                title: "t".into(),
                name: None,
            })
            .chain([TabRecord {
                kind: TabKind::Bookmark { id: String::new() },
                title: "empty id".into(),
                name: None,
            }])
            .collect();
        let got = parse(&s.to_bytes(), NOW, "0.1.0").unwrap();
        assert_eq!(got.tab_count(), MAX_TABS);
        assert_eq!(got.left_out(), 5);
        assert!(Reject::Stale.message().contains("too old"));
        assert_eq!(left_out_message(0, &[]), None);
        assert!(
            left_out_message(5, &[])
                .expect("a line")
                .starts_with("5 tabs from before the update were not reopened")
        );
    }

    #[test]
    fn left_out_message_names_the_dropped_tabs() {
        let mut s = sample("0.1.0", Vec::new());
        s.tabs = (0..MAX_TABS + 4)
            .map(|i| TabRecord {
                kind: TabKind::Bookmark {
                    id: format!("b{i}"),
                },
                title: format!("tab{i}"),
                name: None,
            })
            .chain([TabRecord {
                kind: TabKind::Bookmark { id: String::new() },
                title: "empty id".into(),
                name: Some("mine".into()),
            }])
            .collect();
        let got = parse(&s.to_bytes(), NOW, "0.1.0").unwrap();
        let titles = got.left_out_titles();
        assert_eq!(titles.len(), 5);
        assert!(titles.contains(&"mine".to_string()), "{titles:?}");
        assert!(titles.contains(&"tab30".to_string()), "{titles:?}");
        let msg = left_out_message(got.left_out(), titles).expect("a line");
        assert!(
            msg.contains("\"mine\"") && msg.contains("\"tab33\""),
            "{msg}"
        );
        // More than the list holds: the rest is a count.
        let mut many = sample("0.1.0", Vec::new());
        many.tabs = (0..MAX_TABS + 14)
            .map(|i| TabRecord {
                kind: TabKind::Bookmark {
                    id: format!("b{i}"),
                },
                title: format!("tab{i}"),
                name: None,
            })
            .collect();
        let got = parse(&many.to_bytes(), NOW, "0.1.0").unwrap();
        assert_eq!(got.left_out_titles().len(), 10);
        let msg = left_out_message(got.left_out(), got.left_out_titles()).unwrap();
        assert!(msg.contains("and 4 more"), "{msg}");
    }

    #[test]
    fn hostile_content_is_cleaned_and_bounded_on_read() {
        let mut s = sample("0.1.0", Vec::new());
        s.tabs = (0..MAX_TABS + 50)
            .map(|i| TabRecord {
                kind: TabKind::Bookmark {
                    id: format!("b{i}"),
                },
                title: "x\u{202e}".repeat(100),
                name: None,
            })
            .chain([
                TabRecord {
                    kind: TabKind::Bookmark { id: String::new() },
                    title: "empty id".into(),
                    name: None,
                },
                TabRecord {
                    kind: TabKind::Quick { text: " ".into() },
                    title: "blank".into(),
                    name: None,
                },
            ])
            .collect();
        let got = parse(&s.to_bytes(), NOW, "0.1.0").unwrap();
        assert!(got.tabs.len() <= MAX_TABS);
        assert!(
            got.tabs
                .iter()
                .all(|t| t.title.chars().count() <= TITLE_MAX + 1 && !t.title.contains('\u{202e}'))
        );
    }

    #[test]
    fn private_and_empty_records_cannot_be_made() {
        // The type has no "private" kind: a caller that skips private tabs writes nothing about
        // them, and a record with no usable address cannot exist.
        assert!(TabRecord::new(TabKind::Bookmark { id: "".into() }, "x").is_none());
        assert!(TabRecord::new(TabKind::Quick { text: "  ".into() }, "x").is_none());
        assert!(
            TabRecord::new(
                TabKind::Quick {
                    text: "a".repeat(QUICK_MAX + 1)
                },
                "x"
            )
            .is_none()
        );
    }

    #[test]
    fn build_caps_the_tab_count() {
        let many: Vec<TabRecord> = (0..MAX_TABS + 10)
            .map(|_| rec(TabKind::Local, "s"))
            .collect();
        assert_eq!(sample("0.1.0", many).tabs.len(), MAX_TABS);
    }

    /// Quit-restore model: tabs over the cap are said to be left out when the file is read.
    #[test]
    fn tabs_over_the_cap_are_counted_when_the_file_is_read() {
        let many: Vec<TabRecord> = (0..MAX_TABS + 4)
            .map(|_| rec(TabKind::Local, "s"))
            .collect();
        let bytes = Snapshot::build("0.1.0", many, 1_000).to_bytes();
        let back = parse(&bytes, 1_000, "0.1.0").expect("reads");
        assert_eq!(back.tab_count(), MAX_TABS);
        assert_eq!(back.left_out(), 4);
        let few = Snapshot::build("0.1.0", tabs3(), 1_000).to_bytes();
        assert_eq!(parse(&few, 1_000, "0.1.0").expect("reads").left_out(), 0);
    }

    /// A hand-edited file with a huge count must not panic or wrap.
    #[test]
    fn a_huge_dropped_count_saturates() {
        let mut v: serde_json::Value =
            serde_json::from_slice(&Snapshot::build("0.1.0", tabs3(), 1_000).to_bytes())
                .expect("json");
        v["dropped"] = serde_json::json!(usize::MAX);
        let bytes = serde_json::to_vec(&v).expect("bytes");
        let back = parse(&bytes, 1_000, "0.1.0").expect("reads");
        assert_eq!(back.left_out(), usize::MAX);
        assert!(left_out_message(back.left_out(), back.left_out_titles()).is_some());
    }

    #[test]
    fn a_closing_window_leaves_no_restart_records() {
        let live = || vec![rec(TabKind::Local, "s")];
        assert_eq!(records_of_window(false, live).len(), 1);
        assert!(records_of_window(true, live).is_empty());
    }

    #[test]
    fn decide_gives_tabs_only_when_the_setting_is_on() {
        let s = sample("0.1.0-rc.3", tabs3());
        assert_eq!(decide(Ok(s.clone()), true).len(), 3);
        assert!(decide(Ok(s), false).is_empty());
        for r in [Reject::Malformed, Reject::Stale, Reject::OtherVersion] {
            assert!(decide(Err(r), true).is_empty());
        }
    }

    #[test]
    fn the_tab_cap_is_small_enough_to_reopen_by_hand() {
        let cap = std::hint::black_box(MAX_TABS);
        assert!(
            cap <= 30,
            "{cap} tabs would be 100 Reconnect tabs to close by hand"
        );
    }

    fn live<'a>() -> LivePane<'a> {
        LivePane::default()
    }

    #[test]
    fn a_record_carries_the_bookmark_label_or_the_host_never_a_terminal_title() {
        // The label is what the tab was called when it opened; a program's later title
        // (`mysql -pXXX`) is not an input at all.
        let b = record_for(&LivePane {
            bookmark_id: Some("b1"),
            label: "prod",
            ..live()
        })
        .unwrap();
        assert_eq!(b.title, "prod");
        let q = record_for(&LivePane {
            quick_text: Some("me@host:2222"),
            label: "me@host",
            ..live()
        })
        .unwrap();
        assert_eq!(
            (q.kind, q.title.as_str()),
            (
                TabKind::Quick {
                    text: "me@host:2222".into()
                },
                "me@host"
            )
        );
        let l = record_for(&LivePane {
            plain_local: true,
            label: "mysql -pSECRET",
            ..live()
        })
        .unwrap();
        assert_eq!((l.kind, l.title.as_str()), (TabKind::Local, ""));
    }

    #[test]
    fn private_files_and_addressless_panes_leave_no_record() {
        for p in [
            LivePane {
                private: true,
                quick_text: Some("me@host"),
                label: "me@host",
                ..live()
            },
            LivePane {
                private: true,
                bookmark_id: Some("b1"),
                label: "x",
                ..live()
            },
            LivePane {
                private: true,
                plain_local: true,
                ..live()
            },
            LivePane {
                files: true,
                bookmark_id: Some("b1"),
                label: "x",
                ..live()
            },
            live(),
        ] {
            assert_eq!(record_for(&p), None, "{p:?}");
        }
    }

    #[test]
    fn sync_file_removes_an_older_file_when_there_is_nothing_to_write() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), &sample("0.1.0", tabs3())).unwrap();
        assert!(d.path().join(FILE).is_file());
        sync_file(d.path(), None).unwrap();
        assert!(!d.path().join(FILE).exists());
        // Nothing there: still fine.
        sync_file(d.path(), None).unwrap();
        // And with a snapshot it writes.
        sync_file(d.path(), Some(&sample("0.1.0", tabs3()))).unwrap();
        assert!(d.path().join(FILE).is_file());
    }

    #[test]
    fn write_then_take_uses_the_file_once() {
        let d = tempfile::tempdir().unwrap();
        let s = sample("0.1.0", tabs3());
        write(d.path(), &s).unwrap();
        assert!(d.path().join(FILE).is_file());
        // No temporary file is left behind.
        let names: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1, "{names:?}");
        assert_eq!(take(d.path(), NOW, "0.1.0"), Taken::Found(Box::new(s)));
        assert!(!d.path().join(FILE).exists());
        assert_eq!(take(d.path(), NOW, "0.1.0"), Taken::NoFile);
    }

    #[test]
    fn take_removes_unusable_files_too() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), &sample("0.1.0", tabs3())).unwrap();
        assert_eq!(
            take(d.path(), NOW, "0.2.0"),
            Taken::Rejected(Reject::OtherVersion)
        );
        assert!(!d.path().join(FILE).exists());
        std::fs::write(d.path().join(FILE), b"garbage").unwrap();
        assert_eq!(
            take(d.path(), NOW, "0.1.0"),
            Taken::Rejected(Reject::Malformed)
        );
        assert!(!d.path().join(FILE).exists());
    }

    #[test]
    fn write_replaces_an_older_file() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), &sample("0.1.0", tabs3())).unwrap();
        write(d.path(), &sample("0.1.1", Vec::new())).unwrap();
        match take(d.path(), NOW, "0.1.1") {
            Taken::Found(s) => assert!(s.tabs.is_empty()),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_file_holds_no_server_text_and_an_old_file_with_it_still_reads() {
        let v: serde_json::Value =
            serde_json::from_slice(&sample("0.1.0", tabs3()).to_bytes()).unwrap();
        for k in ["title", "notes"] {
            assert!(v.get(k).is_none(), "{k} is written");
        }
        let old = br#"{"format":1,"created":1800000000,"version":"0.1.0","title":"Release","notes":"- x","tabs":[]}"#;
        assert!(parse(old, NOW, "0.1.0").is_ok());
    }

    #[test]
    fn a_tab_name_is_kept_in_the_record_and_cleaned_on_read() {
        let r = record_for(&LivePane {
            bookmark_id: Some("b1"),
            label: "prod",
            name: Some("  db \n"),
            ..live()
        })
        .unwrap();
        assert_eq!(r.name.as_deref(), Some("db"));
        let l = record_for(&LivePane {
            plain_local: true,
            name: Some("scratch"),
            ..live()
        })
        .unwrap();
        assert_eq!(l.name.as_deref(), Some("scratch"));
        // No name, or a blank one: none.
        let n = record_for(&LivePane {
            bookmark_id: Some("b1"),
            name: Some("  "),
            ..live()
        })
        .unwrap();
        assert_eq!(n.name, None);
        // Written, read back: the name survives, and a hostile one is cleaned.
        let mut hostile = r.clone();
        hostile.name = Some("a\u{202e}b\nc".into());
        let s = sample("0.1.0", vec![r, hostile]);
        let got = parse(&s.to_bytes(), NOW, "0.1.0").unwrap();
        assert_eq!(got.tabs[0].name.as_deref(), Some("db"));
        assert_eq!(got.tabs[1].name.as_deref(), Some("ab c"));
        // A file from before names existed has none.
        let old = format!(
            r#"{{"format":1,"created":{NOW},"version":"0.1.0","tabs":[{{"kind":{{"type":"local"}},"title":""}}]}}"#
        );
        let got = parse(old.as_bytes(), NOW, "0.1.0").unwrap();
        assert_eq!(got.tabs[0].name, None);
    }

    #[test]
    fn a_tab_kind_from_a_newer_build_is_dropped_not_the_whole_file() {
        let newer = format!(
            r#"{{"format":1,"created":{NOW},"version":"0.1.0","tabs":[{{"kind":{{"type":"local"}},"title":"a"}},{{"kind":{{"type":"hologram"}},"title":"b"}},{{"kind":{{"type":"target","target":{{"kind":"podman","name":"x"}}}},"title":"c"}}]}}"#
        );
        let got = parse(newer.as_bytes(), NOW, "0.1.0").expect("still loads");
        assert_eq!(got.tabs.len(), 2);
        assert_eq!(got.tabs[0].kind, TabKind::Local);
        assert_eq!(
            got.tabs[1].kind,
            TabKind::Target {
                target: RestoreTarget::Unknown
            }
        );
    }

    #[test]
    fn a_target_pane_survives_an_update_restart_as_a_target_record() {
        let t = RestoreTarget::Docker {
            context: None,
            name: "web".into(),
            shell: "/bin/sh".into(),
        };
        let r = record_for(&LivePane {
            target: Some(&t),
            label: "docker: web",
            name: Some("my web"),
            ..LivePane::default()
        })
        .expect("a record");
        assert_eq!(r.kind, TabKind::Target { target: t.clone() });
        assert_eq!(r.title, "docker: web");
        assert_eq!(r.name.as_deref(), Some("my web"));
        // It goes through the file and comes back the same.
        let s = Snapshot::build("0.1.0", vec![r.clone()], NOW);
        let got = parse(&s.to_bytes(), NOW, "0.1.0").unwrap();
        assert_eq!(got.tabs, vec![r]);
        // A private pane still leaves nothing.
        assert!(
            record_for(&LivePane {
                private: true,
                target: Some(&t),
                ..LivePane::default()
            })
            .is_none()
        );
    }

    #[test]
    fn peek_leaves_file_on_disk_until_remove_is_called() {
        let d = tempfile::tempdir().unwrap();
        let s = sample("0.1.0", tabs3());
        write(d.path(), &s).unwrap();
        assert_eq!(
            peek(d.path(), NOW, "0.1.0"),
            Taken::Found(Box::new(s.clone()))
        );
        assert!(
            d.path().join(FILE).is_file(),
            "peek must not delete the file"
        );
        assert_eq!(peek(d.path(), NOW, "0.1.0"), Taken::Found(Box::new(s)));
        remove(d.path());
        assert!(!d.path().join(FILE).exists());
        assert_eq!(peek(d.path(), NOW, "0.1.0"), Taken::NoFile);
    }

    #[test]
    fn a_missing_restart_file_after_an_install_quit_is_reported() {
        // The quit wrote 3 tabs; the next start finds no file: say so.
        let msg = restart_report(&RestartFile::Written(3), &Taken::NoFile).unwrap();
        assert!(msg.contains("3 tab"), "{msg}");
        // The file is there (or has its own rejection notice): nothing more to say.
        let found = Taken::Found(Box::new(sample("0.2.0", tabs3())));
        assert_eq!(restart_report(&RestartFile::Written(3), &found), None);
        assert_eq!(
            restart_report(&RestartFile::Written(3), &Taken::Rejected(Reject::Stale)),
            None
        );
        // No file was meant, or it held no tabs: a missing file is right.
        assert_eq!(
            restart_report(&RestartFile::NotWanted, &Taken::NoFile),
            None
        );
        assert_eq!(
            restart_report(&RestartFile::Written(0), &Taken::NoFile),
            None
        );
        // A failed write is reported with its reason, whatever the next start finds.
        for taken in [Taken::NoFile, Taken::Rejected(Reject::OtherVersion)] {
            let msg = restart_report(&RestartFile::Failed("disk full".into()), &taken).unwrap();
            assert!(msg.contains("disk full"), "{msg}");
        }
    }

    #[test]
    fn the_quits_restart_file_step_becomes_an_outcome() {
        // No snapshot was meant (only an older file removed): a failure there loses no tab.
        assert_eq!(
            RestartFile::after_write(None, Err("busy".into())),
            RestartFile::NotWanted
        );
        assert_eq!(
            RestartFile::after_write(None, Ok(())),
            RestartFile::NotWanted
        );
        assert_eq!(
            RestartFile::after_write(Some(3), Ok(())),
            RestartFile::Written(3)
        );
        assert_eq!(
            RestartFile::after_write(Some(3), Err("disk full".into())),
            RestartFile::Failed("disk full".into())
        );
    }

    #[test]
    fn a_restart_file_outcome_keeps_one_line_and_a_bounded_reason() {
        let long = format!("bad\n{}", "x".repeat(500));
        let v = RestartFile::Failed(long).to_value().unwrap();
        let why = v["failed"].as_str().unwrap();
        assert!(!why.contains('\n'));
        assert!(why.chars().count() <= 163);
        assert_eq!(RestartFile::NotWanted.to_value(), None);
    }
}
