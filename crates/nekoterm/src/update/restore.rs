//! What survives an update restart, and the rules for using it once.
//!
//! Right before the installer starts, the window writes one small file in the profile data
//! folder: the tabs that were open (kind, bookmark id or quick-connect text, title) and the
//! release notes of the version being installed. The next start reads it, deletes it, and, only
//! if it is fresh and for exactly the version now running, reopens the tabs as Reconnect tabs and
//! opens a "What's new" tab. Nothing here connects to anything and nothing secret is stored: a
//! bookmark is its id, a quick connect is the text the Recent list already keeps (a password in an
//! address is refused before it gets that far), and a Private quick connect is never recorded.
//!
//! Everything that decides is a pure function ([`Snapshot::build`], [`parse`], [`decide`]); the
//! file functions at the end only move bytes.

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
pub const MAX_TABS: usize = 100;
const TITLE_MAX: usize = 120;
const ID_MAX: usize = 200;
const QUICK_MAX: usize = 512;
const CUT_MARKER: &str = "\n[The rest of the notes is not shown.]";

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
}

/// One tab (one session).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabRecord {
    pub kind: TabKind,
    pub title: String,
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
            _ => return None,
        };
        Some(TabRecord {
            kind,
            title: text::title(title, TITLE_MAX),
        })
    }
}

/// The notes of the version that was installed, shown in the "What's new" tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhatsNew {
    pub version: String,
    pub title: String,
    pub notes: String,
}

/// The file's content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    format: u32,
    /// Seconds since the epoch when it was written.
    created: u64,
    /// The version the installer was started for.
    version: String,
    title: String,
    notes: String,
    tabs: Vec<TabRecord>,
}

/// Notes as shown: server text, written out and bounded again, without doubling a cut marker.
pub fn clean_notes(s: &str) -> String {
    match s.strip_suffix(CUT_MARKER) {
        Some(body) => {
            let mut out = text::notes(body);
            if !out.ends_with(CUT_MARKER) {
                out.push_str(CUT_MARKER);
            }
            out
        }
        None => text::notes(s),
    }
}

impl Snapshot {
    /// The snapshot to write. `tabs` is empty when the person turned reopening off (the notes
    /// are still kept). Titles and notes are cleaned here and again when read.
    pub fn build(
        version: &str,
        title: &str,
        notes: &str,
        tabs: Vec<TabRecord>,
        now: u64,
    ) -> Snapshot {
        Snapshot {
            format: FORMAT,
            created: now,
            version: version.to_string(),
            title: text::title(title, text::TITLE_MAX),
            notes: clean_notes(notes),
            tabs: tabs.into_iter().take(MAX_TABS).collect(),
        }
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
    s.title = text::title(&s.title, text::TITLE_MAX);
    s.notes = clean_notes(&s.notes);
    s.tabs = s
        .tabs
        .into_iter()
        .take(MAX_TABS)
        .filter_map(|t| TabRecord::new(t.kind, &t.title))
        .collect();
    Ok(s)
}

/// What the start opens.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Plan {
    pub tabs: Vec<TabRecord>,
    pub whats_new: Option<WhatsNew>,
}

/// The decision: a usable snapshot gives a "What's new" tab always, and the tabs only when the
/// setting "After an update, reopen my tabs" is on. Anything else opens nothing extra.
pub fn decide(read: Result<Snapshot, Reject>, reopen_tabs: bool) -> Plan {
    match read {
        Ok(s) => Plan {
            whats_new: Some(WhatsNew {
                version: s.version,
                title: s.title,
                notes: s.notes,
            }),
            tabs: if reopen_tabs { s.tabs } else { Vec::new() },
        },
        Err(_) => Plan::default(),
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

/// Read the file once: whatever it holds (usable or not) it is deleted, so it can never apply
/// twice or linger.
pub fn take(dir: &Path, now: u64, running: &str) -> Taken {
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
    remove(dir);
    match result {
        Ok(s) => Taken::Found(Box::new(s)),
        Err(r) => Taken::Rejected(r),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    fn rec(kind: TabKind, t: &str) -> TabRecord {
        TabRecord::new(kind, t).unwrap()
    }

    fn sample(version: &str, tabs: Vec<TabRecord>) -> Snapshot {
        Snapshot::build(version, "Release", "- fixes", tabs, NOW)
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
            br#"{"format":1,"created":1800000000,"version":"0.1.0","title":"","notes":"","tabs":[{"kind":{"type":"ssh"},"title":"x"}]}"#,
        ] {
            assert_eq!(parse(bad, NOW, "0.1.0"), Err(Reject::Malformed), "{bad:?}");
        }
        let big = vec![b' '; MAX_FILE_BYTES as usize + 1];
        assert_eq!(parse(&big, NOW, "0.1.0"), Err(Reject::Malformed));
    }

    #[test]
    fn hostile_content_is_cleaned_and_bounded_on_read() {
        let mut s = sample("0.1.0", Vec::new());
        s.notes = "ok\u{1b}[31m red \u{202e}rtl\n".into();
        s.title = "t\u{7}".into();
        s.tabs = (0..MAX_TABS + 50)
            .map(|i| TabRecord {
                kind: TabKind::Bookmark {
                    id: format!("b{i}"),
                },
                title: "x\u{202e}".repeat(100),
            })
            .chain([
                TabRecord {
                    kind: TabKind::Bookmark { id: String::new() },
                    title: "empty id".into(),
                },
                TabRecord {
                    kind: TabKind::Quick { text: " ".into() },
                    title: "blank".into(),
                },
            ])
            .collect();
        let got = parse(&s.to_bytes(), NOW, "0.1.0").unwrap();
        assert!(!got.notes.contains('\u{1b}') && !got.notes.contains('\u{202e}'));
        assert!(got.notes.contains("\\u{1b}") && got.notes.contains("\\u{202e}"));
        assert!(!got.title.contains('\u{7}'));
        assert!(got.tabs.len() <= MAX_TABS);
        assert!(
            got.tabs
                .iter()
                .all(|t| t.title.chars().count() <= TITLE_MAX + 1 && !t.title.contains('\u{202e}'))
        );
    }

    #[test]
    fn whats_new_content_is_server_text_written_out() {
        let n = clean_notes("a\u{1b}[31mb\u{202e}c\u{200b}d\0e");
        assert!(n.chars().all(|c| !c.is_control() || c == '\n'));
        assert!(!n.contains('\u{202e}') && !n.contains('\u{200b}'));
        // Cleaning is stable: a second pass changes nothing, including a cut marker.
        assert_eq!(clean_notes(&n), n);
        let long = "line\n".repeat(500);
        let cut = clean_notes(&long);
        assert!(cut.ends_with(CUT_MARKER));
        assert_eq!(cut.matches("not shown").count(), 1);
        assert_eq!(clean_notes(&cut), cut);
        let huge = clean_notes(&"x".repeat(100_000));
        assert_eq!(clean_notes(&huge).matches("not shown").count(), 1);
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

    #[test]
    fn decide_opens_notes_always_and_tabs_by_setting() {
        let s = sample("0.1.0-rc.3", tabs3());
        let on = decide(Ok(s.clone()), true);
        assert_eq!(on.tabs.len(), 3);
        let w = on.whats_new.unwrap();
        assert_eq!(
            (w.version.as_str(), w.notes.as_str()),
            ("0.1.0-rc.3", "- fixes")
        );
        let off = decide(Ok(s), false);
        assert!(off.tabs.is_empty());
        assert!(off.whats_new.is_some());
        for r in [Reject::Malformed, Reject::Stale, Reject::OtherVersion] {
            assert_eq!(decide(Err(r), true), Plan::default());
        }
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
}
