//! Session history: recent connections and recent quick-connect strings.
//!
//! Both lists are de-duplicated (reconnecting moves an entry to the top),
//! capped by the `history_max_*` settings, and switched off entirely by the
//! `history_enabled` setting. Quick-connect text has any password in URL
//! userinfo stripped before it is stored. Deleting a bookmark removes its
//! connection-history rows (foreign key cascade).

use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::store::Store;
use crate::util::now_ms;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConnectionRecord {
    pub seq: i64,
    pub bookmark_id: Option<String>,
    pub title: String,
    pub kind: String,
    /// Human-readable target, e.g. `user@host:22`.
    pub target: String,
    pub connected_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuickConnectEntry {
    pub text: String,
    pub used_at: i64,
    pub use_count: u64,
}

impl Store {
    /// Record a connection (no-op when history is disabled).
    pub fn record_connection(
        &self,
        bookmark_id: Option<&str>,
        title: &str,
        kind: &str,
        target: &str,
    ) -> Result<()> {
        let s = self.settings()?;
        if !s.history_enabled {
            return Ok(());
        }
        let cap = i64::from(s.history_max_connections);
        self.with_tx(|tx| {
            // Reconnecting moves the entry up: drop the earlier row for the same
            // bookmark, or for the same ad-hoc target.
            tx.prepare_cached(
                "DELETE FROM history_connections
                 WHERE (bookmark_id IS NOT NULL AND bookmark_id = ?1) OR (bookmark_id IS NULL AND kind = ?2 AND target = ?3)",
            )?
            .execute(params![bookmark_id, kind, target])?;
            // A bookmark id that does not exist (ad-hoc or already deleted) is stored as
            // NULL: the column is a foreign key.
            tx.prepare_cached(
                "INSERT INTO history_connections(bookmark_id, title, kind, target, connected_at)
                 VALUES ((SELECT id FROM bookmarks WHERE id = ?1), ?2, ?3, ?4, ?5)",
            )?
            .execute(params![bookmark_id, title, kind, target, now_ms()])?;
            tx.prepare_cached(
                "DELETE FROM history_connections WHERE seq NOT IN (SELECT seq FROM history_connections ORDER BY seq DESC LIMIT ?1)",
            )?
            .execute([cap])?;
            Ok(())
        })
    }

    /// Newest first.
    pub fn recent_connections(&self, limit: usize) -> Result<Vec<ConnectionRecord>> {
        self.with_conn(|c| {
            let mut st = c.prepare_cached(
                "SELECT seq, bookmark_id, title, kind, target, connected_at FROM history_connections ORDER BY seq DESC LIMIT ?1",
            )?;
            let it = st.query_map([limit as i64], |r| {
                Ok(ConnectionRecord {
                    seq: r.get(0)?,
                    bookmark_id: r.get(1)?,
                    title: r.get(2)?,
                    kind: r.get(3)?,
                    target: r.get(4)?,
                    connected_at: r.get(5)?,
                })
            })?;
            Ok(it.collect::<std::result::Result<_, _>>()?)
        })
    }

    pub fn clear_connection_history(&self) -> Result<()> {
        self.with_conn(|c| {
            c.prepare_cached("DELETE FROM history_connections")?
                .execute([])?;
            Ok(())
        })
    }

    /// Record text typed into the quick-connect box (e.g. `ssh://me@host:2222`).
    ///
    /// A password typed as URL userinfo (`ssh://me:secret@host`) is removed
    /// before anything is stored; the history keeps `ssh://me@host`.
    pub fn record_quick_connect(&self, text: &str) -> Result<()> {
        let cleaned = crate::util::strip_password_from_userinfo(text.trim());
        let text = cleaned.as_str();
        if text.is_empty() {
            return Ok(());
        }
        let s = self.settings()?;
        if !s.history_enabled {
            return Ok(());
        }
        let cap = i64::from(s.history_max_quick_connect);
        self.with_tx(|tx| {
            // Strictly increasing timestamps keep ordering stable within one millisecond.
            let max: Option<i64> = tx
                .prepare_cached("SELECT MAX(used_at) FROM history_quick_connect")?
                .query_row([], |r| r.get(0))?;
            let at = now_ms().max(max.map(|m| m + 1).unwrap_or(0));
            tx.prepare_cached(
                "INSERT INTO history_quick_connect(text, used_at, use_count) VALUES (?1, ?2, 1)
                 ON CONFLICT(text) DO UPDATE SET used_at = excluded.used_at, use_count = use_count + 1",
            )?
            .execute(params![text, at])?;
            tx.prepare_cached(
                "DELETE FROM history_quick_connect WHERE text NOT IN
                 (SELECT text FROM history_quick_connect ORDER BY used_at DESC, rowid DESC LIMIT ?1)",
            )?
            .execute([cap])?;
            Ok(())
        })
    }

    pub fn recent_quick_connects(&self, limit: usize) -> Result<Vec<QuickConnectEntry>> {
        self.with_conn(|c| {
            let mut st = c.prepare_cached(
                "SELECT text, used_at, use_count FROM history_quick_connect ORDER BY used_at DESC, rowid DESC LIMIT ?1",
            )?;
            let it = st.query_map([limit as i64], |r| {
                Ok(QuickConnectEntry { text: r.get(0)?, used_at: r.get(1)?, use_count: r.get::<_, i64>(2)? as u64 })
            })?;
            Ok(it.collect::<std::result::Result<_, _>>()?)
        })
    }

    pub fn remove_quick_connect(&self, text: &str) -> Result<()> {
        self.with_conn(|c| {
            c.prepare_cached("DELETE FROM history_quick_connect WHERE text = ?1")?
                .execute([text])?;
            Ok(())
        })
    }

    pub fn clear_quick_connect_history(&self) -> Result<()> {
        self.with_conn(|c| {
            c.prepare_cached("DELETE FROM history_quick_connect")?
                .execute([])?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connections_dedupe_cap_and_clear() {
        let s = Store::open_in_memory().unwrap();
        s.update_settings(|c| c.history_max_connections = 3)
            .unwrap();
        s.record_connection(Some("a"), "A", "ssh", "u@a:22")
            .unwrap();
        s.record_connection(Some("b"), "B", "ssh", "u@b:22")
            .unwrap();
        s.record_connection(Some("a"), "A", "ssh", "u@a:22")
            .unwrap();
        let r = s.recent_connections(10).unwrap();
        assert_eq!(
            r.iter().map(|x| x.title.as_str()).collect::<Vec<_>>(),
            vec!["A", "B"]
        );
        s.record_connection(None, "adhoc", "telnet", "x:23")
            .unwrap();
        s.record_connection(None, "adhoc", "telnet", "x:23")
            .unwrap();
        s.record_connection(Some("c"), "C", "ssh", "u@c:22")
            .unwrap();
        s.record_connection(Some("d"), "D", "ssh", "u@d:22")
            .unwrap();
        let r = s.recent_connections(10).unwrap();
        assert_eq!(r.len(), 3, "capped");
        assert_eq!(r[0].title, "D");
        assert_eq!(s.recent_connections(1).unwrap().len(), 1);
        s.clear_connection_history().unwrap();
        assert!(s.recent_connections(10).unwrap().is_empty());
    }

    #[test]
    fn quick_connect_counts_orders_and_caps() {
        let s = Store::open_in_memory().unwrap();
        s.update_settings(|c| c.history_max_quick_connect = 2)
            .unwrap();
        s.record_quick_connect("ssh://one").unwrap();
        s.record_quick_connect("  ").unwrap();
        s.record_quick_connect("ssh://two").unwrap();
        s.record_quick_connect("ssh://one").unwrap();
        let r = s.recent_quick_connects(10).unwrap();
        assert_eq!(r[0].text, "ssh://one");
        assert_eq!(r[0].use_count, 2);
        s.record_quick_connect("ssh://three").unwrap();
        let r = s.recent_quick_connects(10).unwrap();
        assert_eq!(
            r.iter().map(|x| x.text.as_str()).collect::<Vec<_>>(),
            vec!["ssh://three", "ssh://one"]
        );
        s.remove_quick_connect("ssh://one").unwrap();
        assert_eq!(s.recent_quick_connects(10).unwrap().len(), 1);
        s.clear_quick_connect_history().unwrap();
        assert!(s.recent_quick_connects(10).unwrap().is_empty());
    }

    #[test]
    fn disabled_history_records_nothing() {
        let s = Store::open_in_memory().unwrap();
        s.update_settings(|c| c.history_enabled = false).unwrap();
        s.record_connection(Some("a"), "A", "ssh", "t").unwrap();
        s.record_quick_connect("x").unwrap();
        assert!(s.recent_connections(10).unwrap().is_empty());
        assert!(s.recent_quick_connects(10).unwrap().is_empty());
    }
}
