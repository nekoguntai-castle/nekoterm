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
];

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
    for m in MIGRATIONS.iter().filter(|m| m.version <= target) {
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
