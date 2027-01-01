//! Forward-only schema migrations, tracked with `PRAGMA user_version`.
//!
//! Rules: never edit a shipped migration; append a new one. (Nothing has shipped yet, so
//! version 1 is the whole initial schema; the first release freezes it.) Each migration runs
//! in its own transaction together with the version bump, so a crash leaves the
//! database at a clean earlier version.

use rusqlite::Connection;

use crate::error::{Error, Result};

pub struct Migration {
    pub version: u32,
    pub name: &'static str,
    pub sql: &'static str,
    /// Rust step run after `sql`, in the same transaction (data rewrites).
    pub apply: Option<fn(&Connection) -> Result<()>>,
}

pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "initial schema",
        sql: "
CREATE TABLE groups (
    id         TEXT PRIMARY KEY,
    parent_id  TEXT REFERENCES groups(id) ON DELETE RESTRICT,
    name       TEXT NOT NULL,
    color      TEXT,
    sort_order INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    extra      TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX groups_parent ON groups(parent_id);

CREATE TABLE bookmarks (
    id           TEXT PRIMARY KEY,
    group_id     TEXT REFERENCES groups(id) ON DELETE RESTRICT,
    kind         TEXT NOT NULL,
    title        TEXT NOT NULL,
    host         TEXT NOT NULL DEFAULT '',
    username     TEXT NOT NULL DEFAULT '',
    tags         TEXT NOT NULL DEFAULT '',
    color        TEXT,
    sort_order   INTEGER NOT NULL DEFAULT 0,
    created_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL,
    last_used_at INTEGER,
    use_count    INTEGER NOT NULL DEFAULT 0,
    search_text  TEXT NOT NULL,
    data         TEXT NOT NULL
);
CREATE INDEX bookmarks_group ON bookmarks(group_id);
CREATE INDEX bookmarks_last_used ON bookmarks(last_used_at);

CREATE TABLE settings (
    key        TEXT PRIMARY KEY,
    value      TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE themes (
    id         TEXT PRIMARY KEY,
    name       TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    data       TEXT NOT NULL
);

CREATE TABLE history_connections (
    seq          INTEGER PRIMARY KEY AUTOINCREMENT,
    bookmark_id  TEXT REFERENCES bookmarks(id) ON DELETE CASCADE,
    title        TEXT NOT NULL,
    kind         TEXT NOT NULL,
    target       TEXT NOT NULL,
    connected_at INTEGER NOT NULL
);
CREATE INDEX history_connections_at ON history_connections(connected_at);

CREATE TABLE history_quick_connect (
    text      TEXT PRIMARY KEY,
    used_at   INTEGER NOT NULL,
    use_count INTEGER NOT NULL DEFAULT 1
);

CREATE TABLE vault_meta (
    id             INTEGER PRIMARY KEY CHECK (id = 1),
    kdf_m_kib      INTEGER NOT NULL,
    kdf_t          INTEGER NOT NULL,
    kdf_p          INTEGER NOT NULL,
    salt           BLOB NOT NULL,
    verifier_nonce BLOB NOT NULL,
    verifier_ct    BLOB NOT NULL,
    created_at     INTEGER NOT NULL
);

CREATE TABLE vault_secrets (
    owner      TEXT NOT NULL,
    slot       TEXT NOT NULL,
    nonce      BLOB NOT NULL,
    ct         BLOB NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (owner, slot)
);
",
        apply: None,
    },
    Migration {
        version: 2,
        name: "secret destination bindings",
        sql: "
CREATE TABLE secret_bindings (
    owner TEXT NOT NULL,
    slot  TEXT NOT NULL,
    dest  TEXT NOT NULL,
    PRIMARY KEY (owner, slot)
);
",
        apply: Some(crate::binding::backfill),
    },
    Migration {
        version: 3,
        name: "keyed digest in secret bindings",
        sql: "ALTER TABLE secret_bindings ADD COLUMN mac BLOB;",
        apply: None,
    },
    Migration {
        version: 4,
        name: "profile id",
        sql: "CREATE TABLE profile_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        apply: Some(crate::binding::create_profile_id),
    },
    Migration {
        version: 5,
        name: "telnet and serial sessions",
        sql: "",
        apply: Some(telnet_serial_rows),
    },
    Migration {
        version: 6,
        name: "quick commands",
        sql: "
CREATE TABLE quick_commands (
    id          TEXT PRIMARY KEY,
    name        TEXT NOT NULL,
    text        TEXT NOT NULL,
    enter       INTEGER NOT NULL DEFAULT 0,
    description TEXT NOT NULL DEFAULT '',
    sort_order  INTEGER NOT NULL DEFAULT 0,
    -- Fingerprint of the text and Enter flag the user has looked at, or NULL (never reviewed). The
    -- command counts as reviewed only while this equals the fingerprint of its CURRENT content, so
    -- a change that forgets to touch it cannot leave a stale 'reviewed' behind.
    reviewed_fp TEXT,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);
CREATE INDEX quick_commands_order ON quick_commands(sort_order);
",
        apply: None,
    },
    Migration {
        version: 7,
        name: "named profiles and sparse bookmark overrides",
        sql: "
CREATE TABLE profiles (
    id         TEXT PRIMARY KEY,
    name       TEXT NOT NULL,
    -- The name folded to lower case: what makes names unique regardless of case.
    name_key   TEXT NOT NULL UNIQUE,
    sort_order INTEGER NOT NULL DEFAULT 0,
    -- JSON object of registry key to value, only the keys the profile sets.
    data       TEXT NOT NULL DEFAULT '{}',
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE INDEX profiles_order ON profiles(sort_order);
",
        apply: Some(crate::profiles::migrate_terminal_rows),
    },
    Migration {
        version: 8,
        name: "bookmark summary columns and query indexes",
        sql: "
ALTER TABLE bookmarks ADD COLUMN env_label TEXT;
ALTER TABLE bookmarks ADD COLUMN profile_id TEXT;
DROP INDEX IF EXISTS bookmarks_group;
DROP INDEX IF EXISTS bookmarks_last_used;
DROP INDEX IF EXISTS groups_parent;
DROP INDEX IF EXISTS history_connections_at;
CREATE INDEX bookmarks_group_order ON bookmarks(group_id, sort_order, title COLLATE NOCASE);
CREATE INDEX bookmarks_last_used_present ON bookmarks(last_used_at DESC) WHERE last_used_at IS NOT NULL;
CREATE INDEX bookmarks_profile ON bookmarks(profile_id) WHERE profile_id IS NOT NULL;
CREATE INDEX bookmarks_env_label ON bookmarks(env_label) WHERE env_label IS NOT NULL;
CREATE INDEX groups_parent_order ON groups(parent_id, sort_order, name COLLATE NOCASE);
CREATE INDEX history_connections_bookmark ON history_connections(bookmark_id) WHERE bookmark_id IS NOT NULL;
CREATE INDEX history_quick_connect_used ON history_quick_connect(used_at DESC);
",
        apply: Some(backfill_bookmark_summary_cols),
    },
    Migration {
        version: 9,
        name: "quick command folders and bookmark scoping",
        sql: "
ALTER TABLE quick_commands ADD COLUMN folder TEXT NOT NULL DEFAULT '';
ALTER TABLE quick_commands ADD COLUMN bookmark_id TEXT REFERENCES bookmarks(id) ON DELETE SET NULL;
CREATE INDEX quick_commands_bookmark ON quick_commands(bookmark_id);
",
        apply: None,
    },
    Migration {
        version: 10,
        name: "saved layouts",
        sql: "
CREATE TABLE layouts (
    id          TEXT PRIMARY KEY,
    name        TEXT NOT NULL UNIQUE,
    json        TEXT NOT NULL,
    reviewed_fp TEXT,
    updated_at  INTEGER NOT NULL
);
CREATE INDEX layouts_updated ON layouts(updated_at);
",
        apply: None,
    },
    Migration {
        version: 11,
        name: "pinned remote paths",
        sql: "
CREATE TABLE pinned_paths (
    id         TEXT PRIMARY KEY,
    host_key   TEXT NOT NULL,
    path       TEXT NOT NULL,
    label      TEXT NOT NULL DEFAULT '',
    position   INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    UNIQUE(host_key, path)
);
CREATE INDEX idx_pinned_paths_host_key ON pinned_paths(host_key, position, created_at);
",
        apply: None,
    },
    Migration {
        version: 12,
        name: "transfer ledger",
        sql: "
CREATE TABLE transfer_ledger (
    id            TEXT PRIMARY KEY,
    protocol      TEXT NOT NULL,
    direction     TEXT NOT NULL,
    host_key      TEXT NOT NULL DEFAULT '',
    host_label    TEXT NOT NULL DEFAULT '',
    name          TEXT NOT NULL,
    local_path    TEXT NOT NULL DEFAULT '',
    remote_path   TEXT NOT NULL DEFAULT '',
    total_bytes      INTEGER,
    done_bytes       INTEGER NOT NULL DEFAULT 0,
    checkpoint_acked INTEGER NOT NULL DEFAULT 0,
    is_dir           INTEGER NOT NULL DEFAULT 0,
    status           TEXT NOT NULL,
    error_text       TEXT NOT NULL DEFAULT '',
    partial_name     TEXT NOT NULL DEFAULT '',
    local_dev        INTEGER,
    local_ino        INTEGER,
    write_seq        INTEGER NOT NULL DEFAULT 0,
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL
);
CREATE INDEX idx_transfer_ledger_updated ON transfer_ledger(updated_at DESC);
",
        apply: None,
    },
    Migration {
        version: 13,
        name: "ai chat threads",
        sql: "
CREATE TABLE ai_threads (
    id         TEXT PRIMARY KEY,
    title      TEXT NOT NULL,
    provider   TEXT NOT NULL DEFAULT '',
    endpoint   TEXT NOT NULL DEFAULT '',
    model      TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE INDEX idx_ai_threads_updated ON ai_threads(updated_at DESC);

CREATE TABLE ai_messages (
    id               TEXT PRIMARY KEY,
    thread_id        TEXT NOT NULL REFERENCES ai_threads(id) ON DELETE CASCADE,
    seq              INTEGER NOT NULL,
    role             TEXT NOT NULL,
    content          TEXT NOT NULL,
    user_text        TEXT NOT NULL DEFAULT '',
    had_context      INTEGER NOT NULL DEFAULT 0,
    provider         TEXT NOT NULL DEFAULT '',
    endpoint         TEXT NOT NULL DEFAULT '',
    model            TEXT NOT NULL DEFAULT '',
    tool_calls_json  TEXT,
    tool_result_json TEXT,
    created_at       INTEGER NOT NULL
);
CREATE INDEX idx_ai_messages_thread_seq ON ai_messages(thread_id, seq);
",
        apply: None,
    },
    Migration {
        version: 14,
        name: "serial macros",
        sql: "
CREATE TABLE serial_macros (
    id          TEXT PRIMARY KEY,
    name        TEXT NOT NULL,
    kind        TEXT NOT NULL,
    payload     TEXT NOT NULL,
    suffix      TEXT NOT NULL DEFAULT 'none',
    bookmark_id TEXT REFERENCES bookmarks(id) ON DELETE SET NULL,
    sort_order  INTEGER NOT NULL DEFAULT 0,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);
CREATE INDEX idx_serial_macros_order ON serial_macros(sort_order, created_at);
CREATE INDEX idx_serial_macros_bookmark ON serial_macros(bookmark_id) WHERE bookmark_id IS NOT NULL;
",
        apply: None,
    },
    Migration {
        version: 15,
        name: "external secret approvals",
        sql: "
CREATE TABLE ext_secret_approvals (
    bookmark_id TEXT NOT NULL REFERENCES bookmarks(id) ON DELETE CASCADE,
    slot        TEXT NOT NULL,
    tag         TEXT NOT NULL,
    PRIMARY KEY (bookmark_id, slot)
);
",
        apply: None,
    },
];

/// Migration 8: populate `env_label` and `profile_id` summary columns from existing `data` JSON,
/// and normalise newlines in `title` within `search_text`.
/// Malformed JSON, non-object documents, and invalid/non-string values are ignored cleanly.
fn backfill_bookmark_summary_cols(conn: &Connection) -> Result<()> {
    use serde_json::Value;
    let mut updates: Vec<(String, Option<String>, Option<String>)> = Vec::new();
    {
        let mut st = conn.prepare(
            "SELECT id, data FROM bookmarks WHERE instr(data, '\"env_label\"') > 0 OR instr(data, '\"profile_id\"') > 0",
        )?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            let id: String = r.get(0)?;
            let data: String = r.get(1)?;
            let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&data) else {
                continue;
            };
            let env_label = obj
                .get("env_label")
                .and_then(Value::as_str)
                .filter(|s| crate::env_label::valid_ref(s))
                .map(str::to_string);
            let profile_id = obj
                .get("profile_id")
                .and_then(Value::as_str)
                .filter(|s| crate::util::valid_id(s))
                .map(str::to_string);
            if env_label.is_some() || profile_id.is_some() {
                updates.push((id, env_label, profile_id));
            }
        }
    }
    if !updates.is_empty() {
        let mut upd =
            conn.prepare("UPDATE bookmarks SET env_label = ?2, profile_id = ?3 WHERE id = ?1")?;
        for (id, env_label, profile_id) in updates {
            upd.execute(rusqlite::params![id, env_label, profile_id])?;
        }
    }

    let mut search_updates: Vec<(String, String)> = Vec::new();
    {
        let mut st = conn.prepare(
            "SELECT id, title, host, username, tags FROM bookmarks WHERE instr(title, char(10)) > 0",
        )?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            let id: String = r.get(0)?;
            let title: String = r.get(1)?;
            let host: String = r.get(2)?;
            let username: String = r.get(3)?;
            let tags: String = r.get(4)?;
            let search = crate::util::fold(&format!(
                "{}\n{}\n{}\n{}",
                title.replace('\n', " "),
                host,
                username,
                tags
            ));
            search_updates.push((id, search));
        }
    }
    if !search_updates.is_empty() {
        let mut upd = conn.prepare("UPDATE bookmarks SET search_text = ?2 WHERE id = ?1")?;
        for (id, search) in search_updates {
            upd.execute(rusqlite::params![id, search])?;
        }
    }
    Ok(())
}

/// Migration 5: telnet and serial bookmarks are first-class now. Rows of those kinds written
/// before (kept as opaque records) get the list columns (`host`, `username`, `search_text`) a
/// first-class row has, and a saved password of a telnet bookmark gets a destination-only binding row (no digest: it
/// reads as `Unrecorded`, "enter it once more").
/// A row that does not fit the current shape stays as it is.
fn telnet_serial_rows(conn: &Connection) -> Result<()> {
    use crate::model::Session;
    let mut st =
        conn.prepare("SELECT id, data FROM bookmarks WHERE kind IN ('telnet', 'serial')")?;
    let rows: Vec<(String, String)> = st
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;
    drop(st);
    for (id, data) in rows {
        let Ok(b) = serde_json::from_str::<crate::model::Bookmark>(&data) else {
            continue;
        };
        if matches!(b.session, Session::Unknown(_)) {
            continue;
        }
        let search = crate::util::fold(&format!(
            "{}\n{}\n{}\n{}",
            b.title,
            b.session.host(),
            b.session.username(),
            b.tags.join("\n")
        ));
        conn.execute(
            "UPDATE bookmarks SET host = ?2, username = ?3, search_text = ?4 WHERE id = ?1",
            rusqlite::params![id, b.session.host(), b.session.username(), search],
        )?;
        let key = crate::secrets::SecretKey::password(&id);
        let held: Option<i64> = crate::theme::optional(conn.query_row(
            "SELECT 1 FROM vault_secrets WHERE owner = ?1 AND slot = ?2",
            rusqlite::params![key.owner, key.slot],
            |r| r.get(0),
        ))?;
        if held.is_some() && matches!(b.session, Session::Telnet(_)) {
            crate::binding::bind_destination_only(conn, &b, &key)?;
        }
    }
    Ok(())
}

/// The newest schema version this build knows.
pub fn latest_version() -> u32 {
    MIGRATIONS.last().map(|m| m.version).unwrap_or(0)
}

pub fn current_version(conn: &Connection) -> Result<u32> {
    let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    Ok(v as u32)
}

/// Apply every migration above the current version, up to and including `target`.
///
/// Each step takes the write lock up front (`BEGIN IMMEDIATE`) and re-reads
/// `user_version` *inside* the transaction, so two processes opening a fresh
/// database at once cannot both run the same migration: the loser waits (busy
/// timeout), then sees the new version and skips the step. Foreign keys must be
/// switched off on the connection by the caller (table rebuilds), and are
/// verified with `foreign_key_check` before each commit.
pub fn migrate_to(conn: &mut Connection, target: u32) -> Result<()> {
    let first = current_version(conn)?;
    if first > latest_version() {
        return Err(Error::SchemaTooNew {
            found: first,
            supported: latest_version(),
        });
    }
    if first >= target {
        return Ok(());
    }
    for m in MIGRATIONS
        .iter()
        .filter(|m| m.version > first && m.version <= target)
    {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current = current_version(&tx)?;
        if current > latest_version() {
            return Err(Error::SchemaTooNew {
                found: current,
                supported: latest_version(),
            });
        }
        if current >= m.version {
            continue;
        }
        let fail = |e: String| Error::Migration {
            version: m.version,
            reason: format!("{} ({e})", m.name),
        };
        tx.execute_batch(m.sql).map_err(|e| fail(e.to_string()))?;
        if let Some(f) = m.apply {
            f(&tx).map_err(|e| fail(e.to_string()))?;
        }
        let violations: i64 =
            tx.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
                r.get(0)
            })?;
        if violations > 0 {
            return Err(fail(format!("{violations} foreign key violation(s)")));
        }
        tx.pragma_update(None, "user_version", m.version)?;
        tx.commit()?;
    }
    Ok(())
}

pub fn migrate(conn: &mut Connection) -> Result<()> {
    migrate_to(conn, latest_version())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two branches that both add "version 6" must not merge with one of them silently skipped:
    /// the numbers are exactly 1, 2, 3, ... in order.
    #[test]
    fn migration_versions_are_consecutive_from_one() {
        for (i, m) in MIGRATIONS.iter().enumerate() {
            assert_eq!(
                m.version as usize,
                i + 1,
                "migration {:?} is at position {} and must be version {}",
                m.name,
                i,
                i + 1
            );
        }
        assert_eq!(latest_version() as usize, MIGRATIONS.len());
    }
}
