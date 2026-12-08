//! Remote folder bookmarks ("pinned paths") per host, stored in SQLite (`pinned_paths`).
//!
//! Rules enforced on every write, import, and sync pull:
//!
//! * **Canonical host keys.** Every pin belongs to either a saved bookmark
//!   (`bookmark:<id>`) or a concrete non-private SSH target
//!   (`host:<user>@<lowercased-host>:<port>`). Private sessions never read or write pins.
//! * **Strict validation & normalization.** Paths are non-empty, absolute (`/...`), bounded
//!   at [`MAX_PATH_BYTES`] bytes, free of NUL/control characters, with repeated slashes collapsed
//!   and trailing slashes stripped (except `"/"`). Labels are bounded at [`MAX_LABEL_BYTES`] bytes
//!   and free of control/bidi characters.
//! * **Bounded.** At most [`MAX_PINS_PER_HOST`] pinned folders per host and [`MAX_PINS_TOTAL`]
//!   across the entire store.

use std::collections::HashMap;

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::store::Store;
use crate::theme::optional;
use crate::util::{has_control_chars, is_unsafe_id_char, new_id, now_ms, valid_id};

pub const MAX_HOST_KEY_BYTES: usize = 512;
pub const MAX_PATH_BYTES: usize = 4096;
pub const MAX_LABEL_BYTES: usize = 128;
pub const MAX_PINS_PER_HOST: usize = 100;
pub const MAX_PINS_TOTAL: usize = 2_000;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PinnedPathError {
    #[error("pinned folder host key is invalid")]
    HostKeyInvalid,
    #[error("pinned folder path must be an absolute remote path without control characters")]
    PathInvalid,
    #[error("pinned folder path exceeds {MAX_PATH_BYTES} bytes")]
    PathTooLong,
    #[error("pinned folder label contains disallowed characters")]
    LabelInvalid,
    #[error("pinned folder label exceeds {MAX_LABEL_BYTES} bytes")]
    LabelTooLong,
    #[error("a host can have at most {MAX_PINS_PER_HOST} pinned folders")]
    TooManyForHost,
    #[error("there can be at most {MAX_PINS_TOTAL} pinned folders in total")]
    TooManyTotal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedPath {
    pub id: String,
    pub host_key: String,
    pub path: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub position: i64,
    #[serde(default)]
    pub created_at: i64,
}

/// Canonical host key for a saved bookmark.
pub fn host_key_for_bookmark(bookmark_id: &str) -> String {
    format!("bookmark:{bookmark_id}")
}

/// Canonical host key for a non-private SSH target (`user`, `host`, `port`).
/// The host name is lowercased so case differences map to the same host.
pub fn host_key_for_target(user: &str, host: &str, port: u16) -> String {
    format!("host:{user}@{}:{port}", host.to_lowercase())
}

/// If `host_key` is a bookmark key (`"bookmark:<id>"`), return `<id>`.
pub fn bookmark_id_from_host_key(host_key: &str) -> Option<&str> {
    host_key.strip_prefix("bookmark:").filter(|s| !s.is_empty())
}

/// Remap a `"bookmark:<old>"` host key when bookmarks are remapped during import/sync.
pub fn remap_host_key(host_key: &str, bookmark_ids: &HashMap<String, String>) -> String {
    if let Some(old) = bookmark_id_from_host_key(host_key) {
        if let Some(new_id) = bookmark_ids.get(old) {
            return host_key_for_bookmark(new_id);
        }
    }
    host_key.to_string()
}

/// Validate a canonical host key (`bookmark:<id>` or `host:<user>@<host>:<port>`).
pub fn validate_host_key(host_key: &str) -> std::result::Result<(), PinnedPathError> {
    if host_key.is_empty() || host_key.len() > MAX_HOST_KEY_BYTES {
        return Err(PinnedPathError::HostKeyInvalid);
    }
    if has_control_chars(host_key)
        || host_key
            .chars()
            .any(|c| c.is_control() || is_unsafe_id_char(c))
    {
        return Err(PinnedPathError::HostKeyInvalid);
    }
    if let Some(bid) = host_key.strip_prefix("bookmark:") {
        if !valid_id(bid) {
            return Err(PinnedPathError::HostKeyInvalid);
        }
        return Ok(());
    }
    if let Some(rest) = host_key.strip_prefix("host:") {
        if rest.is_empty() || rest.chars().any(char::is_whitespace) {
            return Err(PinnedPathError::HostKeyInvalid);
        }
        let Some((user, host_port)) = rest.rsplit_once('@') else {
            return Err(PinnedPathError::HostKeyInvalid);
        };
        if user.is_empty() || user.contains(':') {
            return Err(PinnedPathError::HostKeyInvalid);
        }
        let Some((host, port_str)) = host_port.rsplit_once(':') else {
            return Err(PinnedPathError::HostKeyInvalid);
        };
        if host.is_empty() || port_str.is_empty() || port_str.parse::<u16>().is_err() {
            return Err(PinnedPathError::HostKeyInvalid);
        }
        return Ok(());
    }
    Err(PinnedPathError::HostKeyInvalid)
}

/// Sanitize a pinned path or label for display in sync summaries and reports, removing bidi/format
/// characters (`is_unsafe_id_char`) and replacing control characters with spaces.
pub(crate) fn sanitize_display(s: &str) -> String {
    s.chars()
        .filter(|c| !is_unsafe_id_char(*c) || c.is_control())
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Validate and normalize a remote path:
/// * non-empty, starts with `'/'`
/// * at most [`MAX_PATH_BYTES`] bytes
/// * no NUL or control characters (`< 0x20`, `0x7f`, or Unicode control)
/// * collapses repeated `'/'` and strips trailing `'/'` (except root `"/"`)
pub fn normalize_path(raw: &str) -> std::result::Result<String, PinnedPathError> {
    if raw.is_empty() {
        return Err(PinnedPathError::PathInvalid);
    }
    if raw.len() > MAX_PATH_BYTES {
        return Err(PinnedPathError::PathTooLong);
    }
    if !raw.starts_with('/') {
        return Err(PinnedPathError::PathInvalid);
    }
    if has_control_chars(raw) || raw.chars().any(char::is_control) {
        return Err(PinnedPathError::PathInvalid);
    }
    let mut out = String::with_capacity(raw.len());
    let mut prev_slash = false;
    for ch in raw.chars() {
        if ch == '/' {
            if !prev_slash {
                out.push('/');
                prev_slash = true;
            }
        } else {
            out.push(ch);
            prev_slash = false;
        }
    }
    while out.len() > 1 && out.ends_with('/') {
        out.pop();
    }
    if out.len() > MAX_PATH_BYTES {
        return Err(PinnedPathError::PathTooLong);
    }
    Ok(out)
}

/// Validate and trim an optional user label (empty is allowed).
pub fn validate_label(raw: &str) -> std::result::Result<String, PinnedPathError> {
    let trimmed = raw.trim();
    if trimmed.len() > MAX_LABEL_BYTES {
        return Err(PinnedPathError::LabelTooLong);
    }
    if has_control_chars(trimmed)
        || trimmed
            .chars()
            .any(|c| c.is_control() || is_unsafe_id_char(c))
    {
        return Err(PinnedPathError::LabelInvalid);
    }
    Ok(trimmed.to_string())
}

// ---------------------------------------------------------------------------
// SQLite raw access (shared with importer, sync, and bookmark deletion)
// ---------------------------------------------------------------------------

const COLS: &str = "id, host_key, path, label, position, created_at";

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PinnedPath> {
    Ok(PinnedPath {
        id: r.get(0)?,
        host_key: r.get(1)?,
        path: r.get(2)?,
        label: r.get(3)?,
        position: r.get(4)?,
        created_at: r.get(5)?,
    })
}

pub(crate) fn get_raw(c: &Connection, id: &str) -> Result<Option<PinnedPath>> {
    optional(c.query_row(
        &format!("SELECT {COLS} FROM pinned_paths WHERE id = ?1"),
        [id],
        row,
    ))
}

pub(crate) fn get_by_host_and_path_raw(
    c: &Connection,
    host_key: &str,
    path: &str,
) -> Result<Option<PinnedPath>> {
    optional(c.query_row(
        &format!("SELECT {COLS} FROM pinned_paths WHERE host_key = ?1 AND path = ?2"),
        params![host_key, path],
        row,
    ))
}

pub(crate) fn list_for_host_raw(c: &Connection, host_key: &str) -> Result<Vec<PinnedPath>> {
    let mut st = c.prepare_cached(&format!(
        "SELECT {COLS} FROM pinned_paths WHERE host_key = ?1 ORDER BY position ASC, created_at ASC, id ASC"
    ))?;
    let it = st.query_map([host_key], row)?;
    Ok(it.collect::<std::result::Result<_, _>>()?)
}

pub(crate) fn list_all_raw(c: &Connection) -> Result<Vec<PinnedPath>> {
    let mut st = c.prepare_cached(&format!(
        "SELECT {COLS} FROM pinned_paths ORDER BY host_key ASC, position ASC, created_at ASC, id ASC"
    ))?;
    let it = st.query_map([], row)?;
    Ok(it.collect::<std::result::Result<_, _>>()?)
}

pub(crate) fn count_for_host_raw(c: &Connection, host_key: &str) -> Result<usize> {
    let n: i64 = c
        .prepare_cached("SELECT COUNT(*) FROM pinned_paths WHERE host_key = ?1")?
        .query_row([host_key], |r| r.get(0))?;
    Ok(usize::try_from(n).unwrap_or(0))
}

pub(crate) fn count_all_raw(c: &Connection) -> Result<usize> {
    let n: i64 = c
        .prepare_cached("SELECT COUNT(*) FROM pinned_paths")?
        .query_row([], |r| r.get(0))?;
    Ok(usize::try_from(n).unwrap_or(0))
}

pub(crate) fn next_position_raw(c: &Connection, host_key: &str) -> Result<i64> {
    let next: i64 = c
        .prepare_cached(
            "SELECT COALESCE(MAX(position) + 1, 0) FROM pinned_paths WHERE host_key = ?1",
        )?
        .query_row([host_key], |r| r.get(0))?;
    Ok(next)
}

pub(crate) fn insert_raw(c: &Connection, pin: &PinnedPath) -> Result<()> {
    if count_for_host_raw(c, &pin.host_key)? >= MAX_PINS_PER_HOST {
        return Err(PinnedPathError::TooManyForHost.into());
    }
    if count_all_raw(c)? >= MAX_PINS_TOTAL {
        return Err(PinnedPathError::TooManyTotal.into());
    }
    c.prepare_cached(
        "INSERT INTO pinned_paths(id, host_key, path, label, position, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?
    .execute(params![
        pin.id,
        pin.host_key,
        pin.path,
        pin.label,
        pin.position,
        pin.created_at
    ])?;
    Ok(())
}

pub(crate) fn bookmark_exists_raw(c: &Connection, id: &str) -> Result<bool> {
    let exists: i64 = c
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM bookmarks WHERE id = ?1)")?
        .query_row([id], |r| r.get(0))?;
    Ok(exists != 0)
}

pub(crate) fn update_raw(c: &Connection, pin: &PinnedPath) -> Result<()> {
    let Some(old) = get_raw(c, &pin.id)? else {
        return Err(Error::not_found("pinned path", &pin.id));
    };
    if old.host_key != pin.host_key && count_for_host_raw(c, &pin.host_key)? >= MAX_PINS_PER_HOST {
        return Err(PinnedPathError::TooManyForHost.into());
    }
    let n = c
        .prepare_cached(
            "UPDATE pinned_paths SET host_key = ?2, path = ?3, label = ?4, position = ?5 WHERE id = ?1",
        )?
        .execute(params![pin.id, pin.host_key, pin.path, pin.label, pin.position])?;
    if n == 0 {
        return Err(Error::not_found("pinned path", &pin.id));
    }
    Ok(())
}

pub(crate) fn delete_for_bookmark_raw(c: &Connection, bookmark_id: &str) -> Result<usize> {
    let host_key = host_key_for_bookmark(bookmark_id);
    let n = c
        .prepare_cached("DELETE FROM pinned_paths WHERE host_key = ?1")?
        .execute([host_key])?;
    Ok(n)
}

impl Store {
    /// List pinned remote folders for `host_key`, ordered by position then creation time.
    pub fn list_pinned_paths(&self, host_key: &str) -> Result<Vec<PinnedPath>> {
        self.with_conn(|c| list_for_host_raw(c, host_key))
    }

    /// List every pinned remote folder across all hosts.
    pub fn list_all_pinned_paths(&self) -> Result<Vec<PinnedPath>> {
        self.with_conn(list_all_raw)
    }

    /// Pin `path` for `host_key`. Idempotent: if `(host_key, normalized_path)` is already pinned,
    /// returns the existing row without duplicating it.
    pub fn add_pinned_path(&self, host_key: &str, path: &str, label: &str) -> Result<PinnedPath> {
        validate_host_key(host_key)?;
        let norm_path = normalize_path(path)?;
        let clean_label = validate_label(label)?;
        let (pin, created) = self.with_tx(|tx| {
            if let Some(existing) = get_by_host_and_path_raw(tx, host_key, &norm_path)? {
                return Ok((existing, false));
            }
            let pin = PinnedPath {
                id: new_id(),
                host_key: host_key.to_string(),
                path: norm_path,
                label: clean_label,
                position: next_position_raw(tx, host_key)?,
                created_at: now_ms(),
            };
            insert_raw(tx, &pin)?;
            Ok((pin, true))
        })?;
        if created {
            self.notify_event(&crate::store::StoreEvent::PinnedPathsChanged);
        }
        Ok(pin)
    }

    /// Copy the pins of `from` to `to` (a quick-connect target saved as a bookmark: the tab now
    /// reads the bookmark's key). A path `to` already has keeps its own row; copies go after the
    /// existing ones, in `from`'s order, up to the per-host bound. Returns how many were added.
    pub fn copy_pinned_paths(&self, from: &str, to: &str) -> Result<usize> {
        validate_host_key(from)?;
        validate_host_key(to)?;
        if from == to {
            return Ok(0);
        }
        let added = self.with_tx(|tx| {
            let mut added = 0;
            for src in list_for_host_raw(tx, from)? {
                if get_by_host_and_path_raw(tx, to, &src.path)?.is_some() {
                    continue;
                }
                if count_for_host_raw(tx, to)? >= MAX_PINS_PER_HOST
                    || count_all_raw(tx)? >= MAX_PINS_TOTAL
                {
                    break;
                }
                let pin = PinnedPath {
                    id: new_id(),
                    host_key: to.to_string(),
                    path: src.path,
                    label: src.label,
                    position: next_position_raw(tx, to)?,
                    created_at: now_ms(),
                };
                insert_raw(tx, &pin)?;
                added += 1;
            }
            Ok(added)
        })?;
        if added > 0 {
            self.notify_event(&crate::store::StoreEvent::PinnedPathsChanged);
        }
        Ok(added)
    }

    /// Atomically toggle pinning for `(host_key, path)`. Returns `Some(pin)` if newly pinned, or
    /// `None` if an existing pin was removed.
    pub fn toggle_pinned_path(
        &self,
        host_key: &str,
        path: &str,
        label: &str,
    ) -> Result<Option<PinnedPath>> {
        validate_host_key(host_key)?;
        let norm_path = normalize_path(path)?;
        let clean_label = validate_label(label)?;
        let result = self.with_tx(|tx| {
            if let Some(existing) = get_by_host_and_path_raw(tx, host_key, &norm_path)? {
                tx.prepare_cached("DELETE FROM pinned_paths WHERE id = ?1")?
                    .execute([&existing.id])?;
                return Ok(None);
            }
            let pin = PinnedPath {
                id: new_id(),
                host_key: host_key.to_string(),
                path: norm_path,
                label: clean_label,
                position: next_position_raw(tx, host_key)?,
                created_at: now_ms(),
            };
            insert_raw(tx, &pin)?;
            Ok(Some(pin))
        })?;
        self.notify_event(&crate::store::StoreEvent::PinnedPathsChanged);
        Ok(result)
    }

    /// Update the display label of a pinned path (empty label clears the custom label).
    pub fn rename_pinned_path(&self, id: &str, label: &str) -> Result<()> {
        let clean_label = validate_label(label)?;
        self.with_tx(|tx| {
            let n = tx
                .prepare_cached("UPDATE pinned_paths SET label = ?2 WHERE id = ?1")?
                .execute(params![id, clean_label])?;
            if n == 0 {
                return Err(Error::not_found("pinned path", id));
            }
            Ok(())
        })?;
        self.notify_event(&crate::store::StoreEvent::PinnedPathsChanged);
        Ok(())
    }

    /// Remove a pinned path by id. Idempotent if the id is already absent.
    pub fn remove_pinned_path(&self, id: &str) -> Result<()> {
        let deleted = self.with_tx(|tx| {
            Ok(tx
                .prepare_cached("DELETE FROM pinned_paths WHERE id = ?1")?
                .execute([id])?
                > 0)
        })?;
        if deleted {
            self.notify_event(&crate::store::StoreEvent::PinnedPathsChanged);
        }
        Ok(())
    }

    /// Remove a pinned path by `(host_key, path)`. Returns `true` if a row was removed.
    pub fn remove_pinned_path_by_host_and_path(&self, host_key: &str, path: &str) -> Result<bool> {
        validate_host_key(host_key)?;
        let norm_path = normalize_path(path)?;
        let deleted = self.with_tx(|tx| {
            Ok(tx
                .prepare_cached("DELETE FROM pinned_paths WHERE host_key = ?1 AND path = ?2")?
                .execute(params![host_key, norm_path])?
                > 0)
        })?;
        if deleted {
            self.notify_event(&crate::store::StoreEvent::PinnedPathsChanged);
        }
        Ok(deleted)
    }

    /// Remove all pinned paths associated with a bookmark id.
    pub fn remove_pinned_paths_for_bookmark(&self, bookmark_id: &str) -> Result<()> {
        let deleted = self.with_tx(|tx| delete_for_bookmark_raw(tx, bookmark_id))?;
        if deleted > 0 {
            self.notify_event(&crate::store::StoreEvent::PinnedPathsChanged);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exchange::{ExportDoc, ExportOptions, ImportOptions, MergeStrategy};
    use crate::model::{Bookmark, DeleteMode, Session, SshSession};
    use crate::sync::{
        apply_sync, prepare_sync, ConflictChoice, SyncBaseline, SyncEntityKind, SyncOptions,
    };

    fn ssh_bookmark(id: &str, title: &str, host: &str) -> Bookmark {
        let mut b = Bookmark::new(
            title,
            Session::Ssh(SshSession {
                host: host.into(),
                port: 22,
                username: "alice".into(),
                ..Default::default()
            }),
        );
        b.id = id.into();
        b
    }

    #[test]
    fn migration_11_creates_pinned_paths_and_crud_works() {
        let s = Store::open_in_memory().unwrap();
        assert_eq!(
            s.schema_version().unwrap(),
            crate::migrations::latest_version()
        );
        assert!(s.schema_version().unwrap() >= 11);

        let hk = host_key_for_target("alice", "App.Example.COM", 22);
        assert_eq!(hk, "host:alice@app.example.com:22");

        let p1 = s.add_pinned_path(&hk, "/var/log/", "Logs").unwrap();
        assert_eq!(p1.path, "/var/log");
        assert_eq!(p1.label, "Logs");
        assert_eq!(p1.position, 0);

        // Idempotent add on normalized duplicate path returns existing row.
        let p1_dup = s.add_pinned_path(&hk, "//var///log//", "Other").unwrap();
        assert_eq!(p1_dup.id, p1.id);
        assert_eq!(s.list_pinned_paths(&hk).unwrap().len(), 1);

        let p2 = s.add_pinned_path(&hk, "/etc", "").unwrap();
        assert_eq!(p2.position, 1);

        let p_root = s.add_pinned_path(&hk, "///", "Root").unwrap();
        assert_eq!(p_root.path, "/");

        let list = s.list_pinned_paths(&hk).unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].path, "/var/log");
        assert_eq!(list[1].path, "/etc");
        assert_eq!(list[2].path, "/");

        // Rename
        s.rename_pinned_path(&p2.id, "Config").unwrap();
        let list = s.list_pinned_paths(&hk).unwrap();
        assert_eq!(list[1].label, "Config");

        // Toggle removes existing, then re-adds
        assert!(s.toggle_pinned_path(&hk, "/etc/", "").unwrap().is_none());
        assert_eq!(s.list_pinned_paths(&hk).unwrap().len(), 2);
        let readded = s.toggle_pinned_path(&hk, "/etc", "Etc").unwrap().unwrap();
        assert_eq!(readded.path, "/etc");
        assert_eq!(readded.label, "Etc");

        // Remove by id and by host+path
        s.remove_pinned_path(&p1.id).unwrap();
        assert!(!s
            .remove_pinned_path_by_host_and_path(&hk, "/missing")
            .unwrap());
        assert!(s.remove_pinned_path_by_host_and_path(&hk, "/etc/").unwrap());
        assert_eq!(s.list_pinned_paths(&hk).unwrap().len(), 1);
    }

    #[test]
    fn saving_a_target_as_a_bookmark_copies_its_pins_once() {
        // E10: pins made on a quick-connect tab live under the target key; once the tab is saved
        // as a bookmark it reads the bookmark key, so the pins must come along.
        let s = Store::open_in_memory().unwrap();
        let target = host_key_for_target("alice", "app.example.com", 22);
        let bookmark = host_key_for_bookmark("b1");
        s.add_pinned_path(&target, "/var/log", "Logs").unwrap();
        s.add_pinned_path(&target, "/etc", "").unwrap();
        s.add_pinned_path(&bookmark, "/etc", "Mine").unwrap();
        let fired = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let f2 = fired.clone();
        s.subscribe_events(move |ev| {
            if matches!(ev, crate::store::StoreEvent::PinnedPathsChanged) {
                f2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });

        assert_eq!(s.copy_pinned_paths(&target, &bookmark).unwrap(), 1);
        let list = s.list_pinned_paths(&bookmark).unwrap();
        let paths: Vec<(&str, &str)> = list
            .iter()
            .map(|p| (p.path.as_str(), p.label.as_str()))
            .collect();
        // The bookmark's own pin stays as it was; the new one follows it.
        assert_eq!(paths, [("/etc", "Mine"), ("/var/log", "Logs")]);
        // The target keeps its pins (other quick-connect tabs to it still use them).
        assert_eq!(s.list_pinned_paths(&target).unwrap().len(), 2);
        assert_eq!(fired.load(std::sync::atomic::Ordering::SeqCst), 1);
        // A second copy changes nothing and says nothing.
        assert_eq!(s.copy_pinned_paths(&target, &bookmark).unwrap(), 0);
        assert_eq!(fired.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn normalization_and_validation_reject_bad_inputs() {
        assert_eq!(normalize_path("/").unwrap(), "/");
        assert_eq!(normalize_path("///").unwrap(), "/");
        assert_eq!(normalize_path("/var/log/").unwrap(), "/var/log");
        assert_eq!(normalize_path("//a///b//c/").unwrap(), "/a/b/c");
        assert_eq!(
            normalize_path("/home/user/My Projects").unwrap(),
            "/home/user/My Projects"
        );

        // Relative / empty / control chars / too long
        for bad in [
            "",
            "var/log",
            "./etc",
            "/var/\0log",
            "/var/\nlog",
            "/var/\rlog",
            "/var/\tlog",
            "/var/\x1b[31mlog",
            "/var/\x7flog",
        ] {
            assert!(normalize_path(bad).is_err(), "expected err for {bad:?}");
        }
        let too_long_path = format!("/{}", "a".repeat(MAX_PATH_BYTES));
        assert_eq!(
            normalize_path(&too_long_path),
            Err(PinnedPathError::PathTooLong)
        );

        // Host keys
        assert!(validate_host_key("bookmark:bm-1").is_ok());
        assert!(validate_host_key("host:alice@example.com:22").is_ok());
        assert!(validate_host_key("host:alice@[::1]:2222").is_ok());
        for bad_hk in [
            "",
            "other:abc",
            "bookmark:",
            "bookmark:bad\nid",
            "host:",
            "host:no-at-sign:22",
            "host:@example.com:22",
            "host:alice@example.com",
            "host:alice@example.com:99999",
            "host:alice@:22",
            "host:alice:secret@example.com:22",
            "host:alice@example.com:22\0",
            "host:alice@exam ple.com:22",
        ] {
            assert!(
                validate_host_key(bad_hk).is_err(),
                "expected err for host_key {bad_hk:?}"
            );
        }
        let too_long_hk = format!("host:u@{}:22", "a".repeat(MAX_HOST_KEY_BYTES));
        assert!(validate_host_key(&too_long_hk).is_err());

        // Labels
        assert_eq!(validate_label("  Logs  ").unwrap(), "Logs");
        assert_eq!(validate_label("").unwrap(), "");
        assert_eq!(
            validate_label("bad\nlabel"),
            Err(PinnedPathError::LabelInvalid)
        );
        assert_eq!(
            validate_label("bad\u{202e}label"),
            Err(PinnedPathError::LabelInvalid)
        );
        assert_eq!(
            validate_label(&"x".repeat(MAX_LABEL_BYTES + 1)),
            Err(PinnedPathError::LabelTooLong)
        );
    }

    #[test]
    fn enforces_per_host_and_total_bounds() {
        let s = Store::open_in_memory().unwrap();
        let hk = host_key_for_target("u", "h1.example", 22);
        for i in 0..MAX_PINS_PER_HOST {
            s.add_pinned_path(&hk, &format!("/dir/{i}"), "").unwrap();
        }
        let err = s.add_pinned_path(&hk, "/dir/overflow", "").unwrap_err();
        assert!(matches!(
            err,
            Error::PinnedPath(PinnedPathError::TooManyForHost)
        ));

        // Another host can still add up to MAX_PINS_TOTAL across hosts.
        let hosts_needed = MAX_PINS_TOTAL / MAX_PINS_PER_HOST;
        for h in 2..=hosts_needed {
            let hk2 = host_key_for_target("u", &format!("h{h}.example"), 22);
            for i in 0..MAX_PINS_PER_HOST {
                s.add_pinned_path(&hk2, &format!("/dir/{i}"), "").unwrap();
            }
        }
        assert_eq!(s.list_all_pinned_paths().unwrap().len(), MAX_PINS_TOTAL);
        let extra_host = host_key_for_target("u", "overflow.example", 22);
        let err = s
            .add_pinned_path(&extra_host, "/dir/extra", "")
            .unwrap_err();
        assert!(matches!(
            err,
            Error::PinnedPath(PinnedPathError::TooManyTotal)
        ));
    }

    #[test]
    fn deleting_bookmark_cascades_pinned_paths() {
        let s = Store::open_in_memory().unwrap();
        let g = s.create_group("Servers", None).unwrap();
        let bm1 = s
            .create_bookmark(ssh_bookmark("bm1", "Prod", "prod.example"))
            .unwrap();
        let mut bm2 = ssh_bookmark("bm2", "Staging", "stg.example");
        bm2.group_id = Some(g.id.clone());
        let bm2 = s.create_bookmark(bm2).unwrap();

        let hk1 = host_key_for_bookmark(&bm1.id);
        let hk2 = host_key_for_bookmark(&bm2.id);
        let hk_target = host_key_for_target("alice", "other.example", 22);

        s.add_pinned_path(&hk1, "/var/log", "Logs").unwrap();
        s.add_pinned_path(&hk1, "/srv/app", "App").unwrap();
        s.add_pinned_path(&hk2, "/etc", "Etc").unwrap();
        s.add_pinned_path(&hk_target, "/tmp", "Tmp").unwrap();

        s.delete_bookmark(&bm1.id).unwrap();
        assert!(s.list_pinned_paths(&hk1).unwrap().is_empty());
        assert_eq!(s.list_pinned_paths(&hk2).unwrap().len(), 1);
        assert_eq!(s.list_pinned_paths(&hk_target).unwrap().len(), 1);

        s.delete_group(&g.id, DeleteMode::DeleteChildren).unwrap();
        assert!(s.list_pinned_paths(&hk2).unwrap().is_empty());
        assert_eq!(s.list_pinned_paths(&hk_target).unwrap().len(), 1);
    }

    #[test]
    fn export_import_round_trip_and_bookmark_remap() {
        let src = Store::open_in_memory().unwrap();
        let bm = src
            .create_bookmark(ssh_bookmark("bm-orig", "Web", "web.example"))
            .unwrap();
        let hk_bm = host_key_for_bookmark(&bm.id);
        let hk_host = host_key_for_target("ops", "db.example", 22);
        src.add_pinned_path(&hk_bm, "/var/www", "WebRoot").unwrap();
        src.add_pinned_path(&hk_host, "/var/lib/pg", "PG").unwrap();

        let doc = src.export(&ExportOptions::default()).unwrap();
        assert_eq!(doc.pinned_paths.len(), 2);

        // Fresh import
        let dst = Store::open_in_memory().unwrap();
        let rep = dst.import(&doc, &ImportOptions::default()).unwrap();
        assert_eq!(rep.pinned_paths.created, 2);
        assert_eq!(dst.list_pinned_paths(&hk_bm).unwrap().len(), 1);
        assert_eq!(dst.list_pinned_paths(&hk_host).unwrap().len(), 1);

        // Duplicate import: bookmark gets a new id, and its pin remaps to the duplicated bookmark!
        // Meanwhile the host: pin already exists on (host_key, path) so it is cleanly skipped.
        let rep_dup = dst
            .import(
                &doc,
                &ImportOptions {
                    strategy: MergeStrategy::Duplicate,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(rep_dup.bookmarks.duplicated, 1);
        assert_eq!(rep_dup.pinned_paths.duplicated, 1);
        assert_eq!(rep_dup.pinned_paths.skipped, 1);

        let all_bms = dst.list_bookmarks().unwrap();
        assert_eq!(all_bms.len(), 2);
        let copied_bm = all_bms.iter().find(|b| b.id != bm.id).unwrap();
        let copied_pins = dst
            .list_pinned_paths(&host_key_for_bookmark(&copied_bm.id))
            .unwrap();
        assert_eq!(copied_pins.len(), 1);
        assert_eq!(copied_pins[0].path, "/var/www");
        assert_eq!(copied_pins[0].label, "WebRoot");
    }

    #[test]
    fn backward_compat_deserialize_without_pinned_paths() {
        let old_doc_json = r#"{
            "format": "nekoterm-export",
            "version": 3,
            "exported_at": 1000,
            "app": "nekoterm-store 0.1.0",
            "groups": [],
            "bookmarks": [],
            "themes": [],
            "settings": {}
        }"#;
        let doc: ExportDoc = serde_json::from_str(old_doc_json).unwrap();
        assert!(doc.pinned_paths.is_empty());

        let old_baseline_json = r#"{
            "groups": {},
            "bookmarks": {},
            "profiles": {},
            "themes": {},
            "quick_commands": {},
            "layouts": {},
            "settings": {}
        }"#;
        let base: SyncBaseline = serde_json::from_str(old_baseline_json).unwrap();
        assert!(base.pinned_paths.is_empty());
    }

    #[test]
    fn sync_diff_conflicts_and_unique_path_collision_converge() {
        let dir = tempfile::tempdir().unwrap();
        let sync_file = dir.path().join("bundle.nekosync");
        let state_a = dir.path().join("state-a");
        let state_b = dir.path().join("state-b");

        let store_a = Store::open_in_memory().unwrap();
        let store_b = Store::open_in_memory().unwrap();
        let hk = host_key_for_target("alice", "srv.example", 22);

        // 1. Device A pins /var/log, pushes to remote.
        let pin_a = store_a.add_pinned_path(&hk, "/var/log", "Logs").unwrap();
        let opts_a = SyncOptions {
            sync_path: &sync_file,
            state_dir: &state_a,
            passphrase: "sync-test-passphrase",
            include_secrets: false,
            secret_store: None,
            kdf: crate::crypto::KdfParams::weak_for_tests(),
        };
        let opts_b = SyncOptions {
            sync_path: &sync_file,
            state_dir: &state_b,
            passphrase: "sync-test-passphrase",
            include_secrets: false,
            secret_store: None,
            kdf: crate::crypto::KdfParams::weak_for_tests(),
        };

        let p1 = prepare_sync(&store_a, &opts_a).unwrap();
        assert_eq!(p1.push_count(), 1);
        apply_sync(&store_a, &p1, "sync-test-passphrase", None, None).unwrap();

        // 2. Device B independently pinned /var/log (different id!) and /etc BEFORE first sync.
        let _pin_b_collide = store_b.add_pinned_path(&hk, "/var/log", "B-Logs").unwrap();
        let _pin_b_etc = store_b.add_pinned_path(&hk, "/etc", "Etc").unwrap();

        let p_b = prepare_sync(&store_b, &opts_b).unwrap();
        apply_sync(&store_b, &p_b, "sync-test-passphrase", None, None).unwrap();

        // B converged cleanly without UNIQUE(host_key, path) error: has /var/log and /etc.
        let b_pins = store_b.list_pinned_paths(&hk).unwrap();
        assert_eq!(b_pins.len(), 2);
        let paths: Vec<&str> = b_pins.iter().map(|p| p.path.as_str()).collect();
        assert!(paths.contains(&"/var/log"));
        assert!(paths.contains(&"/etc"));

        // A pulls and converges cleanly too.
        let p_a2 = prepare_sync(&store_a, &opts_a).unwrap();
        apply_sync(&store_a, &p_a2, "sync-test-passphrase", None, None).unwrap();
        assert_eq!(store_a.list_pinned_paths(&hk).unwrap().len(), 2);

        // Both devices now have 0 changes on next prepare_sync.
        assert!(!prepare_sync(&store_a, &opts_a).unwrap().has_changes());
        assert!(!prepare_sync(&store_b, &opts_b).unwrap().has_changes());

        // 3. Conflict on the same pin id (both sides rename the same pin).
        let shared_id = store_a
            .list_pinned_paths(&hk)
            .unwrap()
            .into_iter()
            .find(|p| p.path == "/etc")
            .unwrap()
            .id;
        store_a.rename_pinned_path(&shared_id, "A-Config").unwrap();
        store_b.rename_pinned_path(&shared_id, "B-Config").unwrap();

        let p_a3 = prepare_sync(&store_a, &opts_a).unwrap();
        apply_sync(&store_a, &p_a3, "sync-test-passphrase", None, None).unwrap();

        let mut p_b3 = prepare_sync(&store_b, &opts_b).unwrap();
        let c_idx = p_b3
            .conflicts
            .iter()
            .position(|c| c.kind == SyncEntityKind::PinnedPath && c.id == shared_id)
            .expect("expected pinned path conflict");
        p_b3.set_conflict_resolution(c_idx, ConflictChoice::KeepRemote);
        apply_sync(&store_b, &p_b3, "sync-test-passphrase", None, None).unwrap();

        let resolved = store_b
            .list_pinned_paths(&hk)
            .unwrap()
            .into_iter()
            .find(|p| p.id == shared_id)
            .unwrap();
        assert_eq!(resolved.label, "A-Config");

        // 4. KeepBoth on a same-path label conflict deduplicates cleanly and converges.
        store_a.rename_pinned_path(&shared_id, "A-Label2").unwrap();
        store_b.rename_pinned_path(&shared_id, "B-Label2").unwrap();

        let p_a4 = prepare_sync(&store_a, &opts_a).unwrap();
        apply_sync(&store_a, &p_a4, "sync-test-passphrase", None, None).unwrap();

        let mut p_b4 = prepare_sync(&store_b, &opts_b).unwrap();
        let c_idx = p_b4
            .conflicts
            .iter()
            .position(|c| c.kind == SyncEntityKind::PinnedPath && c.id == shared_id)
            .expect("expected pinned path conflict for KeepBoth");
        assert!(p_b4.conflicts[c_idx].supports_keep_both());
        p_b4.set_conflict_resolution(c_idx, ConflictChoice::KeepBoth);
        apply_sync(&store_b, &p_b4, "sync-test-passphrase", None, None).unwrap();

        // Both devices converge cleanly with no duplicate (host_key, path) rows.
        let p_a5 = prepare_sync(&store_a, &opts_a).unwrap();
        apply_sync(&store_a, &p_a5, "sync-test-passphrase", None, None).unwrap();
        assert!(!prepare_sync(&store_a, &opts_a).unwrap().has_changes());
        assert!(!prepare_sync(&store_b, &opts_b).unwrap().has_changes());
        assert_eq!(store_a.list_pinned_paths(&hk).unwrap().len(), 2);
        assert_eq!(store_b.list_pinned_paths(&hk).unwrap().len(), 2);

        // 5. KeepLocal conflict resolution pushes local label and converges.
        store_a.rename_pinned_path(&shared_id, "A-Final").unwrap();
        store_b.rename_pinned_path(&shared_id, "B-Final").unwrap();
        let p_a6 = prepare_sync(&store_a, &opts_a).unwrap();
        apply_sync(&store_a, &p_a6, "sync-test-passphrase", None, None).unwrap();
        let mut p_b6 = prepare_sync(&store_b, &opts_b).unwrap();
        let c_idx = p_b6
            .conflicts
            .iter()
            .position(|c| c.kind == SyncEntityKind::PinnedPath && c.id == shared_id)
            .expect("expected pinned path conflict for KeepLocal");
        p_b6.set_conflict_resolution(c_idx, ConflictChoice::KeepLocal);
        apply_sync(&store_b, &p_b6, "sync-test-passphrase", None, None).unwrap();

        let p_a7 = prepare_sync(&store_a, &opts_a).unwrap();
        apply_sync(&store_a, &p_a7, "sync-test-passphrase", None, None).unwrap();
        let a_final = store_a
            .list_pinned_paths(&hk)
            .unwrap()
            .into_iter()
            .find(|p| p.id == shared_id)
            .unwrap();
        assert_eq!(a_final.label, "B-Final");
        let _ = pin_a;
    }

    #[test]
    fn import_rejects_orphan_bookmark_pins_and_enforces_cap_on_overwrite_move() {
        let dst = Store::open_in_memory().unwrap();
        let mut doc = ExportDoc::empty();

        // An invalid bookmark (empty host in SSH) whose pin must NOT be imported, plus a pin for
        // a bookmark id that does not exist anywhere.
        let mut bad_bm = ssh_bookmark("bm-bad", "Broken", "");
        if let Session::Ssh(ref mut s) = bad_bm.session {
            s.host = "".into();
        }
        doc.bookmarks.push(bad_bm);
        doc.pinned_paths.push(PinnedPath {
            id: "pin-bad-bm".into(),
            host_key: host_key_for_bookmark("bm-bad"),
            path: "/var/log".into(),
            label: "BadBM".into(),
            position: 0,
            created_at: 100,
        });
        doc.pinned_paths.push(PinnedPath {
            id: "pin-missing-bm".into(),
            host_key: host_key_for_bookmark("nonexistent"),
            path: "/etc".into(),
            label: "Ghost".into(),
            position: 0,
            created_at: 100,
        });

        let rep = dst.import(&doc, &ImportOptions::default()).unwrap();
        assert_eq!(rep.pinned_paths.created, 0);
        assert_eq!(rep.pinned_paths.skipped, 2);
        assert!(dst.list_all_pinned_paths().unwrap().is_empty());
        assert!(
            rep.warnings
                .iter()
                .filter(|w| w.contains("referenced bookmark was not found"))
                .count()
                == 2,
            "expected orphan bookmark warnings, got: {:?}",
            rep.warnings
        );

        // Overwrite moving an existing pin onto a host already at MAX_PINS_PER_HOST must enforce the cap.
        let full_host = host_key_for_target("u", "full.example", 22);
        let other_host = host_key_for_target("u", "other.example", 22);
        for i in 0..MAX_PINS_PER_HOST {
            dst.add_pinned_path(&full_host, &format!("/p/{i}"), "")
                .unwrap();
        }
        let movable = dst
            .add_pinned_path(&other_host, "/move-me", "Move")
            .unwrap();

        let mut move_doc = ExportDoc::empty();
        move_doc.pinned_paths.push(PinnedPath {
            id: movable.id.clone(),
            host_key: full_host.clone(),
            path: "/overflow-moved".into(),
            label: "Moved".into(),
            position: 0,
            created_at: 200,
        });
        let move_rep = dst
            .import(
                &move_doc,
                &ImportOptions {
                    strategy: MergeStrategy::Overwrite,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(move_rep.pinned_paths.updated, 0);
        assert_eq!(
            dst.list_pinned_paths(&full_host).unwrap().len(),
            MAX_PINS_PER_HOST
        );
        assert_eq!(dst.list_pinned_paths(&other_host).unwrap().len(), 1);
        assert!(
            move_rep.warnings.iter().any(|w| w.contains("at most")),
            "expected cap warning, got: {:?}",
            move_rep.warnings
        );
    }

    #[test]
    fn shown_name_and_sanitize_display_neutralize_bidi_overrides() {
        let hostile = "/var/log/\u{202e}txt.exe\nline2";
        let s1 = crate::util::shown_name(hostile);
        let s2 = sanitize_display(hostile);
        assert!(!s1.contains('\u{202e}'), "shown_name leaked bidi: {s1:?}");
        assert!(!s1.contains('\n'), "shown_name leaked newline: {s1:?}");
        assert!(
            !s2.contains('\u{202e}'),
            "sanitize_display leaked bidi: {s2:?}"
        );
        assert!(
            !s2.contains('\n'),
            "sanitize_display leaked newline: {s2:?}"
        );
    }
}
