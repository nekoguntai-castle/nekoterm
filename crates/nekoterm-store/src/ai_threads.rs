//! Local-only persisted multi-thread AI chat history (`ai_threads`, `ai_messages`).
//!
//! Security & privacy invariants:
//! * Strictly machine-local SQLite tables — never exported (`exchange.rs`) or synced (`sync.rs`).
//! * Callers MUST NOT persist turns from Private tabs (enforced in `AiPanel`) and MUST scrub
//!   secrets before writing.
//! * Bounded sizes: at most [`MAX_AI_THREADS`] threads, title capped at [`MAX_AI_THREAD_TITLE_CHARS`],
//!   and message content capped at [`MAX_AI_MESSAGE_BYTES`].

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::store::Store;
use crate::util::{new_id, now_ms};

/// Maximum number of persisted AI chat threads retained locally.
pub const MAX_AI_THREADS: usize = 200;
/// Maximum character length of a thread title.
pub const MAX_AI_THREAD_TITLE_CHARS: usize = 200;
/// Maximum UTF-8 byte length of a stored message content field (512 KiB).
pub const MAX_AI_MESSAGE_BYTES: usize = 512 * 1024;
/// Maximum messages returned in a single load call.
pub const MAX_AI_MESSAGES_LOAD: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiThread {
    pub id: String,
    pub title: String,
    pub provider: String,
    pub endpoint: String,
    pub model: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredAiMessage {
    pub id: String,
    pub thread_id: String,
    pub seq: i64,
    pub role: String,
    pub content: String,
    pub user_text: String,
    pub had_context: bool,
    pub provider: String,
    pub endpoint: String,
    pub model: String,
    pub tool_calls_json: Option<String>,
    pub tool_result_json: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAiMessage {
    pub role: String,
    pub content: String,
    pub user_text: String,
    pub had_context: bool,
    pub provider: String,
    pub endpoint: String,
    pub model: String,
    pub tool_calls_json: Option<String>,
    pub tool_result_json: Option<String>,
}

fn sanitize_title(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return "New chat".to_string();
    }
    trimmed.chars().take(MAX_AI_THREAD_TITLE_CHARS).collect()
}

fn sanitize_meta(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .take(max_chars)
        .collect()
}

fn cap_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn prune_excess_threads(conn: &Connection) -> Result<()> {
    conn.execute(
        "DELETE FROM ai_threads
         WHERE id NOT IN (
             SELECT id FROM ai_threads ORDER BY updated_at DESC, created_at DESC LIMIT ?1
         )",
        params![MAX_AI_THREADS as i64],
    )?;
    Ok(())
}

impl Store {
    /// List persisted AI chat threads, most recently updated first.
    pub fn list_ai_threads(&self, limit: usize) -> Result<Vec<AiThread>> {
        let cap = limit.clamp(1, MAX_AI_THREADS) as i64;
        self.with_conn(|conn| {
            let mut st = conn.prepare(
                "SELECT id, title, provider, endpoint, model, created_at, updated_at
                 FROM ai_threads
                 ORDER BY updated_at DESC, created_at DESC
                 LIMIT ?1",
            )?;
            let rows = st
                .query_map(params![cap], |r| {
                    Ok(AiThread {
                        id: r.get(0)?,
                        title: r.get(1)?,
                        provider: r.get(2)?,
                        endpoint: r.get(3)?,
                        model: r.get(4)?,
                        created_at: r.get(5)?,
                        updated_at: r.get(6)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
    }

    /// Ensure a local AI chat thread exists with the caller-supplied `id` (`INSERT OR IGNORE`),
    /// so concurrent UI commits sharing a pre-minted thread ID never split into duplicate threads.
    pub fn ensure_ai_thread(
        &self,
        id: &str,
        title: &str,
        provider: &str,
        endpoint: &str,
        model: &str,
    ) -> Result<AiThread> {
        let now = now_ms();
        let thread = AiThread {
            id: sanitize_meta(id, 128),
            title: sanitize_title(title),
            provider: sanitize_meta(provider, 64),
            endpoint: sanitize_meta(endpoint, 512),
            model: sanitize_meta(model, 256),
            created_at: now,
            updated_at: now,
        };
        let ret = thread.clone();
        self.with_tx(move |tx| {
            tx.execute(
                "INSERT OR IGNORE INTO ai_threads (id, title, provider, endpoint, model, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    thread.id,
                    thread.title,
                    thread.provider,
                    thread.endpoint,
                    thread.model,
                    thread.created_at,
                    thread.updated_at,
                ],
            )?;
            prune_excess_threads(tx)?;
            Ok(ret)
        })
    }

    /// Create a new local AI chat thread.
    pub fn create_ai_thread(
        &self,
        title: &str,
        provider: &str,
        endpoint: &str,
        model: &str,
    ) -> Result<AiThread> {
        let now = now_ms();
        let thread = AiThread {
            id: new_id(),
            title: sanitize_title(title),
            provider: sanitize_meta(provider, 64),
            endpoint: sanitize_meta(endpoint, 512),
            model: sanitize_meta(model, 256),
            created_at: now,
            updated_at: now,
        };
        let ret = thread.clone();
        self.with_tx(move |tx| {
            tx.execute(
                "INSERT INTO ai_threads (id, title, provider, endpoint, model, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    thread.id,
                    thread.title,
                    thread.provider,
                    thread.endpoint,
                    thread.model,
                    thread.created_at,
                    thread.updated_at,
                ],
            )?;
            prune_excess_threads(tx)?;
            Ok(ret)
        })
    }

    /// Rename an existing AI chat thread. Returns `true` if a row was updated.
    pub fn rename_ai_thread(&self, id: &str, title: &str) -> Result<bool> {
        let clean_title = sanitize_title(title);
        let now = now_ms();
        let id = id.to_string();
        self.with_tx(move |tx| {
            let n = tx.execute(
                "UPDATE ai_threads SET title = ?2, updated_at = ?3 WHERE id = ?1",
                params![id, clean_title, now],
            )?;
            Ok(n > 0)
        })
    }

    /// Delete an AI chat thread and all of its messages (`ON DELETE CASCADE`).
    pub fn delete_ai_thread(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        self.with_tx(move |tx| {
            let n = tx.execute("DELETE FROM ai_threads WHERE id = ?1", params![id])?;
            Ok(n > 0)
        })
    }

    /// Load messages for a thread in ascending `seq` order (capped at `limit`).
    pub fn load_ai_messages(&self, thread_id: &str, limit: usize) -> Result<Vec<StoredAiMessage>> {
        let cap = limit.clamp(1, MAX_AI_MESSAGES_LOAD) as i64;
        let thread_id = thread_id.to_string();
        self.with_conn(|conn| {
            // Fetch the newest `cap` messages, then reverse into ascending seq order.
            let mut st = conn.prepare(
                "SELECT id, thread_id, seq, role, content, user_text, had_context,
                        provider, endpoint, model, tool_calls_json, tool_result_json, created_at
                 FROM ai_messages
                 WHERE thread_id = ?1
                 ORDER BY seq DESC
                 LIMIT ?2",
            )?;
            let mut rows = st
                .query_map(params![thread_id, cap], |r| {
                    let had_ctx: i64 = r.get(6)?;
                    Ok(StoredAiMessage {
                        id: r.get(0)?,
                        thread_id: r.get(1)?,
                        seq: r.get(2)?,
                        role: r.get(3)?,
                        content: r.get(4)?,
                        user_text: r.get(5)?,
                        had_context: had_ctx != 0,
                        provider: r.get(7)?,
                        endpoint: r.get(8)?,
                        model: r.get(9)?,
                        tool_calls_json: r.get(10)?,
                        tool_result_json: r.get(11)?,
                        created_at: r.get(12)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows.reverse();
            Ok(rows)
        })
    }

    /// Append a message to an existing thread and bump `ai_threads.updated_at`.
    pub fn append_ai_message(
        &self,
        thread_id: &str,
        msg: &NewAiMessage,
    ) -> Result<StoredAiMessage> {
        let now = now_ms();
        let id = new_id();
        let thread_id = thread_id.to_string();
        let role = sanitize_meta(&msg.role, 32);
        let content = cap_utf8(&msg.content, MAX_AI_MESSAGE_BYTES);
        let user_text = cap_utf8(&msg.user_text, MAX_AI_MESSAGE_BYTES);
        let had_context = msg.had_context;
        let provider = sanitize_meta(&msg.provider, 64);
        let endpoint = sanitize_meta(&msg.endpoint, 512);
        let model = sanitize_meta(&msg.model, 256);
        let tool_calls_json = msg
            .tool_calls_json
            .as_deref()
            .map(|s| cap_utf8(s, MAX_AI_MESSAGE_BYTES));
        let tool_result_json = msg
            .tool_result_json
            .as_deref()
            .map(|s| cap_utf8(s, MAX_AI_MESSAGE_BYTES));

        self.with_tx(move |tx| {
            let next_seq: i64 = tx.query_row(
                "SELECT COALESCE(MAX(seq), 0) + 1 FROM ai_messages WHERE thread_id = ?1",
                params![thread_id],
                |r| r.get(0),
            )?;
            tx.execute(
                "INSERT INTO ai_messages (
                    id, thread_id, seq, role, content, user_text, had_context,
                    provider, endpoint, model, tool_calls_json, tool_result_json, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    id,
                    thread_id,
                    next_seq,
                    role,
                    content,
                    user_text,
                    if had_context { 1i64 } else { 0i64 },
                    provider,
                    endpoint,
                    model,
                    tool_calls_json,
                    tool_result_json,
                    now,
                ],
            )?;
            tx.execute(
                "UPDATE ai_threads
                 SET updated_at = ?2, provider = ?3, endpoint = ?4, model = ?5
                 WHERE id = ?1",
                params![thread_id, now, provider, endpoint, model],
            )?;
            Ok(StoredAiMessage {
                id,
                thread_id,
                seq: next_seq,
                role,
                content,
                user_text,
                had_context,
                provider,
                endpoint,
                model,
                tool_calls_json,
                tool_result_json,
                created_at: now,
            })
        })
    }

    /// Clear all messages in a thread while keeping the thread row itself.
    pub fn clear_ai_thread_messages(&self, thread_id: &str) -> Result<()> {
        let thread_id = thread_id.to_string();
        let now = now_ms();
        self.with_tx(move |tx| {
            tx.execute(
                "DELETE FROM ai_messages WHERE thread_id = ?1",
                params![thread_id],
            )?;
            tx.execute(
                "UPDATE ai_threads SET updated_at = ?2 WHERE id = ?1",
                params![thread_id, now],
            )?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ai_threads_crud_cascade_and_ordering() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_dir(dir.path()).unwrap();
        assert!(store.list_ai_threads(50).unwrap().is_empty());

        let t1 = store
            .create_ai_thread(
                "Check disk usage",
                "openai_compat",
                "http://localhost:11434/v1",
                "llama3.2",
            )
            .unwrap();
        let t2 = store
            .create_ai_thread(
                "   ",
                "anthropic",
                "https://api.anthropic.com",
                "claude-sonnet-4-5",
            )
            .unwrap();
        assert_eq!(t2.title, "New chat");

        let m1 = store
            .append_ai_message(
                &t1.id,
                &NewAiMessage {
                    role: "user".into(),
                    content: "df -h?".into(),
                    user_text: "df -h?".into(),
                    had_context: false,
                    provider: "openai_compat".into(),
                    endpoint: "http://localhost:11434/v1".into(),
                    model: "llama3.2".into(),
                    tool_calls_json: None,
                    tool_result_json: None,
                },
            )
            .unwrap();
        assert_eq!(m1.seq, 1);
        let m2 = store
            .append_ai_message(
                &t1.id,
                &NewAiMessage {
                    role: "assistant".into(),
                    content: "Run `df -h`.".into(),
                    user_text: "Run `df -h`.".into(),
                    had_context: false,
                    provider: "openai_compat".into(),
                    endpoint: "http://localhost:11434/v1".into(),
                    model: "llama3.2".into(),
                    tool_calls_json: None,
                    tool_result_json: None,
                },
            )
            .unwrap();
        assert_eq!(m2.seq, 2);

        let msgs = store.load_ai_messages(&t1.id, 100).unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].role, "user");
        assert_eq!(msgs[1].role, "assistant");

        // The list is ordered by millisecond: a rename in the one `t2` was made in would tie.
        while now_ms() <= t2.updated_at {
            std::thread::yield_now();
        }
        assert!(store.rename_ai_thread(&t1.id, "Disk triage").unwrap());
        let list = store.list_ai_threads(50).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].title, "Disk triage");

        store.clear_ai_thread_messages(&t1.id).unwrap();
        assert!(store.load_ai_messages(&t1.id, 100).unwrap().is_empty());

        assert!(store.delete_ai_thread(&t1.id).unwrap());
        assert_eq!(store.list_ai_threads(50).unwrap().len(), 1);

        // ensure_ai_thread is idempotent for concurrent commits using the same pre-minted id (H5).
        let ensured1 = store
            .ensure_ai_thread(
                "fixed-id-1",
                "First Title",
                "openai_compat",
                "http://localhost/v1",
                "m1",
            )
            .unwrap();
        let ensured2 = store
            .ensure_ai_thread(
                "fixed-id-1",
                "Second Title",
                "openai_compat",
                "http://localhost/v1",
                "m1",
            )
            .unwrap();
        assert_eq!(ensured1.id, "fixed-id-1");
        assert_eq!(ensured2.id, "fixed-id-1");
        let all = store.list_ai_threads(50).unwrap();
        assert_eq!(all.iter().filter(|t| t.id == "fixed-id-1").count(), 1);
        assert_eq!(
            all.iter().find(|t| t.id == "fixed-id-1").unwrap().title,
            "First Title"
        );
    }
}
