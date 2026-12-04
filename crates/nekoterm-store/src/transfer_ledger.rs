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

/// Start of the reason a transfer shows while it waits for an answer about an existing file.
pub const WAITING_NOTE_PREFIX: &str = "Waiting for your answer";
/// What a retry note adds after the plain cause ("Connection lost. Trying again in 4 s.").
pub const RETRY_NOTE_MARK: &str = " Trying again in ";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransferStatus {
    Active,
    Paused,
    Interrupted,
    Completed,
    /// Finished without copying: the file that was there was kept (the user said skip, or nobody
    /// could be asked). Not a success.
    Skipped,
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
            TransferStatus::Skipped => "skipped",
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
            "skipped" => Some(TransferStatus::Skipped),
            "failed" => Some(TransferStatus::Failed),
            "cancelled" => Some(TransferStatus::Cancelled),
            _ => None,
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            TransferStatus::Completed
                | TransferStatus::Skipped
                | TransferStatus::Failed
                | TransferStatus::Cancelled
        )
    }

    pub fn label(self) -> &'static str {
        match self {
            TransferStatus::Active => "Active",
            TransferStatus::Paused => "Paused",
            TransferStatus::Interrupted => "Interrupted",
            TransferStatus::Completed => "Completed",
            TransferStatus::Skipped => "Skipped",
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
    /// Contiguous acknowledged byte offset verified safe for SFTP partial resume (never inflated
    /// by out-of-order pipelined progress, and always 0 for directory or terminal rows).
    pub checkpoint_acked: u64,
    /// True when the transfer represents a directory/tree rather than a single file.
    pub is_dir: bool,
    pub status: TransferStatus,
    pub error_text: String,
    pub partial_name: String,
    pub local_dev: Option<u64>,
    pub local_ino: Option<u64>,
    /// Monotonic sequence number used to reject out-of-order SQLite upserts.
    pub write_seq: u64,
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
    let mut partial_name =
        validate_path_field(&entry.partial_name, MAX_PARTIAL_NAME_BYTES, "partial_name")?;
    let host_label = sanitize_display_field(&entry.host_label, MAX_HOST_LABEL_BYTES);
    let mut name = sanitize_display_field(&entry.name, MAX_NAME_BYTES);
    if name.is_empty() {
        name = "transfer".to_string();
    }
    let error_text = sanitize_display_field(&entry.error_text, MAX_ERROR_BYTES);
    let clear_checkpoint = entry.is_dir
        || matches!(
            entry.status,
            TransferStatus::Completed | TransferStatus::Skipped | TransferStatus::Cancelled
        );
    let (checkpoint_acked, local_dev, local_ino) = if clear_checkpoint {
        partial_name.clear();
        (0, None, None)
    } else {
        (entry.checkpoint_acked, entry.local_dev, entry.local_ino)
    };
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
        checkpoint_acked,
        is_dir: entry.is_dir,
        status: entry.status,
        error_text,
        partial_name,
        local_dev,
        local_ino,
        write_seq: entry.write_seq,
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
                    total_bytes, done_bytes, checkpoint_acked, is_dir, status, error_text, \
                    partial_name, local_dev, local_ino, write_seq, created_at, updated_at";

fn parse_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Option<TransferLedgerEntry>> {
    let proto_s: String = r.get(1)?;
    let dir_s: String = r.get(2)?;
    let status_s: String = r.get(12)?;
    let (Some(protocol), Some(direction), Some(status)) = (
        TransferProtocol::from_db(&proto_s),
        TransferDirection::from_db(&dir_s),
        TransferStatus::from_db(&status_s),
    ) else {
        return Ok(None);
    };
    let total_bytes: Option<i64> = r.get(8)?;
    let done_bytes: i64 = r.get(9)?;
    let checkpoint_acked: i64 = r.get(10)?;
    let is_dir: i64 = r.get(11)?;
    let local_dev: Option<i64> = r.get(15)?;
    let local_ino: Option<i64> = r.get(16)?;
    let write_seq: i64 = r.get(17)?;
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
        checkpoint_acked: checkpoint_acked.max(0) as u64,
        is_dir: is_dir != 0,
        status,
        error_text: r.get(13)?,
        partial_name: r.get(14)?,
        local_dev: local_dev.map(|v| v as u64),
        local_ino: local_ino.map(|v| v as u64),
        write_seq: write_seq.max(0) as u64,
        created_at: r.get(18)?,
        updated_at: r.get(19)?,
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
             WHERE status IN ('completed', 'skipped', 'failed', 'cancelled')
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
    /// [`MAX_LEDGER_ENTRIES`]. Rejects out-of-order writes whose `write_seq` is older than the
    /// stored row (and never lets an equal-sequence `active`/`paused` write regress a terminal
    /// row). Emits [`StoreEvent::TransferLedgerChanged`] after commit when a row changed.
    pub fn upsert_transfer(&self, entry: &TransferLedgerEntry) -> Result<()> {
        let e = validate_entry(entry)?;
        let changed = self.with_tx(|tx| {
            let n = tx
                .prepare_cached(
                    "INSERT INTO transfer_ledger(
                        id, protocol, direction, host_key, host_label, name, local_path, remote_path,
                        total_bytes, done_bytes, checkpoint_acked, is_dir, status, error_text,
                        partial_name, local_dev, local_ino, write_seq, created_at, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)
                     ON CONFLICT(id) DO UPDATE SET
                        protocol         = excluded.protocol,
                        direction        = excluded.direction,
                        host_key         = excluded.host_key,
                        host_label       = excluded.host_label,
                        name             = excluded.name,
                        local_path       = excluded.local_path,
                        remote_path      = excluded.remote_path,
                        total_bytes      = excluded.total_bytes,
                        done_bytes       = excluded.done_bytes,
                        checkpoint_acked = excluded.checkpoint_acked,
                        is_dir           = excluded.is_dir,
                        status           = excluded.status,
                        error_text       = excluded.error_text,
                        partial_name     = excluded.partial_name,
                        local_dev        = excluded.local_dev,
                        local_ino        = excluded.local_ino,
                        write_seq        = excluded.write_seq,
                        updated_at       = excluded.updated_at
                     WHERE excluded.write_seq > transfer_ledger.write_seq
                        OR (
                            excluded.write_seq = transfer_ledger.write_seq
                            AND NOT (
                                transfer_ledger.status IN ('completed', 'skipped', 'failed', 'cancelled')
                                AND excluded.status IN ('active', 'paused')
                            )
                        )",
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
                    clamp_u64_to_i64(e.checkpoint_acked),
                    i64::from(e.is_dir),
                    e.status.as_str(),
                    e.error_text,
                    e.partial_name,
                    e.local_dev.map(|v| v as i64),
                    e.local_ino.map(|v| v as i64),
                    clamp_u64_to_i64(e.write_seq),
                    e.created_at,
                    e.updated_at,
                ])?;
            prune_excess_terminal_raw(tx)?;
            Ok(n > 0)
        })?;
        if changed {
            self.notify_event(&StoreEvent::TransferLedgerChanged);
        }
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
    /// The wording about what the app was about to do ("Waiting for your answer ...", "Trying again
    /// in N s") described a state that no longer exists after a restart, so it is dropped; the
    /// plain cause ("Connection lost.") stays.
    /// Intended to be called once at app startup when opening the real profile database.
    pub fn mark_interrupted_transfers(&self) -> Result<usize> {
        let now = now_ms();
        let changed = self.with_tx(|tx| {
            let n = tx
                .prepare_cached(
                    "UPDATE transfer_ledger
                     SET status = 'interrupted', updated_at = ?1,
                         error_text = CASE
                             WHEN error_text LIKE ?2 || '%' THEN ''
                             WHEN instr(error_text, ?3) > 0
                                 THEN substr(error_text, 1, instr(error_text, ?3) - 1)
                             ELSE error_text
                         END
                     WHERE status IN ('active', 'paused')",
                )?
                .execute(params![now, WAITING_NOTE_PREFIX, RETRY_NOTE_MARK])?;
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

    /// Delete cleanly finished transfer ledger rows (`completed`, `cancelled`), preserving
    /// `active`, `paused`, `interrupted`, and retryable `failed` rows.
    pub fn clear_finished_transfers(&self) -> Result<usize> {
        let deleted = self.with_tx(|tx| {
            let n = tx
                .prepare_cached(
                    "DELETE FROM transfer_ledger
                     WHERE status IN ('completed', 'skipped', 'cancelled')",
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
            checkpoint_acked: 262_144,
            is_dir: false,
            status,
            error_text: String::new(),
            partial_name: ".archive.tar.gz.0123456789abcdef.nekopart".into(),
            local_dev: Some(42),
            local_ino: Some(u64::MAX - 7),
            write_seq: 1,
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

        // Clear finished removes Completed and Cancelled while preserving Interrupted and Failed.
        let cleared = s.clear_finished_transfers().unwrap();
        assert_eq!(cleared, 2);
        let left = s.list_transfers(10).unwrap();
        assert_eq!(left.len(), 3);
        assert!(left
            .iter()
            .any(|r| r.id == "trzsz:4" && r.status == TransferStatus::Failed));
        assert_eq!(
            left.iter()
                .filter(|r| r.status == TransferStatus::Interrupted)
                .count(),
            2
        );

        // Remove single entry.
        s.remove_transfer("sftp:1").unwrap();
        assert_eq!(s.list_transfers(10).unwrap().len(), 2);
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

    #[test]
    fn out_of_order_upserts_never_regress_terminal_status_and_explicit_resume_advances() {
        let s = Store::open_in_memory().unwrap();

        for terminal in [
            TransferStatus::Completed,
            TransferStatus::Cancelled,
            TransferStatus::Failed,
        ] {
            let id = format!("sftp:race-{}", terminal.as_str());
            let mut active = sample_entry(&id, TransferStatus::Active, 100);
            active.write_seq = 1;
            s.upsert_transfer(&active).unwrap();

            // Terminal write arrives at seq 5 (clears partial_name for Completed/Cancelled).
            let mut term = active.clone();
            term.status = terminal;
            term.write_seq = 5;
            term.done_bytes = 1_048_576;
            term.partial_name = String::new();
            term.checkpoint_acked = 0;
            term.updated_at = 500;
            s.upsert_transfer(&term).unwrap();

            // Delayed earlier Active progress write at seq 4 arrives AFTER terminal write.
            let mut stale = active.clone();
            stale.status = TransferStatus::Active;
            stale.write_seq = 4;
            stale.done_bytes = 700_000;
            stale.partial_name = ".archive.tar.gz.0123456789abcdef.nekopart".into();
            stale.checkpoint_acked = 500_000;
            stale.updated_at = 400;
            s.upsert_transfer(&stale).unwrap();

            // Even an equal-seq Active write cannot regress a terminal row.
            let mut same_seq = stale.clone();
            same_seq.write_seq = 5;
            s.upsert_transfer(&same_seq).unwrap();

            let row = s
                .list_transfers(10)
                .unwrap()
                .into_iter()
                .find(|r| r.id == id)
                .unwrap();
            assert_eq!(row.status, terminal);
            assert_eq!(row.write_seq, 5);
            assert!(row.partial_name.is_empty());
            assert_eq!(row.checkpoint_acked, 0);

            // An explicit resume/retry bumps write_seq = 6 and cleanly transitions to Active.
            let mut resumed = active.clone();
            resumed.status = TransferStatus::Active;
            resumed.write_seq = 6;
            resumed.updated_at = 600;
            s.upsert_transfer(&resumed).unwrap();

            let row2 = s
                .list_transfers(10)
                .unwrap()
                .into_iter()
                .find(|r| r.id == id)
                .unwrap();
            assert_eq!(row2.status, TransferStatus::Active);
            assert_eq!(row2.write_seq, 6);
        }
    }

    #[test]
    fn is_dir_and_checkpoint_acked_round_trip_and_sanitize() {
        let s = Store::open_in_memory().unwrap();

        let mut file = sample_entry("sftp:file", TransferStatus::Active, 100);
        file.done_bytes = 900_000;
        file.checkpoint_acked = 262_144;
        file.is_dir = false;
        s.upsert_transfer(&file).unwrap();

        let mut dir = sample_entry("sftp:dir", TransferStatus::Active, 200);
        dir.is_dir = true;
        dir.partial_name = ".ignored.0123456789abcdef.nekopart".into();
        dir.checkpoint_acked = 123_456;
        dir.local_dev = Some(1);
        dir.local_ino = Some(2);
        s.upsert_transfer(&dir).unwrap();

        let rows = s.list_transfers(10).unwrap();
        let got_file = rows.iter().find(|r| r.id == "sftp:file").unwrap();
        assert!(!got_file.is_dir);
        assert_eq!(got_file.done_bytes, 900_000);
        assert_eq!(got_file.checkpoint_acked, 262_144);

        let got_dir = rows.iter().find(|r| r.id == "sftp:dir").unwrap();
        assert!(got_dir.is_dir);
        assert!(got_dir.partial_name.is_empty());
        assert_eq!(got_dir.checkpoint_acked, 0);
        assert_eq!(got_dir.local_dev, None);
        assert_eq!(got_dir.local_ino, None);
    }

    /// A skipped transfer is stored as its own terminal status, never read back as completed, and
    /// the finished-transfer clean-up removes it.
    #[test]
    fn skipped_is_its_own_terminal_status() {
        assert_eq!(
            TransferStatus::from_db("skipped"),
            Some(TransferStatus::Skipped)
        );
        assert_eq!(TransferStatus::Skipped.as_str(), "skipped");
        assert!(TransferStatus::Skipped.is_terminal());
        let s = Store::open_in_memory().unwrap();
        s.upsert_transfer(&sample_entry("sftp:skip", TransferStatus::Skipped, 5))
            .unwrap();
        let got = s
            .list_transfers(100)
            .unwrap()
            .into_iter()
            .find(|r| r.id == "sftp:skip")
            .unwrap();
        assert_eq!(got.status, TransferStatus::Skipped);
        // A late "active" write never brings a finished row back.
        let mut late = sample_entry("sftp:skip", TransferStatus::Active, 6);
        late.write_seq = 0;
        s.upsert_transfer(&late).unwrap();
        let again = s
            .list_transfers(100)
            .unwrap()
            .into_iter()
            .find(|r| r.id == "sftp:skip")
            .unwrap();
        assert_eq!(again.status, TransferStatus::Skipped);
        assert_eq!(s.clear_finished_transfers().unwrap(), 1);
    }

    /// After a restart a row that was waiting for an answer is just interrupted: the old reason
    /// is gone with the state it described.
    #[test]
    fn interrupting_clears_the_reason_of_the_old_state() {
        let s = Store::open_in_memory().unwrap();
        let mut e = sample_entry("sftp:wait", TransferStatus::Paused, 5);
        e.error_text = "Waiting for your answer about \"a.txt\" already existing".into();
        s.upsert_transfer(&e).unwrap();
        let mut retry = sample_entry("sftp:retry", TransferStatus::Active, 7);
        retry.error_text = format!("Connection lost.{RETRY_NOTE_MARK}4 s.");
        s.upsert_transfer(&retry).unwrap();
        let mut failed = sample_entry("sftp:failed", TransferStatus::Failed, 6);
        failed.error_text = "permission denied".into();
        s.upsert_transfer(&failed).unwrap();
        assert_eq!(s.mark_interrupted_transfers().unwrap(), 2);
        let rows = s.list_transfers(100).unwrap();
        let get = |id: &str| rows.iter().find(|r| r.id == id).unwrap().clone();
        assert_eq!(get("sftp:wait").status, TransferStatus::Interrupted);
        assert_eq!(get("sftp:wait").error_text, "");
        assert_eq!(get("sftp:retry").error_text, "Connection lost.");
        assert_eq!(get("sftp:failed").error_text, "permission denied");
    }
}
