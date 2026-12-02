//! Machine-local persistent transfer ledger (`transfer_ledger`) and durable per-profile SFTP
//! resume key (`profile_meta['sftp_resume_key']`).
//!
//! Neither table/key is exported or synced across devices: local paths, partial filenames,
//! device/inode numbers, and the SFTP resume key are strictly machine-local.

use rusqlite::{params, Connection};

use crate::error::{Error, Result};
use crate::store::{Store, StoreEvent};
use crate::theme::optional;
use crate::util::{has_control_chars, is_unsafe_id_char, now_ms, random_bytes, valid_id};

/// Maximum rows retained in `transfer_ledger`. Inserting beyond this cap automatically prunes
/// the oldest terminal rows (`completed`, `failed`, `cancelled`), preserving active, paused, and
/// interrupted transfers.
pub const MAX_LEDGER_ENTRIES: usize = 500;

pub const MAX_ID_BYTES: usize = 128;
pub const MAX_HOST_KEY_BYTES: usize = 512;
pub const MAX_HOST_LABEL_BYTES: usize = 256;
pub const MAX_NAME_BYTES: usize = 512;
pub const MAX_PATH_BYTES: usize = 4096;
pub const MAX_ERROR_BYTES: usize = 512;
pub const MAX_PARTIAL_NAME_BYTES: usize = 512;

const SFTP_RESUME_KEY_META: &str = "sftp_resume_key";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransferProtocol {
    Sftp,
    Zmodem,
    Xmodem,
    Ymodem,
    Trzsz,
}

impl TransferProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            TransferProtocol::Sftp => "sftp",
            TransferProtocol::Zmodem => "zmodem",
            TransferProtocol::Xmodem => "xmodem",
            TransferProtocol::Ymodem => "ymodem",
            TransferProtocol::Trzsz => "trzsz",
        }
    }

    pub fn from_db(s: &str) -> Option<Self> {
        match s {
            "sftp" => Some(TransferProtocol::Sftp),
            "zmodem" => Some(TransferProtocol::Zmodem),
            "xmodem" => Some(TransferProtocol::Xmodem),
            "ymodem" => Some(TransferProtocol::Ymodem),
            "trzsz" => Some(TransferProtocol::Trzsz),
            _ => None,
        }
    }

    pub fn badge(self) -> &'static str {
        match self {
            TransferProtocol::Sftp => "SFTP",
            TransferProtocol::Zmodem => "ZMODEM",
            TransferProtocol::Xmodem => "XMODEM",
            TransferProtocol::Ymodem => "YMODEM",
            TransferProtocol::Trzsz => "trzsz",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransferDirection {
    Download,
    Upload,
}

impl TransferDirection {
    pub fn as_str(self) -> &'static str {
        match self {
            TransferDirection::Download => "download",
            TransferDirection::Upload => "upload",
        }
    }

    pub fn from_db(s: &str) -> Option<Self> {
        match s {
            "download" => Some(TransferDirection::Download),
            "upload" => Some(TransferDirection::Upload),
            _ => None,
        }
    }

    pub fn arrow(self) -> &'static str {
        match self {
            TransferDirection::Download => "\u{2193}",
            TransferDirection::Upload => "\u{2191}",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransferStatus {
    Active,
    Paused,
    Interrupted,
    Completed,
    Failed,
    Cancelled,
}

impl TransferStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            TransferStatus::Active => "active",
            TransferStatus::Paused => "paused",
            TransferStatus::Interrupted => "interrupted",
            TransferStatus::Completed => "completed",
            TransferStatus::Failed => "failed",
            TransferStatus::Cancelled => "cancelled",
        }
    }

    pub fn from_db(s: &str) -> Option<Self> {
        match s {
            "active" => Some(TransferStatus::Active),
            "paused" => Some(TransferStatus::Paused),
            "interrupted" => Some(TransferStatus::Interrupted),
            "completed" => Some(TransferStatus::Completed),
            "failed" => Some(TransferStatus::Failed),
            "cancelled" => Some(TransferStatus::Cancelled),
            _ => None,
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            TransferStatus::Completed | TransferStatus::Failed | TransferStatus::Cancelled
        )
    }

    pub fn label(self) -> &'static str {
        match self {
            TransferStatus::Active => "Active",
            TransferStatus::Paused => "Paused",
            TransferStatus::Interrupted => "Interrupted",
            TransferStatus::Completed => "Completed",
            TransferStatus::Failed => "Failed",
            TransferStatus::Cancelled => "Cancelled",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferLedgerEntry {
    pub id: String,
    pub protocol: TransferProtocol,
    pub direction: TransferDirection,
    pub host_key: String,
    pub host_label: String,
    pub name: String,
    pub local_path: String,
    pub remote_path: String,
    pub total_bytes: Option<u64>,
    pub done_bytes: u64,
    pub status: TransferStatus,
    pub error_text: String,
    pub partial_name: String,
    pub local_dev: Option<u64>,
    pub local_ino: Option<u64>,
    pub created_at: i64,
    pub updated_at: i64,
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// Sanitize display-only text: strip bidi/zero-width/format characters (`is_unsafe_id_char`),
/// replace control characters with spaces, trim, and bound to `max_bytes`.
pub fn sanitize_display_field(raw: &str, max_bytes: usize) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !is_unsafe_id_char(*c) || c.is_control())
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    truncate_utf8(cleaned.trim(), max_bytes)
}

fn validate_path_field(raw: &str, max_bytes: usize, field: &'static str) -> Result<String> {
    if raw.len() > max_bytes {
        return Err(Error::Invalid(format!(
            "transfer {field} exceeds {max_bytes} bytes"
        )));
    }
    if has_control_chars(raw) || raw.chars().any(char::is_control) {
        return Err(Error::Invalid(format!(
            "transfer {field} contains disallowed control characters"
        )));
    }
    Ok(raw.to_string())
}

fn validate_host_key_field(raw: &str) -> Result<String> {
    if raw.len() > MAX_HOST_KEY_BYTES {
        return Err(Error::Invalid(format!(
            "transfer host_key exceeds {MAX_HOST_KEY_BYTES} bytes"
        )));
    }
    if has_control_chars(raw) || raw.chars().any(|c| c.is_control() || is_unsafe_id_char(c)) {
        return Err(Error::Invalid(
            "transfer host_key contains disallowed characters".into(),
        ));
    }
    Ok(raw.to_string())
}

fn validate_entry(entry: &TransferLedgerEntry) -> Result<TransferLedgerEntry> {
    if !valid_id(&entry.id) || entry.id.len() > MAX_ID_BYTES {
        return Err(Error::Invalid("transfer ledger id is invalid".into()));
    }
    let host_key = validate_host_key_field(&entry.host_key)?;
    let local_path = validate_path_field(&entry.local_path, MAX_PATH_BYTES, "local_path")?;
    let remote_path = validate_path_field(&entry.remote_path, MAX_PATH_BYTES, "remote_path")?;
    let partial_name =
        validate_path_field(&entry.partial_name, MAX_PARTIAL_NAME_BYTES, "partial_name")?;
    let host_label = sanitize_display_field(&entry.host_label, MAX_HOST_LABEL_BYTES);
    let mut name = sanitize_display_field(&entry.name, MAX_NAME_BYTES);
    if name.is_empty() {
        name = "transfer".to_string();
    }
    let error_text = sanitize_display_field(&entry.error_text, MAX_ERROR_BYTES);
    let now = now_ms();
    let created_at = if entry.created_at > 0 {
        entry.created_at
    } else {
        now
    };
    let updated_at = if entry.updated_at > 0 {
        entry.updated_at
    } else {
        now
    };
    Ok(TransferLedgerEntry {
        id: entry.id.clone(),
        protocol: entry.protocol,
        direction: entry.direction,
        host_key,
        host_label,
        name,
        local_path,
        remote_path,
        total_bytes: entry.total_bytes,
        done_bytes: entry.done_bytes,
        status: entry.status,
        error_text,
        partial_name,
        local_dev: entry.local_dev,
        local_ino: entry.local_ino,
        created_at,
        updated_at,
    })
}

fn clamp_u64_to_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

fn decode_hex_16(s: &str) -> Option<[u8; 16]> {
    if s.len() != 32 || !s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

fn encode_hex_16(bytes: &[u8; 16]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

const COLS: &str = "id, protocol, direction, host_key, host_label, name, local_path, remote_path, \
                    total_bytes, done_bytes, status, error_text, partial_name, local_dev, local_ino, \
                    created_at, updated_at";

fn parse_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Option<TransferLedgerEntry>> {
    let proto_s: String = r.get(1)?;
    let dir_s: String = r.get(2)?;
    let status_s: String = r.get(10)?;
    let (Some(protocol), Some(direction), Some(status)) = (
        TransferProtocol::from_db(&proto_s),
        TransferDirection::from_db(&dir_s),
        TransferStatus::from_db(&status_s),
    ) else {
        return Ok(None);
    };
    let total_bytes: Option<i64> = r.get(8)?;
    let done_bytes: i64 = r.get(9)?;
    let local_dev: Option<i64> = r.get(13)?;
    let local_ino: Option<i64> = r.get(14)?;
    Ok(Some(TransferLedgerEntry {
        id: r.get(0)?,
        protocol,
        direction,
        host_key: r.get(3)?,
        host_label: r.get(4)?,
        name: r.get(5)?,
        local_path: r.get(6)?,
        remote_path: r.get(7)?,
        total_bytes: total_bytes.map(|v| v.max(0) as u64),
        done_bytes: done_bytes.max(0) as u64,
        status,
        error_text: r.get(11)?,
        partial_name: r.get(12)?,
        local_dev: local_dev.map(|v| v as u64),
        local_ino: local_ino.map(|v| v as u64),
        created_at: r.get(15)?,
        updated_at: r.get(16)?,
    }))
}

fn prune_excess_terminal_raw(c: &Connection) -> Result<()> {
    let total: i64 = c
        .prepare_cached("SELECT COUNT(*) FROM transfer_ledger")?
        .query_row([], |r| r.get(0))?;
    let total = usize::try_from(total).unwrap_or(0);
    if total <= MAX_LEDGER_ENTRIES {
        return Ok(());
    }
    let excess = (total - MAX_LEDGER_ENTRIES) as i64;
    c.prepare_cached(
        "DELETE FROM transfer_ledger
         WHERE id IN (
             SELECT id FROM transfer_ledger
             WHERE status IN ('completed', 'failed', 'cancelled')
             ORDER BY updated_at ASC, created_at ASC, id ASC
             LIMIT ?1
         )",
    )?
    .execute([excess])?;
    Ok(())
}

impl Store {
    /// Durable per-profile 16-byte secret mixed into SFTP `.nekopart` names so interrupted
    /// transfers can verify and resume their own partial files across app restarts.
    ///
    /// Generated once via `getrandom` and stored in `profile_meta['sftp_resume_key']` as 32
    /// lowercase hex digits. Strictly machine-local (never exported or synced).
    pub fn sftp_resume_key(&self) -> Result<[u8; 16]> {
        self.with_tx(|tx| {
            let existing: Option<String> = optional(
                tx.prepare_cached("SELECT value FROM profile_meta WHERE key = ?1")?
                    .query_row([SFTP_RESUME_KEY_META], |r| r.get(0)),
            )?;
            if let Some(ref hex) = existing {
                if let Some(bytes) = decode_hex_16(hex) {
                    return Ok(bytes);
                }
            }
            let raw = random_bytes::<16>()?;
            let hex = encode_hex_16(&raw);
            if existing.is_some() {
                tx.prepare_cached("UPDATE profile_meta SET value = ?2 WHERE key = ?1")?
                    .execute(params![SFTP_RESUME_KEY_META, hex])?;
                return Ok(raw);
            }
            tx.prepare_cached("INSERT OR IGNORE INTO profile_meta(key, value) VALUES (?1, ?2)")?
                .execute(params![SFTP_RESUME_KEY_META, hex])?;
            let stored: String = tx
                .prepare_cached("SELECT value FROM profile_meta WHERE key = ?1")?
                .query_row([SFTP_RESUME_KEY_META], |r| r.get(0))?;
            decode_hex_16(&stored)
                .ok_or_else(|| Error::Crypto("invalid sftp resume key in profile_meta".into()))
        })
    }

    /// Insert or update a transfer ledger entry and prune oldest terminal rows beyond
    /// [`MAX_LEDGER_ENTRIES`]. Emits [`StoreEvent::TransferLedgerChanged`] after commit.
    pub fn upsert_transfer(&self, entry: &TransferLedgerEntry) -> Result<()> {
        let e = validate_entry(entry)?;
        self.with_tx(|tx| {
            tx.prepare_cached(
                "INSERT INTO transfer_ledger(
                    id, protocol, direction, host_key, host_label, name, local_path, remote_path,
                    total_bytes, done_bytes, status, error_text, partial_name, local_dev, local_ino,
                    created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
                 ON CONFLICT(id) DO UPDATE SET
                    protocol     = excluded.protocol,
                    direction    = excluded.direction,
                    host_key     = excluded.host_key,
                    host_label   = excluded.host_label,
                    name         = excluded.name,
                    local_path   = excluded.local_path,
                    remote_path  = excluded.remote_path,
                    total_bytes  = excluded.total_bytes,
                    done_bytes   = excluded.done_bytes,
                    status       = excluded.status,
                    error_text   = excluded.error_text,
                    partial_name = excluded.partial_name,
                    local_dev    = excluded.local_dev,
                    local_ino    = excluded.local_ino,
                    updated_at   = excluded.updated_at",
            )?
            .execute(params![
                e.id,
                e.protocol.as_str(),
                e.direction.as_str(),
                e.host_key,
                e.host_label,
                e.name,
                e.local_path,
                e.remote_path,
                e.total_bytes.map(clamp_u64_to_i64),
                clamp_u64_to_i64(e.done_bytes),
                e.status.as_str(),
                e.error_text,
                e.partial_name,
                e.local_dev.map(|v| v as i64),
                e.local_ino.map(|v| v as i64),
                e.created_at,
                e.updated_at,
            ])?;
            prune_excess_terminal_raw(tx)?;
            Ok(())
        })?;
        self.notify_event(&StoreEvent::TransferLedgerChanged);
        Ok(())
    }

    /// List up to `limit` transfer ledger entries ordered most-recently-updated first.
    pub fn list_transfers(&self, limit: usize) -> Result<Vec<TransferLedgerEntry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let lim = i64::try_from(limit.min(10_000)).unwrap_or(10_000);
        self.with_conn(|c| {
            let mut st = c.prepare_cached(&format!(
                "SELECT {COLS} FROM transfer_ledger
                 ORDER BY updated_at DESC, created_at DESC, id DESC
                 LIMIT ?1"
            ))?;
            let mut rows = st.query([lim])?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                if let Some(entry) = parse_row(r)? {
                    out.push(entry);
                }
            }
            Ok(out)
        })
    }

    /// Transition any rows still marked `'active'` or `'paused'` to `'interrupted'`.
    /// Intended to be called once at app startup when opening the real profile database.
    pub fn mark_interrupted_transfers(&self) -> Result<usize> {
        let now = now_ms();
        let changed = self.with_tx(|tx| {
            let n = tx
                .prepare_cached(
                    "UPDATE transfer_ledger
                     SET status = 'interrupted', updated_at = ?1
                     WHERE status IN ('active', 'paused')",
                )?
                .execute([now])?;
            Ok(n)
        })?;
        if changed > 0 {
            self.notify_event(&StoreEvent::TransferLedgerChanged);
        }
        Ok(changed)
    }

    /// Remove a single transfer ledger entry by id. Idempotent if absent.
    pub fn remove_transfer(&self, id: &str) -> Result<()> {
        let deleted = self.with_tx(|tx| {
            Ok(tx
                .prepare_cached("DELETE FROM transfer_ledger WHERE id = ?1")?
                .execute([id])?
                > 0)
        })?;
        if deleted {
            self.notify_event(&StoreEvent::TransferLedgerChanged);
        }
        Ok(())
    }

    /// Delete all terminal transfer ledger rows (`completed`, `failed`, `cancelled`), preserving
    /// `active`, `paused`, and `interrupted` rows.
    pub fn clear_finished_transfers(&self) -> Result<usize> {
        let deleted = self.with_tx(|tx| {
            let n = tx
                .prepare_cached(
                    "DELETE FROM transfer_ledger
                     WHERE status IN ('completed', 'failed', 'cancelled')",
                )?
                .execute([])?;
            Ok(n)
        })?;
        if deleted > 0 {
            self.notify_event(&StoreEvent::TransferLedgerChanged);
        }
        Ok(deleted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn sample_entry(id: &str, status: TransferStatus, ts: i64) -> TransferLedgerEntry {
        TransferLedgerEntry {
            id: id.into(),
            protocol: TransferProtocol::Sftp,
            direction: TransferDirection::Download,
            host_key: "host:alice@app.example:22".into(),
            host_label: "app.example".into(),
            name: "archive.tar.gz".into(),
            local_path: "/tmp/archive.tar.gz".into(),
            remote_path: "/var/backups/archive.tar.gz".into(),
            total_bytes: Some(1_048_576),
            done_bytes: 524_288,
            status,
            error_text: String::new(),
            partial_name: ".archive.tar.gz.0123456789abcdef.nekopart".into(),
            local_dev: Some(42),
            local_ino: Some(u64::MAX - 7),
            created_at: ts,
            updated_at: ts,
        }
    }

    #[test]
    fn crud_interruption_sweep_and_clear_finished_work() {
        let s = Store::open_in_memory().unwrap();
        let events: Arc<Mutex<Vec<StoreEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let ev2 = events.clone();
        let sub = s.subscribe_events(move |e| ev2.lock().unwrap().push(e.clone()));

        let e1 = sample_entry("sftp:1", TransferStatus::Active, 100);
        let e2 = sample_entry("sftp:2", TransferStatus::Paused, 200);
        let e3 = sample_entry("zmodem:3", TransferStatus::Completed, 300);
        let mut e4 = sample_entry("trzsz:4", TransferStatus::Failed, 400);
        e4.protocol = TransferProtocol::Trzsz;
        e4.direction = TransferDirection::Upload;
        e4.error_text = "link lost".into();
        let mut e5 = sample_entry("sftp:5", TransferStatus::Cancelled, 500);
        e5.partial_name.clear();

        for e in [&e1, &e2, &e3, &e4, &e5] {
            s.upsert_transfer(e).unwrap();
        }

        let listed = s.list_transfers(10).unwrap();
        assert_eq!(listed.len(), 5);
        assert_eq!(listed[0].id, "sftp:5");
        assert_eq!(listed[4].id, "sftp:1");
        // High-bit u64 inode round-trips without signed overflow.
        assert_eq!(listed[4].local_ino, Some(u64::MAX - 7));

        // Upsert updates existing row while preserving original created_at.
        let mut e1_upd = e1.clone();
        e1_upd.done_bytes = 700_000;
        e1_upd.updated_at = 600;
        e1_upd.created_at = 9999;
        s.upsert_transfer(&e1_upd).unwrap();
        let after_upd = s.list_transfers(10).unwrap();
        assert_eq!(after_upd[0].id, "sftp:1");
        assert_eq!(after_upd[0].done_bytes, 700_000);
        assert_eq!(after_upd[0].created_at, 100);

        // Startup interruption sweep transitions Active and Paused -> Interrupted only.
        let marked = s.mark_interrupted_transfers().unwrap();
        assert_eq!(marked, 2);
        let rows = s.list_transfers(10).unwrap();
        let status_of = |id: &str| rows.iter().find(|r| r.id == id).unwrap().status;
        assert_eq!(status_of("sftp:1"), TransferStatus::Interrupted);
        assert_eq!(status_of("sftp:2"), TransferStatus::Interrupted);
        assert_eq!(status_of("zmodem:3"), TransferStatus::Completed);
        assert_eq!(status_of("trzsz:4"), TransferStatus::Failed);
        assert_eq!(status_of("sftp:5"), TransferStatus::Cancelled);

        // Second sweep is a no-op.
        assert_eq!(s.mark_interrupted_transfers().unwrap(), 0);

        // Clear finished removes Completed, Failed, Cancelled while preserving Interrupted.
        let cleared = s.clear_finished_transfers().unwrap();
        assert_eq!(cleared, 3);
        let left = s.list_transfers(10).unwrap();
        assert_eq!(left.len(), 2);
        assert!(left.iter().all(|r| r.status == TransferStatus::Interrupted));

        // Remove single entry.
        s.remove_transfer("sftp:1").unwrap();
        assert_eq!(s.list_transfers(10).unwrap().len(), 1);
        // Removing missing id is idempotent.
        s.remove_transfer("missing").unwrap();

        s.unsubscribe_events(sub);
        assert!(events
            .lock()
            .unwrap()
            .iter()
            .all(|e| *e == StoreEvent::TransferLedgerChanged));
        assert!(!events.lock().unwrap().is_empty());
    }

    #[test]
    fn prunes_oldest_terminal_rows_above_max_ledger_entries_while_preserving_active() {
        let s = Store::open_in_memory().unwrap();

        // Keep two non-terminal rows with the OLDEST timestamps: they must never be pruned.
        s.upsert_transfer(&sample_entry("keep-active", TransferStatus::Active, 1))
            .unwrap();
        s.upsert_transfer(&sample_entry("keep-inter", TransferStatus::Interrupted, 2))
            .unwrap();

        for i in 0..(MAX_LEDGER_ENTRIES + 15) {
            let e = sample_entry(
                &format!("done:{i:04}"),
                TransferStatus::Completed,
                100 + i as i64,
            );
            s.upsert_transfer(&e).unwrap();
        }

        let rows = s.list_transfers(MAX_LEDGER_ENTRIES + 50).unwrap();
        assert_eq!(rows.len(), MAX_LEDGER_ENTRIES);
        assert!(rows.iter().any(|r| r.id == "keep-active"));
        assert!(rows.iter().any(|r| r.id == "keep-inter"));
        // The oldest 17 completed rows (0..17) were pruned so total == MAX_LEDGER_ENTRIES.
        assert!(!rows.iter().any(|r| r.id == "done:0000"));
        assert!(!rows.iter().any(|r| r.id == "done:0016"));
        assert!(rows.iter().any(|r| r.id == "done:0017"));
        assert!(rows
            .iter()
            .any(|r| r.id == format!("done:{:04}", MAX_LEDGER_ENTRIES + 14)));
    }

    #[test]
    fn validation_and_sanitization_guard_fields() {
        let s = Store::open_in_memory().unwrap();

        // Invalid id rejected.
        let bad_id = sample_entry("bad\nid", TransferStatus::Active, 10);
        assert!(s.upsert_transfer(&bad_id).is_err());

        // Control chars in paths rejected.
        let mut bad_path = sample_entry("ok-1", TransferStatus::Active, 10);
        bad_path.local_path = "/tmp/a\0b".into();
        assert!(s.upsert_transfer(&bad_path).is_err());

        let mut bad_partial = sample_entry("ok-2", TransferStatus::Active, 10);
        bad_partial.partial_name = ".foo\nbar.nekopart".into();
        assert!(s.upsert_transfer(&bad_partial).is_err());

        let mut bad_hk = sample_entry("ok-3", TransferStatus::Active, 10);
        bad_hk.host_key = "host:a\u{202e}b".into();
        assert!(s.upsert_transfer(&bad_hk).is_err());

        // Display fields sanitize bidi/control characters and truncate safely.
        let mut dirty = sample_entry("ok-4", TransferStatus::Failed, 10);
        dirty.host_label = "prod\u{202e}\x1b[31m\nhost".into();
        dirty.name = "  \u{202e}report\t.pdf  ".into();
        dirty.error_text = format!("err\r\n{}", "x".repeat(MAX_ERROR_BYTES + 100));
        s.upsert_transfer(&dirty).unwrap();

        let got = s.list_transfers(10).unwrap().pop().unwrap();
        assert!(!got.host_label.contains('\u{202e}'));
        assert!(!got.host_label.contains('\n'));
        assert!(!got.host_label.contains('\x1b'));
        assert!(!got.name.contains('\u{202e}'));
        assert!(!got.name.contains('\t'));
        assert!(got.error_text.len() <= MAX_ERROR_BYTES);
        assert!(!got.error_text.contains('\r'));
    }

    #[test]
    fn sftp_resume_key_is_16_bytes_persisted_and_reused_across_reopens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("resume.db");

        let k1 = {
            let s = Store::open(&path).unwrap();
            let key = s.sftp_resume_key().unwrap();
            assert_eq!(key.len(), 16);
            // Stable across repeated calls in the same session.
            assert_eq!(s.sftp_resume_key().unwrap(), key);
            // Stored in profile_meta as 32-char lowercase hex.
            let raw: String = s
                .with_conn(|c| {
                    Ok(c.query_row(
                        "SELECT value FROM profile_meta WHERE key = 'sftp_resume_key'",
                        [],
                        |r| r.get(0),
                    )?)
                })
                .unwrap();
            assert_eq!(raw.len(), 32);
            assert!(raw.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
            key
        };

        // Reopen database -> exact same key!
        let s2 = Store::open(&path).unwrap();
        let k2 = s2.sftp_resume_key().unwrap();
        assert_eq!(k1, k2);
    }
}
