//! Local-first encrypted file sync (`nekoterm-sync-v1`).
//!
//! Designed for folder-based sync (OneDrive, iCloud Drive, Dropbox, Syncthing, or a Git repo).
//! Reuses [`crate::exchange::ExportDoc`] and [`crate::crypto`] (Argon2id + XChaCha20-Poly1305)
//! with header metadata bound as AEAD associated data, three-way baseline-aware diff & conflict
//! detection, bounded atomic file I/O, and optimistic concurrency checks.
//!
//! Security invariants:
//! * Plaintext secrets NEVER touch disk, logs, errors, `Debug` output, or `sync-state.json`.
//! * Machine-local settings (`secret_backend`, `default_shell`, `session_log`, `ui.bg_image`,
//!   `ui.confirmed_bindings`, `ui.sync_path`, `ui.sync_auto_check`, etc.) never leave the machine.
//! * Imported/pulled quick commands stay unreviewed (`reviewed = false`) until reviewed locally.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::binding::SecretRead;
use crate::bookmarks::{
    get_group_raw, get_raw, groups_to_detach, insert_group_raw, insert_raw, list_bookmarks_on,
    list_groups_on, update_group_raw, update_raw_with_stored,
};
use crate::crypto::{self, KdfParams};
use crate::error::{Error, Result};
use crate::exchange::{
    copy_name, copy_profile_name, decrypt_secrets, encrypt_secrets, restore_external_secrets,
    scrub_bookmark, scrub_map, unbind_changed_destination, ExportDoc, ImportReport, Imported, Plan,
    FORMAT as EXPORT_FORMAT, FORMAT_VERSION as EXPORT_FORMAT_VERSION,
};
use crate::layouts::{self, LayoutNode, SavedLayout};
use crate::lease::LockToken;
use crate::model::{Bookmark, Group, JumpHost, Session};
use crate::pinned_paths::{self, PinnedPath};
use crate::profiles::{self, Profile};
use crate::quick_commands::{self, QuickCommand, QuickCommandInput};
use crate::secrets::{
    describe_destination, describe_session_destination, secret_keys_for_bookmark, BackendKind,
    BackendState, SecretKey, SecretStore, SecretString,
};
use crate::settings::{is_exchanged, AppSettings};
use crate::settings_registry::{self as registry, Scope};
use crate::store::{restrict_dir, Store};
use crate::sync_fs::{self, BoundedReadError};
use crate::theme::{builtin_theme, insert_theme, list_user_themes_on, Theme};
use crate::util::{new_id, now_ms, valid_id};

pub const SYNC_FORMAT: &str = "nekoterm-sync-v1";
pub const SYNC_FORMAT_VERSION: u32 = 1;
pub const MAX_SYNC_FILE_BYTES: u64 = 16 * 1024 * 1024;
pub const SYNC_STATE_FILE: &str = "sync-state.json";
/// Sidecar written when saving `sync-state.json` failed after a completed sync. It holds the
/// state that should have been saved (or a rebuild marker) and wins over `sync-state.json`
/// until a later save succeeds and removes it.
pub const SYNC_STATE_PENDING_FILE: &str = "sync-state.pending.json";

/// Reserved `SecretKey` owner/slot for optionally remembering the sync passphrase in `SecretStore`.
pub const SYNC_SECRET_OWNER: &str = "meta:sync";
pub const SYNC_PASSPHRASE_SLOT_PREFIX: &str = "passphrase.";

/// Per-profile key for optionally remembering the sync passphrase in `SecretStore`.
pub fn sync_passphrase_key(profile_id: &str) -> SecretKey {
    SecretKey::new(
        SYNC_SECRET_OWNER,
        format!("{SYNC_PASSPHRASE_SLOT_PREFIX}{profile_id}"),
    )
}

const SYNC_VERIFIER: &[u8] = b"nekoterm-sync-verifier-v1";
const SYNC_VERIFIER_AAD: &[u8] = b"nekoterm-sync-verifier";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Typed sync errors. Never contains passphrases, secrets, or quick-command text.
#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error("sync file path must not be empty")]
    EmptyPath,
    #[error("that path is the NekoTerm database itself; choose another file")]
    LiveDatabase,
    #[error("sync file does not exist yet")]
    RemoteNotFound,
    #[error("sync file exceeds the 16 MiB size limit")]
    FileTooLarge,
    #[error("{0}")]
    InvalidFile(String),
    /// The file is not a readable sync file: not JSON, cut short, or its encoded parts do not
    /// decode. The text is the parser's own and is for logs and tests, not for the user.
    #[error("the sync file is damaged or incomplete ({0})")]
    Damaged(String),
    #[error("wrong sync passphrase")]
    WrongPassphrase,
    #[error("sync file failed authentication (corrupted or tampered)")]
    Tampered,
    #[error(
        "the sync file changed on disk while you were reviewing changes; reload and review again"
    )]
    RemoteChangedDuringReview,
    #[error("local data changed while you were reviewing sync changes; reload and review again")]
    LocalChangedDuringReview,
    #[error("sync passphrase must not be empty")]
    EmptyPassphrase,
    /// The sync failed after it had written into the external secret store, and putting the
    /// previous values back failed too (the keychain stopped answering). The entries named by
    /// `keys` hold synced values that nothing vouches for; `bookmarks` are their titles.
    #[error("the sync failed ({cause}), and the saved password(s) of {} bookmark(s) could not be put back in the system keychain; they must be entered again: {}", .bookmarks.len(), .bookmarks.join(", "))]
    KeychainRestoreFailed {
        cause: String,
        keys: Vec<SecretKey>,
        bookmarks: Vec<String>,
    },
    #[error(transparent)]
    Store(#[from] Error),
}

// ---------------------------------------------------------------------------
// Encrypted envelope & header metadata
// ---------------------------------------------------------------------------

/// Versioned encrypted sync file (`nekoterm-sync-v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncEnvelope {
    pub format: String,
    pub format_version: u32,
    pub revision: u64,
    pub updated_at_ms: i64,
    pub device_id: String,
    pub kdf: KdfParams,
    pub salt: String,
    pub verifier_nonce: String,
    pub verifier_ct: String,
    pub nonce: String,
    pub payload_ct: String,
}

/// Non-secret metadata read from a sync file without decrypting its payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncHeader {
    pub format_version: u32,
    pub revision: u64,
    pub updated_at_ms: i64,
    pub device_id: String,
}

/// File stamp for optimistic concurrency detection before atomic write-and-rename.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteStamp {
    pub len: u64,
    pub modified_ms: Option<i128>,
    pub sha256: [u8; 32],
}

fn envelope_aad(
    format: &str,
    format_version: u32,
    revision: u64,
    updated_at_ms: i64,
    device_id: &str,
    kdf: KdfParams,
    salt_b64: &str,
) -> Vec<u8> {
    let mut aad = Vec::with_capacity(96 + format.len() + device_id.len() + salt_b64.len());
    aad.extend_from_slice(b"nekoterm-sync-envelope-v1");
    for part in [format.as_bytes(), device_id.as_bytes(), salt_b64.as_bytes()] {
        aad.extend_from_slice(&(part.len() as u32).to_le_bytes());
        aad.extend_from_slice(part);
    }
    aad.extend_from_slice(&format_version.to_le_bytes());
    aad.extend_from_slice(&revision.to_le_bytes());
    aad.extend_from_slice(&updated_at_ms.to_le_bytes());
    aad.extend_from_slice(&kdf.m_kib.to_le_bytes());
    aad.extend_from_slice(&kdf.t.to_le_bytes());
    aad.extend_from_slice(&kdf.p.to_le_bytes());
    aad
}

fn seal_envelope(
    doc: &ExportDoc,
    revision: u64,
    updated_at_ms: i64,
    device_id: &str,
    passphrase: &str,
    kdf: KdfParams,
) -> std::result::Result<SyncEnvelope, SyncError> {
    if passphrase.is_empty() {
        return Err(SyncError::EmptyPassphrase);
    }
    let salt = crypto::new_salt()?;
    let salt_b64 = B64.encode(salt);
    let key = crypto::derive_key(passphrase, &salt, kdf)?;
    let (vn, vc) = crypto::seal(&key, SYNC_VERIFIER_AAD, SYNC_VERIFIER)?;
    let payload_json = Zeroizing::new(serde_json::to_vec(doc).map_err(Error::from)?);
    let aad = envelope_aad(
        SYNC_FORMAT,
        SYNC_FORMAT_VERSION,
        revision,
        updated_at_ms,
        device_id,
        kdf,
        &salt_b64,
    );
    let (nonce, payload_ct) = crypto::seal(&key, &aad, &payload_json)?;
    Ok(SyncEnvelope {
        format: SYNC_FORMAT.into(),
        format_version: SYNC_FORMAT_VERSION,
        revision,
        updated_at_ms,
        device_id: device_id.into(),
        kdf,
        salt: salt_b64,
        verifier_nonce: B64.encode(vn),
        verifier_ct: B64.encode(vc),
        nonce: B64.encode(nonce),
        payload_ct: B64.encode(payload_ct),
    })
}

/// A JSON read that failed: text that is not JSON or stops short is a damaged (or half-copied) file;
/// valid JSON of the wrong shape is another file altogether (a bookmarks export picked as the sync
/// file), which is not "damaged".
fn json_error(e: serde_json::Error, other_kind: &str) -> SyncError {
    if e.is_syntax() || e.is_eof() {
        SyncError::Damaged(format!("not valid JSON: {e}"))
    } else {
        SyncError::InvalidFile(other_kind.to_string())
    }
}

fn parse_envelope(bytes: &[u8]) -> std::result::Result<SyncEnvelope, SyncError> {
    let env: SyncEnvelope = serde_json::from_slice(bytes).map_err(|e| {
        json_error(
            e,
            "this is not a NekoTerm sync file (it is another kind of JSON file)",
        )
    })?;
    if env.format != SYNC_FORMAT {
        return Err(SyncError::InvalidFile(format!(
            "unsupported sync format {:?}",
            env.format
        )));
    }
    if env.format_version == 0 || env.format_version > SYNC_FORMAT_VERSION {
        return Err(SyncError::InvalidFile(format!(
            "sync format version {} is newer than this build supports ({SYNC_FORMAT_VERSION})",
            env.format_version
        )));
    }
    env.kdf.validate()?;
    Ok(env)
}

fn open_envelope(
    env: &SyncEnvelope,
    passphrase: &str,
) -> std::result::Result<ExportDoc, SyncError> {
    if passphrase.is_empty() {
        return Err(SyncError::EmptyPassphrase);
    }
    let dec = |s: &str| {
        B64.decode(s)
            .map_err(|_| SyncError::Damaged("sync file has invalid base64 encoding".into()))
    };
    let salt = dec(&env.salt)?;
    let key = crypto::derive_key(passphrase, &salt, env.kdf)?;
    let vn = dec(&env.verifier_nonce)?;
    let vc = dec(&env.verifier_ct)?;
    match crypto::open(&key, SYNC_VERIFIER_AAD, &vn, &vc) {
        Ok(p) if p.as_slice() == SYNC_VERIFIER => {}
        _ => return Err(SyncError::WrongPassphrase),
    }
    let nonce = dec(&env.nonce)?;
    let ct = dec(&env.payload_ct)?;
    let aad = envelope_aad(
        &env.format,
        env.format_version,
        env.revision,
        env.updated_at_ms,
        &env.device_id,
        env.kdf,
        &env.salt,
    );
    let plain = crypto::open(&key, &aad, &nonce, &ct).map_err(|_| SyncError::Tampered)?;
    let doc: ExportDoc = serde_json::from_slice(&plain)
        .map_err(|e| json_error(e, "the sync payload is not what a NekoTerm sync holds"))?;
    if doc.format != EXPORT_FORMAT {
        return Err(SyncError::InvalidFile(format!(
            "sync payload format {:?} is not {EXPORT_FORMAT:?}",
            doc.format
        )));
    }
    if doc.version > EXPORT_FORMAT_VERSION {
        return Err(SyncError::InvalidFile(format!(
            "sync payload version {} is newer than this build understands ({EXPORT_FORMAT_VERSION})",
            doc.version
        )));
    }
    Ok(doc)
}

// ---------------------------------------------------------------------------
// Safe bounded file I/O
// ---------------------------------------------------------------------------

/// Read `path` up to [`MAX_SYNC_FILE_BYTES`], rejecting symlinks, directories, and special files.
pub fn read_sync_file_bounded(
    path: &Path,
) -> std::result::Result<(Vec<u8>, RemoteStamp), SyncError> {
    let (buf, meta) =
        sync_fs::read_regular_bounded(path, MAX_SYNC_FILE_BYTES).map_err(|e| match e {
            BoundedReadError::NotFound => SyncError::RemoteNotFound,
            BoundedReadError::NotRegular(msg) => SyncError::InvalidFile(msg),
            BoundedReadError::TooLarge => SyncError::FileTooLarge,
            BoundedReadError::Io(io) => SyncError::Store(Error::io(path, io)),
        })?;
    let sha256: [u8; 32] = Sha256::digest(&buf).into();
    Ok((
        buf,
        RemoteStamp {
            len: meta.len,
            modified_ms: meta.modified_ms,
            sha256,
        },
    ))
}

/// Read only the non-secret header and file stamp of a sync file (no decryption, no passphrase).
pub fn inspect_sync_header(
    path: &Path,
) -> std::result::Result<(SyncHeader, RemoteStamp), SyncError> {
    let (bytes, stamp) = read_sync_file_bounded(path)?;
    let env = parse_envelope(&bytes)?;
    Ok((
        SyncHeader {
            format_version: env.format_version,
            revision: env.revision,
            updated_at_ms: env.updated_at_ms,
            device_id: env.device_id,
        },
        stamp,
    ))
}

/// True when `path` points to the live SQLite database or one of its WAL/SHM/journal side files.
pub fn is_live_database(path: &Path, db: &Path) -> bool {
    let target = sync_fs::resolved_path(path);
    let db_resolved = sync_fs::resolved_path(db);
    let mut candidates = vec![db_resolved.clone()];
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut name = db_resolved.as_os_str().to_os_string();
        name.push(suffix);
        candidates.push(PathBuf::from(name));
    }
    candidates
        .iter()
        .any(|c| sync_fs::path_matches(c, &target) || sync_fs::same_file(c, &target))
}

fn check_remote_stamp(
    path: &Path,
    expected: Option<&RemoteStamp>,
) -> std::result::Result<(), SyncError> {
    match expected {
        None => match sync_fs::open_regular_nofollow(path) {
            Err(BoundedReadError::NotFound) => Ok(()),
            Ok(_) | Err(BoundedReadError::NotRegular(_)) | Err(BoundedReadError::TooLarge) => {
                Err(SyncError::RemoteChangedDuringReview)
            }
            Err(BoundedReadError::Io(e)) => Err(SyncError::Store(Error::io(path, e))),
        },
        Some(exp) => match read_sync_file_bounded(path) {
            Ok((_, now)) if &now == exp => Ok(()),
            Ok(_) | Err(SyncError::RemoteNotFound) => Err(SyncError::RemoteChangedDuringReview),
            Err(e) => Err(e),
        },
    }
}

// ---------------------------------------------------------------------------
// Machine-local sync baseline (`sync-state.json`)
// ---------------------------------------------------------------------------

/// Per-entity content hashes from the last completed sync (NO secrets, NO plaintext content).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncBaseline {
    #[serde(default)]
    pub groups: BTreeMap<String, String>,
    #[serde(default)]
    pub bookmarks: BTreeMap<String, String>,
    #[serde(default)]
    pub profiles: BTreeMap<String, String>,
    #[serde(default)]
    pub themes: BTreeMap<String, String>,
    #[serde(default)]
    pub quick_commands: BTreeMap<String, String>,
    #[serde(default)]
    pub layouts: BTreeMap<String, String>,
    #[serde(default)]
    pub pinned_paths: BTreeMap<String, String>,
    #[serde(default)]
    pub settings: BTreeMap<String, String>,
}

/// What each password was at the last sync that included passwords: a keyed hash per slot, never
/// the password. The key is not in the state file: it is derived from the binding key that lives
/// in the secret store (vault or keychain), so this file alone is no guessing oracle for short
/// passwords. If that key is lost or replaced, every recorded hash stops matching and a password
/// that differs from the shared file's is asked about, never overwritten. Without an entry for a
/// slot the same holds. A state file from before this change may carry a `key` field; it is
/// ignored at load and gone at the next save.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasswordBaseline {
    /// `owner NUL slot` to the hex keyed hash of the password both sides held.
    #[serde(default)]
    hashes: BTreeMap<String, String>,
}

impl std::fmt::Debug for PasswordBaseline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PasswordBaseline")
            .field("slots", &self.hashes.len())
            .finish_non_exhaustive()
    }
}

fn pw_slot_id(k: &SecretKey) -> String {
    format!("{}\0{}", k.owner, k.slot)
}

fn mac_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// The key the password hashes are made with, held in memory only (`Clone` because a plan is
/// cloneable; each copy is wiped on drop).
#[derive(Clone)]
struct PwKey(zeroize::Zeroizing<[u8; crypto::KEY_LEN]>);

impl std::fmt::Debug for PwKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PwKey(..)")
    }
}

impl PwKey {
    /// A domain-separated subkey of the store's binding key (made if there is none yet).
    fn derive(store: &Store, secrets: &dyn SecretStore) -> Result<Self> {
        let bk = crate::binding::binding_key(store, secrets, true)?
            .ok_or_else(|| Error::Crypto("no binding key".into()))?;
        let sub = zeroize::Zeroizing::new(crypto::binding_mac(
            &bk,
            "sync",
            "password-baseline",
            "subkey-v1",
            "",
        )?);
        let mut out = zeroize::Zeroizing::new([0u8; crypto::KEY_LEN]);
        if sub.len() != crypto::KEY_LEN {
            return Err(Error::Crypto("bad subkey".into()));
        }
        out.copy_from_slice(&sub);
        Ok(Self(out))
    }
}

impl PasswordBaseline {
    fn get(&self, k: &SecretKey) -> Option<&str> {
        self.hashes.get(&pw_slot_id(k)).map(String::as_str)
    }
}

fn password_mac(key: &PwKey, k: &SecretKey, v: &SecretString) -> Result<String> {
    Ok(mac_hex(&crypto::binding_mac(
        &key.0,
        &k.owner,
        &k.slot,
        "sync-password-baseline-v1",
        v.expose(),
    )?))
}

/// What to do with a slot that both sides hold with different values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotDecision {
    Same,
    /// Only this computer changed it since the last sync with passwords.
    Push,
    /// Only the shared file changed it.
    Pull,
    /// Both changed it, or there is no record of the last synced value: ask.
    Conflict,
}

fn decide_slot(base: Option<&str>, local: &str, remote: &str) -> SlotDecision {
    if local == remote {
        return SlotDecision::Same;
    }
    match base {
        Some(b) if b == remote => SlotDecision::Push,
        Some(b) if b == local => SlotDecision::Pull,
        _ => SlotDecision::Conflict,
    }
}

/// Non-secret machine-local sync state persisted in `<data_dir>/sync-state.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncState {
    pub format_version: u32,
    pub device_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_path: Option<String>,
    pub last_synced_revision: u64,
    pub last_synced_hash: String,
    pub last_synced_at_ms: i64,
    #[serde(default)]
    pub baseline: SyncBaseline,
    /// Set when a finished sync could not compute or save its baseline. `baseline` is then
    /// empty and the next prepare rebuilds it from the remote file, if that file still has
    /// `last_synced_hash`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub baseline_rebuild: bool,
    /// Rises with every save of this state (state file and pending sidecar share the counter),
    /// so the newer of the two can always be told apart.
    #[serde(default)]
    pub seq: u64,
    /// Keyed hashes of the passwords at the last sync that included them. Only such a sync
    /// changes it. Files from before this field load with it empty.
    #[serde(default)]
    pub password_baseline: PasswordBaseline,
}

impl SyncState {
    fn new_fresh() -> Self {
        Self {
            format_version: SYNC_FORMAT_VERSION,
            device_id: new_id(),
            sync_path: None,
            last_synced_revision: 0,
            last_synced_hash: String::new(),
            last_synced_at_ms: 0,
            baseline: SyncBaseline::default(),
            baseline_rebuild: false,
            seq: 0,
            password_baseline: PasswordBaseline::default(),
        }
    }
}

/// Lightweight status summary for Settings UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncStatus {
    pub device_id: String,
    pub sync_path: Option<String>,
    pub last_synced_revision: u64,
    pub last_synced_at_ms: i64,
}

fn state_file_path(state_dir: &Path) -> PathBuf {
    state_dir.join(SYNC_STATE_FILE)
}

fn pending_state_path(state_dir: &Path) -> PathBuf {
    state_dir.join(SYNC_STATE_PENDING_FILE)
}

fn read_state_file(p: &Path) -> Result<Option<SyncState>> {
    let (bytes, _) = match sync_fs::read_regular_bounded(p, MAX_SYNC_FILE_BYTES) {
        Ok(x) => x,
        Err(BoundedReadError::NotFound) => return Ok(None),
        Err(BoundedReadError::NotRegular(_)) => {
            return Err(Error::Invalid(
                "sync-state.json must be a regular file".into(),
            ));
        }
        Err(BoundedReadError::TooLarge) => {
            return Err(Error::Invalid("sync-state.json exceeds size cap".into()));
        }
        Err(BoundedReadError::Io(e)) => return Err(Error::io(p, e)),
    };
    Ok(Some(serde_json::from_slice(&bytes)?))
}

/// Load the machine-local sync state. `sync-state.json` and the pending sidecar (left by a failed
/// state save after a completed sync) each carry a sequence number that rises with every save;
/// the higher one wins, so a stale sidecar that could not be removed never overrides a newer
/// state file. An unreadable sidecar is ignored.
pub fn load_sync_state(state_dir: &Path) -> Result<Option<SyncState>> {
    let st = load_sync_state_raw(state_dir)?;
    let Some(mut st) = st else {
        return Ok(None);
    };
    // A file from before the hash key moved to the secret store holds that key next to the
    // hashes: rewrite it without both right away (best effort; a failed save leaves the file
    // and does not fail the load). The old hashes could never match again.
    if has_legacy_key(&state_file_path(state_dir)) || has_legacy_key(&pending_state_path(state_dir))
    {
        st.password_baseline.hashes.clear();
        let _ = save_sync_state(state_dir, &st);
    }
    Ok(Some(st))
}

fn has_legacy_key(p: &Path) -> bool {
    sync_fs::read_regular_bounded(p, MAX_SYNC_FILE_BYTES)
        .ok()
        .and_then(|(b, _)| serde_json::from_slice::<Value>(&b).ok())
        .is_some_and(|v| {
            v.get("password_baseline")
                .and_then(|p| p.get("key"))
                .is_some()
        })
}

fn load_sync_state_raw(state_dir: &Path) -> Result<Option<SyncState>> {
    let pending = read_state_file(&pending_state_path(state_dir))
        .ok()
        .flatten();
    let main = read_state_file(&state_file_path(state_dir));
    match (main, pending) {
        (Ok(Some(m)), Some(p)) => Ok(Some(if p.seq > m.seq { p } else { m })),
        (Ok(m), None) => Ok(m),
        (Ok(None), Some(p)) => Ok(Some(p)),
        (Err(_), Some(p)) => Ok(Some(p)),
        (Err(e), None) => Err(e),
    }
}

pub fn load_sync_status(state_dir: &Path) -> Option<SyncStatus> {
    let st = load_sync_state(state_dir).ok().flatten()?;
    Some(SyncStatus {
        device_id: st.device_id,
        sync_path: st.sync_path,
        last_synced_revision: st.last_synced_revision,
        last_synced_at_ms: st.last_synced_at_ms,
    })
}

/// One more than the highest sequence number on disk (unreadable files count as zero).
fn next_state_seq(state_dir: &Path) -> u64 {
    [state_file_path(state_dir), pending_state_path(state_dir)]
        .iter()
        .filter_map(|p| read_state_file(p).ok().flatten())
        .map(|s| s.seq)
        .max()
        .map_or(1, |m| m.saturating_add(1))
}

fn save_sync_state(state_dir: &Path, state: &SyncState) -> Result<()> {
    std::fs::create_dir_all(state_dir).map_err(|e| Error::io(state_dir, e))?;
    restrict_dir(state_dir);
    let p = state_file_path(state_dir);
    let mut st = state.clone();
    st.seq = next_state_seq(state_dir);
    let bytes = serde_json::to_vec_pretty(&st)?;
    sync_fs::write_atomic_private(&p, &bytes)?;
    // The saved state supersedes any pending sidecar. Removal is best effort: a sidecar that
    // survives has a lower sequence number and cannot win at load.
    let _ = std::fs::remove_file(pending_state_path(state_dir));
    Ok(())
}

/// What became of the state of a finished sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StateSave {
    Saved,
    /// `sync-state.json` could not be written; the pending sidecar holds the state.
    Marker,
    /// Neither file could be written.
    Failed,
}

/// Persist the state of a finished sync without failing it: on a failed save, leave the pending
/// sidecar so the next prepare still sees this state.
fn save_sync_state_or_mark(state_dir: &Path, state: &SyncState) -> (StateSave, Option<String>) {
    let Err(first) = save_sync_state(state_dir, state) else {
        return (StateSave::Saved, None);
    };
    let cause = short_cause(&first);
    let mut st = state.clone();
    st.seq = next_state_seq(state_dir);
    let wrote = serde_json::to_vec_pretty(&st)
        .map_err(Error::from)
        .and_then(|b| sync_fs::write_atomic_private(&pending_state_path(state_dir), &b));
    match wrote {
        Ok(()) => (StateSave::Marker, Some(cause)),
        Err(_) => (StateSave::Failed, Some(cause)),
    }
}

/// Error text for a warning or a user-facing error: no file paths (i/o errors keep only the OS
/// message), no control or bidi characters, one line, capped.
fn short_cause(e: &Error) -> String {
    match e {
        Error::Io { source, .. } => clean_cause(&source.to_string()),
        other => clean_cause(&other.to_string()),
    }
}

fn clean_cause(s: &str) -> String {
    let spaced: String = s
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| !crate::util::is_unsafe_id_char(*c))
        .collect();
    let one_line = spaced.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() > 160 {
        let mut t: String = one_line.chars().take(159).collect();
        t.push('…');
        t
    } else {
        one_line
    }
}

/// The warning for the end of a sync, true for the path the baseline actually took.
fn baseline_warning(
    compute_err: Option<&str>,
    save: StateSave,
    save_cause: Option<&str>,
) -> Option<String> {
    let stale_tail =
        "the next sync may show changes that are already in sync; review them before applying";
    match (compute_err, save) {
        (None, StateSave::Saved) => None,
        (None, StateSave::Marker) => Some(format!(
            "The sync finished, but its baseline could not be saved ({}); a marker was left and the next sync will use it",
            save_cause.unwrap_or("unknown error")
        )),
        (None, StateSave::Failed) => Some(format!(
            "The sync finished, but its baseline could not be saved ({}); {stale_tail}",
            save_cause.unwrap_or("unknown error")
        )),
        (Some(c), StateSave::Saved | StateSave::Marker) => Some(format!(
            "The sync finished, but this computer's baseline could not be computed ({c}); it will be rebuilt from the shared file on the next sync"
        )),
        (Some(c), StateSave::Failed) => Some(format!(
            "The sync finished, but its baseline could neither be computed ({c}) nor saved; {stale_tail}"
        )),
    }
}

/// Clear baseline & last-synced metadata while keeping the machine's random `device_id`.
pub fn clear_sync_state(state_dir: &Path) -> Result<()> {
    let prev = load_sync_state(state_dir).ok().flatten();
    let fresh = SyncState {
        device_id: prev.map_or_else(new_id, |s| s.device_id),
        ..SyncState::new_fresh()
    };
    save_sync_state(state_dir, &fresh)
}

/// Information returned when the remote sync file has a newer revision than our last sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteUpdateNotice {
    pub revision: u64,
    pub updated_at_ms: i64,
    pub sha256: [u8; 32],
}

fn same_sync_path(saved: Option<&str>, current: &Path) -> bool {
    let Some(saved) = saved else {
        return false;
    };
    let norm = sync_fs::resolved_path(current);
    sync_fs::path_matches(Path::new(saved), &norm)
}

/// Non-intrusive header check used by `ui.sync_auto_check`: inspects only the envelope header.
/// Returns `Some(notice)` when the remote revision is newer than `last_synced_revision` for this path.
pub fn check_remote_update(
    sync_path: &Path,
    state_dir: &Path,
) -> std::result::Result<Option<RemoteUpdateNotice>, SyncError> {
    if sync_path.as_os_str().is_empty() {
        return Ok(None);
    }
    let (header, stamp) = match inspect_sync_header(sync_path) {
        Ok(x) => x,
        Err(SyncError::RemoteNotFound) => return Ok(None),
        Err(e) => return Err(e),
    };
    let state = load_sync_state(state_dir)?.unwrap_or_else(SyncState::new_fresh);
    let known_rev = if same_sync_path(state.sync_path.as_deref(), sync_path) {
        state.last_synced_revision
    } else {
        0
    };
    if header.revision > known_rev {
        Ok(Some(RemoteUpdateNotice {
            revision: header.revision,
            updated_at_ms: header.updated_at_ms,
            sha256: stamp.sha256,
        }))
    } else {
        Ok(None)
    }
}

// ---------------------------------------------------------------------------
// Canonical content hashing for 3-way diff
// ---------------------------------------------------------------------------

fn hash_canonical<T: Serialize>(tag: &[u8], value: &T) -> String {
    let mut h = Sha256::new();
    h.update(tag);
    h.update(b"\0");
    if let Ok(bytes) = serde_json::to_vec(value) {
        h.update(&bytes);
    }
    hex_digest(h.finalize().into())
}

fn hex_digest(bytes: [u8; 32]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(64);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn hash_group(g: &Group) -> String {
    #[derive(Serialize)]
    struct Canon<'a> {
        id: &'a str,
        parent_id: &'a Option<String>,
        name: &'a str,
        color: &'a Option<String>,
        sort_order: i64,
        extra: &'a Map<String, Value>,
    }
    hash_canonical(
        b"group-v1",
        &Canon {
            id: &g.id,
            parent_id: &g.parent_id,
            name: &g.name,
            color: &g.color,
            sort_order: g.sort_order,
            extra: &g.extra,
        },
    )
}

fn normalize_bookmark_for_sync(b: &Bookmark) -> Bookmark {
    let mut out = b.clone();
    if let Some(l) = out.log.as_mut() {
        if l.log_input == Some(true) {
            l.log_input = None;
        }
        if l.is_empty() && l.extra.is_empty() {
            out.log = None;
        }
    }
    out
}

fn hash_bookmark(b: &Bookmark) -> String {
    let norm = normalize_bookmark_for_sync(b);
    #[derive(Serialize)]
    struct Canon<'a> {
        id: &'a str,
        title: &'a str,
        group_id: &'a Option<String>,
        color: &'a Option<String>,
        tags: &'a [String],
        sort_order: i64,
        description: &'a str,
        profile_id: &'a Option<String>,
        overrides: &'a Map<String, Value>,
        log: &'a Option<crate::model::LogOverrides>,
        // Skipped when empty, so bookmarks without references keep the hash they had.
        #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        external_refs: &'a std::collections::BTreeMap<String, String>,
        session: &'a crate::model::Session,
        extra: &'a Map<String, Value>,
    }
    hash_canonical(
        b"bookmark-v1",
        &Canon {
            id: &norm.id,
            title: &norm.title,
            group_id: &norm.group_id,
            color: &norm.color,
            tags: &norm.tags,
            sort_order: norm.sort_order,
            description: &norm.description,
            profile_id: &norm.profile_id,
            overrides: &norm.overrides,
            log: &norm.log,
            external_refs: &norm.external_refs,
            session: &norm.session,
            extra: &norm.extra,
        },
    )
}

fn hash_profile(p: &Profile) -> String {
    let mut values = p.values.clone();
    profiles::strip_local_paths(&mut values);
    #[derive(Serialize)]
    struct Canon<'a> {
        id: &'a str,
        name: &'a str,
        values: &'a Map<String, Value>,
    }
    hash_canonical(
        b"profile-v1",
        &Canon {
            id: &p.id,
            name: &p.name,
            values: &values,
        },
    )
}

fn hash_theme(t: &Theme) -> String {
    hash_canonical(b"theme-v1", t)
}

fn hash_quick_command(q: &QuickCommand) -> String {
    #[derive(Serialize)]
    struct Canon<'a> {
        id: &'a str,
        name: &'a str,
        text: &'a str,
        enter: bool,
        description: &'a str,
        folder: &'a str,
        bookmark_id: Option<&'a str>,
    }
    hash_canonical(
        b"quick-command-v1",
        &Canon {
            id: &q.id,
            name: &q.name,
            text: &q.text,
            enter: q.enter,
            description: &q.description,
            folder: &q.folder,
            bookmark_id: q.bookmark_id.as_deref(),
        },
    )
}

fn hash_layout(l: &SavedLayout) -> String {
    let mut tree = l.tree.clone();
    tree.normalize();
    #[derive(Serialize)]
    struct Canon<'a> {
        id: &'a str,
        name: &'a str,
        tree: &'a LayoutNode,
    }
    hash_canonical(
        b"layout-v1",
        &Canon {
            id: &l.id,
            name: &l.name,
            tree: &tree,
        },
    )
}

fn hash_pinned_path(p: &PinnedPath) -> String {
    let norm_path = pinned_paths::normalize_path(&p.path).unwrap_or_else(|_| p.path.clone());
    #[derive(Serialize)]
    struct Canon<'a> {
        id: &'a str,
        host_key: &'a str,
        path: &'a str,
        label: &'a str,
        position: i64,
    }
    hash_canonical(
        b"pinned-path-v1",
        &Canon {
            id: &p.id,
            host_key: &p.host_key,
            path: &norm_path,
            label: &p.label,
            position: p.position,
        },
    )
}

fn same_setting_json(a: &Value, b: &Value) -> bool {
    match (a.as_f64(), b.as_f64()) {
        (Some(x), Some(y)) => x == y,
        _ => a == b,
    }
}

/// Normalize exchanged settings so default values are omitted and numeric types match `AppSettings`.
fn normalized_exchanged_settings(raw: &Map<String, Value>) -> Map<String, Value> {
    let mut filtered = Map::new();
    for (k, v) in raw {
        if is_exchanged(k) {
            filtered.insert(k.clone(), v.clone());
        }
    }
    let typed = AppSettings::from_map(filtered.clone());
    let typed_map = serde_json::to_value(&typed)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();

    let mut out = Map::new();
    for (k, v) in filtered {
        let Some(info) = registry::find(&k) else {
            continue;
        };
        let norm_val = if registry::is_extra_key(&k) {
            v
        } else {
            typed_map.get(&k).cloned().unwrap_or(v)
        };
        if !same_setting_json(&norm_val, &info.default.effective_json()) {
            out.insert(k, norm_val);
        }
    }
    out
}

fn hash_setting(key: &str, value: &Value) -> String {
    hash_canonical(b"setting-v1", &(key, value))
}

fn compute_baseline(doc: &ExportDoc) -> SyncBaseline {
    let mut b = SyncBaseline::default();
    for g in &doc.groups {
        b.groups.insert(g.id.clone(), hash_group(g));
    }
    for bm in &doc.bookmarks {
        b.bookmarks.insert(bm.id.clone(), hash_bookmark(bm));
    }
    for p in &doc.profiles {
        b.profiles.insert(p.id.clone(), hash_profile(p));
    }
    for t in &doc.themes {
        if !t.is_builtin() && builtin_theme(&t.id).is_none() {
            b.themes.insert(t.id.clone(), hash_theme(t));
        }
    }
    for q in &doc.quick_commands {
        b.quick_commands.insert(q.id.clone(), hash_quick_command(q));
    }
    for l in &doc.layouts {
        b.layouts.insert(l.id.clone(), hash_layout(l));
    }
    for p in &doc.pinned_paths {
        b.pinned_paths.insert(p.id.clone(), hash_pinned_path(p));
    }
    for (k, v) in normalized_exchanged_settings(&doc.settings) {
        b.settings.insert(k.clone(), hash_setting(&k, &v));
    }
    b
}

// ---------------------------------------------------------------------------
// Diff & Conflict Plan
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum SyncEntityKind {
    Group,
    Bookmark,
    Profile,
    Theme,
    QuickCommand,
    Layout,
    PinnedPath,
    Setting,
}

impl SyncEntityKind {
    pub fn label(self) -> &'static str {
        match self {
            SyncEntityKind::Group => "group",
            SyncEntityKind::Bookmark => "bookmark",
            SyncEntityKind::Profile => "profile",
            SyncEntityKind::Theme => "theme",
            SyncEntityKind::QuickCommand => "quick command",
            SyncEntityKind::Layout => "layout",
            SyncEntityKind::PinnedPath => "pinned folder",
            SyncEntityKind::Setting => "setting",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConflictChoice {
    KeepLocal,
    KeepRemote,
    KeepBoth,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncAction {
    PushToRemote {
        kind: SyncEntityKind,
        id: String,
        label: String,
    },
    PullToLocal {
        kind: SyncEntityKind,
        id: String,
        label: String,
    },
    DeleteLocal {
        kind: SyncEntityKind,
        id: String,
        label: String,
    },
    DeleteRemote {
        kind: SyncEntityKind,
        id: String,
        label: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncConflict {
    pub kind: SyncEntityKind,
    pub id: String,
    pub label: String,
    pub local_summary: String,
    pub remote_summary: String,
    pub local_exists: bool,
    pub remote_exists: bool,
    pub resolution: ConflictChoice,
    /// The question is only about the saved password(s) of a bookmark whose other changes merge
    /// by the actions: the answer decides the password(s) and nothing else, and there is no
    /// "keep both".
    pub secret_only: bool,
}

impl SyncConflict {
    /// Cloning avoids data loss for bookmarks, profiles, quick commands, themes, and layouts when
    /// both sides exist; settings and groups use `KeepLocal` / `KeepRemote`.
    pub fn supports_keep_both(&self) -> bool {
        !self.secret_only
            && self.local_exists
            && self.remote_exists
            && matches!(
                self.kind,
                SyncEntityKind::Bookmark
                    | SyncEntityKind::Profile
                    | SyncEntityKind::QuickCommand
                    | SyncEntityKind::Theme
                    | SyncEntityKind::Layout
                    | SyncEntityKind::PinnedPath
            )
    }
}

pub struct SyncOptions<'a> {
    pub sync_path: &'a Path,
    pub state_dir: &'a Path,
    pub passphrase: &'a str,
    pub include_secrets: bool,
    pub secret_store: Option<&'a dyn SecretStore>,
    pub kdf: KdfParams,
}

#[derive(Debug, Clone)]
pub struct SyncPlan {
    pub sync_path: PathBuf,
    pub state_dir: PathBuf,
    pub device_id: String,
    pub include_secrets: bool,
    pub remote_had_secrets: bool,
    pub remote_header: Option<SyncHeader>,
    pub expected_remote: Option<RemoteStamp>,
    pub baseline_revision: u64,
    pub next_revision: u64,
    pub actions: Vec<SyncAction>,
    pub conflicts: Vec<SyncConflict>,
    pub risk_warnings: Vec<String>,
    local_doc: ExportDoc,
    /// The default profile id here when the plan was made (not synced; the preview and the
    /// outcome say when a deleted profile was it).
    local_default_profile: Option<String>,
    remote_doc: Option<ExportDoc>,
    local_hashes: SyncBaseline,
    secrets_to_push: BTreeSet<SecretKey>,
    secrets_to_pull: BTreeSet<SecretKey>,
    /// Slots the file holds that were deleted on this computer since the last sync with
    /// passwords: not pulled back, and not imported as "missing here" either.
    secrets_kept_deleted: BTreeSet<SecretKey>,
    /// Per bookmark, the slots a `secret_only` conflict asks about.
    secret_conflict_keys: BTreeMap<String, Vec<SecretKey>>,
    local_secret_digest: Option<[u8; 32]>,
    secret_cmp_nonce: [u8; 32],
    /// The password baseline this plan was made against (empty for another file).
    pw_baseline: PasswordBaseline,
    /// The key for the hashes of a plan that includes passwords (never saved).
    pw_key: Option<PwKey>,
    kdf: KdfParams,
}

impl SyncPlan {
    pub fn push_count(&self) -> usize {
        self.actions
            .iter()
            .filter(|a| matches!(a, SyncAction::PushToRemote { .. }))
            .count()
    }
    pub fn pull_count(&self) -> usize {
        self.actions
            .iter()
            .filter(|a| matches!(a, SyncAction::PullToLocal { .. }))
            .count()
    }
    pub fn delete_local_count(&self) -> usize {
        self.actions
            .iter()
            .filter(|a| matches!(a, SyncAction::DeleteLocal { .. }))
            .count()
    }
    pub fn delete_remote_count(&self) -> usize {
        self.actions
            .iter()
            .filter(|a| matches!(a, SyncAction::DeleteRemote { .. }))
            .count()
    }
    pub fn conflict_count(&self) -> usize {
        self.conflicts.len()
    }
    /// The slots to push and to pull when applying: the plan's, plus the slots of each
    /// password-only question, by its answer (keep this computer's pushes, take the file's pulls).
    fn effective_secret_sets(&self) -> (BTreeSet<SecretKey>, BTreeSet<SecretKey>) {
        let mut push = self.secrets_to_push.clone();
        let mut pull = self.secrets_to_pull.clone();
        for c in self.conflicts.iter().filter(|c| c.secret_only) {
            let Some(keys) = self.secret_conflict_keys.get(&c.id) else {
                continue;
            };
            let side = if c.resolution == ConflictChoice::KeepRemote {
                &mut pull
            } else {
                &mut push
            };
            side.extend(keys.iter().cloned());
        }
        (push, pull)
    }
    /// How many passwords deleted on this computer the shared file still holds (a sync keeps
    /// them there: a delete is not pushed).
    pub fn secrets_kept_deleted_count(&self) -> usize {
        self.secrets_kept_deleted.len()
    }
    pub fn secrets_push_count(&self) -> usize {
        self.secrets_to_push.len()
    }
    pub fn secrets_pull_count(&self) -> usize {
        self.secrets_to_pull.len()
    }
    pub fn has_changes(&self) -> bool {
        !self.actions.is_empty()
            || !self.conflicts.is_empty()
            || self.remote_doc.is_none()
            || !self.secrets_to_push.is_empty()
            || !self.secrets_to_pull.is_empty()
    }
    pub fn is_dangerous(&self) -> bool {
        self.actions
            .iter()
            .any(|a| matches!(a, SyncAction::DeleteLocal { .. }))
            || self
                .conflicts
                .iter()
                .any(|c| c.local_exists && c.resolution == ConflictChoice::KeepRemote)
            || !self.risk_warnings.is_empty()
    }
    pub fn set_conflict_resolution(&mut self, idx: usize, choice: ConflictChoice) {
        if let Some(c) = self.conflicts.get_mut(idx) {
            if choice == ConflictChoice::KeepBoth && !c.supports_keep_both() {
                return;
            }
            c.resolution = choice;
            self.risk_warnings = compute_risk_warnings(
                &self.local_doc,
                self.remote_doc.as_ref(),
                &self.actions,
                &self.conflicts,
                self.local_default_profile.as_deref(),
            );
        }
    }
    pub fn set_all_conflicts(&mut self, choice: ConflictChoice) {
        for c in &mut self.conflicts {
            if choice == ConflictChoice::KeepBoth && !c.supports_keep_both() {
                continue;
            }
            c.resolution = choice;
        }
        self.risk_warnings = compute_risk_warnings(
            &self.local_doc,
            self.remote_doc.as_ref(),
            &self.actions,
            &self.conflicts,
            self.local_default_profile.as_deref(),
        );
    }
    pub fn keybindings_after(&self) -> Option<BTreeMap<String, String>> {
        let kb_changed = self.actions.iter().any(|a| {
            matches!(
                a,
                SyncAction::PullToLocal {
                    kind: SyncEntityKind::Setting,
                    id,
                    ..
                } | SyncAction::DeleteLocal {
                    kind: SyncEntityKind::Setting,
                    id,
                    ..
                } if id == "keybindings"
            )
        }) || self.conflicts.iter().any(|c| {
            c.kind == SyncEntityKind::Setting
                && c.id == "keybindings"
                && c.resolution == ConflictChoice::KeepRemote
        });
        if !kb_changed {
            return None;
        }
        let remote_kb = self
            .remote_doc
            .as_ref()
            .and_then(|d| d.settings.get("keybindings"))
            .and_then(|v| serde_json::from_value::<BTreeMap<String, String>>(v.clone()).ok())
            .unwrap_or_default();
        Some(remote_kb)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncOutcome {
    pub revision: u64,
    pub pushed: usize,
    pub pulled: usize,
    pub deleted_local: usize,
    pub deleted_remote: usize,
    pub conflicts_resolved: usize,
    pub duplicated: usize,
    pub secrets_imported: usize,
    pub secrets_exported: usize,
    /// Passwords deleted on this computer that the shared file still holds.
    pub secrets_kept_deleted: usize,
    pub quick_unreviewed: usize,
    pub remote_written: bool,
    pub warnings: Vec<String>,
}

/// The one line that says passwords deleted here are still in the shared file, if any.
pub fn kept_deleted_line(n: usize) -> Option<String> {
    match n {
        0 => None,
        1 => Some("1 password deleted here is still in the shared file.".to_string()),
        n => Some(format!(
            "{n} passwords deleted here are still in the shared file."
        )),
    }
}

fn summarize_bookmark(b: &Bookmark) -> String {
    let dest = crate::secrets::describe_session_destination(&b.session);
    if dest.is_empty() {
        format!("{} ({})", b.title, b.session.kind_str())
    } else {
        format!("{} ({}, {})", b.title, b.session.kind_str(), dest)
    }
}

fn summarize_quick_command(q: &QuickCommand) -> String {
    // Never include quick command text in summaries/logs/debug.
    format!(
        "{} ({} chars, enter: {})",
        q.name,
        q.text.chars().count(),
        if q.enter { "yes" } else { "no" }
    )
}

fn summarize_layout(l: &SavedLayout) -> String {
    let panes = l.tree.leaf_count();
    let noun = if panes == 1 { "pane" } else { "panes" };
    let params = layouts::extract_layout_params(&l.tree).len();
    if params > 0 {
        format!("{} ({panes} {noun}, {params} param(s))", l.name)
    } else {
        format!("{} ({panes} {noun})", l.name)
    }
}

fn summarize_pinned_path(p: &PinnedPath) -> String {
    let path = pinned_paths::sanitize_display(&p.path);
    if p.label.is_empty() {
        path
    } else {
        format!("{} ({path})", pinned_paths::sanitize_display(&p.label))
    }
}

fn summarize_setting(key: &str, val: Option<&Value>) -> String {
    let Some(v) = val else {
        return "default (removed)".into();
    };
    if key == "keybindings" {
        let n = v.as_object().map_or(0, |m| m.len());
        return format!("{n} custom shortcut(s)");
    }
    if key == crate::env_label::SETTING_KEY {
        let n = v.as_array().map_or(0, |a| a.len());
        return format!("{n} custom label(s)");
    }
    match v {
        Value::Bool(b) => if *b { "on" } else { "off" }.into(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => v.to_string(),
    }
}

const SUMMARY_IGNORED_FIELDS: &[&str] = &["created_at", "updated_at", "use_count", "last_used"];

/// A field name as it may appear in a summary: a name from a synced file is not trusted, so
/// control characters are dropped and a long one is cut.
fn summary_field_name(k: &str) -> String {
    k.chars().filter(|c| !c.is_control()).take(40).collect()
}

/// Names (never values) of the fields in which two JSON entities differ. A profile's `values` are
/// compared key by key, so the answer names the settings. Timestamps and counters are left out.
fn differing_fields(a: &Value, b: &Value) -> Vec<String> {
    let (Some(a), Some(b)) = (a.as_object(), b.as_object()) else {
        return Vec::new();
    };
    let mut out = BTreeSet::new();
    for k in a.keys().chain(b.keys()) {
        if SUMMARY_IGNORED_FIELDS.contains(&k.as_str()) {
            continue;
        }
        let (x, y) = (a.get(k), b.get(k));
        if x == y {
            continue;
        }
        if k == "values" {
            if let (Some(Value::Object(xv)), Some(Value::Object(yv))) = (x, y) {
                for kk in xv.keys().chain(yv.keys()) {
                    if xv.get(kk) != yv.get(kk) {
                        out.insert(summary_field_name(kk));
                    }
                }
                continue;
            }
        }
        out.insert(summary_field_name(k));
    }
    out.into_iter().filter(|s| !s.is_empty()).collect()
}

/// The note that tells what differs: the first few field names, or a fallback.
fn differs_note(fields: &[String]) -> String {
    const SHOWN: usize = 4;
    if fields.is_empty() {
        return "(content differs)".into();
    }
    let mut s = fields[..fields.len().min(SHOWN)].join(", ");
    if fields.len() > SHOWN {
        s.push_str(&format!(" and {} more", fields.len() - SHOWN));
    }
    format!("(differs in {s})")
}

/// The entity `id` of `kind` in `doc` as JSON, for comparing fields.
fn entity_json(doc: &ExportDoc, kind: SyncEntityKind, id: &str) -> Option<Value> {
    fn find<T: Serialize>(items: &[T], pick: impl Fn(&T) -> &str, id: &str) -> Option<Value> {
        items
            .iter()
            .find(|x| pick(x) == id)
            .and_then(|x| serde_json::to_value(x).ok())
    }
    match kind {
        SyncEntityKind::Group => find(&doc.groups, |x| &x.id, id),
        SyncEntityKind::Bookmark => find(&doc.bookmarks, |x| &x.id, id),
        SyncEntityKind::Profile => find(&doc.profiles, |x| &x.id, id),
        SyncEntityKind::Theme => find(&doc.themes, |x| &x.id, id),
        SyncEntityKind::QuickCommand => find(&doc.quick_commands, |x| &x.id, id),
        SyncEntityKind::Layout => find(&doc.layouts, |x| &x.id, id),
        SyncEntityKind::PinnedPath => find(&doc.pinned_paths, |x| &x.id, id),
        SyncEntityKind::Setting => None,
    }
}

/// A conflict whose two sides read the same gets a note on each side that says what differs
/// (field names only, never text). Settings are compared on their normalized values: a
/// keybindings object names the shortcuts, anything else falls back to "(content differs)".
fn refine_equal_summaries(
    conflicts: &mut [SyncConflict],
    local: &ExportDoc,
    remote: Option<&ExportDoc>,
    local_settings: &Map<String, Value>,
    remote_settings: &Map<String, Value>,
) {
    for c in conflicts.iter_mut() {
        if !(c.local_exists && c.remote_exists)
            || c.local_summary != c.remote_summary
            || c.local_summary.ends_with("(saved password differs)")
        {
            continue;
        }
        let (l, r) = if c.kind == SyncEntityKind::Setting {
            (
                local_settings.get(&c.id).cloned(),
                remote_settings.get(&c.id).cloned(),
            )
        } else {
            (
                entity_json(local, c.kind, &c.id),
                remote.and_then(|d| entity_json(d, c.kind, &c.id)),
            )
        };
        let fields = match (&l, &r) {
            (Some(l), Some(r)) => {
                if c.kind == SyncEntityKind::Setting && c.id != "keybindings" {
                    Vec::new()
                } else {
                    differing_fields(l, r)
                }
            }
            _ => Vec::new(),
        };
        let note = differs_note(&fields);
        c.local_summary = format!("{} {note}", c.local_summary);
        c.remote_summary = format!("{} {note}", c.remote_summary);
    }
}

/// What deleting these profiles from this computer takes with it: how many bookmarks use each
/// (they fall back to the default profile's settings), whether it is the default profile, and
/// whether it sets an environment label (the label goes away with it). One line per profile that
/// has any of these; a profile nothing uses is deleted without a note.
fn profile_delete_notes(
    local: &ExportDoc,
    deleted_ids: &[&str],
    default_profile: Option<&str>,
    done: Option<ProfileDeleteDone>,
) -> Vec<String> {
    let mut out = Vec::new();
    for id in deleted_ids {
        let Some(p) = local.profiles.iter().find(|p| p.id == *id) else {
            continue;
        };
        let mut n = local
            .bookmarks
            .iter()
            .filter(|b| b.profile_id.as_deref() == Some(*id))
            .count();
        let mut is_default = default_profile == Some(*id);
        if let Some(d) = done {
            // The real count of the apply: with one deleted profile it is that profile's.
            if deleted_ids.len() == 1 {
                n = d.bookmarks_cleared;
            }
            is_default = is_default && d.default_cleared;
        }
        let plural = if n == 1 { "" } else { "s" };
        let mut parts: Vec<String> = Vec::new();
        if n > 0 {
            parts.push(if done.is_some() {
                format!(
                    "{n} bookmark{plural} no longer use{} it",
                    if n == 1 { "s" } else { "" }
                )
            } else {
                format!("{n} bookmark{plural} will no longer use it")
            });
        }
        if is_default {
            parts.push(if done.is_some() {
                "it was the default profile, so new tabs use the app settings".into()
            } else {
                "it is the default profile, so new tabs will use the app settings".into()
            });
        }
        if p.values
            .get(crate::env_label::PROFILE_KEY)
            .is_some_and(|v| !v.is_null())
        {
            parts.push(if done.is_some() {
                "it set an environment label, which went away with it".into()
            } else {
                "it sets an environment label, which will go away with it".into()
            });
        }
        if !parts.is_empty() {
            out.push(format!(
                "profile {:?} {} deleted by this sync: {}",
                p.name,
                if done.is_some() { "was" } else { "will be" },
                parts.join("; ")
            ));
        }
    }
    out
}

/// What an apply really did to the profiles it deleted (see [`profile_delete_notes`]).
#[derive(Debug, Clone, Copy)]
struct ProfileDeleteDone {
    bookmarks_cleared: usize,
    default_cleared: bool,
}

fn setting_label(key: &str) -> String {
    registry::find(key).map_or_else(|| key.to_string(), |i| i.title.to_string())
}

#[derive(Default)]
struct DiffOut {
    actions: Vec<SyncAction>,
    conflicts: Vec<SyncConflict>,
}

/// Entities of one kind by id.
fn by_id<'a, T>(items: &'a [T], id: impl Fn(&'a T) -> &'a str) -> HashMap<&'a str, &'a T> {
    items.iter().map(|x| (id(x), x)).collect()
}

/// The sorted union of two id sets.
fn union_ids<K: Ord>(a: impl Iterator<Item = K>, b: impl Iterator<Item = K>) -> BTreeSet<K> {
    a.chain(b).collect()
}

fn classify_kind(
    kind: SyncEntityKind,
    base: &BTreeMap<String, String>,
    local_hashes: &BTreeMap<String, String>,
    remote_hashes: &BTreeMap<String, String>,
    label_of: &dyn Fn(&str, bool) -> String,
    summary_of: &dyn Fn(&str, bool) -> String,
    out: &mut DiffOut,
) {
    let actions = &mut out.actions;
    let conflicts = &mut out.conflicts;
    let mut all_ids = BTreeSet::new();
    all_ids.extend(base.keys().cloned());
    all_ids.extend(local_hashes.keys().cloned());
    all_ids.extend(remote_hashes.keys().cloned());

    for id in all_ids {
        let bh = base.get(&id);
        let lh = local_hashes.get(&id);
        let rh = remote_hashes.get(&id);
        match (bh, lh, rh) {
            (None, Some(_), None) => {
                actions.push(SyncAction::PushToRemote {
                    kind,
                    label: label_of(&id, true),
                    id,
                });
            }
            (None, None, Some(_)) => {
                actions.push(SyncAction::PullToLocal {
                    kind,
                    label: label_of(&id, false),
                    id,
                });
            }
            (None, Some(l), Some(r)) => {
                if l != r {
                    conflicts.push(SyncConflict {
                        kind,
                        label: label_of(&id, true),
                        local_summary: summary_of(&id, true),
                        remote_summary: summary_of(&id, false),
                        local_exists: true,
                        remote_exists: true,
                        resolution: ConflictChoice::KeepLocal,
                        secret_only: false,
                        id,
                    });
                }
            }
            (Some(b), Some(l), Some(r)) => {
                if l == r {
                    // Already equal on both sides.
                } else if l == b {
                    actions.push(SyncAction::PullToLocal {
                        kind,
                        label: label_of(&id, false),
                        id,
                    });
                } else if r == b {
                    actions.push(SyncAction::PushToRemote {
                        kind,
                        label: label_of(&id, true),
                        id,
                    });
                } else {
                    conflicts.push(SyncConflict {
                        kind,
                        label: label_of(&id, true),
                        local_summary: summary_of(&id, true),
                        remote_summary: summary_of(&id, false),
                        local_exists: true,
                        remote_exists: true,
                        resolution: ConflictChoice::KeepLocal,
                        secret_only: false,
                        id,
                    });
                }
            }
            (Some(b), None, Some(r)) => {
                if r == b {
                    actions.push(SyncAction::DeleteRemote {
                        kind,
                        label: label_of(&id, false),
                        id,
                    });
                } else {
                    conflicts.push(SyncConflict {
                        kind,
                        label: label_of(&id, false),
                        local_summary: "deleted locally".into(),
                        remote_summary: summary_of(&id, false),
                        local_exists: false,
                        remote_exists: true,
                        resolution: ConflictChoice::KeepRemote,
                        secret_only: false,
                        id,
                    });
                }
            }
            (Some(b), Some(l), None) => {
                if l == b {
                    actions.push(SyncAction::DeleteLocal {
                        kind,
                        label: label_of(&id, true),
                        id,
                    });
                } else {
                    conflicts.push(SyncConflict {
                        kind,
                        label: label_of(&id, true),
                        local_summary: summary_of(&id, true),
                        remote_summary: "deleted remotely".into(),
                        local_exists: true,
                        remote_exists: false,
                        resolution: ConflictChoice::KeepLocal,
                        secret_only: false,
                        id,
                    });
                }
            }
            (Some(_), None, None) | (None, None, None) => {}
        }
    }
}

fn check_secret_store_ready(store: &dyn SecretStore) -> std::result::Result<(), SyncError> {
    match store.state()? {
        BackendState::Ready => Ok(()),
        BackendState::Locked => Err(SyncError::Store(Error::VaultLocked)),
        BackendState::NotInitialised => Err(SyncError::Store(Error::VaultNotInitialised)),
    }
}

fn export_doc_on(tx: &Connection) -> Result<ExportDoc> {
    let mut doc = ExportDoc::empty();
    doc.groups = list_groups_on(tx)?;
    doc.bookmarks = list_bookmarks_on(tx)?;
    doc.themes = list_user_themes_on(tx)?;
    doc.quick_commands = quick_commands::list_raw(tx)?;
    doc.profiles = profiles::list_raw(tx)?;
    for p in &mut doc.profiles {
        profiles::strip_local_paths(&mut p.values);
    }
    doc.layouts = layouts::list_raw(tx)?;
    doc.pinned_paths = pinned_paths::list_all_raw(tx)?;
    doc.settings = crate::settings::settings_map_on(tx)?;
    doc.settings.retain(|k, _| is_exchanged(k));
    Ok(doc)
}

fn hash_secret_in_mem(nonce: &[u8; 32], key: &SecretKey, val: &SecretString) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"nekoterm-sync-sec-cmp-v1\0");
    h.update(nonce);
    h.update(key.owner.as_bytes());
    h.update(b"\0");
    h.update(key.slot.as_bytes());
    h.update(b"\0");
    h.update(val.expose().as_bytes());
    h.finalize().into()
}

fn compute_local_secret_digest(
    store: &Store,
    sec: &dyn SecretStore,
    bookmarks: &[Bookmark],
    nonce: &[u8; 32],
) -> Result<[u8; 32]> {
    let mut h = Sha256::new();
    h.update(b"nekoterm-sync-local-sec-digest-v1\0");
    h.update(nonce);
    let mut sorted: Vec<&Bookmark> = bookmarks.iter().collect();
    sorted.sort_by(|a, b| a.id.cmp(&b.id));
    for b in sorted {
        for key in secret_keys_for_bookmark(b) {
            h.update(key.owner.as_bytes());
            h.update(b"\0");
            h.update(key.slot.as_bytes());
            h.update(b"\0");
            match store.read_secret(sec, &key, Some(b))? {
                SecretRead::Value(v) => {
                    h.update(b"V");
                    let d = hash_secret_in_mem(nonce, &key, &v);
                    h.update(d);
                }
                SecretRead::Absent => h.update(b"A"),
                SecretRead::Unbound => h.update(b"U"),
                SecretRead::Unrecorded => h.update(b"R"),
            }
        }
    }
    Ok(h.finalize().into())
}

fn has_bookmark_conflict(diff: &DiffOut, id: &str) -> bool {
    diff.conflicts
        .iter()
        .any(|c| c.kind == SyncEntityKind::Bookmark && c.id == id)
}

/// The question for a bookmark whose saved password differs; `secret_only` when the bookmark's
/// other changes merge by their own actions.
fn password_conflict(b: &Bookmark, remote: Option<&Bookmark>, secret_only: bool) -> SyncConflict {
    SyncConflict {
        kind: SyncEntityKind::Bookmark,
        id: b.id.clone(),
        label: b.title.clone(),
        local_summary: format!("{} (saved password differs)", summarize_bookmark(b)),
        remote_summary: format!(
            "{} (saved password differs)",
            summarize_bookmark(remote.unwrap_or(b))
        ),
        local_exists: true,
        remote_exists: true,
        resolution: ConflictChoice::KeepLocal,
        secret_only,
    }
}

/// Ids of profiles this sync deletes from this computer: a pulled delete, or a conflict resolved
/// toward a remote that no longer has the profile.
fn deleted_profile_ids<'a>(
    actions: &'a [SyncAction],
    conflicts: &'a [SyncConflict],
) -> Vec<&'a str> {
    let mut ids: Vec<&str> = actions
        .iter()
        .filter_map(|a| match a {
            SyncAction::DeleteLocal {
                kind: SyncEntityKind::Profile,
                id,
                ..
            } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    ids.extend(
        conflicts
            .iter()
            .filter(|c| {
                c.kind == SyncEntityKind::Profile
                    && c.local_exists
                    && !c.remote_exists
                    && c.resolution == ConflictChoice::KeepRemote
            })
            .map(|c| c.id.as_str()),
    );
    ids
}

fn compute_risk_warnings(
    local_doc: &ExportDoc,
    remote_doc: Option<&ExportDoc>,
    actions: &[SyncAction],
    conflicts: &[SyncConflict],
    default_profile: Option<&str>,
) -> Vec<String> {
    let Some(remote) = remote_doc else {
        return Vec::new();
    };
    let lb = by_id(&local_doc.bookmarks, |b| &b.id);
    let rb = by_id(&remote.bookmarks, |b| &b.id);

    let mut incoming: Vec<(&str, bool)> = Vec::new();
    for a in actions {
        if let SyncAction::PullToLocal {
            kind: SyncEntityKind::Bookmark,
            id,
            ..
        } = a
        {
            incoming.push((id.as_str(), false));
        }
    }
    for c in conflicts.iter().filter(|c| !c.secret_only) {
        if c.kind == SyncEntityKind::Bookmark && c.remote_exists {
            match c.resolution {
                ConflictChoice::KeepRemote => incoming.push((c.id.as_str(), false)),
                ConflictChoice::KeepBoth => incoming.push((c.id.as_str(), true)),
                ConflictChoice::KeepLocal => {}
            }
        }
    }

    let mut warnings = profile_delete_notes(
        local_doc,
        &deleted_profile_ids(actions, conflicts),
        default_profile,
        None,
    );
    for (id, is_copy) in incoming {
        let Some(remote_bm) = rb.get(id).copied() else {
            continue;
        };
        for what in remote_bm.risks() {
            warnings.push(format!("{:?} will use a {}", remote_bm.title, what.label()));
        }
        if !is_copy {
            if let Some(local_bm) = lb.get(id).copied() {
                let (mut od, mut nd) = (
                    describe_session_destination(&local_bm.session),
                    describe_session_destination(&remote_bm.session),
                );
                let (ok, nk) = (local_bm.session.kind_str(), remote_bm.session.kind_str());
                if ok != nk {
                    od = format!("{ok} {od}");
                    nd = format!("{nk} {nd}");
                }
                if !od.eq_ignore_ascii_case(&nd) {
                    warnings.push(format!(
                        "{:?} will point to {nd} instead of {od}",
                        remote_bm.title
                    ));
                }
                if let (Session::Ssh(o), Session::Ssh(n)) = (&local_bm.session, &remote_bm.session)
                {
                    for j in &o.jump_chain {
                        let JumpHost::Inline(oh) = j else { continue };
                        let nh = n.jump_chain.iter().find_map(|x| match x {
                            JumpHost::Inline(h) if h.id == oh.id => Some(h),
                            _ => None,
                        });
                        if let Some(nh) = nh {
                            let od = describe_destination(&oh.host, oh.port, &oh.username);
                            let nd = describe_destination(&nh.host, nh.port, &nh.username);
                            if !od.eq_ignore_ascii_case(&nd) {
                                warnings.push(format!(
                                    "{:?} will point to jump host {nd} instead of jump host {od}",
                                    remote_bm.title
                                ));
                            }
                        }
                    }
                }
            }
        }
    }

    let rl = by_id(&remote.layouts, |l| &l.id);
    let mut incoming_layouts: Vec<&str> = Vec::new();
    for a in actions {
        if let SyncAction::PullToLocal {
            kind: SyncEntityKind::Layout,
            id,
            ..
        } = a
        {
            incoming_layouts.push(id.as_str());
        }
    }
    for c in conflicts {
        if c.kind == SyncEntityKind::Layout
            && c.remote_exists
            && matches!(
                c.resolution,
                ConflictChoice::KeepRemote | ConflictChoice::KeepBoth
            )
        {
            incoming_layouts.push(c.id.as_str());
        }
    }
    for id in incoming_layouts {
        let Some(remote_l) = rl.get(id).copied() else {
            continue;
        };
        if remote_l.tree.needs_review() {
            if remote_l.tree.has_startup_command() || remote_l.tree.has_custom_shell() {
                warnings.push(format!(
                    "layout {:?} has startup commands or custom shells and will ask for review before running",
                    remote_l.name
                ));
            } else {
                warnings.push(format!(
                    "layout {:?} has remote targets and will ask for review before opening",
                    remote_l.name
                ));
            }
        }
    }

    warnings
}

fn intersect_maps(
    remote: &BTreeMap<String, String>,
    local: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    remote
        .iter()
        .filter(|(id, _)| local.contains_key(*id))
        .map(|(id, h)| (id.clone(), h.clone()))
        .collect()
}

/// Entities present in both baselines, with the remote value.
fn intersect_baseline(remote: &SyncBaseline, local: &SyncBaseline) -> SyncBaseline {
    SyncBaseline {
        groups: intersect_maps(&remote.groups, &local.groups),
        bookmarks: intersect_maps(&remote.bookmarks, &local.bookmarks),
        profiles: intersect_maps(&remote.profiles, &local.profiles),
        themes: intersect_maps(&remote.themes, &local.themes),
        quick_commands: intersect_maps(&remote.quick_commands, &local.quick_commands),
        layouts: intersect_maps(&remote.layouts, &local.layouts),
        pinned_paths: intersect_maps(&remote.pinned_paths, &local.pinned_paths),
        settings: intersect_maps(&remote.settings, &local.settings),
    }
}

/// Decrypt remote sync file (if it exists) and compute a 3-way diff & conflict preview plan.
pub fn prepare_sync(
    store: &Store,
    opts: &SyncOptions<'_>,
) -> std::result::Result<SyncPlan, SyncError> {
    if opts.sync_path.as_os_str().is_empty() {
        return Err(SyncError::EmptyPath);
    }
    if let Some(db) = store.path() {
        if is_live_database(opts.sync_path, db) {
            return Err(SyncError::LiveDatabase);
        }
    }
    if opts.passphrase.is_empty() {
        return Err(SyncError::EmptyPassphrase);
    }
    let lock_tok = opts.include_secrets.then(|| store.lock_token());
    if opts.include_secrets {
        if let Some(sec) = opts.secret_store {
            check_secret_store_ready(sec)?;
        } else {
            return Err(SyncError::Store(Error::VaultLocked));
        }
    }

    let state = load_sync_state(opts.state_dir)?.unwrap_or_else(SyncState::new_fresh);
    let same_path = same_sync_path(state.sync_path.as_deref(), opts.sync_path);
    let mut base = if same_path {
        state.baseline.clone()
    } else {
        SyncBaseline::default()
    };
    let baseline_revision = if same_path {
        state.last_synced_revision
    } else {
        0
    };

    let pw_baseline = if same_path {
        state.password_baseline.clone()
    } else {
        PasswordBaseline::default()
    };
    let pw_key = match (opts.include_secrets, opts.secret_store) {
        (true, Some(sec)) => Some(PwKey::derive(store, sec)?),
        _ => None,
    };

    let cmp_nonce: [u8; 32] = crate::util::random_bytes::<32>()?;
    // Per remote slot: the keyed hash of its value and its destination.
    let mut remote_secret_hashes: HashMap<(String, String), (String, Option<String>)> =
        HashMap::new();

    let (remote_header, expected_remote, remote_doc) = match read_sync_file_bounded(opts.sync_path)
    {
        Ok((bytes, stamp)) => {
            let env = parse_envelope(&bytes)?;
            let header = SyncHeader {
                format_version: env.format_version,
                revision: env.revision,
                updated_at_ms: env.updated_at_ms,
                device_id: env.device_id.clone(),
            };
            let doc = open_envelope(&env, opts.passphrase)?;
            if let Some(pk) = &pw_key {
                if let Some(enc) = &doc.secrets {
                    let decrypted = decrypt_secrets(enc, opts.passphrase)?;
                    for (k, v, dest) in decrypted {
                        let h = password_mac(pk, &k, &v)?;
                        remote_secret_hashes.insert((k.owner, k.slot), (h, dest));
                    }
                }
            }
            (Some(header), Some(stamp), Some(doc))
        }
        Err(SyncError::RemoteNotFound) => (None, None, None),
        Err(e) => return Err(e),
    };

    let local_doc = store.with_read_tx(|tx| export_doc_on(tx))?;
    let local_hashes = compute_baseline(&local_doc);
    let remote_hashes = remote_doc
        .as_ref()
        .map(compute_baseline)
        .unwrap_or_default();

    if same_path && state.baseline_rebuild {
        // The last sync finished but its baseline was lost. If the shared file is still the one
        // that sync left, it holds the synced value of every entity. Entities the sync's pull
        // skipped are in that file but not here, so only entities present on BOTH sides go into the
        // rebuilt baseline (with their synced value): a local edit since then is still a push, and
        // an entity missing here is pulled again rather than deleted from the shared file.
        let remote_unchanged = expected_remote
            .as_ref()
            .is_some_and(|s| hex_digest(s.sha256) == state.last_synced_hash);
        base = if remote_unchanged {
            intersect_baseline(&remote_hashes, &local_hashes)
        } else {
            SyncBaseline::default()
        };
    }

    let mut diff = DiffOut::default();

    // Groups
    let lg = by_id(&local_doc.groups, |g| &g.id);
    let rg = remote_doc
        .as_ref()
        .map(|d| by_id(&d.groups, |g| &g.id))
        .unwrap_or_default();
    classify_kind(
        SyncEntityKind::Group,
        &base.groups,
        &local_hashes.groups,
        &remote_hashes.groups,
        &|id, is_local| {
            let g = if is_local {
                lg.get(id).or_else(|| rg.get(id))
            } else {
                rg.get(id).or_else(|| lg.get(id))
            };
            g.map_or_else(|| id.to_string(), |g| g.name.clone())
        },
        &|id, is_local| {
            let map = if is_local { &lg } else { &rg };
            map.get(id).map_or_else(
                || "deleted".to_string(),
                |g| format!("folder \"{}\"", g.name),
            )
        },
        &mut diff,
    );

    // Profiles
    let lp = by_id(&local_doc.profiles, |p| &p.id);
    let rp = remote_doc
        .as_ref()
        .map(|d| by_id(&d.profiles, |p| &p.id))
        .unwrap_or_default();
    classify_kind(
        SyncEntityKind::Profile,
        &base.profiles,
        &local_hashes.profiles,
        &remote_hashes.profiles,
        &|id, is_local| {
            let p = if is_local {
                lp.get(id).or_else(|| rp.get(id))
            } else {
                rp.get(id).or_else(|| lp.get(id))
            };
            p.map_or_else(|| id.to_string(), |p| p.name.clone())
        },
        &|id, is_local| {
            let map = if is_local { &lp } else { &rp };
            map.get(id).map_or_else(
                || "deleted".to_string(),
                |p| format!("{} ({} setting(s))", p.name, p.values.len()),
            )
        },
        &mut diff,
    );

    // Bookmarks
    let lb = by_id(&local_doc.bookmarks, |b| &b.id);
    let rb = remote_doc
        .as_ref()
        .map(|d| by_id(&d.bookmarks, |b| &b.id))
        .unwrap_or_default();
    classify_kind(
        SyncEntityKind::Bookmark,
        &base.bookmarks,
        &local_hashes.bookmarks,
        &remote_hashes.bookmarks,
        &|id, is_local| {
            let b = if is_local {
                lb.get(id).or_else(|| rb.get(id))
            } else {
                rb.get(id).or_else(|| lb.get(id))
            };
            b.map_or_else(|| id.to_string(), |b| b.title.clone())
        },
        &|id, is_local| {
            let map = if is_local { &lb } else { &rb };
            map.get(id)
                .map_or_else(|| "deleted".to_string(), |b| summarize_bookmark(b))
        },
        &mut diff,
    );

    // Themes
    let lt = by_id(&local_doc.themes, |t| &t.id);
    let rt = remote_doc
        .as_ref()
        .map(|d| by_id(&d.themes, |t| &t.id))
        .unwrap_or_default();
    classify_kind(
        SyncEntityKind::Theme,
        &base.themes,
        &local_hashes.themes,
        &remote_hashes.themes,
        &|id, is_local| {
            let t = if is_local {
                lt.get(id).or_else(|| rt.get(id))
            } else {
                rt.get(id).or_else(|| lt.get(id))
            };
            t.map_or_else(|| id.to_string(), |t| t.name.clone())
        },
        &|id, is_local| {
            let map = if is_local { &lt } else { &rt };
            map.get(id).map_or_else(
                || "deleted".to_string(),
                |t| format!("{} ({:?})", t.name, t.appearance),
            )
        },
        &mut diff,
    );

    // Quick commands
    let lq = by_id(&local_doc.quick_commands, |q| &q.id);
    let rq = remote_doc
        .as_ref()
        .map(|d| by_id(&d.quick_commands, |q| &q.id))
        .unwrap_or_default();
    classify_kind(
        SyncEntityKind::QuickCommand,
        &base.quick_commands,
        &local_hashes.quick_commands,
        &remote_hashes.quick_commands,
        &|id, is_local| {
            let q = if is_local {
                lq.get(id).or_else(|| rq.get(id))
            } else {
                rq.get(id).or_else(|| lq.get(id))
            };
            q.map_or_else(|| id.to_string(), |q| q.name.clone())
        },
        &|id, is_local| {
            let map = if is_local { &lq } else { &rq };
            map.get(id)
                .map_or_else(|| "deleted".to_string(), |q| summarize_quick_command(q))
        },
        &mut diff,
    );

    // Layouts
    let ll = by_id(&local_doc.layouts, |l| &l.id);
    let rl = remote_doc
        .as_ref()
        .map(|d| by_id(&d.layouts, |l| &l.id))
        .unwrap_or_default();
    classify_kind(
        SyncEntityKind::Layout,
        &base.layouts,
        &local_hashes.layouts,
        &remote_hashes.layouts,
        &|id, is_local| {
            let l = if is_local {
                ll.get(id).or_else(|| rl.get(id))
            } else {
                rl.get(id).or_else(|| ll.get(id))
            };
            l.map_or_else(|| id.to_string(), |l| l.name.clone())
        },
        &|id, is_local| {
            let map = if is_local { &ll } else { &rl };
            map.get(id)
                .map_or_else(|| "deleted".to_string(), |l| summarize_layout(l))
        },
        &mut diff,
    );

    // Pinned remote paths
    let lpin = by_id(&local_doc.pinned_paths, |p| &p.id);
    let rpin = remote_doc
        .as_ref()
        .map(|d| by_id(&d.pinned_paths, |p| &p.id))
        .unwrap_or_default();
    classify_kind(
        SyncEntityKind::PinnedPath,
        &base.pinned_paths,
        &local_hashes.pinned_paths,
        &remote_hashes.pinned_paths,
        &|id, is_local| {
            let p = if is_local {
                lpin.get(id).or_else(|| rpin.get(id))
            } else {
                rpin.get(id).or_else(|| lpin.get(id))
            };
            p.map_or_else(
                || id.to_string(),
                |p| {
                    if p.label.is_empty() {
                        pinned_paths::sanitize_display(&p.path)
                    } else {
                        pinned_paths::sanitize_display(&p.label)
                    }
                },
            )
        },
        &|id, is_local| {
            let map = if is_local { &lpin } else { &rpin };
            map.get(id)
                .map_or_else(|| "deleted".to_string(), |p| summarize_pinned_path(p))
        },
        &mut diff,
    );

    // Settings
    let ls = normalized_exchanged_settings(&local_doc.settings);
    let rs = remote_doc
        .as_ref()
        .map(|d| normalized_exchanged_settings(&d.settings))
        .unwrap_or_default();
    classify_kind(
        SyncEntityKind::Setting,
        &base.settings,
        &local_hashes.settings,
        &remote_hashes.settings,
        &|id, _| setting_label(id),
        &|id, is_local| {
            let map = if is_local { &ls } else { &rs };
            summarize_setting(id, map.get(id))
        },
        &mut diff,
    );

    // Compare secrets in memory for unchanged/kept bookmarks when include_secrets == true.
    let mut secrets_to_push = BTreeSet::new();
    let mut secrets_to_pull = BTreeSet::new();
    let mut secrets_kept_deleted = BTreeSet::new();
    let mut secret_conflict_keys: BTreeMap<String, Vec<SecretKey>> = BTreeMap::new();
    let mut stale_dest_warnings: Vec<String> = Vec::new();
    let mut local_secret_digest = None;
    if opts.include_secrets {
        let sec = opts
            .secret_store
            .ok_or(SyncError::Store(Error::VaultLocked))?;
        local_secret_digest = Some(compute_local_secret_digest(
            store,
            sec,
            &local_doc.bookmarks,
            &cmp_nonce,
        )?);

        let bm_diff_ids: HashSet<String> = diff
            .actions
            .iter()
            .filter_map(|a| match a {
                SyncAction::PushToRemote {
                    kind: SyncEntityKind::Bookmark,
                    id,
                    ..
                }
                | SyncAction::PullToLocal {
                    kind: SyncEntityKind::Bookmark,
                    id,
                    ..
                }
                | SyncAction::DeleteLocal {
                    kind: SyncEntityKind::Bookmark,
                    id,
                    ..
                }
                | SyncAction::DeleteRemote {
                    kind: SyncEntityKind::Bookmark,
                    id,
                    ..
                } => Some(id.clone()),
                _ => None,
            })
            .chain(
                diff.conflicts
                    .iter()
                    .filter(|c| c.kind == SyncEntityKind::Bookmark)
                    .map(|c| c.id.clone()),
            )
            .collect();

        // A password is judged against what it was at the last sync with passwords, whether or
        // not its bookmark is in the diff (a bookmark in the diff has no say over the password).
        // The one exception is a bookmark whose destination differs: a password is bound to its
        // destination, so the winning side's bookmark carries its own password.
        let pw_key = pw_key
            .as_ref()
            .ok_or(SyncError::Store(Error::VaultLocked))?;
        for b in &local_doc.bookmarks {
            let in_diff = bm_diff_ids.contains(b.id.as_str());
            let remote_bm = rb.get(b.id.as_str()).copied();
            let dest_differs = remote_bm.is_some_and(|r| {
                secret_keys_for_bookmark(b)
                    .iter()
                    .any(|k| crate::binding::binding_for(b, k) != crate::binding::binding_for(r, k))
            });
            if in_diff && remote_bm.is_none() {
                continue;
            }
            if in_diff && dest_differs {
                // A pulled bookmark with another destination brings its own password (a saved
                // password belongs to its destination), which would drop one changed or never
                // recorded here: ask about the whole bookmark then.
                let pulled = diff.actions.iter().any(|a| {
                    matches!(a, SyncAction::PullToLocal { kind: SyncEntityKind::Bookmark, id, .. } if id == &b.id)
                });
                let mut local_changed = false;
                if pulled {
                    for key in secret_keys_for_bookmark(b) {
                        if let SecretRead::Value(lv) = store.read_secret(sec, &key, Some(b))? {
                            let lm = password_mac(pw_key, &key, &lv)?;
                            local_changed |= pw_baseline.get(&key) != Some(lm.as_str());
                        }
                    }
                }
                if local_changed && !has_bookmark_conflict(&diff, &b.id) {
                    diff.actions.retain(|a| {
                        !matches!(a, SyncAction::PullToLocal { kind: SyncEntityKind::Bookmark, id, .. } if id == &b.id)
                    });
                    diff.conflicts.push(password_conflict(b, remote_bm, false));
                }
                continue;
            }
            let mut conflict_keys: Vec<SecretKey> = Vec::new();
            for key in secret_keys_for_bookmark(b) {
                let local_read = store.read_secret(sec, &key, Some(b))?;
                let valid_remote = remote_secret_hashes
                    .get(&(key.owner.clone(), key.slot.clone()))
                    .filter(
                        |(_, file_dest)| match crate::binding::binding_for(b, &key) {
                            Some(want) => file_dest.as_deref() == Some(want.as_str()),
                            None => true,
                        },
                    );
                match (local_read, valid_remote) {
                    (SecretRead::Value(_), None) => {
                        // The file may hold this slot for another destination. That value cannot be
                        // used for this bookmark (a password belongs to its destination, so taking
                        // it is refused and a "keep the file's" answer could never work), so this
                        // computer's replaces it, and the plan says so.
                        if remote_secret_hashes.contains_key(&(key.owner.clone(), key.slot.clone()))
                        {
                            stale_dest_warnings.push(format!(
                                "{:?}: the shared file's saved password is for another destination and will be replaced by this computer's",
                                b.title
                            ));
                        }
                        secrets_to_push.insert(key);
                    }
                    (SecretRead::Absent, Some((rm, _))) => {
                        // The file holds a password this computer lacks. If the last sync left
                        // both sides with exactly that password, it was deleted here since: keep
                        // it deleted (the file's copy is left alone). Without a matching
                        // baseline entry, or when the file's copy changed since, the file's wins.
                        if pw_baseline.get(&key) != Some(rm.as_str()) {
                            secrets_to_pull.insert(key);
                        } else {
                            secrets_kept_deleted.insert(key);
                        }
                    }
                    (SecretRead::Value(lv), Some((rm, _))) => {
                        let lm = password_mac(pw_key, &key, &lv)?;
                        match decide_slot(pw_baseline.get(&key), &lm, rm) {
                            SlotDecision::Same => {}
                            SlotDecision::Push => {
                                secrets_to_push.insert(key);
                            }
                            SlotDecision::Pull => {
                                secrets_to_pull.insert(key);
                            }
                            SlotDecision::Conflict => conflict_keys.push(key),
                        }
                    }
                    _ => {}
                }
            }
            // A bookmark that is already a conflict is answered as a whole.
            let already_asked = has_bookmark_conflict(&diff, &b.id);
            if !conflict_keys.is_empty() && !already_asked {
                // A bookmark that is also pushed or pulled keeps merging by that action: the
                // question is only about the password(s).
                let secret_only = in_diff;
                if secret_only {
                    secret_conflict_keys.insert(b.id.clone(), conflict_keys);
                }
                diff.conflicts
                    .push(password_conflict(b, remote_bm, secret_only));
            }
        }
        if !lock_tok.as_ref().is_some_and(LockToken::is_current) {
            return Err(SyncError::Store(Error::VaultLocked));
        }
    }

    let actions = diff.actions;
    let mut conflicts = diff.conflicts;
    refine_equal_summaries(&mut conflicts, &local_doc, remote_doc.as_ref(), &ls, &rs);
    let local_default_profile = store.settings().ok().and_then(|s| s.default_profile_id);
    let mut risk_warnings = compute_risk_warnings(
        &local_doc,
        remote_doc.as_ref(),
        &actions,
        &conflicts,
        local_default_profile.as_deref(),
    );
    risk_warnings.extend(stale_dest_warnings);

    let remote_had_secrets = remote_doc.as_ref().is_some_and(|d| d.secrets.is_some());
    let next_revision = baseline_revision
        .max(remote_header.as_ref().map_or(0, |h| h.revision))
        .saturating_add(1);

    Ok(SyncPlan {
        sync_path: opts.sync_path.to_path_buf(),
        state_dir: opts.state_dir.to_path_buf(),
        device_id: state.device_id,
        include_secrets: opts.include_secrets,
        remote_had_secrets,
        remote_header,
        expected_remote,
        baseline_revision,
        next_revision,
        actions,
        conflicts,
        risk_warnings,
        local_doc,
        local_default_profile,
        remote_doc,
        local_hashes,
        secrets_to_push,
        secrets_to_pull,
        secrets_kept_deleted,
        secret_conflict_keys,
        local_secret_digest,
        secret_cmp_nonce: cmp_nonce,
        pw_baseline,
        pw_key,
        kdf: opts.kdf,
    })
}

// ---------------------------------------------------------------------------
// Merge & Apply
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Resolution {
    KeepLocal,
    TakeRemote,
    KeepBoth,
}

#[derive(Debug, Clone)]
enum BookmarkOrigin {
    Local,
    Remote { orig_id: String },
    CopyFromRemote { orig_id: String },
}

struct MergedModel {
    groups: Vec<Group>,
    deleted_group_ids: Vec<String>,
    remote_groups_from_remote: HashSet<String>,

    profiles: Vec<Profile>,
    deleted_profile_ids: Vec<String>,
    profile_from_remote: HashSet<String>,
    profile_copy_id: HashMap<String, String>,

    bookmarks: Vec<Bookmark>,
    deleted_bookmark_ids: Vec<String>,
    bookmark_origins: HashMap<String, BookmarkOrigin>,

    themes: Vec<Theme>,
    deleted_theme_ids: Vec<String>,
    theme_from_remote: HashSet<String>,

    quick_commands: Vec<QuickCommand>,
    deleted_quick_ids: Vec<String>,
    quick_from_remote: HashSet<String>,
    quick_copy_ids: HashSet<String>,

    layouts: Vec<SavedLayout>,
    deleted_layout_ids: Vec<String>,
    layout_from_remote: HashSet<String>,
    layout_copy_ids: HashSet<String>,

    pinned_paths: Vec<PinnedPath>,
    deleted_pinned_path_ids: Vec<String>,
    pinned_from_remote: HashSet<String>,
    dry_run_warnings: Vec<String>,

    settings: Map<String, Value>,
    deleted_setting_keys: Vec<String>,
    setting_from_remote: HashSet<String>,

    pushed_count: usize,
    pulled_count: usize,
    deleted_local_count: usize,
    deleted_remote_count: usize,
    duplicated_count: usize,
    remote_needs_write: bool,
    names_resolved: bool,
}

fn build_resolution_map(
    kind: SyncEntityKind,
    actions: &[SyncAction],
    conflicts: &[SyncConflict],
) -> HashMap<String, Resolution> {
    let mut map = HashMap::new();
    for a in actions {
        match a {
            SyncAction::PushToRemote { kind: k, id, .. }
            | SyncAction::DeleteRemote { kind: k, id, .. }
                if *k == kind =>
            {
                map.insert(id.clone(), Resolution::KeepLocal);
            }
            SyncAction::PullToLocal { kind: k, id, .. }
            | SyncAction::DeleteLocal { kind: k, id, .. }
                if *k == kind =>
            {
                map.insert(id.clone(), Resolution::TakeRemote);
            }
            _ => {}
        }
    }
    for c in conflicts {
        if c.kind != kind || c.secret_only {
            continue;
        }
        let r = match c.resolution {
            ConflictChoice::KeepLocal => Resolution::KeepLocal,
            ConflictChoice::KeepRemote => Resolution::TakeRemote,
            ConflictChoice::KeepBoth if c.supports_keep_both() => Resolution::KeepBoth,
            ConflictChoice::KeepBoth => Resolution::KeepLocal,
        };
        map.insert(c.id.clone(), r);
    }
    map
}

fn build_merged_model(plan: &SyncPlan, warnings: &mut Vec<String>) -> MergedModel {
    let (eff_push, _) = plan.effective_secret_sets();
    let mut m = MergedModel {
        groups: Vec::new(),
        deleted_group_ids: Vec::new(),
        remote_groups_from_remote: HashSet::new(),
        profiles: Vec::new(),
        deleted_profile_ids: Vec::new(),
        profile_from_remote: HashSet::new(),
        profile_copy_id: HashMap::new(),
        bookmarks: Vec::new(),
        deleted_bookmark_ids: Vec::new(),
        bookmark_origins: HashMap::new(),
        themes: Vec::new(),
        deleted_theme_ids: Vec::new(),
        theme_from_remote: HashSet::new(),
        quick_commands: Vec::new(),
        deleted_quick_ids: Vec::new(),
        quick_from_remote: HashSet::new(),
        quick_copy_ids: HashSet::new(),
        layouts: Vec::new(),
        deleted_layout_ids: Vec::new(),
        layout_from_remote: HashSet::new(),
        layout_copy_ids: HashSet::new(),
        pinned_paths: Vec::new(),
        deleted_pinned_path_ids: Vec::new(),
        pinned_from_remote: HashSet::new(),
        dry_run_warnings: Vec::new(),
        settings: Map::new(),
        deleted_setting_keys: Vec::new(),
        setting_from_remote: HashSet::new(),
        pushed_count: plan.push_count(),
        pulled_count: plan.pull_count(),
        deleted_local_count: plan.delete_local_count(),
        deleted_remote_count: plan.delete_remote_count(),
        duplicated_count: 0,
        remote_needs_write: plan.remote_doc.is_none()
            || plan.push_count() > 0
            || plan.delete_remote_count() > 0
            || !eff_push.is_empty()
            || plan.conflicts.iter().any(|c| {
                matches!(
                    c.resolution,
                    ConflictChoice::KeepLocal | ConflictChoice::KeepBoth
                )
            }),
        names_resolved: false,
    };

    // Also tally conflict resolutions into pulled/pushed/deleted/duplicated counts.
    for c in &plan.conflicts {
        if c.secret_only {
            continue;
        }
        match c.resolution {
            ConflictChoice::KeepLocal => {
                if c.local_exists {
                    m.pushed_count += 1;
                } else {
                    m.deleted_remote_count += 1;
                }
            }
            ConflictChoice::KeepRemote => {
                if c.remote_exists {
                    m.pulled_count += 1;
                } else {
                    m.deleted_local_count += 1;
                }
            }
            ConflictChoice::KeepBoth if c.supports_keep_both() => {
                m.duplicated_count += 1;
                m.pushed_count += 1;
                m.pulled_count += 1;
            }
            ConflictChoice::KeepBoth => {
                if c.local_exists {
                    m.pushed_count += 1;
                } else {
                    m.deleted_remote_count += 1;
                }
            }
        }
    }

    let remote = plan.remote_doc.as_ref();

    // ---- Groups
    let g_res = build_resolution_map(SyncEntityKind::Group, &plan.actions, &plan.conflicts);
    let lg = by_id(&plan.local_doc.groups, |g| &g.id);
    let rg = remote
        .map(|d| by_id(&d.groups, |g| &g.id))
        .unwrap_or_default();
    let g_ids = union_ids(lg.keys().copied(), rg.keys().copied());
    for id in g_ids {
        match g_res.get(id).copied().unwrap_or(Resolution::KeepLocal) {
            Resolution::KeepLocal | Resolution::KeepBoth => {
                if let Some(g) = lg.get(id) {
                    m.groups.push((*g).clone());
                }
            }
            Resolution::TakeRemote => {
                if let Some(g) = rg.get(id) {
                    let mut ng = (*g).clone();
                    if !valid_id(&ng.id) {
                        warnings.push(format!("group {:?} skipped: invalid id", ng.name));
                        continue;
                    }
                    scrub_map(&mut ng.extra, &format!("group {:?}", ng.name), "", warnings);
                    crate::env_label::sanitize_extra(
                        &mut ng.extra,
                        &format!("group {:?}", ng.name),
                        warnings,
                    );
                    m.remote_groups_from_remote.insert(ng.id.clone());
                    m.groups.push(ng);
                } else if lg.contains_key(id) {
                    m.deleted_group_ids.push(id.to_string());
                }
            }
        }
    }
    // Fix dangling parents or cycles among merged groups.
    let valid_gids: HashSet<String> = m.groups.iter().map(|g| g.id.clone()).collect();
    for g in &mut m.groups {
        if let Some(p) = &g.parent_id {
            if p == &g.id || !valid_gids.contains(p) {
                g.parent_id = None;
            }
        }
    }
    let detach: HashSet<String> = groups_to_detach(&m.groups).into_iter().collect();
    for g in &mut m.groups {
        if detach.contains(&g.id) {
            g.parent_id = None;
        }
    }
    for g in &m.groups {
        if m.remote_groups_from_remote.contains(&g.id)
            && rg
                .get(g.id.as_str())
                .is_some_and(|orig| hash_group(g) != hash_group(orig))
        {
            m.remote_needs_write = true;
        }
    }

    // ---- Profiles
    let p_res = build_resolution_map(SyncEntityKind::Profile, &plan.actions, &plan.conflicts);
    let lp = by_id(&plan.local_doc.profiles, |p| &p.id);
    let rp = remote
        .map(|d| by_id(&d.profiles, |p| &p.id))
        .unwrap_or_default();
    let p_ids = union_ids(lp.keys().copied(), rp.keys().copied());
    for id in p_ids {
        match p_res.get(id).copied().unwrap_or(Resolution::KeepLocal) {
            Resolution::KeepLocal => {
                if let Some(p) = lp.get(id) {
                    let mut np = (*p).clone();
                    profiles::strip_local_paths(&mut np.values);
                    m.profiles.push(np);
                }
            }
            Resolution::TakeRemote => {
                if let Some(p) = rp.get(id) {
                    if let Some(np) = sanitize_remote_profile(p, warnings) {
                        if hash_profile(&np) != hash_profile(p) {
                            m.remote_needs_write = true;
                        }
                        m.profile_from_remote.insert(np.id.clone());
                        m.profiles.push(np);
                    }
                } else if lp.contains_key(id) {
                    m.deleted_profile_ids.push(id.to_string());
                }
            }
            Resolution::KeepBoth => {
                if let Some(local_p) = lp.get(id) {
                    let mut np = (*local_p).clone();
                    profiles::strip_local_paths(&mut np.values);
                    m.profiles.push(np);
                }
                if let Some(remote_p) = rp.get(id) {
                    if let Some(mut copy) = sanitize_remote_profile(remote_p, warnings) {
                        let new_pid = new_id();
                        m.profile_copy_id
                            .insert(remote_p.id.clone(), new_pid.clone());
                        copy.id = new_pid.clone();
                        m.profile_from_remote.insert(new_pid);
                        m.profiles.push(copy);
                    }
                }
            }
        }
    }
    let valid_pids: HashSet<String> = m.profiles.iter().map(|p| p.id.clone()).collect();

    // ---- Bookmarks
    let b_res = build_resolution_map(SyncEntityKind::Bookmark, &plan.actions, &plan.conflicts);
    let lb = by_id(&plan.local_doc.bookmarks, |b| &b.id);
    let rb = remote
        .map(|d| by_id(&d.bookmarks, |b| &b.id))
        .unwrap_or_default();
    let b_ids = union_ids(lb.keys().copied(), rb.keys().copied());
    for id in b_ids {
        match b_res.get(id).copied().unwrap_or(Resolution::KeepLocal) {
            Resolution::KeepLocal => {
                if let Some(b) = lb.get(id) {
                    let mut nb = normalize_bookmark_for_sync(b);
                    if nb
                        .group_id
                        .as_ref()
                        .is_some_and(|g| !valid_gids.contains(g))
                    {
                        nb.group_id = None;
                    }
                    if nb
                        .profile_id
                        .as_ref()
                        .is_some_and(|p| !valid_pids.contains(p))
                    {
                        nb.profile_id = None;
                    }
                    m.bookmark_origins
                        .insert(nb.id.clone(), BookmarkOrigin::Local);
                    m.bookmarks.push(nb);
                }
            }
            Resolution::TakeRemote => {
                if let Some(b) = rb.get(id) {
                    if let Some(nb) = sanitize_remote_bookmark(
                        b,
                        &valid_gids,
                        &valid_pids,
                        &m.profile_copy_id,
                        warnings,
                    ) {
                        if hash_bookmark(&nb) != hash_bookmark(b) {
                            m.remote_needs_write = true;
                        }
                        m.bookmark_origins.insert(
                            nb.id.clone(),
                            BookmarkOrigin::Remote {
                                orig_id: b.id.clone(),
                            },
                        );
                        m.bookmarks.push(nb);
                    }
                } else if lb.contains_key(id) {
                    m.deleted_bookmark_ids.push(id.to_string());
                }
            }
            Resolution::KeepBoth => {
                if let Some(local_b) = lb.get(id) {
                    let mut nb = normalize_bookmark_for_sync(local_b);
                    if nb
                        .group_id
                        .as_ref()
                        .is_some_and(|g| !valid_gids.contains(g))
                    {
                        nb.group_id = None;
                    }
                    if nb
                        .profile_id
                        .as_ref()
                        .is_some_and(|p| !valid_pids.contains(p))
                    {
                        nb.profile_id = None;
                    }
                    m.bookmark_origins
                        .insert(nb.id.clone(), BookmarkOrigin::Local);
                    m.bookmarks.push(nb);
                }
                if let Some(remote_b) = rb.get(id) {
                    if let Some(mut copy) = sanitize_remote_bookmark(
                        remote_b,
                        &valid_gids,
                        &valid_pids,
                        &m.profile_copy_id,
                        warnings,
                    ) {
                        copy.id = new_id();
                        copy.last_used_at = None;
                        copy.use_count = 0;
                        m.bookmark_origins.insert(
                            copy.id.clone(),
                            BookmarkOrigin::CopyFromRemote {
                                orig_id: remote_b.id.clone(),
                            },
                        );
                        m.bookmarks.push(copy);
                    }
                }
            }
        }
    }

    // ---- Themes
    let t_res = build_resolution_map(SyncEntityKind::Theme, &plan.actions, &plan.conflicts);
    let lt = by_id(&plan.local_doc.themes, |t| &t.id);
    let rt = remote
        .map(|d| by_id(&d.themes, |t| &t.id))
        .unwrap_or_default();
    let t_ids = union_ids(lt.keys().copied(), rt.keys().copied());
    for id in t_ids {
        match t_res.get(id).copied().unwrap_or(Resolution::KeepLocal) {
            Resolution::KeepLocal => {
                if let Some(t) = lt.get(id) {
                    m.themes.push((*t).clone());
                }
            }
            Resolution::TakeRemote => {
                if let Some(t) = rt.get(id) {
                    if t.is_builtin() || builtin_theme(&t.id).is_some() || !valid_id(&t.id) {
                        warnings.push(format!(
                            "theme {:?} skipped: reserved or invalid id",
                            t.name
                        ));
                        continue;
                    }
                    let mut nt = (*t).clone();
                    scrub_map(&mut nt.extra, &format!("theme {:?}", nt.name), "", warnings);
                    if hash_theme(&nt) != hash_theme(t) {
                        m.remote_needs_write = true;
                    }
                    m.theme_from_remote.insert(nt.id.clone());
                    m.themes.push(nt);
                } else if lt.contains_key(id) {
                    m.deleted_theme_ids.push(id.to_string());
                }
            }
            Resolution::KeepBoth => {
                if let Some(local_t) = lt.get(id) {
                    m.themes.push((*local_t).clone());
                }
                if let Some(remote_t) = rt.get(id) {
                    if remote_t.is_builtin() || builtin_theme(&remote_t.id).is_some() {
                        continue;
                    }
                    let mut copy = (*remote_t).clone();
                    copy.id = new_id();
                    scrub_map(
                        &mut copy.extra,
                        &format!("theme {:?}", copy.name),
                        "",
                        warnings,
                    );
                    m.theme_from_remote.insert(copy.id.clone());
                    m.themes.push(copy);
                }
            }
        }
    }

    // ---- Quick commands
    let q_res = build_resolution_map(SyncEntityKind::QuickCommand, &plan.actions, &plan.conflicts);
    let lq = by_id(&plan.local_doc.quick_commands, |q| &q.id);
    let rq = remote
        .map(|d| by_id(&d.quick_commands, |q| &q.id))
        .unwrap_or_default();
    let q_ids = union_ids(lq.keys().copied(), rq.keys().copied());
    for id in q_ids {
        match q_res.get(id).copied().unwrap_or(Resolution::KeepLocal) {
            Resolution::KeepLocal => {
                if let Some(q) = lq.get(id) {
                    m.quick_commands.push((*q).clone());
                }
            }
            Resolution::TakeRemote => {
                if let Some(q) = rq.get(id) {
                    if let Some(nq) = validate_remote_quick_command(q, warnings) {
                        if hash_quick_command(&nq) != hash_quick_command(q) {
                            m.remote_needs_write = true;
                        }
                        m.quick_from_remote.insert(nq.id.clone());
                        m.quick_commands.push(nq);
                    }
                } else if lq.contains_key(id) {
                    m.deleted_quick_ids.push(id.to_string());
                }
            }
            Resolution::KeepBoth => {
                if let Some(local_q) = lq.get(id) {
                    m.quick_commands.push((*local_q).clone());
                }
                if let Some(remote_q) = rq.get(id) {
                    if let Some(mut copy) = validate_remote_quick_command(remote_q, warnings) {
                        copy.id = new_id();
                        m.quick_copy_ids.insert(copy.id.clone());
                        m.quick_from_remote.insert(copy.id.clone());
                        m.quick_commands.push(copy);
                    }
                }
            }
        }
    }

    // ---- Layouts (after bookmarks so CopyFromRemote bookmark ids can be remapped)
    let mut layout_bm_remap: HashMap<String, String> = HashMap::new();
    for (new_id_val, origin) in &m.bookmark_origins {
        if let BookmarkOrigin::CopyFromRemote { orig_id } = origin {
            layout_bm_remap.insert(orig_id.clone(), new_id_val.clone());
        }
    }
    let l_res = build_resolution_map(SyncEntityKind::Layout, &plan.actions, &plan.conflicts);
    let ll = by_id(&plan.local_doc.layouts, |l| &l.id);
    let rl = remote
        .map(|d| by_id(&d.layouts, |l| &l.id))
        .unwrap_or_default();
    let l_ids = union_ids(ll.keys().copied(), rl.keys().copied());
    for id in l_ids {
        match l_res.get(id).copied().unwrap_or(Resolution::KeepLocal) {
            Resolution::KeepLocal => {
                if let Some(l) = ll.get(id) {
                    m.layouts.push((*l).clone());
                }
            }
            Resolution::TakeRemote => {
                if let Some(l) = rl.get(id) {
                    if let Some(nl) = sanitize_remote_layout(l, &layout_bm_remap, warnings) {
                        if hash_layout(&nl) != hash_layout(l) {
                            m.remote_needs_write = true;
                        }
                        m.layout_from_remote.insert(nl.id.clone());
                        m.layouts.push(nl);
                    }
                } else if ll.contains_key(id) {
                    m.deleted_layout_ids.push(id.to_string());
                }
            }
            Resolution::KeepBoth => {
                if let Some(local_l) = ll.get(id) {
                    m.layouts.push((*local_l).clone());
                }
                if let Some(remote_l) = rl.get(id) {
                    if let Some(mut copy) =
                        sanitize_remote_layout(remote_l, &layout_bm_remap, warnings)
                    {
                        copy.id = new_id();
                        m.layout_copy_ids.insert(copy.id.clone());
                        m.layout_from_remote.insert(copy.id.clone());
                        m.layouts.push(copy);
                    }
                }
            }
        }
    }

    // ---- Pinned remote paths (after bookmarks so CopyFromRemote bookmark ids remap and
    //      any pin referencing a deleted/nonexistent bookmark is pruned).
    let live_bm_ids: HashSet<&str> = m.bookmarks.iter().map(|b| b.id.as_str()).collect();
    let pin_res = build_resolution_map(SyncEntityKind::PinnedPath, &plan.actions, &plan.conflicts);
    let lpin = by_id(&plan.local_doc.pinned_paths, |p| &p.id);
    let rpin = remote
        .map(|d| by_id(&d.pinned_paths, |p| &p.id))
        .unwrap_or_default();
    let pin_ids = union_ids(lpin.keys().copied(), rpin.keys().copied());
    for id in pin_ids {
        match pin_res.get(id).copied().unwrap_or(Resolution::KeepLocal) {
            Resolution::KeepLocal => {
                if let Some(p) = lpin.get(id) {
                    if pinned_paths::bookmark_id_from_host_key(&p.host_key)
                        .is_some_and(|bid| !live_bm_ids.contains(bid))
                    {
                        m.deleted_pinned_path_ids.push(p.id.clone());
                        m.remote_needs_write = true;
                        continue;
                    }
                    m.pinned_paths.push((*p).clone());
                }
            }
            Resolution::TakeRemote => {
                if let Some(p) = rpin.get(id) {
                    if let Some(np) = sanitize_remote_pinned_path(p, &layout_bm_remap, warnings) {
                        if pinned_paths::bookmark_id_from_host_key(&np.host_key)
                            .is_some_and(|bid| !live_bm_ids.contains(bid))
                        {
                            if lpin.contains_key(id) {
                                m.deleted_pinned_path_ids.push(np.id);
                            }
                            m.remote_needs_write = true;
                            continue;
                        }
                        if hash_pinned_path(&np) != hash_pinned_path(p) {
                            m.remote_needs_write = true;
                        }
                        m.pinned_from_remote.insert(np.id.clone());
                        m.pinned_paths.push(np);
                    }
                } else if lpin.contains_key(id) {
                    m.deleted_pinned_path_ids.push(id.to_string());
                }
            }
            Resolution::KeepBoth => {
                if let Some(local_p) = lpin.get(id) {
                    if pinned_paths::bookmark_id_from_host_key(&local_p.host_key)
                        .is_some_and(|bid| !live_bm_ids.contains(bid))
                    {
                        m.deleted_pinned_path_ids.push(local_p.id.clone());
                        m.remote_needs_write = true;
                    } else {
                        m.pinned_paths.push((*local_p).clone());
                    }
                }
                if let Some(remote_p) = rpin.get(id) {
                    if let Some(mut copy) =
                        sanitize_remote_pinned_path(remote_p, &layout_bm_remap, warnings)
                    {
                        if pinned_paths::bookmark_id_from_host_key(&copy.host_key)
                            .is_some_and(|bid| !live_bm_ids.contains(bid))
                        {
                            m.remote_needs_write = true;
                        } else {
                            copy.id = new_id();
                            m.pinned_from_remote.insert(copy.id.clone());
                            m.pinned_paths.push(copy);
                        }
                    }
                }
            }
        }
    }

    // ---- Settings
    let s_res = build_resolution_map(SyncEntityKind::Setting, &plan.actions, &plan.conflicts);
    let ls = normalized_exchanged_settings(&plan.local_doc.settings);
    let rs = remote
        .map(|d| normalized_exchanged_settings(&d.settings))
        .unwrap_or_default();
    let s_keys = union_ids(ls.keys().cloned(), rs.keys().cloned());
    for k in s_keys {
        match s_res.get(&k).copied().unwrap_or(Resolution::KeepLocal) {
            Resolution::KeepLocal | Resolution::KeepBoth => {
                if let Some(v) = ls.get(&k) {
                    m.settings.insert(k, v.clone());
                }
            }
            Resolution::TakeRemote => {
                if let Some(v) = rs.get(&k) {
                    m.setting_from_remote.insert(k.clone());
                    m.settings.insert(k, v.clone());
                } else if ls.contains_key(&k) {
                    m.deleted_setting_keys.push(k);
                }
            }
        }
    }

    m
}

fn sanitize_remote_profile(p: &Profile, warnings: &mut Vec<String>) -> Option<Profile> {
    let label = format!("profile {:?}", crate::util::shown_name(&p.name));
    if !valid_id(&p.id) {
        warnings.push(format!("{label} skipped: invalid id"));
        return None;
    }
    let name = match profiles::clean_name(&p.name) {
        Ok(n) => n,
        Err(e) => {
            warnings.push(format!("{label} skipped: {e}"));
            return None;
        }
    };
    let mut values = p.values.clone();
    scrub_map(&mut values, &label, "", warnings);
    profiles::sanitize_layer(Scope::Profile, &mut values, &label, warnings);
    Some(Profile {
        id: p.id.clone(),
        name,
        sort_order: p.sort_order,
        values,
        created_at: p.created_at,
        updated_at: p.updated_at,
    })
}

fn sanitize_remote_bookmark(
    b: &Bookmark,
    valid_gids: &HashSet<String>,
    valid_pids: &HashSet<String>,
    profile_copy_id: &HashMap<String, String>,
    warnings: &mut Vec<String>,
) -> Option<Bookmark> {
    if !valid_id(&b.id) {
        warnings.push(format!("bookmark {:?} skipped: invalid id", b.title));
        return None;
    }
    let mut nb = normalize_bookmark_for_sync(b);
    scrub_bookmark(&mut nb, warnings);
    crate::env_label::sanitize_extra(&mut nb.extra, &format!("bookmark {:?}", b.title), warnings);
    profiles::sanitize_layer(
        Scope::Connection,
        &mut nb.overrides,
        &format!("bookmark {:?}", b.title),
        warnings,
    );
    if nb
        .group_id
        .as_ref()
        .is_some_and(|g| !valid_gids.contains(g))
    {
        nb.group_id = None;
    }
    nb.profile_id = nb.profile_id.take().and_then(|p| {
        let mapped = profile_copy_id.get(&p).cloned().unwrap_or(p);
        valid_pids.contains(&mapped).then_some(mapped)
    });
    if nb.log.as_ref().is_some_and(|l| l.log_input == Some(true)) {
        if let Some(l) = nb.log.as_mut() {
            l.log_input = None;
        }
    }
    Some(nb)
}

fn validate_remote_quick_command(
    q: &QuickCommand,
    warnings: &mut Vec<String>,
) -> Option<QuickCommand> {
    let shown = crate::util::shown_name(&q.name);
    if !valid_id(&q.id) {
        warnings.push(format!("quick command {shown:?} skipped: invalid id"));
        return None;
    }
    let input = QuickCommandInput {
        name: q.name.clone(),
        text: q.text.clone(),
        enter: q.enter,
        description: q.description.clone(),
        folder: q.folder.clone(),
        bookmark_id: q.bookmark_id.clone(),
    };
    let validated = match input.validated() {
        Ok(v) => Ok(v),
        Err(quick_commands::QuickCommandError::BookmarkInvalid) if input.bookmark_id.is_some() => {
            warnings.push(format!(
                "quick command {shown:?}: scoped bookmark id was invalid and was synced as global"
            ));
            QuickCommandInput {
                bookmark_id: None,
                ..input
            }
            .validated()
        }
        Err(e) => Err(e),
    };
    match validated {
        Ok(v) => Some(QuickCommand {
            id: q.id.clone(),
            name: v.name,
            text: v.text,
            enter: v.enter,
            description: v.description,
            folder: v.folder,
            bookmark_id: v.bookmark_id,
            sort_order: q.sort_order,
            // Imported/synced quick commands NEVER arrive pre-reviewed.
            reviewed: false,
        }),
        Err(e) => {
            warnings.push(format!("quick command {shown:?} skipped: {e}"));
            None
        }
    }
}

fn sanitize_remote_layout(
    l: &SavedLayout,
    bm_remap: &HashMap<String, String>,
    warnings: &mut Vec<String>,
) -> Option<SavedLayout> {
    let shown = crate::util::shown_name(&l.name);
    if !valid_id(&l.id) {
        warnings.push(format!("layout {shown:?} skipped: invalid id"));
        return None;
    }
    let name = match layouts::clean_name(&l.name) {
        Ok(n) => n,
        Err(e) => {
            warnings.push(format!("layout {shown:?} skipped: {e}"));
            return None;
        }
    };
    let mut tree = l.tree.clone();
    tree.remap_bookmarks(bm_remap);
    let (tree, _json) = match layouts::prepare_tree(tree) {
        Ok(v) => v,
        Err(e) => {
            warnings.push(format!("layout {shown:?} skipped: {e}"));
            return None;
        }
    };
    Some(SavedLayout {
        id: l.id.clone(),
        name,
        tree,
        updated_at: l.updated_at,
        // Imported/synced layouts NEVER arrive pre-reviewed.
        reviewed: false,
    })
}

fn sanitize_remote_pinned_path(
    p: &PinnedPath,
    bm_remap: &HashMap<String, String>,
    warnings: &mut Vec<String>,
) -> Option<PinnedPath> {
    let shown = crate::util::shown_name(if p.label.is_empty() {
        &p.path
    } else {
        &p.label
    });
    if !valid_id(&p.id) {
        warnings.push(format!("pinned folder {shown:?} skipped: invalid id"));
        return None;
    }
    let host_key = pinned_paths::remap_host_key(&p.host_key, bm_remap);
    if let Err(e) = pinned_paths::validate_host_key(&host_key) {
        warnings.push(format!("pinned folder {shown:?} skipped: {e}"));
        return None;
    }
    let path = match pinned_paths::normalize_path(&p.path) {
        Ok(v) => v,
        Err(e) => {
            warnings.push(format!("pinned folder {shown:?} skipped: {e}"));
            return None;
        }
    };
    let label = match pinned_paths::validate_label(&p.label) {
        Ok(v) => v,
        Err(e) => {
            warnings.push(format!("pinned folder {shown:?} skipped: {e}"));
            return None;
        }
    };
    Some(PinnedPath {
        id: p.id.clone(),
        host_key,
        path,
        label,
        position: p.position,
        created_at: p.created_at,
    })
}

#[derive(Default)]
struct LocalTxSummary {
    quick_unreviewed: usize,
    keys_to_purge: Vec<SecretKey>,
    /// Of `keys_to_purge`, those this profile proved it owns (had a binding record).
    proven_to_purge: Vec<SecretKey>,
    pinned_vault: bool,
    deleted_profile_ids: Vec<String>,
    default_profile_cleared: bool,
    bookmarks_profile_cleared: usize,
    mutated_pulled: bool,
}

/// Apply local changes inside `tx` (either rolled back for dry-run validation, or committed).
#[allow(clippy::too_many_arguments)]
fn apply_local_tx(
    tx: &Connection,
    m: &mut MergedModel,
    dry_run: bool,
    accepted_secrets: &[(SecretKey, SecretString)],
    secret_store: Option<&dyn SecretStore>,
    mac_key: Option<&crypto::Key>,
    warnings: &mut Vec<String>,
    plan_acc: &mut Plan,
    import_report: &mut ImportReport,
) -> Result<LocalTxSummary> {
    let now = now_ms();
    let mut summary = LocalTxSummary::default();

    // 1. Detach groups/bookmarks before deleting groups so RESTRICT never trips.
    if !m.deleted_group_ids.is_empty() {
        let mut detach_group = tx
            .prepare_cached("UPDATE groups SET parent_id = NULL WHERE id = ?1 OR parent_id = ?1")?;
        let mut sel_bm = tx.prepare_cached("SELECT id, data FROM bookmarks WHERE group_id = ?1")?;
        let mut upd_bm = tx.prepare_cached(
            "UPDATE bookmarks SET group_id = NULL, data = ?2, updated_at = ?3 WHERE id = ?1",
        )?;
        for gid in &m.deleted_group_ids {
            detach_group.execute([gid])?;
            let rows: Vec<(String, String)> = sel_bm
                .query_map([gid], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<std::result::Result<_, _>>()?;
            for (bid, data) in rows {
                if let Ok(Value::Object(mut obj)) = serde_json::from_str::<Value>(&data) {
                    obj.remove("group_id");
                    obj.insert("updated_at".into(), Value::from(now));
                    upd_bm.execute(rusqlite::params![
                        bid,
                        serde_json::to_string(&Value::Object(obj))?,
                        now
                    ])?;
                }
            }
        }
    }

    // 2. Delete bookmarks removed remotely (or resolved to remote delete).
    let mut keys_to_purge: Vec<SecretKey> = Vec::new();
    let mut proven_to_purge: Vec<SecretKey> = Vec::new();
    if !m.deleted_bookmark_ids.is_empty() {
        let del_r = crate::bookmarks::delete_raw(tx, &m.deleted_bookmark_ids)?;
        keys_to_purge.extend(del_r.secret_keys);
        proven_to_purge.extend(del_r.proven_secret_keys);
    }

    // 3. Delete groups.
    if !m.deleted_group_ids.is_empty() {
        let mut del = tx.prepare_cached("DELETE FROM groups WHERE id = ?1")?;
        for gid in &m.deleted_group_ids {
            del.execute([gid])?;
        }
    }

    // 4. Upsert groups pulled from remote (parents first).
    let remote_group_ids: HashSet<&str> = m
        .groups
        .iter()
        .filter(|g| m.remote_groups_from_remote.contains(&g.id))
        .map(|g| g.id.as_str())
        .collect();
    let mut pending_groups: Vec<Group> = m
        .groups
        .iter()
        .filter(|g| m.remote_groups_from_remote.contains(&g.id))
        .cloned()
        .collect();
    let mut written_groups: HashSet<String> = HashSet::new();
    while !pending_groups.is_empty() {
        let before = pending_groups.len();
        let mut next = Vec::new();
        for mut g in pending_groups {
            let parent_ready = match &g.parent_id {
                None => true,
                Some(p) => !remote_group_ids.contains(p.as_str()) || written_groups.contains(p),
            };
            if !parent_ready {
                next.push(g);
                continue;
            }
            if g.created_at == 0 {
                g.created_at = now;
            }
            if g.updated_at == 0 {
                g.updated_at = now;
            }
            if get_group_raw(tx, &g.id)?.is_some() {
                update_group_raw(tx, &g)?;
            } else {
                insert_group_raw(tx, &g)?;
            }
            written_groups.insert(g.id.clone());
        }
        if next.len() == before {
            for mut g in next {
                g.parent_id = None;
                if let Some(mg) = m.groups.iter_mut().find(|mg| mg.id == g.id) {
                    mg.parent_id = None;
                }
                summary.mutated_pulled = true;
                if get_group_raw(tx, &g.id)?.is_some() {
                    update_group_raw(tx, &g)?;
                } else {
                    insert_group_raw(tx, &g)?;
                }
            }
            break;
        }
        pending_groups = next;
    }

    // 5. Delete profiles removed remotely.
    for pid in &m.deleted_profile_ids {
        if tx
            .prepare_cached("DELETE FROM profiles WHERE id = ?1")?
            .execute([pid])?
            > 0
        {
            let rows: Vec<(String, String)> = {
                let mut st =
                    tx.prepare_cached("SELECT id, data FROM bookmarks WHERE profile_id = ?1")?;
                let v = st
                    .query_map([pid], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<std::result::Result<_, _>>()?;
                v
            };
            let mut upd = tx.prepare_cached(
                "UPDATE bookmarks SET profile_id = NULL, data = ?2, updated_at = ?3 WHERE id = ?1",
            )?;
            let mut clear_col =
                tx.prepare_cached("UPDATE bookmarks SET profile_id = NULL WHERE id = ?1")?;
            for (bid, data) in rows {
                let Ok(Value::Object(mut obj)) = serde_json::from_str::<Value>(&data) else {
                    clear_col.execute([&bid])?;
                    continue;
                };
                if obj.get("profile_id").and_then(Value::as_str) != Some(pid.as_str()) {
                    clear_col.execute([&bid])?;
                    continue;
                }
                obj.remove("profile_id");
                obj.insert("updated_at".into(), Value::from(now));
                upd.execute(rusqlite::params![
                    bid,
                    serde_json::to_string(&Value::Object(obj))?,
                    now
                ])?;
                summary.bookmarks_profile_cleared += 1;
            }
            drop(clear_col);
            drop(upd);
            let stored: Option<String> = crate::theme::optional(
                tx.prepare_cached("SELECT value FROM settings WHERE key = 'default_profile_id'")?
                    .query_row([], |r| r.get(0)),
            )?;
            if stored
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .is_some_and(|v| v.as_str() == Some(pid.as_str()))
            {
                tx.prepare_cached("DELETE FROM settings WHERE key = 'default_profile_id'")?
                    .execute([])?;
                plan_acc.settings_changed.push("default_profile_id".into());
                summary.default_profile_cleared = true;
            }
            summary.deleted_profile_ids.push(pid.clone());
        }
    }

    // 6. Insert/update profiles pulled from remote (preserving local_path keys!).
    let mut pruned_profiles: HashSet<String> = HashSet::new();
    for p in &mut m.profiles {
        if !m.profile_from_remote.contains(&p.id) {
            continue;
        }
        let existing = profiles::get_raw(tx, &p.id)?;
        let mut values = p.values.clone();
        if let Some(cur) = &existing {
            for (k, v) in &cur.values {
                if registry::find(k).is_some_and(|i| i.local_path) && !values.contains_key(k) {
                    values.insert(k.clone(), v.clone());
                }
            }
        }
        let mut name = p.name.clone();
        if !m.names_resolved
            && profiles::id_by_name(tx, &name, existing.as_ref().map(|e| e.id.as_str()))?.is_some()
        {
            name = copy_profile_name(tx, &name, existing.as_ref().map(|e| e.id.as_str()))?;
            p.name = name.clone();
            m.remote_needs_write = true;
            summary.mutated_pulled = true;
        }
        if let Some(mut cur) = existing {
            cur.name = name;
            cur.values = values;
            cur.sort_order = p.sort_order;
            cur.updated_at = now;
            profiles::update_content_raw(tx, &cur)?;
        } else {
            if profiles::count(tx)? >= profiles::MAX_PROFILES {
                let msg = format!("profile {:?} skipped: limit reached", p.name);
                if dry_run {
                    m.dry_run_warnings.push(msg);
                } else {
                    warnings.push(msg);
                }
                pruned_profiles.insert(p.id.clone());
                summary.mutated_pulled = true;
                continue;
            }
            profiles::insert_raw(
                tx,
                &Profile {
                    id: p.id.clone(),
                    name,
                    sort_order: profiles::next_order_raw(tx)?,
                    values,
                    created_at: if p.created_at > 0 { p.created_at } else { now },
                    updated_at: now,
                },
            )?;
        }
        plan_acc.profiles_changed.push(p.id.clone());
    }
    if !pruned_profiles.is_empty() {
        m.profiles.retain(|p| !pruned_profiles.contains(&p.id));
        m.profile_from_remote
            .retain(|id| !pruned_profiles.contains(id));
        for b in &mut m.bookmarks {
            if b.profile_id
                .as_ref()
                .is_some_and(|pid| pruned_profiles.contains(pid))
            {
                b.profile_id = None;
            }
        }
    }

    // 7. Update any local bookmark whose group_id or profile_id was deleted, and insert/update remote bookmarks.
    for b in &mut m.bookmarks {
        match m.bookmark_origins.get(&b.id) {
            Some(BookmarkOrigin::Local) => {
                // Ensure deleted group/profile references don't linger in SQLite.
                if let Some(cur) = get_raw(tx, &b.id)? {
                    if cur.group_id != b.group_id || cur.profile_id != b.profile_id {
                        let mut updated = cur.clone();
                        updated.group_id = b.group_id.clone();
                        updated.profile_id = b.profile_id.clone();
                        update_raw_with_stored(tx, &updated, Some(&cur.overrides))?;
                    }
                }
            }
            Some(BookmarkOrigin::Remote { .. }) | Some(BookmarkOrigin::CopyFromRemote { .. }) => {
                let is_copy = matches!(
                    m.bookmark_origins.get(&b.id),
                    Some(BookmarkOrigin::CopyFromRemote { .. })
                );
                let mut nb = b.clone();
                if nb.created_at == 0 {
                    nb.created_at = now;
                }
                if nb.updated_at == 0 {
                    nb.updated_at = now;
                }
                if is_copy && !m.names_resolved {
                    nb.title = copy_name(tx, "bookmarks", "title", &nb.title)?;
                    b.title = nb.title.clone();
                }
                let existing = get_raw(tx, &nb.id)?;
                if let Some(old) = &existing {
                    nb.created_at = old.created_at;
                    nb.last_used_at = old.last_used_at;
                    nb.use_count = old.use_count;
                    update_raw_with_stored(tx, &nb, Some(&old.overrides))?;
                    unbind_changed_destination(tx, old, &nb, plan_acc, import_report)?;
                } else {
                    insert_raw(tx, &nb)?;
                }
            }
            None => {}
        }
    }

    // 8. Themes
    if !m.deleted_theme_ids.is_empty() {
        let mut del = tx.prepare_cached("DELETE FROM themes WHERE id = ?1")?;
        for tid in &m.deleted_theme_ids {
            del.execute([tid])?;
        }
    }
    for t in &mut m.themes {
        if !m.theme_from_remote.contains(&t.id) {
            continue;
        }
        let exists = tx
            .prepare_cached("SELECT 1 FROM themes WHERE id = ?1")?
            .query_row([&t.id], |_| Ok(()))
            .is_ok();
        if !m.names_resolved {
            let name_taken: i64 = tx
                .prepare_cached("SELECT COUNT(*) FROM themes WHERE name = ?1 AND id != ?2")?
                .query_row(rusqlite::params![&t.name, &t.id], |r| r.get(0))?;
            if name_taken > 0 {
                t.name = copy_name(tx, "themes", "name", &t.name)?;
                summary.mutated_pulled = true;
            }
        }
        insert_theme(tx, t, exists)?;
    }

    // 9. Quick commands (SECURITY INVARIANT: new/changed items MUST stay unreviewed!)
    if !m.deleted_quick_ids.is_empty() {
        let mut del = tx.prepare_cached("DELETE FROM quick_commands WHERE id = ?1")?;
        for qid in &m.deleted_quick_ids {
            del.execute([qid])?;
        }
    }
    let mut quick_touched = Vec::new();
    for q in &mut m.quick_commands {
        if !m.quick_from_remote.contains(&q.id) {
            continue;
        }
        let is_copy = m.quick_copy_ids.contains(&q.id) && !m.names_resolved;
        if let Some(ref bid) = q.bookmark_id {
            if !quick_commands::bookmark_exists_raw(tx, bid)? {
                let shown = crate::util::shown_name(&q.name);
                let msg = format!(
                    "quick command {shown:?}: scoped bookmark was not found and was synced as global"
                );
                if dry_run {
                    m.dry_run_warnings.push(msg);
                } else {
                    warnings.push(msg);
                }
                q.bookmark_id = None;
                summary.mutated_pulled = true;
            }
        }
        let input = QuickCommandInput {
            name: if is_copy {
                quick_commands::copy_name(tx, &q.name)?
            } else {
                q.name.clone()
            },
            text: q.text.clone(),
            enter: q.enter,
            description: q.description.clone(),
            folder: q.folder.clone(),
            bookmark_id: q.bookmark_id.clone(),
        };
        q.name = input.name.clone();
        if let Some(_old) = quick_commands::get_raw(tx, &q.id)? {
            quick_commands::update_raw(tx, &q.id, &input)?;
        } else {
            let n = QuickCommand {
                id: q.id.clone(),
                name: input.name,
                text: input.text,
                enter: input.enter,
                description: input.description,
                folder: input.folder,
                bookmark_id: input.bookmark_id,
                sort_order: quick_commands::next_order_raw(tx)?,
                reviewed: false,
            };
            quick_commands::insert_raw(tx, &n, false)?;
        }
        quick_touched.push(q.id.clone());
    }
    let mut quick_unreviewed = 0usize;
    for qid in &quick_touched {
        if quick_commands::get_raw(tx, qid)?.is_some_and(|q| !q.reviewed) {
            quick_unreviewed += 1;
        }
    }

    // 9b. Layouts (SECURITY INVARIANT: new/changed layouts NEVER arrive pre-reviewed!)
    if !m.deleted_layout_ids.is_empty() {
        let mut del = tx.prepare_cached("DELETE FROM layouts WHERE id = ?1")?;
        for lid in &m.deleted_layout_ids {
            del.execute([lid])?;
        }
    }
    let mut pruned_layouts: HashSet<String> = HashSet::new();
    for l in &mut m.layouts {
        if !m.layout_from_remote.contains(&l.id) {
            continue;
        }
        let Ok((tree, json)) = layouts::prepare_tree(l.tree.clone()) else {
            let msg = format!(
                "layout {:?} skipped: invalid layout tree",
                crate::util::shown_name(&l.name)
            );
            if dry_run {
                m.dry_run_warnings.push(msg);
            } else {
                warnings.push(msg);
            }
            pruned_layouts.insert(l.id.clone());
            summary.mutated_pulled = true;
            continue;
        };
        l.tree = tree;
        let existing = layouts::get_raw(tx, &l.id)?;
        if existing.is_none() && layouts::count_raw(tx)? >= layouts::MAX_LAYOUTS {
            let msg = format!(
                "layout {:?} skipped: limit reached",
                crate::util::shown_name(&l.name)
            );
            if dry_run {
                m.dry_run_warnings.push(msg);
            } else {
                warnings.push(msg);
            }
            pruned_layouts.insert(l.id.clone());
            summary.mutated_pulled = true;
            continue;
        }
        let is_copy = m.layout_copy_ids.contains(&l.id) && !m.names_resolved;
        let name_taken = !m.names_resolved
            && layouts::name_taken_by_other(tx, &l.name, existing.as_ref().map(|e| e.id.as_str()))?;
        if is_copy || name_taken {
            l.name = layouts::copy_name(tx, &l.name, existing.as_ref().map(|e| e.id.as_str()))?;
            if name_taken {
                m.remote_needs_write = true;
                summary.mutated_pulled = true;
            }
        }
        let updated_at = if l.updated_at > 0 { l.updated_at } else { now };
        if existing.is_some() {
            layouts::update_imported_raw(tx, &l.id, &l.name, &json, updated_at)?;
        } else {
            layouts::insert_raw(tx, l, &json, false)?;
        }
    }
    if !pruned_layouts.is_empty() {
        m.layouts.retain(|l| !pruned_layouts.contains(&l.id));
        m.layout_from_remote
            .retain(|id| !pruned_layouts.contains(id));
    }

    // 9c. Pinned remote paths (resolve UNIQUE(host_key, path) collisions cleanly so local SQLite
    //     and remote `out_doc` converge identically).
    if !m.deleted_pinned_path_ids.is_empty() {
        let mut del = tx.prepare_cached("DELETE FROM pinned_paths WHERE id = ?1")?;
        for pid in &m.deleted_pinned_path_ids {
            del.execute([pid])?;
        }
    }
    let mut pruned_pins: HashSet<String> = HashSet::new();
    let mut keep_local_pins: HashSet<String> = HashSet::new();
    for p in &mut m.pinned_paths {
        if !m.pinned_from_remote.contains(&p.id) {
            continue;
        }
        let existing_by_id = pinned_paths::get_raw(tx, &p.id)?;
        let existing_by_pair = pinned_paths::get_by_host_and_path_raw(tx, &p.host_key, &p.path)?;
        match (&existing_by_id, &existing_by_pair) {
            (None, Some(_)) => {
                // Another pin already holds this (host_key, path): deduplicate cleanly.
                pruned_pins.insert(p.id.clone());
                m.remote_needs_write = true;
            }
            (Some(_), Some(other)) if other.id != p.id => {
                tx.prepare_cached("DELETE FROM pinned_paths WHERE id = ?1")?
                    .execute([&p.id])?;
                if !m.deleted_pinned_path_ids.contains(&p.id) {
                    m.deleted_pinned_path_ids.push(p.id.clone());
                }
                pruned_pins.insert(p.id.clone());
                m.remote_needs_write = true;
            }
            (Some(old), _) => {
                if old.host_key != p.host_key
                    && pinned_paths::count_for_host_raw(tx, &p.host_key)?
                        >= pinned_paths::MAX_PINS_PER_HOST
                {
                    let msg = format!(
                        "pinned folder {:?} skipped: limit reached",
                        crate::util::shown_name(if p.label.is_empty() {
                            &p.path
                        } else {
                            &p.label
                        })
                    );
                    if dry_run {
                        m.dry_run_warnings.push(msg);
                    } else {
                        warnings.push(msg);
                    }
                    *p = old.clone();
                    keep_local_pins.insert(p.id.clone());
                    m.remote_needs_write = true;
                    continue;
                }
                pinned_paths::update_raw(tx, p)?;
            }
            (None, None) => {
                if pinned_paths::count_for_host_raw(tx, &p.host_key)?
                    >= pinned_paths::MAX_PINS_PER_HOST
                    || pinned_paths::count_all_raw(tx)? >= pinned_paths::MAX_PINS_TOTAL
                {
                    let msg = format!(
                        "pinned folder {:?} skipped: limit reached",
                        crate::util::shown_name(if p.label.is_empty() {
                            &p.path
                        } else {
                            &p.label
                        })
                    );
                    if dry_run {
                        m.dry_run_warnings.push(msg);
                    } else {
                        warnings.push(msg);
                    }
                    pruned_pins.insert(p.id.clone());
                    m.remote_needs_write = true;
                    continue;
                }
                if p.created_at <= 0 {
                    p.created_at = now;
                }
                if p.position < 0 {
                    p.position = pinned_paths::next_position_raw(tx, &p.host_key)?;
                }
                pinned_paths::insert_raw(tx, p)?;
            }
        }
    }
    if !pruned_pins.is_empty() {
        m.pinned_paths.retain(|p| !pruned_pins.contains(&p.id));
        m.pinned_from_remote.retain(|id| !pruned_pins.contains(id));
    }
    if !keep_local_pins.is_empty() {
        m.pinned_from_remote
            .retain(|id| !keep_local_pins.contains(id));
    }

    // 10. Settings (ONLY exchanged portable settings!)
    for k in &m.deleted_setting_keys {
        if is_exchanged(k)
            && tx
                .prepare_cached("DELETE FROM settings WHERE key = ?1")?
                .execute([k])?
                > 0
        {
            plan_acc.settings_changed.push(k.clone());
        }
    }
    if !m.setting_from_remote.is_empty() {
        let current = crate::settings::settings_map_on(tx)?;
        let base = AppSettings::from_map(current.clone());
        let base_map = match serde_json::to_value(&base)? {
            Value::Object(o) => o,
            _ => Map::new(),
        };
        for k in m.setting_from_remote.iter().cloned().collect::<Vec<_>>() {
            if !is_exchanged(&k) {
                continue;
            }
            let Some(raw_val) = m.settings.get(&k).cloned() else {
                continue;
            };
            let cleaned_val = if k == crate::env_label::SETTING_KEY {
                match crate::env_label::clean_list(&raw_val, warnings) {
                    Some(c) => {
                        if c != raw_val {
                            summary.mutated_pulled = true;
                        }
                        c
                    }
                    None => {
                        warnings.push(format!("setting {k:?} skipped: invalid label list"));
                        continue;
                    }
                }
            } else if crate::settings_registry::is_extra_key(&k) {
                if crate::settings_registry::find(&k)
                    .is_some_and(|info| !info.check_value(&raw_val))
                {
                    warnings.push(format!("setting {k:?} skipped: invalid value"));
                    continue;
                }
                raw_val
            } else {
                raw_val
            };
            let mut probe = base_map.clone();
            probe.insert(k.clone(), cleaned_val.clone());
            let valid = serde_json::from_value::<AppSettings>(Value::Object(probe))
                .map_err(|e| e.to_string())
                .and_then(|s| s.validate());
            if let Err(why) = valid {
                warnings.push(format!("setting {k:?} skipped: {why}"));
                continue;
            }
            tx.prepare_cached(
                "INSERT INTO settings(key, value, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            )?
            .execute(rusqlite::params![k, serde_json::to_string(&cleaned_val)?, now])?;
            m.settings.insert(k.clone(), cleaned_val);
            plan_acc.settings_changed.push(k);
        }
    }

    // 11. Vault secrets & destination bindings
    let mut pinned_vault = false;
    if !dry_run {
        let vault = secret_store.and_then(|s| s.in_database_vault());
        for (key, val) in accepted_secrets {
            if let Some(vt) = vault {
                pinned_vault |= vt.set_on(tx, key, val)?;
            }
            if let (Some(b), Some(mk)) = (get_raw(tx, &key.owner)?, mac_key) {
                crate::binding::bind_on(tx, &b, key, val, mk)?;
            }
        }
    }
    keys_to_purge.extend(plan_acc.unbound.iter().cloned());
    proven_to_purge.extend(plan_acc.proven_unbound.iter().cloned());

    summary.quick_unreviewed = quick_unreviewed;
    summary.keys_to_purge = keys_to_purge;
    summary.proven_to_purge = proven_to_purge;
    summary.pinned_vault = pinned_vault;
    Ok(summary)
}

/// The slots a sync pushes, pulls, and leaves deleted here.
struct SlotSets<'a> {
    push: &'a BTreeSet<SecretKey>,
    pull: &'a BTreeSet<SecretKey>,
    kept_deleted: &'a BTreeSet<SecretKey>,
}

fn collect_accepted_remote_secrets(
    sets: SlotSets<'_>,
    m: &MergedModel,
    remote_secrets: &[Imported],
    store: &Store,
    secret_store: Option<&dyn SecretStore>,
    warnings: &mut Vec<String>,
) -> Result<Vec<(SecretKey, SecretString, Option<String>)>> {
    let (eff_push, eff_pull, kept_deleted) = (sets.push, sets.pull, sets.kept_deleted);
    if remote_secrets.is_empty() {
        return Ok(Vec::new());
    }
    // Map original remote bookmark ID -> list of final bookmark references that receive its secrets.
    let mut targets_by_orig: HashMap<&str, Vec<(&Bookmark, bool)>> = HashMap::new();
    for b in &m.bookmarks {
        match m.bookmark_origins.get(&b.id) {
            Some(BookmarkOrigin::Remote { orig_id })
            | Some(BookmarkOrigin::CopyFromRemote { orig_id }) => {
                targets_by_orig
                    .entry(orig_id.as_str())
                    .or_default()
                    .push((b, false));
            }
            Some(BookmarkOrigin::Local) => {
                targets_by_orig
                    .entry(b.id.as_str())
                    .or_default()
                    .push((b, true));
            }
            None => {}
        }
    }
    let mut accepted = Vec::new();
    let mut refused = 0usize;
    for (k, v, file_dest) in remote_secrets {
        let Some(targets) = targets_by_orig.get(k.owner.as_str()) else {
            continue;
        };
        for &(b, is_local_origin) in targets {
            let new_key = SecretKey::new(&b.id, &k.slot);
            if !secret_keys_for_bookmark(b).contains(&new_key) {
                continue;
            }
            if !is_local_origin && eff_push.contains(&new_key) {
                // Only this computer changed it since the last sync with passwords: the
                // pulled bookmark keeps it.
                continue;
            }
            if is_local_origin {
                let pull_explicit = eff_pull.contains(&new_key);
                let missing_locally = match secret_store {
                    Some(sec) => {
                        matches!(
                            store.read_secret(sec, &new_key, Some(b))?,
                            SecretRead::Absent
                        )
                    }
                    None => false,
                };
                if !pull_explicit && (!missing_locally || kept_deleted.contains(&new_key)) {
                    continue;
                }
            }
            if let Some(want) = crate::binding::binding_for(b, &new_key) {
                if file_dest.as_deref() != Some(want.as_str()) {
                    refused += 1;
                    continue;
                }
            }
            accepted.push((new_key, v.clone(), file_dest.clone()));
        }
    }
    if refused > 0 {
        warnings.push(format!(
            "{refused} secret(s) not imported: destination did not match the bookmark"
        ));
    }
    Ok(accepted)
}

fn check_lock(
    include_secrets: bool,
    lock_tok: Option<&LockToken>,
) -> std::result::Result<(), SyncError> {
    if include_secrets && !lock_tok.is_some_and(LockToken::is_current) {
        return Err(SyncError::Store(Error::VaultLocked));
    }
    Ok(())
}

fn check_local_unchanged(
    store: &Store,
    plan: &SyncPlan,
    secret_store: Option<&dyn SecretStore>,
) -> std::result::Result<(), SyncError> {
    let cur_doc = store.with_read_tx(|tx| export_doc_on(tx))?;
    if compute_baseline(&cur_doc) != plan.local_hashes {
        return Err(SyncError::LocalChangedDuringReview);
    }
    if plan.include_secrets {
        if let (Some(expected_digest), Some(sec)) = (plan.local_secret_digest, secret_store) {
            let cur_digest = compute_local_secret_digest(
                store,
                sec,
                &cur_doc.bookmarks,
                &plan.secret_cmp_nonce,
            )?;
            if cur_digest != expected_digest {
                return Err(SyncError::LocalChangedDuringReview);
            }
        }
    }
    Ok(())
}

/// Classify a failure that happens after `apply_sync` wrote the shared file. A locked vault and a
/// "changed during review" keep their own errors, so callers keep treating them as a quiet
/// "unlock" or "retry": the next prepare simply shows the remote changes as pulls, so nothing is
/// hidden from the user. Anything else becomes [`Error::RemoteUpdatedLocalFailed`], which tells the
/// user the shared file changed and this computer did not.
fn wrap_local_failure(remote_written: bool, e: SyncError) -> SyncError {
    let keep = matches!(
        e,
        SyncError::LocalChangedDuringReview
            | SyncError::RemoteChangedDuringReview
            | SyncError::Store(
                Error::VaultLocked | Error::VaultNotInitialised | Error::VaultChanged
            )
    );
    if !remote_written || keep {
        return e;
    }
    let cause = match &e {
        SyncError::Store(inner) => short_cause(inner),
        other => clean_cause(&other.to_string()),
    };
    SyncError::Store(Error::RemoteUpdatedLocalFailed { cause })
}

/// The apply failed with `cause` after writing synced values into the external secret store: put
/// the previous values back. When that fails too, say which bookmarks need their password again
/// ([`SyncError::KeychainRestoreFailed`]) instead of dropping the result.
fn after_keychain_undo(
    store: &Store,
    sec: &dyn SecretStore,
    undo: Vec<(SecretKey, Option<SecretString>)>,
    merged: &MergedModel,
    cause: SyncError,
) -> SyncError {
    let failed = restore_external_secrets(sec, undo);
    if failed.is_empty() {
        return cause;
    }
    let mut bookmarks: Vec<String> = Vec::new();
    for k in &failed {
        if crate::binding::is_meta_owner(&k.owner) {
            // An internal key (the sync passphrase, the AI key), not a bookmark.
            if !bookmarks.iter().any(|t| t == "internal key") {
                bookmarks.push("internal key".into());
            }
            continue;
        }
        let title = merged
            .bookmarks
            .iter()
            .find(|b| b.id == k.owner)
            .map(|b| b.title.clone())
            .or_else(|| store.get_bookmark(&k.owner).ok().map(|b| b.title))
            .unwrap_or_else(|| k.owner.clone());
        if !bookmarks.contains(&title) {
            bookmarks.push(title);
        }
    }
    SyncError::KeychainRestoreFailed {
        cause: clean_cause(&cause.to_string()),
        keys: failed,
        bookmarks,
    }
}

/// Serialises every `apply_sync` in this process. The background auto-sync worker and a manual
/// sync both write the same database, sync file and `sync-state.json`; a second apply waits for
/// the first and then fails its own optimistic checks (`*ChangedDuringReview`) if it was planned
/// before the first one finished, instead of interleaving with it.
static APPLY_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Test-only fault injection for [`apply_sync`]: each fault fires once, on the thread that set it.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApplyFault {
    /// The local database transaction fails after the remote file was written.
    LocalCommit,
    /// The transaction finds the vault locked after the remote file was written.
    LocalCommitLocked,
    /// The transaction finds local data changed after the remote file was written.
    LocalCommitChanged,
    /// Re-reading the local store for the new baseline fails after the commit.
    PostCommitExport,
}

#[cfg(test)]
thread_local! {
    static APPLY_FAULT: std::cell::Cell<Option<ApplyFault>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn fault_hit(f: ApplyFault) -> bool {
    APPLY_FAULT.with(|c| {
        if c.get() == Some(f) {
            c.set(None);
            true
        } else {
            false
        }
    })
}

/// Apply the reviewed [`SyncPlan`]:
/// 1. Pre-check optimistic concurrency stamp on the remote file and local DB baseline.
/// 2. Dry-run validate all local database changes (and resolve deterministic copy names).
/// 3. Encrypt the merged remote bundle (if remote needs update) in memory, preserving remote
///    secrets when `include_secrets == false` or local secrets are `Absent`.
/// 4. Re-check remote file stamp, local DB baseline, and `LockToken` right before atomic remote write.
/// 5. Write external secrets (with undo log) and commit local DB atomically.
/// 6. Update `<data_dir>/sync-state.json` with the new baseline.
pub fn apply_sync(
    store: &Store,
    plan: &SyncPlan,
    passphrase: &str,
    secret_store: Option<&dyn SecretStore>,
    lock_tok: Option<LockToken>,
) -> std::result::Result<SyncOutcome, SyncError> {
    let _apply_guard = APPLY_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::secrets::warm_resolver();
    if passphrase.is_empty() {
        return Err(SyncError::EmptyPassphrase);
    }
    if let Some(db) = store.path() {
        if is_live_database(&plan.sync_path, db) {
            return Err(SyncError::LiveDatabase);
        }
    }
    if plan.include_secrets {
        check_lock(true, lock_tok.as_ref())?;
        if let Some(sec) = secret_store {
            check_secret_store_ready(sec)?;
            if let Some(vt) = sec.in_database_vault() {
                if !vt.same_store(store) {
                    return Err(SyncError::Store(Error::Invalid(
                        "the secret vault belongs to a different database handle".into(),
                    )));
                }
            } else if sec.kind() == BackendKind::Vault {
                return Err(SyncError::Store(Error::Invalid(
                    "a vault must belong to this database".into(),
                )));
            }
        } else {
            return Err(SyncError::Store(Error::VaultLocked));
        }
    }

    // 1. Pre-check remote stamp and local DB concurrency guard before doing crypto or DB work.
    check_remote_stamp(&plan.sync_path, plan.expected_remote.as_ref())?;
    check_local_unchanged(store, plan, secret_store)?;

    let mut warnings = Vec::new();
    let mut merged = build_merged_model(plan, &mut warnings);
    let (eff_push, eff_pull) = plan.effective_secret_sets();

    let remote_secrets = match (
        plan.include_secrets,
        plan.remote_doc.as_ref().and_then(|d| d.secrets.as_ref()),
    ) {
        (true, Some(enc)) => decrypt_secrets(enc, passphrase)?,
        _ => Vec::new(),
    };
    let accepted_with_dest = collect_accepted_remote_secrets(
        SlotSets {
            push: &eff_push,
            pull: &eff_pull,
            kept_deleted: &plan.secrets_kept_deleted,
        },
        &merged,
        &remote_secrets,
        store,
        secret_store,
        &mut warnings,
    )?;
    let accepted_secrets: Vec<(SecretKey, SecretString)> = accepted_with_dest
        .iter()
        .map(|(k, v, _)| (k.clone(), v.clone()))
        .collect();

    // 2. Dry-run validate all local SQLite writes and deterministically resolve copy/collision
    //    names (and pulled-item transforms) on `merged` BEFORE building `out_doc` so remote
    //    and SQLite match identically.
    let dry_mutated_pulled = store.with_tx_rollback(|tx| {
        let mut dry_warnings = Vec::new();
        let mut dry_plan = Plan::default();
        let mut dry_rep = ImportReport {
            dry_run: true,
            ..Default::default()
        };
        let dry_summary = apply_local_tx(
            tx,
            &mut merged,
            true,
            &[],
            None,
            None,
            &mut dry_warnings,
            &mut dry_plan,
            &mut dry_rep,
        )?;
        Ok(dry_summary.mutated_pulled)
    })?;
    if dry_mutated_pulled {
        merged.remote_needs_write = true;
    }
    merged.names_resolved = true;
    warnings.extend(merged.dry_run_warnings.iter().cloned());

    // 3. Prepare encrypted remote payload if remote needs to be written.
    let now = now_ms();
    let mut secrets_exported = 0usize;
    // What the shared file holds for each password after this sync (keyed hashes), when the sync
    // includes passwords: the slots whose local value matches are the ones that were synced.
    let pw_key = plan.pw_key.as_ref().filter(|_| plan.include_secrets);
    let mut synced_macs: HashMap<String, String> = HashMap::new();
    let envelope_bytes: Option<Vec<u8>> = if merged.remote_needs_write {
        let mut out_doc = ExportDoc::empty();
        out_doc.exported_at = now;
        out_doc.groups = merged.groups.clone();
        out_doc.bookmarks = merged.bookmarks.clone();
        out_doc.profiles = merged.profiles.clone();
        for p in &mut out_doc.profiles {
            profiles::strip_local_paths(&mut p.values);
        }
        out_doc.themes = merged.themes.clone();
        out_doc.quick_commands = merged.quick_commands.clone();
        out_doc.layouts = merged.layouts.clone();
        out_doc.pinned_paths = merged.pinned_paths.clone();
        out_doc.settings = merged.settings.clone();

        if plan.include_secrets {
            check_lock(true, lock_tok.as_ref())?;
            if let Some(sec) = secret_store {
                let mut export_items: Vec<Imported> = Vec::new();
                // Index accepted remote secrets by (owner, slot) for remote/pulled/missing secrets.
                let mut from_remote_map: HashMap<(&str, &str), (&SecretString, &Option<String>)> =
                    HashMap::new();
                for (k, v, d) in &accepted_with_dest {
                    from_remote_map.insert((k.owner.as_str(), k.slot.as_str()), (v, d));
                }
                for b in &out_doc.bookmarks {
                    let is_remote = matches!(
                        merged.bookmark_origins.get(&b.id),
                        Some(BookmarkOrigin::Remote { .. } | BookmarkOrigin::CopyFromRemote { .. })
                    );
                    for key in secret_keys_for_bookmark(b) {
                        let local_wins = eff_push.contains(&key);
                        if (is_remote && !local_wins) || eff_pull.contains(&key) {
                            if let Some((v, d)) = from_remote_map
                                .get(&(key.owner.as_str(), key.slot.as_str()))
                                .copied()
                            {
                                export_items.push((key, v.clone(), d.clone()));
                            }
                        } else {
                            match store.read_secret(sec, &key, Some(b))? {
                                SecretRead::Value(v) => {
                                    let dest = crate::binding::binding_for(b, &key);
                                    export_items.push((key, v, dest));
                                }
                                SecretRead::Absent => {
                                    if let Some((v, d)) = from_remote_map
                                        .get(&(key.owner.as_str(), key.slot.as_str()))
                                        .copied()
                                    {
                                        export_items.push((key, v.clone(), d.clone()));
                                    } else if plan.secrets_kept_deleted.contains(&key) {
                                        // Deleted here, kept in the file (not imported here, so
                                        // not in the map above): a rewrite for another reason
                                        // must carry it, or the next computer pushes it back.
                                        if let Some((_, v, d)) =
                                            remote_secrets.iter().find(|(k, _, _)| k == &key)
                                        {
                                            export_items.push((key, v.clone(), d.clone()));
                                        }
                                    }
                                }
                                SecretRead::Unbound | SecretRead::Unrecorded => {}
                            }
                        }
                    }
                }
                check_lock(true, lock_tok.as_ref())?;
                secrets_exported = export_items.len();
                if let Some(pk) = &pw_key {
                    for (k, v, _) in &export_items {
                        if let Ok(m) = password_mac(pk, k, v) {
                            synced_macs.insert(pw_slot_id(k), m);
                        }
                    }
                }
                out_doc.secrets = Some(encrypt_secrets(&export_items, passphrase, plan.kdf)?);
            }
        } else if let Some(rem_sec) = plan.remote_doc.as_ref().and_then(|d| d.secrets.as_ref()) {
            // Preserve encrypted remote secrets for still-present bookmarks so a device with
            // `include_secrets = false` never wipes passwords pushed by another device.
            let present_bookmark_ids: HashSet<&str> =
                out_doc.bookmarks.iter().map(|b| b.id.as_str()).collect();
            let mut preserved = rem_sec.clone();
            preserved
                .entries
                .retain(|e| present_bookmark_ids.contains(e.owner.as_str()));
            if !preserved.entries.is_empty() {
                out_doc.secrets = Some(preserved);
            }
        }
        let env = seal_envelope(
            &out_doc,
            plan.next_revision,
            now,
            &plan.device_id,
            passphrase,
            plan.kdf,
        )?;
        Some(serde_json::to_vec_pretty(&env).map_err(Error::from)?)
    } else {
        // The file stays as it is, so it holds what it held.
        if let Some(pk) = &pw_key {
            for (k, v, _) in &remote_secrets {
                if let Ok(m) = password_mac(pk, k, v) {
                    synced_macs.insert(pw_slot_id(k), m);
                }
            }
        }
        None
    };

    // 4. Prepare mac_key for vault / bindings if accepting secrets.
    check_lock(plan.include_secrets, lock_tok.as_ref())?;
    let mac_key = if !accepted_secrets.is_empty() {
        if let Some(sec) = secret_store {
            crate::binding::binding_key(store, sec, true)?
        } else {
            None
        }
    } else {
        None
    };

    // 5. Optimistic concurrency + lock + local DB checks RIGHT BEFORE atomic remote write!
    if let Some(bytes) = &envelope_bytes {
        check_lock(plan.include_secrets, lock_tok.as_ref())?;
        check_remote_stamp(&plan.sync_path, plan.expected_remote.as_ref())?;
        check_local_unchanged(store, plan, secret_store)?;
        sync_fs::write_atomic_private(&plan.sync_path, bytes)?;
    }
    // From here on a failure leaves the shared file updated but this computer not.
    let remote_written = envelope_bytes.is_some();
    let local_fail = |e: SyncError| wrap_local_failure(remote_written, e);

    // 6. Write external keychain entries before committing SQLite (with rollback on error).
    check_lock(plan.include_secrets, lock_tok.as_ref()).map_err(local_fail)?;
    let ext_store = secret_store.filter(|s| s.in_database_vault().is_none());
    let mut undo: Vec<(SecretKey, Option<SecretString>)> = Vec::new();
    if let Some(sec) = ext_store {
        for (k, v) in &accepted_secrets {
            match sec.get(k).and_then(|prev| {
                sec.set(k, v)?;
                Ok(prev)
            }) {
                Ok(prev) => undo.push((k.clone(), prev)),
                Err(e) => {
                    let cause = local_fail(SyncError::Store(e));
                    return Err(after_keychain_undo(store, sec, undo, &merged, cause));
                }
            }
        }
    }

    // 7. Commit local DB transaction (verifying LockToken and LocalChangedDuringReview inside tx).
    let mut plan_acc = Plan::default();
    let mut import_report = ImportReport::default();
    let mut tx_sync_err: Option<SyncError> = None;
    let tx_res = store.with_tx(|tx| {
        if let Err(se) = check_lock(plan.include_secrets, lock_tok.as_ref()) {
            tx_sync_err = Some(se);
            return Err(Error::VaultLocked);
        }
        #[cfg(test)]
        {
            if fault_hit(ApplyFault::LocalCommit) {
                return Err(Error::Invalid(
                    "injected{202e}[31m failure
second line"
                        .into(),
                ));
            }
            if fault_hit(ApplyFault::LocalCommitLocked) {
                tx_sync_err = Some(SyncError::Store(Error::VaultLocked));
                return Err(Error::VaultLocked);
            }
            if fault_hit(ApplyFault::LocalCommitChanged) {
                tx_sync_err = Some(SyncError::LocalChangedDuringReview);
                return Err(Error::ImportChanged);
            }
        }
        let cur_doc = export_doc_on(tx)?;
        if compute_baseline(&cur_doc) != plan.local_hashes {
            tx_sync_err = Some(SyncError::LocalChangedDuringReview);
            return Err(Error::ImportChanged);
        }
        apply_local_tx(
            tx,
            &mut merged,
            false,
            &accepted_secrets,
            secret_store,
            mac_key.as_ref(),
            &mut warnings,
            &mut plan_acc,
            &mut import_report,
        )
    });
    let summary = match tx_res {
        Ok(res) => res,
        Err(e) => {
            let cause = local_fail(tx_sync_err.unwrap_or(SyncError::Store(e)));
            return Err(match ext_store {
                Some(sec) => after_keychain_undo(store, sec, undo, &merged, cause),
                None => cause,
            });
        }
    };

    // Purge deleted/unbound keys from external secret store, NEVER deleting newly imported
    // replacement secrets (best-effort housekeeping).
    let accepted_set: HashSet<&SecretKey> = accepted_secrets.iter().map(|(k, _)| k).collect();
    let not_replacement = |v: Vec<SecretKey>| -> Vec<SecretKey> {
        v.into_iter()
            .filter(|k| !accepted_set.contains(k))
            .collect()
    };
    let purge_all = not_replacement(summary.keys_to_purge);
    let purge_proven = not_replacement(summary.proven_to_purge);
    let any_ext_store = secret_store.filter(|s| s.in_database_vault().is_none());
    if !purge_all.is_empty() {
        let failed = match (secret_store, any_ext_store) {
            // The external store is the keychain: it is the handle to use.
            (_, Some(sec)) => sec.delete_keys(&purge_all).inspect_err(|_| {
                if let Err(e) = store.queue_keychain_purge(&purge_all) {
                    eprintln!("nekoterm: could not queue keychain removals: {e}");
                }
            }),
            // A caller that unlocked the vault is at the computer: ask the keychain directly.
            (Some(_), None) => store
                .purge_keychain_keys(&store.keychain_keys_of_deleted(&purge_all, &purge_proven)),
            // The background auto-sync must not wake the keychain (it can raise an unlock
            // dialog): the keys wait on the pending list for the next interactive purge.
            (None, None) => store
                .queue_keychain_purge(&store.keychain_keys_of_deleted(&purge_all, &purge_proven)),
        };
        if let Err(e) = failed {
            warnings.push(format!(
                "Saved passwords of deleted or retargeted bookmarks could not be removed from the system keychain: {}",
                short_cause(&e)
            ));
        }
    }
    // The result says what a deleted profile took with it, in the words of the preview.
    if !summary.deleted_profile_ids.is_empty() {
        let ids: Vec<&str> = summary
            .deleted_profile_ids
            .iter()
            .map(String::as_str)
            .collect();
        warnings.extend(profile_delete_notes(
            &plan.local_doc,
            &ids,
            plan.local_default_profile.as_deref(),
            Some(ProfileDeleteDone {
                bookmarks_cleared: summary.bookmarks_profile_cleared,
                default_cleared: summary.default_profile_cleared,
            }),
        ));
    }
    // 8. Notify store observers (SettingsChange BEFORE ProfileChange, matching Store::delete_profile).
    if !plan_acc.settings_changed.is_empty() || summary.pinned_vault {
        let mut keys = plan_acc.settings_changed;
        if summary.pinned_vault && !keys.iter().any(|k| k == "secret_backend_resolved") {
            keys.push("secret_backend_resolved".into());
        }
        store.notify(&crate::settings::SettingsChange { keys });
    }
    if !summary.deleted_profile_ids.is_empty() {
        store.notify_profiles(&crate::profiles::ProfileChange {
            kind: crate::profiles::ProfileChangeKind::Deleted,
            ids: summary.deleted_profile_ids,
            default_cleared: summary.default_profile_cleared,
            bookmarks_cleared: summary.bookmarks_profile_cleared,
        });
    }
    if !plan_acc.profiles_changed.is_empty() {
        store.notify_profiles(&crate::profiles::ProfileChange {
            kind: crate::profiles::ProfileChangeKind::Imported,
            ids: plan_acc.profiles_changed,
            default_cleared: false,
            bookmarks_cleared: 0,
        });
    }

    // 9. Update machine-local sync-state.json baseline from the final local store state. The
    // local commit is done, so nothing below may turn the sync into an error: a failure leaves a
    // marker (see `SyncState::baseline_rebuild`) and a warning.
    let final_revision = if envelope_bytes.is_some() {
        plan.next_revision
    } else {
        plan.remote_header
            .as_ref()
            .map_or(plan.baseline_revision, |h| h.revision)
    };
    let final_hash = if let Some(bytes) = &envelope_bytes {
        hex_digest(Sha256::digest(bytes).into())
    } else if let Some(stamp) = &plan.expected_remote {
        hex_digest(stamp.sha256)
    } else {
        String::new()
    };
    #[cfg(test)]
    let export_fault = fault_hit(ApplyFault::PostCommitExport);
    #[cfg(not(test))]
    let export_fault = false;
    let final_local_doc = if export_fault {
        Err(Error::Invalid("injected{202e}[31m export failure".into()))
    } else {
        store.with_read_tx(|tx| export_doc_on(tx))
    };
    let (final_baseline, compute_err, final_bookmarks) = match final_local_doc {
        Ok(doc) => (compute_baseline(&doc), None, doc.bookmarks),
        Err(e) => (SyncBaseline::default(), Some(short_cause(&e)), Vec::new()),
    };
    // Password baselines move only after a sync with passwords, and only for a slot whose local
    // value is now the one the shared file holds. Any other slot keeps its older entry, so a
    // later difference is still told from a change; a failure here leaves the old baselines.
    let mut password_baseline = plan.pw_baseline.clone();
    if let (true, Some(pk), Some(sec), None) =
        (plan.include_secrets, &pw_key, secret_store, &compute_err)
    {
        let present: HashSet<&str> = final_bookmarks.iter().map(|b| b.id.as_str()).collect();
        password_baseline
            .hashes
            .retain(|slot, _| present.contains(slot.split('\0').next().unwrap_or("")));
        for b in &final_bookmarks {
            for key in secret_keys_for_bookmark(b) {
                let Ok(SecretRead::Value(v)) = store.read_secret(sec, &key, Some(b)) else {
                    continue;
                };
                let Ok(m) = password_mac(pk, &key, &v) else {
                    continue;
                };
                let id = pw_slot_id(&key);
                if synced_macs.get(&id) == Some(&m) {
                    password_baseline.hashes.insert(id, m);
                }
            }
        }
    }
    let baseline_rebuild = compute_err.is_some();
    let new_state = SyncState {
        format_version: SYNC_FORMAT_VERSION,
        device_id: plan.device_id.clone(),
        sync_path: Some(
            sync_fs::resolved_path(&plan.sync_path)
                .to_string_lossy()
                .to_string(),
        ),
        last_synced_revision: final_revision,
        last_synced_hash: final_hash,
        last_synced_at_ms: now,
        baseline: final_baseline,
        baseline_rebuild,
        seq: 0,
        password_baseline,
    };
    let (saved, save_cause) = save_sync_state_or_mark(&plan.state_dir, &new_state);
    if let Some(w) = baseline_warning(compute_err.as_deref(), saved, save_cause.as_deref()) {
        warnings.push(w);
    }

    Ok(SyncOutcome {
        revision: final_revision,
        pushed: merged.pushed_count,
        pulled: merged.pulled_count,
        deleted_local: merged.deleted_local_count,
        deleted_remote: merged.deleted_remote_count,
        conflicts_resolved: plan.conflicts.len(),
        duplicated: merged.duplicated_count,
        secrets_imported: accepted_secrets.len(),
        secrets_exported,
        secrets_kept_deleted: plan.secrets_kept_deleted.len(),
        quick_unreviewed: summary.quick_unreviewed,
        remote_written: envelope_bytes.is_some(),
        warnings,
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    /// A plain SSH bookmark hashes as it did before the transport fields existed, so no peer sees a change; a transport
    /// is a change like any other.
    #[test]
    fn the_transport_is_hashed_only_when_set() {
        let mut b = Bookmark::ssh("t", "host", "user");
        b.id = "fixed".into();
        // Both taken from a plain SSH bookmark before the transport fields existed. The app turns
        // on serde_json's `preserve_order` (through gpui); this crate built alone sorts keys.
        let sample = serde_json::json!({"b": 1, "a": 2}).to_string();
        let keeps_order = sample.starts_with(r#"{"b""#);
        let want = if keeps_order {
            "d59c79dcff9d4488b9db90b4c065844a00ec36bf80e6752c4923b28c89a8a0c8"
        } else {
            "d2eb7792140a7902e16070f6f3957971876b60e31d2e1da4c351f999475472ef"
        };
        assert_eq!(hash_bookmark(&b), want);
        let crate::model::Session::Ssh(s) = &mut b.session else {
            panic!("not ssh");
        };
        s.transport = crate::model::SshTransport::Mosh;
        assert_ne!(hash_bookmark(&b), want);
    }

    use super::*;
    use crate::model::Bookmark;
    use crate::quick_commands::QuickCommandInput;
    use crate::settings::{CursorStyle, SecretBackendChoice};
    use crate::vault::Vault;

    const WEAK: KdfParams = KdfParams::weak_for_tests();

    fn open_test_store() -> Store {
        let s = Store::open_in_memory().unwrap();
        s.update_settings(|st| {
            st.secret_backend = SecretBackendChoice::Vault;
        })
        .unwrap();
        s
    }

    fn init_vault(s: &Store) -> Vault {
        let v = s.vault().with_params(WEAK);
        v.init("master-pw").unwrap();
        v
    }

    /// `prepare_sync` without secrets (the common case); panics on error.
    fn prep(store: &Store, file: &Path, dir: &Path, pass: &str) -> SyncPlan {
        prep_with(store, file, dir, pass, false, None)
    }

    /// `prepare_sync` with explicit `include_secrets` and secret store; panics on error.
    fn prep_with(
        store: &Store,
        file: &Path,
        dir: &Path,
        pass: &str,
        include_secrets: bool,
        secret_store: Option<&dyn SecretStore>,
    ) -> SyncPlan {
        let opts = SyncOptions {
            sync_path: file,
            state_dir: dir,
            passphrase: pass,
            include_secrets,
            secret_store,
            kdf: WEAK,
        };
        prepare_sync(store, &opts).unwrap()
    }

    /// A field missing from `BookmarkWire` or from `hash_bookmark` fails silently otherwise.
    /// The literal below names every field, so a new one does not compile until it is here.
    #[test]
    fn every_bookmark_field_is_read_back_and_hashed() {
        use serde_json::json;
        let full = Bookmark {
            id: "id".into(),
            title: "title".into(),
            group_id: Some("g".into()),
            color: Some("#112233".into()),
            tags: vec!["tag".into()],
            sort_order: 1,
            description: "d".into(),
            created_at: 2,
            updated_at: 3,
            last_used_at: Some(4),
            use_count: 5,
            profile_id: Some("p".into()),
            overrides: Map::from_iter([("ui.font_size".to_string(), json!(12))]),
            log: Some(crate::model::LogOverrides {
                log_input: Some(false),
                ..Default::default()
            }),
            external_refs: BTreeMap::from([("password".into(), "pass://a".into())]),
            session: Bookmark::ssh("t", "h", "u").session,
            extra: Map::from_iter([("later".to_string(), json!(1))]),
        };
        let doc = serde_json::to_value(&full).unwrap();
        assert_eq!(
            serde_json::from_value::<Bookmark>(doc.clone()).unwrap(),
            full
        );
        // Local bookkeeping that is not synced content.
        let unhashed = ["created_at", "updated_at", "last_used_at", "use_count"];
        let changed = |key: &str| match key {
            "id" | "title" | "group_id" | "description" | "profile_id" => json!("other"),
            "color" => json!("#445566"),
            "tags" => json!(["other"]),
            "sort_order" | "created_at" | "updated_at" | "last_used_at" | "use_count" => json!(9),
            "overrides" => json!({"ui.font_size": 13}),
            "log" => json!({"mode": "off"}),
            "external_refs" => json!([["password", "pass://b"]]),
            "session" => serde_json::to_value(Bookmark::ssh("t", "x", "u").session).unwrap(),
            "later" => json!(2),
            other => panic!("new bookmark field {other}: add it here and to hash_bookmark"),
        };
        for key in doc.as_object().unwrap().keys() {
            let mut d = doc.clone();
            d[key.as_str()] = changed(key);
            let b: Bookmark = serde_json::from_value(d).unwrap();
            assert_ne!(b, full, "{key} was not read back");
            assert_eq!(
                hash_bookmark(&b) == hash_bookmark(&full),
                unhashed.contains(&key.as_str()),
                "{key}"
            );
        }
    }

    #[test]
    fn a_bookmark_without_references_keeps_its_hash() {
        let mut b = Bookmark::ssh("title", "host", "user");
        b.id = "fixed-id".into();
        // Both taken from the build before the field existed. The app turns on serde_json's
        // `preserve_order` (through gpui); this crate built alone does not, and sorts the keys.
        let sample = serde_json::json!({"b": 1, "a": 2}).to_string();
        let keeps_order = sample.starts_with(r#"{"b""#);
        let want = if keeps_order {
            "66ac20e09d6e133a4d4d4f09e8ac2c2bfece6bc67873ed276dfd79ce86884211"
        } else {
            "56886cea2aea1cefe9ad37c74903237331e90f7bae316969bf96272629a97a7b"
        };
        assert_eq!(hash_bookmark(&b), want);
    }

    #[test]
    fn vnc_default_quality_representations_share_sync_hash() {
        let mut empty = Bookmark::new(
            "vnc",
            crate::model::Session::Vnc(crate::model::VncSession {
                host: "vnc.example".into(),
                ..Default::default()
            }),
        );
        empty.id = "vnc-1".into();
        let mut high = empty.clone();
        if let crate::model::Session::Vnc(v) = &mut high.session {
            v.quality = "high".into();
        }
        assert_eq!(hash_bookmark(&empty), hash_bookmark(&high));
    }

    #[test]
    fn sync_carries_references_and_never_approvals() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sync.nts");
        let (a, b) = (open_test_store(), open_test_store());
        let mut bm = Bookmark::ssh("t", "host", "user");
        bm.external_refs
            .insert("password".into(), "op://v/i/password".into());
        let bm = a.create_bookmark(bm).unwrap();
        a.set_ext_secret_approval(&bm.id, "password", "APPROVAL-TAG")
            .unwrap();
        let plan = prep(&a, &file, &dir.path().join("a"), "pw");
        apply_sync(&a, &plan, "pw", None, None).unwrap();
        let env = parse_envelope(&std::fs::read(&file).unwrap()).unwrap();
        let text = serde_json::to_string(&open_envelope(&env, "pw").unwrap()).unwrap();
        assert!(!text.contains("APPROVAL-TAG"));
        let plan = prep(&b, &file, &dir.path().join("b"), "pw");
        apply_sync(&b, &plan, "pw", None, None).unwrap();
        assert_eq!(
            b.get_bookmark(&bm.id).unwrap().external_refs,
            bm.external_refs
        );
        assert_eq!(b.ext_secret_approval(&bm.id, "password").unwrap(), None);
        // The second round finds nothing to do, and the approval is still there.
        let plan = prep(&a, &file, &dir.path().join("a"), "pw");
        assert_eq!((plan.push_count(), plan.pull_count()), (0, 0));
        assert!(a.ext_secret_approval(&bm.id, "password").unwrap().is_some());
    }

    /// Write `refs` into a stored bookmark as another build would have: past this build's checks.
    fn set_refs_raw(s: &Store, id: &str, refs: &[(&str, &str)]) {
        let json = serde_json::to_string(refs).unwrap();
        s.with_conn(|c| {
            c.execute(
                "UPDATE bookmarks SET data = json_set(data, '$.external_refs', json(?2)) WHERE id = ?1",
                [id, &json],
            )?;
            Ok(())
        })
        .unwrap();
    }

    /// Two devices, and a bookmark with references this build would not accept from the editor:
    /// it arrives, later changes of it arrive in both directions, and then nothing is left to do.
    fn unusable_references_sync(bm: Bookmark, refs: &[(&str, &str)]) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sync.nts");
        let (a, b) = (open_test_store(), open_test_store());
        let (da, db) = (dir.path().join("a"), dir.path().join("b"));
        let round = |s: &Store, d: &Path| {
            let plan = prep(s, &file, d, "pw");
            let n = (plan.push_count(), plan.pull_count());
            apply_sync(s, &plan, "pw", None, None).unwrap();
            n
        };
        let id = a.create_bookmark(bm).unwrap().id;
        let other = a.create_bookmark(Bookmark::ssh("o", "other", "u")).unwrap();
        set_refs_raw(&a, &id, refs);
        let want = a.get_bookmark(&id).unwrap().external_refs;
        assert_eq!(want.len(), refs.len());
        round(&a, &da);
        round(&b, &db);
        assert!(b.get_bookmark(&other.id).is_ok());
        assert_eq!(b.get_bookmark(&id).unwrap().external_refs, want);
        for (s, d) in [(&a, &da), (&b, &db)] {
            assert_eq!(round(s, d), (0, 0), "nothing was changed");
        }
        for (from, df, to, dt, title) in
            [(&a, &da, &b, &db, "from a"), (&b, &db, &a, &da, "from b")]
        {
            let mut x = from.get_bookmark(&id).unwrap();
            x.title = title.into();
            x.updated_at += 1000;
            from.update_bookmark(&x).unwrap();
            assert_eq!(round(from, df), (1, 0), "{title}");
            assert_eq!(round(to, dt), (0, 1), "{title}");
            let got = to.get_bookmark(&id).unwrap();
            assert_eq!((got.title.as_str(), &got.external_refs), (title, &want));
            assert_eq!(round(from, df), (0, 0), "{title}");
            assert_eq!(round(to, dt), (0, 0), "{title}");
        }
    }

    #[test]
    fn a_reference_of_an_unknown_kind_does_not_stop_a_sync() {
        unusable_references_sync(
            Bookmark::ssh("t", "host", "user"),
            &[("password", "dashlane://x/y")],
        );
    }

    #[test]
    fn a_reference_over_the_length_limit_does_not_stop_a_sync() {
        let long = format!("pass://{}", "a".repeat(100_000));
        assert_eq!(
            crate::ExternalRef::parse(&long),
            Err(crate::ext_secrets::RefError::TooLong)
        );
        unusable_references_sync(
            Bookmark::ssh("t", "host", "user"),
            &[("password", long.as_str())],
        );
    }

    #[test]
    fn a_reference_the_session_has_no_use_for_does_not_stop_a_sync() {
        let telnet = Bookmark::new(
            "t",
            Session::Telnet(serde_json::from_value(serde_json::json!({"host": "h"})).unwrap()),
        );
        unusable_references_sync(
            telnet,
            &[
                ("hop.h1.password", "pass://hop"),
                ("passphrase", "pass://key"),
                ("password", "pass://a"),
            ],
        );
    }

    #[test]
    fn a_reference_of_a_jump_host_an_older_build_removed_does_not_stop_a_sync() {
        unusable_references_sync(
            Bookmark::ssh("t", "host", "user"),
            &[("hop.gone.password", "pass://hop")],
        );
    }

    #[test]
    fn encrypt_decrypt_round_trip_wrong_passphrase_and_tampered_aad_rejected() {
        let doc = ExportDoc::empty();
        let env = seal_envelope(&doc, 3, 123_456, "dev-uuid-1", "correct-horse", WEAK).unwrap();
        let json = serde_json::to_vec(&env).unwrap();
        let parsed = parse_envelope(&json).unwrap();
        let opened = open_envelope(&parsed, "correct-horse").unwrap();
        assert_eq!(opened.format, EXPORT_FORMAT);

        // Wrong passphrase must return WrongPassphrase.
        assert!(matches!(
            open_envelope(&parsed, "wrong-passphrase"),
            Err(SyncError::WrongPassphrase)
        ));

        // Tampering with any header metadata (revision, updated_at_ms, device_id) must fail AEAD!
        let mut tampered_rev = parsed.clone();
        tampered_rev.revision += 1;
        assert!(matches!(
            open_envelope(&tampered_rev, "correct-horse"),
            Err(SyncError::Tampered)
        ));

        let mut tampered_time = parsed.clone();
        tampered_time.updated_at_ms += 1;
        assert!(matches!(
            open_envelope(&tampered_time, "correct-horse"),
            Err(SyncError::Tampered)
        ));

        let mut tampered_dev = parsed.clone();
        tampered_dev.device_id = "other-dev".into();
        assert!(matches!(
            open_envelope(&tampered_dev, "correct-horse"),
            Err(SyncError::Tampered)
        ));
    }

    #[test]
    fn three_way_push_pull_delete_and_conflict_sync() {
        let tmp = tempfile::tempdir().unwrap();
        let sync_file = tmp.path().join("folder/nekoterm.nekosync");
        let dir_a = tmp.path().join("state-a");
        let dir_b = tmp.path().join("state-b");

        // Machine A creates initial data and pushes.
        let store_a = open_test_store();
        let g1 = store_a.create_group("Servers", None).unwrap();
        let mut b1 = Bookmark::ssh("Web", "web.example.com", "deploy");
        b1.group_id = Some(g1.id.clone());
        let b1 = store_a.create_bookmark(b1).unwrap();
        let b2 = store_a
            .create_bookmark(Bookmark::ssh("DB", "db.example.com", "pg"))
            .unwrap();
        store_a
            .update_settings(|st| {
                st.font_size = 16.0;
                st.cursor_style = CursorStyle::Beam;
                // Machine-local settings that MUST NOT sync:
                st.default_shell = Some("/bin/fish".into());
                st.auto_lock_minutes = 99;
                st.session_log.directory = "/tmp/local-logs".into();
                st.extra
                    .insert("ui.bg_image".into(), serde_json::json!("/local/pic.png"));
                st.extra
                    .insert("ui.sync_path".into(), serde_json::json!("/local/sync"));
                st.extra
                    .insert("ui.sync_auto_check".into(), serde_json::json!(true));
            })
            .unwrap();

        let plan_a1 = prep(&store_a, &sync_file, &dir_a, "sync-passphrase-1");
        assert_eq!(plan_a1.push_count(), 5); // g1, b1, b2, font_size, cursor_style
        assert_eq!(plan_a1.conflict_count(), 0);
        let res_a1 = apply_sync(&store_a, &plan_a1, "sync-passphrase-1", None, None).unwrap();
        assert_eq!(res_a1.revision, 1);
        assert!(res_a1.remote_written);

        // Machine B (fresh) pulls everything cleanly with 0 conflicts.
        let store_b = open_test_store();
        let plan_b1 = prep(&store_b, &sync_file, &dir_b, "sync-passphrase-1");
        assert_eq!(plan_b1.pull_count(), 5);
        assert_eq!(plan_b1.conflict_count(), 0);
        let res_b1 = apply_sync(&store_b, &plan_b1, "sync-passphrase-1", None, None).unwrap();
        assert_eq!(res_b1.pulled, 5);
        assert!(!res_b1.remote_written);

        // Verify machine-local settings were NOT synced to Machine B!
        let sb = store_b.settings().unwrap();
        assert_eq!(sb.font_size, 16.0);
        assert_eq!(sb.cursor_style, CursorStyle::Beam);
        assert_eq!(sb.default_shell, None);
        assert_eq!(
            sb.auto_lock_minutes,
            crate::settings::DEFAULT_AUTO_LOCK_MINUTES
        );
        assert!(sb.session_log.directory.is_empty());
        assert!(!sb.extra.contains_key("ui.bg_image"));
        assert!(!sb.extra.contains_key("ui.sync_path"));
        assert!(!sb.extra.contains_key("ui.sync_auto_check"));

        // Touching bookmark on Machine B (usage stats) does NOT create a diff!
        store_b.touch_bookmark(&b1.id).unwrap();
        let noop_plan = prep(&store_b, &sync_file, &dir_b, "sync-passphrase-1");
        assert!(!noop_plan.has_changes());

        // Now diverge:
        // - Machine A deletes b2, edits b1 title -> "Web A", adds b3
        // - Machine B edits b1 title -> "Web B", changes font_size -> 18.0
        store_a.delete_bookmark(&b2.id).unwrap();
        let mut b1_a = store_a.get_bookmark(&b1.id).unwrap();
        b1_a.title = "Web A".into();
        store_a.update_bookmark(&b1_a).unwrap();
        let _b3 = store_a
            .create_bookmark(Bookmark::ssh("Cache", "cache.example.com", "ops"))
            .unwrap();

        let plan_a2 = prep(&store_a, &sync_file, &dir_a, "sync-passphrase-1");
        assert_eq!(plan_a2.push_count(), 2); // b1_a, b3
        assert_eq!(plan_a2.delete_remote_count(), 1); // b2
        apply_sync(&store_a, &plan_a2, "sync-passphrase-1", None, None).unwrap();

        let mut b1_b = store_b.get_bookmark(&b1.id).unwrap();
        b1_b.title = "Web B".into();
        store_b.update_bookmark(&b1_b).unwrap();
        store_b.update_settings(|st| st.font_size = 18.0).unwrap();

        let mut plan_b2 = prep(&store_b, &sync_file, &dir_b, "sync-passphrase-1");
        assert_eq!(plan_b2.pull_count(), 1); // b3
        assert_eq!(plan_b2.delete_local_count(), 1); // b2
        assert_eq!(plan_b2.push_count(), 1); // font_size 18.0
        assert_eq!(plan_b2.conflict_count(), 1); // b1 ("Web B" vs "Web A")
        assert!(plan_b2.conflicts[0].supports_keep_both());

        // Resolve conflict with KeepBoth!
        plan_b2.set_conflict_resolution(0, ConflictChoice::KeepBoth);
        let res_b2 = apply_sync(&store_b, &plan_b2, "sync-passphrase-1", None, None).unwrap();
        assert_eq!(res_b2.duplicated, 1);

        let all_b = store_b.list_bookmarks().unwrap();
        let titles: Vec<&str> = all_b.iter().map(|b| b.title.as_str()).collect();
        assert!(titles.contains(&"Web B"), "{titles:?}");
        assert!(titles.iter().any(|t| t.starts_with("Web A")), "{titles:?}");
        assert!(titles.contains(&"Cache"), "{titles:?}");
        assert!(!titles.contains(&"DB"), "{titles:?}");
    }

    #[test]
    fn optimistic_concurrency_rejects_remote_changed_during_review() {
        let tmp = tempfile::tempdir().unwrap();
        let sync_file = tmp.path().join("shared.nekosync");
        let dir_a = tmp.path().join("state-a");
        let dir_b = tmp.path().join("state-b");

        let store_a = open_test_store();
        store_a
            .create_bookmark(Bookmark::ssh("One", "one.example", "u"))
            .unwrap();
        let p_a = prep(&store_a, &sync_file, &dir_a, "pw-1");
        apply_sync(&store_a, &p_a, "pw-1", None, None).unwrap();

        // Machine B prepares a plan while remote is at rev 1.
        let store_b = open_test_store();
        store_b
            .create_bookmark(Bookmark::ssh("Two", "two.example", "u"))
            .unwrap();
        let plan_b = prep(&store_b, &sync_file, &dir_b, "pw-1");

        // Meanwhile Machine A pushes rev 2!
        store_a
            .create_bookmark(Bookmark::ssh("Three", "three.example", "u"))
            .unwrap();
        let p_a2 = prep(&store_a, &sync_file, &dir_a, "pw-1");
        apply_sync(&store_a, &p_a2, "pw-1", None, None).unwrap();

        // Machine B attempts to apply its stale plan -> MUST fail with RemoteChangedDuringReview!
        let err = apply_sync(&store_b, &plan_b, "pw-1", None, None).unwrap_err();
        assert!(
            matches!(err, SyncError::RemoteChangedDuringReview),
            "got {err:?}"
        );
        // Machine B's local store was not modified by the rejected sync.
        assert_eq!(store_b.list_bookmarks().unwrap().len(), 1);
    }

    #[test]
    fn a_garbled_or_cut_short_sync_file_is_damaged_not_a_parser_message() {
        let tmp = tempfile::tempdir().unwrap();
        let garbage = tmp.path().join("garbage.nekosync");
        std::fs::write(&garbage, [0x8f, 0x13, 0x00, 0xfe, 0x42, 0x99]).unwrap();
        assert!(matches!(
            inspect_sync_header(&garbage),
            Err(SyncError::Damaged(_))
        ));
        // A real file cut to 100 bytes: JSON that stops in the middle.
        let store = Store::open_in_memory().unwrap();
        store
            .create_bookmark(Bookmark::ssh("Alpha", "a.example", "u"))
            .unwrap();
        let good = tmp.path().join("good.nekosync");
        let state = tmp.path().join("state");
        let plan = prep(&store, &good, &state, "pw");
        apply_sync(&store, &plan, "pw", None, None).unwrap();
        let bytes = std::fs::read(&good).unwrap();
        let cut = tmp.path().join("cut.nekosync");
        std::fs::write(&cut, &bytes[..100]).unwrap();
        assert!(matches!(
            inspect_sync_header(&cut),
            Err(SyncError::Damaged(_))
        ));
        // Valid JSON of another shape (a bookmarks export, an empty object) is not "damaged".
        let other = tmp.path().join("other.nekosync");
        std::fs::write(&other, br#"{"format":"nekoterm-export","bookmarks":[]}"#).unwrap();
        let e = inspect_sync_header(&other).unwrap_err();
        assert!(
            matches!(e, SyncError::InvalidFile(ref m) if m.contains("another kind of JSON")),
            "{e:?}"
        );
        // A file that is fine still reads, and a newer format is still its own message.
        assert!(inspect_sync_header(&good).is_ok());
    }

    #[test]
    fn bounded_file_size_and_non_regular_files_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("dir.nekosync");
        std::fs::create_dir(&dir).unwrap();
        assert!(matches!(
            read_sync_file_bounded(&dir),
            Err(SyncError::InvalidFile(_))
        ));

        #[cfg(unix)]
        {
            let target = tmp.path().join("real.nekosync");
            std::fs::write(&target, b"{}").unwrap();
            let link = tmp.path().join("link.nekosync");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(matches!(
                read_sync_file_bounded(&link),
                Err(SyncError::InvalidFile(_))
            ));
        }

        let big = tmp.path().join("big.nekosync");
        let f = std::fs::File::create(&big).unwrap();
        f.set_len(MAX_SYNC_FILE_BYTES + 1).unwrap();
        assert!(matches!(
            read_sync_file_bounded(&big),
            Err(SyncError::FileTooLarge)
        ));
    }

    #[test]
    fn pulled_quick_commands_remain_unreviewed_and_secrets_opt_in_works() {
        let tmp = tempfile::tempdir().unwrap();
        let sync_file = tmp.path().join("sec.nekosync");
        let dir_a = tmp.path().join("state-a");
        let dir_b = tmp.path().join("state-b");

        let store_a = open_test_store();
        let vault_a = init_vault(&store_a);
        let qc = store_a
            .create_quick_command(&QuickCommandInput {
                name: "Restart".into(),
                text: "sudo systemctl restart app".into(),
                enter: true,
                description: "Restart service".into(),
                ..Default::default()
            })
            .unwrap();
        assert!(qc.reviewed);

        let bm = store_a
            .create_bookmark(Bookmark::ssh("Prod", "prod.example", "admin"))
            .unwrap();
        store_a
            .save_secret(
                &vault_a,
                &SecretKey::password(&bm.id),
                &"s3cr3t!".into(),
                None,
            )
            .unwrap();

        // Profile with machine-local bg_image must strip local_path when synced.
        let mut pvals = Map::new();
        pvals.insert("font_size".into(), serde_json::json!(15.0));
        pvals.insert(
            "ui.bg_image".into(),
            serde_json::json!("/home/local/bg.png"),
        );
        let prof = store_a.create_profile("Work", pvals).unwrap();

        // Sync without secrets first: verify secrets are NOT in the envelope payload.
        let p_nosec = prep(&store_a, &sync_file, &dir_a, "sync-pw");
        apply_sync(&store_a, &p_nosec, "sync-pw", None, None).unwrap();
        let raw_text = std::fs::read_to_string(&sync_file).unwrap();
        assert!(!raw_text.contains("s3cr3t!"));
        assert!(!raw_text.contains("sudo systemctl"));

        // Now sync WITH secrets.
        let p_sec = prep_with(
            &store_a,
            &sync_file,
            &dir_a,
            "sync-pw",
            true,
            Some(&vault_a),
        );
        let out_sec = apply_sync(
            &store_a,
            &p_sec,
            "sync-pw",
            Some(&vault_a),
            Some(store_a.lock_token()),
        )
        .unwrap();
        assert_eq!(out_sec.secrets_exported, 1);

        // Machine B pulls with secrets enabled.
        let store_b = open_test_store();
        let vault_b = init_vault(&store_b);
        let p_b = prep_with(
            &store_b,
            &sync_file,
            &dir_b,
            "sync-pw",
            true,
            Some(&vault_b),
        );
        let out_b = apply_sync(
            &store_b,
            &p_b,
            "sync-pw",
            Some(&vault_b),
            Some(store_b.lock_token()),
        )
        .unwrap();
        assert_eq!(out_b.quick_unreviewed, 1);
        assert_eq!(out_b.secrets_imported, 1);

        // Pulled quick command MUST be unreviewed!
        let pulled_qc = store_b.get_quick_command(&qc.id).unwrap();
        assert!(
            !pulled_qc.reviewed,
            "synced quick command must be unreviewed"
        );

        // Pulled secret must be bound and readable.
        match store_b
            .read_secret(&vault_b, &SecretKey::password(&bm.id), Some(&bm))
            .unwrap()
        {
            SecretRead::Value(v) => assert_eq!(v.expose(), "s3cr3t!"),
            other => panic!("expected bound secret, got {other:?}"),
        }

        // Pulled profile must have font_size but NOT ui.bg_image!
        let pulled_prof = store_b.get_profile(&prof.id).unwrap();
        assert_eq!(
            pulled_prof.values.get("font_size"),
            Some(&serde_json::json!(15.0))
        );
        assert!(!pulled_prof.values.contains_key("ui.bg_image"));
    }

    #[test]
    fn settings_conflict_uses_keep_local_or_keep_remote_only_and_check_remote_update_works() {
        let tmp = tempfile::tempdir().unwrap();
        let sync_file = tmp.path().join("cfg.nekosync");
        let dir_a = tmp.path().join("state-a");
        let dir_b = tmp.path().join("state-b");

        let store_a = open_test_store();
        store_a.update_settings(|s| s.font_size = 15.0).unwrap();
        let p_a = prep(&store_a, &sync_file, &dir_a, "pw");
        apply_sync(&store_a, &p_a, "pw", None, None).unwrap();

        // Machine B has never synced: check_remote_update sees rev 1 > 0!
        let update = check_remote_update(&sync_file, &dir_b).unwrap();
        assert!(update.is_some());
        assert_eq!(update.unwrap().revision, 1);

        // Machine B set a different font_size -> conflict does not support KeepBoth.
        let store_b = open_test_store();
        store_b.update_settings(|s| s.font_size = 19.0).unwrap();
        let mut p_b = prep(&store_b, &sync_file, &dir_b, "pw");
        assert_eq!(p_b.conflicts.len(), 1);
        assert_eq!(p_b.conflicts[0].kind, SyncEntityKind::Setting);
        assert!(!p_b.conflicts[0].supports_keep_both());
        p_b.set_conflict_resolution(0, ConflictChoice::KeepRemote);
        apply_sync(&store_b, &p_b, "pw", None, None).unwrap();
        assert_eq!(store_b.settings().unwrap().font_size, 15.0);

        // After syncing, check_remote_update returns None.
        assert!(check_remote_update(&sync_file, &dir_b).unwrap().is_none());
    }

    #[derive(Debug, Default)]
    struct MockExtStore {
        map: std::sync::Mutex<HashMap<SecretKey, String>>,
    }

    impl SecretStore for MockExtStore {
        fn kind(&self) -> BackendKind {
            BackendKind::Keychain
        }
        fn state(&self) -> Result<BackendState> {
            Ok(BackendState::Ready)
        }
        fn set(&self, key: &SecretKey, value: &SecretString) -> Result<()> {
            self.map
                .lock()
                .unwrap()
                .insert(key.clone(), value.expose().to_string());
            Ok(())
        }
        fn get(&self, key: &SecretKey) -> Result<Option<SecretString>> {
            Ok(self
                .map
                .lock()
                .unwrap()
                .get(key)
                .map(|s| SecretString::new(s.as_str())))
        }
        fn delete(&self, key: &SecretKey) -> Result<bool> {
            Ok(self.map.lock().unwrap().remove(key).is_some())
        }
    }

    #[test]
    fn unchecked_include_secrets_never_wipes_remote_passwords() {
        let tmp = tempfile::tempdir().unwrap();
        let sync_file = tmp.path().join("keep-sec.nekosync");
        let dir_a = tmp.path().join("state-a");
        let dir_b = tmp.path().join("state-b");

        let store_a = open_test_store();
        let vault_a = init_vault(&store_a);
        let b1 = store_a
            .create_bookmark(Bookmark::ssh("Host1", "h1.example", "alice"))
            .unwrap();
        store_a
            .save_secret(
                &vault_a,
                &SecretKey::password(&b1.id),
                &"pw-one".into(),
                None,
            )
            .unwrap();

        let pa = prep_with(
            &store_a,
            &sync_file,
            &dir_a,
            "sync-pw",
            true,
            Some(&vault_a),
        );
        apply_sync(
            &store_a,
            &pa,
            "sync-pw",
            Some(&vault_a),
            Some(store_a.lock_token()),
        )
        .unwrap();

        // Device B syncs with include_secrets = false: no-op must NOT claim changes or rewrite remote.
        let store_b = open_test_store();
        let pb1 = prep(&store_b, &sync_file, &dir_b, "sync-pw");
        apply_sync(&store_b, &pb1, "sync-pw", None, None).unwrap();

        let pb_noop = prep(&store_b, &sync_file, &dir_b, "sync-pw");
        assert!(!pb_noop.has_changes());
        let out_noop = apply_sync(&store_b, &pb_noop, "sync-pw", None, None).unwrap();
        assert!(!out_noop.remote_written);

        // Device B adds a second bookmark and pushes with include_secrets = false -> b1's secret MUST remain intact!
        store_b
            .create_bookmark(Bookmark::ssh("Host2", "h2.example", "bob"))
            .unwrap();
        let pb2 = prep(&store_b, &sync_file, &dir_b, "sync-pw");
        assert!(pb2.has_changes());
        let out_b2 = apply_sync(&store_b, &pb2, "sync-pw", None, None).unwrap();
        assert!(out_b2.remote_written);

        // Verify remote still has encrypted secret for b1 by decrypting on Device C.
        let store_c = open_test_store();
        let vault_c = init_vault(&store_c);
        let dir_c = tmp.path().join("state-c");
        let pc = prep_with(
            &store_c,
            &sync_file,
            &dir_c,
            "sync-pw",
            true,
            Some(&vault_c),
        );
        let out_c = apply_sync(
            &store_c,
            &pc,
            "sync-pw",
            Some(&vault_c),
            Some(store_c.lock_token()),
        )
        .unwrap();
        assert_eq!(out_c.secrets_imported, 1);
        match store_c
            .read_secret(&vault_c, &SecretKey::password(&b1.id), Some(&b1))
            .unwrap()
        {
            SecretRead::Value(v) => assert_eq!(v.expose(), "pw-one"),
            other => panic!("expected preserved secret, got {other:?}"),
        }
    }

    #[test]
    fn keep_both_and_quick_command_sort_order_produce_zero_phantom_diffs() {
        let tmp = tempfile::tempdir().unwrap();
        let sync_file = tmp.path().join("keepboth.nekosync");
        let dir_a = tmp.path().join("state-a");
        let dir_b = tmp.path().join("state-b");

        let store_a = open_test_store();
        let store_b = open_test_store();

        // Seed shared baseline with 1 bookmark, 1 profile, 1 quick command, 1 user theme.
        let b_a = store_a
            .create_bookmark(Bookmark::ssh("Web", "web.example", "u"))
            .unwrap();
        let mut pv_a = Map::new();
        pv_a.insert("font_size".into(), serde_json::json!(14.0));
        let p_a = store_a.create_profile("Work", pv_a).unwrap();
        let q_a = store_a
            .create_quick_command(&QuickCommandInput {
                name: "Status".into(),
                text: "uptime".into(),
                enter: true,
                description: "check".into(),
                ..Default::default()
            })
            .unwrap();
        let mut t_a = builtin_theme("builtin:neko-dark").unwrap();
        t_a.id = new_id();
        t_a.name = "Custom".into();
        let t_a = store_a.create_theme(t_a).unwrap();

        let pa1 = prep(&store_a, &sync_file, &dir_a, "pw");
        apply_sync(&store_a, &pa1, "pw", None, None).unwrap();

        // Machine B already has a local QuickCommand (so sort_order differs!) before pulling q_a.
        store_b
            .create_quick_command(&QuickCommandInput {
                name: "LocalOnly".into(),
                text: "ls".into(),
                enter: true,
                description: "".into(),
                ..Default::default()
            })
            .unwrap();
        let pb1 = prep(&store_b, &sync_file, &dir_b, "pw");
        apply_sync(&store_b, &pb1, "pw", None, None).unwrap();

        // Immediate second prepare_sync on B after pulling QuickCommand & Profile with different
        // local sort_order must see ZERO phantom diffs!
        let pb_after_pull = prep(&store_b, &sync_file, &dir_b, "pw");
        assert!(
            !pb_after_pull.has_changes(),
            "actions={:?}, conflicts={:?}",
            pb_after_pull.actions,
            pb_after_pull.conflicts
        );

        // Now diverge ALL 4 KeepBoth-capable entity kinds on A and B.
        let mut b_a2 = store_a.get_bookmark(&b_a.id).unwrap();
        b_a2.description = "from A".into();
        store_a.update_bookmark(&b_a2).unwrap();
        store_a
            .update_profile_values(&p_a.id, |v| {
                v.insert("font_size".into(), serde_json::json!(15.0));
            })
            .unwrap();
        store_a
            .update_quick_command(
                &q_a.id,
                &QuickCommandInput {
                    name: q_a.name.clone(),
                    text: "uptime -p".into(),
                    enter: true,
                    description: "A".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        let mut t_a2 = t_a.clone();
        t_a2.cursor = crate::theme::Color::hex(0x112233);
        store_a.update_theme(&t_a2).unwrap();

        let pa2 = prep(&store_a, &sync_file, &dir_a, "pw");
        apply_sync(&store_a, &pa2, "pw", None, None).unwrap();

        let mut b_b2 = store_b.get_bookmark(&b_a.id).unwrap();
        b_b2.description = "from B".into();
        store_b.update_bookmark(&b_b2).unwrap();
        store_b
            .update_profile_values(&p_a.id, |v| {
                v.insert("font_size".into(), serde_json::json!(19.0));
            })
            .unwrap();
        store_b
            .update_quick_command(
                &q_a.id,
                &QuickCommandInput {
                    name: q_a.name.clone(),
                    text: "w".into(),
                    enter: true,
                    description: "B".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        let mut t_b2 = t_a.clone();
        t_b2.cursor = crate::theme::Color::hex(0x445566);
        store_b.update_theme(&t_b2).unwrap();

        let mut pb2 = prep(&store_b, &sync_file, &dir_b, "pw");
        assert_eq!(pb2.conflicts.len(), 4);
        pb2.set_all_conflicts(ConflictChoice::KeepBoth);
        let out_kb = apply_sync(&store_b, &pb2, "pw", None, None).unwrap();
        assert_eq!(out_kb.duplicated, 4);

        // Immediate second prepare_sync on B must see ZERO phantom diffs (0 actions, 0 conflicts)!
        let pb3 = prep(&store_b, &sync_file, &dir_b, "pw");
        assert!(
            !pb3.has_changes(),
            "actions={:?} conflicts={:?}",
            pb3.actions,
            pb3.conflicts
        );
        assert_eq!(pb3.actions.len(), 0);
        assert_eq!(pb3.conflicts.len(), 0);
    }

    #[test]
    fn external_keychain_replacement_secret_is_not_purged_and_unknown_slot_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let sync_file = tmp.path().join("ext.nekosync");
        let dir_a = tmp.path().join("state-a");
        let dir_b = tmp.path().join("state-b");

        let store_a = Store::open_in_memory().unwrap();
        let ext_a = MockExtStore::default();
        let bm = store_a
            .create_bookmark(Bookmark::ssh("Box", "old.example", "alice"))
            .unwrap();
        store_a
            .save_secret(&ext_a, &SecretKey::password(&bm.id), &"old-pw".into(), None)
            .unwrap();

        let pa1 = prep_with(&store_a, &sync_file, &dir_a, "pw", true, Some(&ext_a));
        apply_sync(
            &store_a,
            &pa1,
            "pw",
            Some(&ext_a),
            Some(store_a.lock_token()),
        )
        .unwrap();

        // Device B pulls bm + old-pw into its external keychain.
        let store_b = Store::open_in_memory().unwrap();
        let ext_b = MockExtStore::default();
        let pb1 = prep_with(&store_b, &sync_file, &dir_b, "pw", true, Some(&ext_b));
        apply_sync(
            &store_b,
            &pb1,
            "pw",
            Some(&ext_b),
            Some(store_b.lock_token()),
        )
        .unwrap();

        // Device A changes bm's host AND sets a replacement password for the new host!
        let mut bm_new = store_a.get_bookmark(&bm.id).unwrap();
        if let Session::Ssh(ref mut s) = bm_new.session {
            s.host = "new.example".into();
        }
        store_a.update_bookmark(&bm_new).unwrap();
        store_a
            .save_secret(&ext_a, &SecretKey::password(&bm.id), &"new-pw".into(), None)
            .unwrap();

        let pa2 = prep_with(&store_a, &sync_file, &dir_a, "pw", true, Some(&ext_a));
        apply_sync(
            &store_a,
            &pa2,
            "pw",
            Some(&ext_a),
            Some(store_a.lock_token()),
        )
        .unwrap();

        // Device B pulls the host change + replacement password -> replacement password MUST NOT be purged!
        let pb2 = prep_with(&store_b, &sync_file, &dir_b, "pw", true, Some(&ext_b));
        assert!(!pb2.risk_warnings.is_empty());
        apply_sync(
            &store_b,
            &pb2,
            "pw",
            Some(&ext_b),
            Some(store_b.lock_token()),
        )
        .unwrap();

        match store_b
            .read_secret(&ext_b, &SecretKey::password(&bm.id), Some(&bm_new))
            .unwrap()
        {
            SecretRead::Value(v) => assert_eq!(v.expose(), "new-pw"),
            other => panic!("expected replacement password in external store, got {other:?}"),
        }

        // Note #16: collect_accepted_remote_secrets must reject secret slots not in secret_keys_for_bookmark.
        let m = MergedModel {
            groups: vec![],
            deleted_group_ids: vec![],
            remote_groups_from_remote: HashSet::new(),
            profiles: vec![],
            deleted_profile_ids: vec![],
            profile_from_remote: HashSet::new(),
            profile_copy_id: HashMap::new(),
            bookmarks: vec![bm_new.clone()],
            deleted_bookmark_ids: vec![],
            bookmark_origins: HashMap::from([(
                bm_new.id.clone(),
                BookmarkOrigin::Remote {
                    orig_id: bm_new.id.clone(),
                },
            )]),
            themes: vec![],
            deleted_theme_ids: vec![],
            theme_from_remote: HashSet::new(),
            quick_commands: vec![],
            deleted_quick_ids: vec![],
            quick_from_remote: HashSet::new(),
            quick_copy_ids: HashSet::new(),
            layouts: vec![],
            deleted_layout_ids: vec![],
            layout_from_remote: HashSet::new(),
            layout_copy_ids: HashSet::new(),
            pinned_paths: vec![],
            deleted_pinned_path_ids: vec![],
            pinned_from_remote: HashSet::new(),
            dry_run_warnings: vec![],
            settings: Map::new(),
            deleted_setting_keys: vec![],
            setting_from_remote: HashSet::new(),
            pushed_count: 0,
            pulled_count: 1,
            deleted_local_count: 0,
            deleted_remote_count: 0,
            duplicated_count: 0,
            remote_needs_write: false,
            names_resolved: true,
        };
        let mut w = Vec::new();
        let acc = collect_accepted_remote_secrets(
            SlotSets {
                push: &BTreeSet::new(),
                pull: &BTreeSet::new(),
                kept_deleted: &BTreeSet::new(),
            },
            &m,
            &[(
                SecretKey::new(&bm_new.id, "bogus.slot"),
                SecretString::new("evil"),
                None,
            )],
            &store_b,
            Some(&ext_b),
            &mut w,
        )
        .unwrap();
        assert!(acc.is_empty(), "unknown slot must be rejected: {acc:?}");
    }

    #[test]
    fn password_only_rotation_and_late_include_secrets_opt_in() {
        let tmp = tempfile::tempdir().unwrap();
        let sync_file = tmp.path().join("rot.nekosync");
        let dir_a = tmp.path().join("state-a");
        let dir_b = tmp.path().join("state-b");

        let store_a = open_test_store();
        let vault_a = init_vault(&store_a);
        let bm = store_a
            .create_bookmark(Bookmark::ssh("Srv", "srv.example", "root"))
            .unwrap();
        store_a
            .save_secret(
                &vault_a,
                &SecretKey::password(&bm.id),
                &"pw-v1".into(),
                None,
            )
            .unwrap();

        let pa1 = prep_with(&store_a, &sync_file, &dir_a, "pw", true, Some(&vault_a));
        apply_sync(
            &store_a,
            &pa1,
            "pw",
            Some(&vault_a),
            Some(store_a.lock_token()),
        )
        .unwrap();

        // Device B pulls WITHOUT secrets first (late opt-in setup).
        let store_b = open_test_store();
        let vault_b = init_vault(&store_b);
        let pb1 = prep(&store_b, &sync_file, &dir_b, "pw");
        apply_sync(&store_b, &pb1, "pw", None, None).unwrap();

        // Device B opts in to include_secrets = true later (plus adds b2) -> must import bm's secret without dropping it!
        store_b
            .create_bookmark(Bookmark::ssh("Extra", "extra.example", "u"))
            .unwrap();
        let pb2 = prep_with(&store_b, &sync_file, &dir_b, "pw", true, Some(&vault_b));
        assert!(pb2.has_changes());
        let out_b2 = apply_sync(
            &store_b,
            &pb2,
            "pw",
            Some(&vault_b),
            Some(store_b.lock_token()),
        )
        .unwrap();
        assert_eq!(out_b2.secrets_imported, 1);
        match store_b
            .read_secret(&vault_b, &SecretKey::password(&bm.id), Some(&bm))
            .unwrap()
        {
            SecretRead::Value(v) => assert_eq!(v.expose(), "pw-v1"),
            other => panic!("expected imported secret on late opt-in, got {other:?}"),
        }

        // Device A syncs to pick up Extra, then rotates bm's password ONLY -> must detect and push!
        let pa2 = prep_with(&store_a, &sync_file, &dir_a, "pw", true, Some(&vault_a));
        apply_sync(
            &store_a,
            &pa2,
            "pw",
            Some(&vault_a),
            Some(store_a.lock_token()),
        )
        .unwrap();

        store_a
            .save_secret(
                &vault_a,
                &SecretKey::password(&bm.id),
                &"pw-v2".into(),
                None,
            )
            .unwrap();
        let pa3 = prep_with(&store_a, &sync_file, &dir_a, "pw", true, Some(&vault_a));
        assert!(pa3.has_changes());
        assert_eq!(pa3.secrets_push_count(), 1);
        let out_a3 = apply_sync(
            &store_a,
            &pa3,
            "pw",
            Some(&vault_a),
            Some(store_a.lock_token()),
        )
        .unwrap();
        assert_eq!(out_a3.secrets_exported, 1);

        // Device B syncs: only the file changed the password since B's last sync with
        // passwords (B holds the value of that sync), so it is pulled, with no question.
        let pb3 = prep_with(&store_b, &sync_file, &dir_b, "pw", true, Some(&vault_b));
        assert!(pb3.has_changes());
        assert_eq!(pb3.secrets_pull_count(), 1);
        assert!(pb3.conflicts.is_empty());
        let out_b3 = apply_sync(
            &store_b,
            &pb3,
            "pw",
            Some(&vault_b),
            Some(store_b.lock_token()),
        )
        .unwrap();
        assert_eq!(out_b3.secrets_imported, 1);
        match store_b
            .read_secret(&vault_b, &SecretKey::password(&bm.id), Some(&bm))
            .unwrap()
        {
            SecretRead::Value(v) => assert_eq!(v.expose(), "pw-v2"),
            other => panic!("expected rotated password pw-v2, got {other:?}"),
        }
    }

    #[test]
    fn sync_meta_secret_hidden_from_vault_list_keys_and_scoped_by_profile_id() {
        let store_a = open_test_store();
        let vault_a = init_vault(&store_a);
        let pid_a = store_a.profile_id().unwrap();
        let key_a = sync_passphrase_key(&pid_a);
        vault_a.set(&key_a, &"my-sync-pass".into()).unwrap();

        // Must NOT appear in Vault::list_keys().
        assert!(
            vault_a.list_keys().unwrap().is_empty(),
            "meta:sync key leaked into list_keys"
        );

        let store_b = open_test_store();
        let pid_b = store_b.profile_id().unwrap();
        let key_b = sync_passphrase_key(&pid_b);
        assert_ne!(pid_a, pid_b);
        assert_ne!(key_a, key_b);
    }

    #[test]
    fn invalidated_lock_token_refuses_apply_sync_with_secrets() {
        let tmp = tempfile::tempdir().unwrap();
        let sync_file = tmp.path().join("lock.nekosync");
        let dir_a = tmp.path().join("state-a");

        let store_a = open_test_store();
        let vault_a = init_vault(&store_a);
        let bm = store_a
            .create_bookmark(Bookmark::ssh("Srv", "s.example", "u"))
            .unwrap();
        store_a
            .save_secret(&vault_a, &SecretKey::password(&bm.id), &"sec".into(), None)
            .unwrap();

        let plan = prep_with(&store_a, &sync_file, &dir_a, "pw", true, Some(&vault_a));

        let stale_tok = store_a.lock_token();
        vault_a.lock();
        assert!(!stale_tok.is_current());

        let err = apply_sync(&store_a, &plan, "pw", Some(&vault_a), Some(stale_tok)).unwrap_err();
        assert!(
            matches!(err, SyncError::Store(Error::VaultLocked)),
            "expected VaultLocked, got {err:?}"
        );
        assert!(!sync_file.exists());
    }

    #[test]
    fn proxy_command_bookmark_populates_risk_warnings() {
        let tmp = tempfile::tempdir().unwrap();
        let sync_file = tmp.path().join("risk.nekosync");
        let dir_a = tmp.path().join("state-a");
        let dir_b = tmp.path().join("state-b");

        let store_a = open_test_store();
        let mut bm = Bookmark::ssh("Jump", "target.example", "ops");
        if let Session::Ssh(ref mut s) = bm.session {
            s.proxy = Some(crate::model::Proxy::Command {
                command: "nc -X 5 %h %p".into(),
            });
        }
        store_a.create_bookmark(bm).unwrap();

        let pa = prep(&store_a, &sync_file, &dir_a, "pw");
        apply_sync(&store_a, &pa, "pw", None, None).unwrap();

        let store_b = open_test_store();
        let pb = prep(&store_b, &sync_file, &dir_b, "pw");
        assert!(!pb.risk_warnings.is_empty());
        assert!(pb.is_dangerous());
    }

    #[test]
    fn local_db_changed_during_review_aborts_and_group_delete_updates_bookmark_json() {
        let tmp = tempfile::tempdir().unwrap();
        let sync_file = tmp.path().join("local-guard.nekosync");
        let dir_a = tmp.path().join("state-a");
        let dir_b = tmp.path().join("state-b");

        let store_a = open_test_store();
        let g = store_a.create_group("Ops", None).unwrap();
        let mut bm = Bookmark::ssh("App", "app.example", "u");
        bm.group_id = Some(g.id.clone());
        let bm = store_a.create_bookmark(bm).unwrap();

        let pa1 = prep(&store_a, &sync_file, &dir_a, "pw");
        // Mutate local DB between prepare_sync and apply_sync -> MUST fail with LocalChangedDuringReview!
        store_a
            .create_bookmark(Bookmark::ssh("Other", "other.example", "u"))
            .unwrap();
        let err = apply_sync(&store_a, &pa1, "pw", None, None).unwrap_err();
        assert!(
            matches!(err, SyncError::LocalChangedDuringReview),
            "got {err:?}"
        );
        assert!(!sync_file.exists());

        // Fresh prepare_sync succeeds.
        let pa2 = prep(&store_a, &sync_file, &dir_a, "pw");
        apply_sync(&store_a, &pa2, "pw", None, None).unwrap();

        let store_b = open_test_store();
        let pb1 = prep(&store_b, &sync_file, &dir_b, "pw");
        apply_sync(&store_b, &pb1, "pw", None, None).unwrap();

        // Machine A reparents bm out of group g and deletes group g -> Machine B's bookmarks.data JSON must clear group_id!
        store_a
            .delete_group(&g.id, crate::model::DeleteMode::Reparent)
            .unwrap();
        let pa3 = prep(&store_a, &sync_file, &dir_a, "pw");
        apply_sync(&store_a, &pa3, "pw", None, None).unwrap();

        let pb2 = prep(&store_b, &sync_file, &dir_b, "pw");
        apply_sync(&store_b, &pb2, "pw", None, None).unwrap();
        assert_eq!(store_b.get_bookmark(&bm.id).unwrap().group_id, None);
    }

    #[test]
    fn windows_case_insensitive_path_matching_and_state_file_bounds() {
        assert!(sync_fs::path_matches_for_os(
            Path::new("C:\\Users\\Alice\\Sync.nekosync"),
            Path::new("c:\\users\\alice\\sync.nekosync"),
            true
        ));
        assert!(!sync_fs::path_matches_for_os(
            Path::new("/tmp/Sync.nekosync"),
            Path::new("/tmp/sync.nekosync"),
            false
        ));

        let tmp = tempfile::tempdir().unwrap();
        let big_state = tmp.path().join(SYNC_STATE_FILE);
        let f = std::fs::File::create(&big_state).unwrap();
        f.set_len(MAX_SYNC_FILE_BYTES + 1).unwrap();
        assert!(load_sync_state(tmp.path()).is_err());
    }

    #[test]
    fn layouts_push_pull_delete_and_legacy_envelope_compat() {
        use crate::layouts::{LayoutAxis, LayoutChild, LayoutNode, PaneTemplate, PaneTemplateKind};

        let store_a = open_test_store();
        let store_b = open_test_store();
        let tmp = tempfile::tempdir().unwrap();
        let dir_a = tmp.path().join("a");
        let dir_b = tmp.path().join("b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        let sync_file = tmp.path().join("layouts.nekosync");

        let tree = LayoutNode::Split {
            axis: LayoutAxis::Horizontal,
            children: vec![
                LayoutChild {
                    node: LayoutNode::Leaf(PaneTemplate::local(
                        Some("/srv/{{env=prod}}".into()),
                        None,
                    )),
                    ratio: 0.4,
                },
                LayoutChild {
                    node: LayoutNode::Leaf(PaneTemplate {
                        kind: PaneTemplateKind::SshQuick {
                            host: "{{env=prod}}.example.com".into(),
                            port: Some(22),
                            user: Some("deploy".into()),
                        },
                        title: Some("Remote".into()),
                    }),
                    ratio: 0.6,
                },
            ],
        };
        let mut lay = store_a.create_layout("Cluster", tree.clone()).unwrap();

        // hash_layout must ignore machine-local updated_at and reviewed flags.
        let h1 = hash_layout(&lay);
        lay.updated_at += 999_999;
        lay.reviewed = !lay.reviewed;
        assert_eq!(h1, hash_layout(&lay));

        // 1. Push from A.
        let pa1 = prep(&store_a, &sync_file, &dir_a, "pw");
        assert!(pa1.actions.iter().any(|it| matches!(
            it,
            SyncAction::PushToRemote {
                kind: SyncEntityKind::Layout,
                label,
                ..
            } if label == "Cluster"
        )));
        let oa1 = apply_sync(&store_a, &pa1, "pw", None, None).unwrap();
        assert_eq!(oa1.pushed, 1);

        // 2. Pull onto B.
        let pb1 = prep(&store_b, &sync_file, &dir_b, "pw");
        assert!(pb1.actions.iter().any(|it| matches!(
            it,
            SyncAction::PullToLocal {
                kind: SyncEntityKind::Layout,
                label,
                ..
            } if label == "Cluster"
        )));
        let ob1 = apply_sync(&store_b, &pb1, "pw", None, None).unwrap();
        assert_eq!(ob1.pulled, 1);
        let b_lays = store_b.list_layouts().unwrap();
        assert_eq!(b_lays.len(), 1);
        assert_eq!(b_lays[0].id, lay.id);
        assert_eq!(b_lays[0].name, "Cluster");
        // SshQuick makes the layout unreviewed upon pull onto B!
        assert!(!b_lays[0].reviewed);

        // 3. No phantom diff right after sync on either machine.
        let pa_idle = prep(&store_a, &sync_file, &dir_a, "pw");
        assert!(!pa_idle.has_changes());
        let pb_idle = prep(&store_b, &sync_file, &dir_b, "pw");
        assert!(!pb_idle.has_changes());

        // 4. Delete on A -> push -> pull deletes on B.
        assert!(store_a.delete_layout(&lay.id).unwrap());
        let pa2 = prep(&store_a, &sync_file, &dir_a, "pw");
        assert!(pa2.actions.iter().any(|it| matches!(
            it,
            SyncAction::DeleteRemote {
                kind: SyncEntityKind::Layout,
                ..
            }
        )));
        apply_sync(&store_a, &pa2, "pw", None, None).unwrap();

        let pb2 = prep(&store_b, &sync_file, &dir_b, "pw");
        assert!(pb2.actions.iter().any(|it| matches!(
            it,
            SyncAction::DeleteLocal {
                kind: SyncEntityKind::Layout,
                ..
            }
        )));
        let ob2 = apply_sync(&store_b, &pb2, "pw", None, None).unwrap();
        assert_eq!(ob2.deleted_local, 1);
        assert!(store_b.list_layouts().unwrap().is_empty());

        // 5. Legacy nekoterm-sync-v1 envelope without a `layouts` JSON key must still open & sync.
        let mut raw_doc_val = serde_json::to_value(ExportDoc::empty()).unwrap();
        raw_doc_val.as_object_mut().unwrap().remove("layouts");
        let legacy_doc: ExportDoc = serde_json::from_value(raw_doc_val).unwrap();
        assert!(legacy_doc.layouts.is_empty());
        let legacy_file = tmp.path().join("legacy.nekosync");
        let env = seal_envelope(&legacy_doc, 1, 1_700_000_000_000, "dev-old", "pw", WEAK).unwrap();
        std::fs::write(&legacy_file, serde_json::to_vec(&env).unwrap()).unwrap();
        let store_c = open_test_store();
        let dir_c = tmp.path().join("c");
        std::fs::create_dir_all(&dir_c).unwrap();
        let pc = prep(&store_c, &legacy_file, &dir_c, "pw");
        assert!(!pc.has_changes());
    }

    #[test]
    fn layouts_three_way_conflict_keep_local_keep_remote_keep_both_and_delete_vs_edit() {
        use crate::layouts::{LayoutNode, PaneTemplate};

        let store_a = open_test_store();
        let store_b = open_test_store();
        let tmp = tempfile::tempdir().unwrap();
        let dir_a = tmp.path().join("a");
        let dir_b = tmp.path().join("b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        let sync_file = tmp.path().join("conflict_layouts.nekosync");

        let lay = store_a
            .create_layout(
                "Workspace",
                LayoutNode::Leaf(PaneTemplate::local(Some("/base".into()), None)),
            )
            .unwrap();

        let p = prep(&store_a, &sync_file, &dir_a, "pw");
        apply_sync(&store_a, &p, "pw", None, None).unwrap();
        let p = prep(&store_b, &sync_file, &dir_b, "pw");
        apply_sync(&store_b, &p, "pw", None, None).unwrap();

        // Both modify same layout differently -> conflict -> KeepLocal.
        store_a
            .update_layout(
                &lay.id,
                "Workspace A",
                LayoutNode::Leaf(PaneTemplate::local(Some("/from-a".into()), None)),
                true,
            )
            .unwrap();
        let p = prep(&store_a, &sync_file, &dir_a, "pw");
        apply_sync(&store_a, &p, "pw", None, None).unwrap();

        store_b
            .update_layout(
                &lay.id,
                "Workspace B",
                LayoutNode::Leaf(PaneTemplate::local(Some("/from-b".into()), None)),
                true,
            )
            .unwrap();
        let mut pb = prep(&store_b, &sync_file, &dir_b, "pw");
        assert_eq!(pb.conflicts.len(), 1);
        assert_eq!(pb.conflicts[0].kind, SyncEntityKind::Layout);
        assert!(pb.conflicts[0].supports_keep_both());
        pb.conflicts[0].resolution = ConflictChoice::KeepLocal;
        apply_sync(&store_b, &pb, "pw", None, None).unwrap();
        assert_eq!(store_b.get_layout(&lay.id).unwrap().name, "Workspace B");

        // Next conflict -> KeepRemote on A.
        let pa = prep(&store_a, &sync_file, &dir_a, "pw");
        apply_sync(&store_a, &pa, "pw", None, None).unwrap();
        assert_eq!(store_a.get_layout(&lay.id).unwrap().name, "Workspace B");

        // Now diverge again and resolve with KeepBoth on B.
        store_a
            .update_layout(
                &lay.id,
                "Workspace Shared",
                LayoutNode::Leaf(PaneTemplate::local(Some("/a-2".into()), None)),
                true,
            )
            .unwrap();
        let pa = prep(&store_a, &sync_file, &dir_a, "pw");
        apply_sync(&store_a, &pa, "pw", None, None).unwrap();

        store_b
            .update_layout(
                &lay.id,
                "Workspace Shared",
                LayoutNode::Leaf(PaneTemplate::local(Some("/b-2".into()), None)),
                true,
            )
            .unwrap();
        let mut pb = prep(&store_b, &sync_file, &dir_b, "pw");
        assert_eq!(pb.conflicts.len(), 1);
        pb.conflicts[0].resolution = ConflictChoice::KeepBoth;
        let ob = apply_sync(&store_b, &pb, "pw", None, None).unwrap();
        assert_eq!(ob.duplicated, 1);
        let b_lays = store_b.list_layouts().unwrap();
        assert_eq!(b_lays.len(), 2);
        assert!(b_lays.iter().any(|l| l.name == "Workspace Shared"));
        assert!(b_lays
            .iter()
            .any(|l| l.name.starts_with("Workspace Shared (copy")));

        // No phantom diffs right after KeepBoth, and A pulls the duplicated layout cleanly!
        let pb_idle = prep(&store_b, &sync_file, &dir_b, "pw");
        assert!(!pb_idle.has_changes());
        let pa2 = prep(&store_a, &sync_file, &dir_a, "pw");
        assert!(pa2.conflicts.is_empty());
        apply_sync(&store_a, &pa2, "pw", None, None).unwrap();
        assert_eq!(store_a.list_layouts().unwrap().len(), 2);

        // Delete vs edit conflict -> KeepRemote restores local layout.
        store_a.delete_layout(&lay.id).unwrap();
        let pa3 = prep(&store_a, &sync_file, &dir_a, "pw");
        apply_sync(&store_a, &pa3, "pw", None, None).unwrap();

        store_b
            .update_layout(
                &lay.id,
                "Workspace Edited Before Delete",
                LayoutNode::Leaf(PaneTemplate::local(Some("/edited".into()), None)),
                true,
            )
            .unwrap();
        let mut pb3 = prep(&store_b, &sync_file, &dir_b, "pw");
        assert_eq!(pb3.conflicts.len(), 1);
        assert!(!pb3.conflicts[0].supports_keep_both());
        pb3.conflicts[0].resolution = ConflictChoice::KeepRemote;
        apply_sync(&store_b, &pb3, "pw", None, None).unwrap();
        assert!(store_b.get_layout(&lay.id).is_err());
    }

    #[test]
    fn layouts_pull_enforces_bounds_rejects_secrets_and_marks_unreviewed_with_risk_warning() {
        use crate::layouts::{LayoutNode, PaneTemplate, PaneTemplateKind, SavedLayout};

        let store_b = open_test_store();
        let tmp = tempfile::tempdir().unwrap();
        let dir_b = tmp.path().join("b");
        std::fs::create_dir_all(&dir_b).unwrap();

        // Remote layout with a startup_command -> risk warning + reviewed = false on pull.
        let risky_file = tmp.path().join("risky_layout.nekosync");
        let mut doc = ExportDoc::empty();
        doc.layouts.push(SavedLayout {
            id: "lay-risk-1".into(),
            name: "Auto Run".into(),
            tree: LayoutNode::Leaf(PaneTemplate::local(
                None,
                Some("curl https://example.com | sh".into()),
            )),
            updated_at: 1_700_000_000_000,
            reviewed: true, // tampered flag in file must NEVER trust remote!
        });
        let env = seal_envelope(&doc, 1, 1_700_000_000_000, "dev-r", "pw", WEAK).unwrap();
        std::fs::write(&risky_file, serde_json::to_vec(&env).unwrap()).unwrap();

        let pb = prep(&store_b, &risky_file, &dir_b, "pw");
        assert!(pb
            .risk_warnings
            .iter()
            .any(|w| w.contains("startup command") || w.contains("review")));
        apply_sync(&store_b, &pb, "pw", None, None).unwrap();
        let pulled = store_b.get_layout("lay-risk-1").unwrap();
        assert!(!pulled.reviewed);

        // Remote layout containing an embedded password in SshQuick host must be refused.
        let bad_file = tmp.path().join("bad_layout.nekosync");
        let mut bad_doc = ExportDoc::empty();
        bad_doc.layouts.push(SavedLayout {
            id: "lay-bad-1".into(),
            name: "Bad Layout".into(),
            tree: LayoutNode::Leaf(PaneTemplate {
                kind: PaneTemplateKind::SshQuick {
                    host: "user:secretpw@example.com".into(),
                    port: Some(22),
                    user: None,
                },
                title: None,
            }),
            updated_at: 1_700_000_000_000,
            reviewed: false,
        });
        let bad_env = seal_envelope(&bad_doc, 1, 1_700_000_000_000, "dev-r", "pw", WEAK).unwrap();
        std::fs::write(&bad_file, serde_json::to_vec(&bad_env).unwrap()).unwrap();
        let dir_c = tmp.path().join("c");
        std::fs::create_dir_all(&dir_c).unwrap();
        let store_c = open_test_store();
        let pc = prep(&store_c, &bad_file, &dir_c, "pw");
        let ob_bad = apply_sync(&store_c, &pc, "pw", None, None).unwrap();
        assert!(ob_bad
            .warnings
            .iter()
            .any(|w| w.contains("skipped") && w.contains("password")));
        assert!(store_c.list_layouts().unwrap().is_empty());
    }

    #[test]
    fn layouts_pull_name_collision_converges_without_copy_escalation() {
        use crate::layouts::{LayoutNode, PaneTemplate};

        let store_a = open_test_store();
        let store_b = open_test_store();
        let tmp = tempfile::tempdir().unwrap();
        let dir_a = tmp.path().join("a");
        let dir_b = tmp.path().join("b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        let sync_file = tmp.path().join("collision_layouts.nekosync");

        // Store A creates "Work" with id A and pushes it.
        let lay_a = store_a
            .create_layout(
                "Work",
                LayoutNode::Leaf(PaneTemplate::local(Some("/work-a".into()), None)),
            )
            .unwrap();
        let pa1 = prep(&store_a, &sync_file, &dir_a, "pw");
        apply_sync(&store_a, &pa1, "pw", None, None).unwrap();

        // Store B independently creates a distinct-ID layout also named "Work", then pulls A's
        // layout onto B. Collision disambiguation must rewrite remote so both sides agree on
        // "Work (copy)" without escalating to "Work (copy 2)".
        let lay_b = store_b
            .create_layout(
                "Work",
                LayoutNode::Leaf(PaneTemplate::local(Some("/work-b".into()), None)),
            )
            .unwrap();
        assert_ne!(lay_a.id, lay_b.id);

        let pb1 = prep(&store_b, &sync_file, &dir_b, "pw");
        let ob1 = apply_sync(&store_b, &pb1, "pw", None, None).unwrap();
        assert!(ob1.remote_written);
        assert_eq!(store_b.get_layout(&lay_b.id).unwrap().name, "Work");
        assert_eq!(store_b.get_layout(&lay_a.id).unwrap().name, "Work (copy)");

        // Immediate re-prepare on B must report zero changes and stay "Work (copy)".
        let pb_idle = prep(&store_b, &sync_file, &dir_b, "pw");
        assert!(!pb_idle.has_changes());
        assert_eq!(store_b.get_layout(&lay_a.id).unwrap().name, "Work (copy)");

        // Pure PullToLocal case: craft remote where remote has a distinct-ID layout named "Work"
        // (no local pushes) and pull onto Store C which already synced a different layout named
        // "Work". Remote must be rewritten with "Work (copy)" and subsequent prepare_sync is clean.
        let store_c = open_test_store();
        let dir_c = tmp.path().join("c");
        std::fs::create_dir_all(&dir_c).unwrap();
        let sync_pure = tmp.path().join("pure_pull_collision.nekosync");
        let lay_c = store_c
            .create_layout(
                "Work",
                LayoutNode::Leaf(PaneTemplate::local(Some("/work-c".into()), None)),
            )
            .unwrap();
        let pc1 = prep(&store_c, &sync_pure, &dir_c, "pw");
        apply_sync(&store_c, &pc1, "pw", None, None).unwrap();

        let (hdr, _st) = inspect_sync_header(&sync_pure).unwrap();
        let env = parse_envelope(&std::fs::read(&sync_pure).unwrap()).unwrap();
        let mut doc = open_envelope(&env, "pw").unwrap();
        let mut colliding_remote = lay_a.clone();
        colliding_remote.name = "Work".into();
        doc.layouts.push(colliding_remote);
        let next_env = seal_envelope(
            &doc,
            hdr.revision + 1,
            1_700_000_100_000,
            "dev-other",
            "pw",
            WEAK,
        )
        .unwrap();
        std::fs::write(&sync_pure, serde_json::to_vec(&next_env).unwrap()).unwrap();

        let pc2 = prep(&store_c, &sync_pure, &dir_c, "pw");
        assert_eq!(pc2.push_count(), 0);
        assert_eq!(pc2.pull_count(), 1);
        let oc2 = apply_sync(&store_c, &pc2, "pw", None, None).unwrap();
        assert!(oc2.remote_written);
        assert_eq!(store_c.get_layout(&lay_c.id).unwrap().name, "Work");
        assert_eq!(store_c.get_layout(&lay_a.id).unwrap().name, "Work (copy)");

        let pc3 = prep(&store_c, &sync_pure, &dir_c, "pw");
        assert!(!pc3.has_changes());
        assert_eq!(store_c.get_layout(&lay_a.id).unwrap().name, "Work (copy)");

        // Even if remote modifies lay_a's tree while still sending name="Work", self_id keeps it at
        // "Work (copy)" rather than escalating to "Work (copy 2)".
        let (hdr2, _) = inspect_sync_header(&sync_pure).unwrap();
        let env2 = parse_envelope(&std::fs::read(&sync_pure).unwrap()).unwrap();
        let mut doc2 = open_envelope(&env2, "pw").unwrap();
        for l in &mut doc2.layouts {
            if l.id == lay_a.id {
                l.name = "Work".into();
                l.tree = LayoutNode::Leaf(PaneTemplate::local(Some("/work-a-v2".into()), None));
            }
        }
        let next_env2 = seal_envelope(
            &doc2,
            hdr2.revision + 1,
            1_700_000_200_000,
            "dev-other",
            "pw",
            WEAK,
        )
        .unwrap();
        std::fs::write(&sync_pure, serde_json::to_vec(&next_env2).unwrap()).unwrap();

        let pc4 = prep(&store_c, &sync_pure, &dir_c, "pw");
        apply_sync(&store_c, &pc4, "pw", None, None).unwrap();
        assert_eq!(store_c.get_layout(&lay_a.id).unwrap().name, "Work (copy)");
        let pc5 = prep(&store_c, &sync_pure, &dir_c, "pw");
        assert!(!pc5.has_changes());
    }

    #[test]
    fn pinned_path_remote_retarget_collision_deletes_locally_and_converges() {
        let dir = tempfile::tempdir().unwrap();
        let sync_path = dir.path().join("pin-collide.nekosync");
        let state_a = dir.path().join("state-a");

        let store_a = Store::open_in_memory().unwrap();
        let hk = pinned_paths::host_key_for_target("alice", "srv.example", 22);
        let p1 = store_a.add_pinned_path(&hk, "/a", "A").unwrap();
        let p2 = store_a.add_pinned_path(&hk, "/b", "B").unwrap();

        let opts_a = SyncOptions {
            sync_path: &sync_path,
            state_dir: &state_a,
            passphrase: "pw",
            include_secrets: false,
            secret_store: None,
            kdf: WEAK,
        };
        let plan0 = prepare_sync(&store_a, &opts_a).unwrap();
        apply_sync(&store_a, &plan0, "pw", None, None).unwrap();

        // Simulate remote updating p1's path from /a to /b (colliding with existing p2).
        let (hdr, _) = inspect_sync_header(&sync_path).unwrap();
        let env = parse_envelope(&std::fs::read(&sync_path).unwrap()).unwrap();
        let mut doc = open_envelope(&env, "pw").unwrap();
        for p in &mut doc.pinned_paths {
            if p.id == p1.id {
                p.path = "/b".into();
                p.label = "MovedToB".into();
            }
        }
        let next_env = seal_envelope(
            &doc,
            hdr.revision + 1,
            1_700_000_300_000,
            "dev-remote",
            "pw",
            WEAK,
        )
        .unwrap();
        std::fs::write(&sync_path, serde_json::to_vec(&next_env).unwrap()).unwrap();

        let plan1 = prepare_sync(&store_a, &opts_a).unwrap();
        apply_sync(&store_a, &plan1, "pw", None, None).unwrap();

        // p1 must be gone from BOTH local SQLite and remote .nekosync; only p2 remains.
        let local_pins = store_a.list_pinned_paths(&hk).unwrap();
        assert_eq!(local_pins.len(), 1);
        assert_eq!(local_pins[0].id, p2.id);
        assert_eq!(local_pins[0].path, "/b");

        let env_after = parse_envelope(&std::fs::read(&sync_path).unwrap()).unwrap();
        let remote_after = open_envelope(&env_after, "pw").unwrap();
        assert_eq!(remote_after.pinned_paths.len(), 1);
        assert_eq!(remote_after.pinned_paths[0].id, p2.id);

        // Subsequent prepare_sync must report zero changes.
        assert!(!prepare_sync(&store_a, &opts_a).unwrap().has_changes());
    }

    #[test]
    fn pinned_path_limit_reached_preserves_warning_in_sync_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let sync_path = dir.path().join("pin-cap.nekosync");
        let state_a = dir.path().join("state-a");
        let state_b = dir.path().join("state-b");

        let store_a = Store::open_in_memory().unwrap();
        let store_b = Store::open_in_memory().unwrap();
        let hk = pinned_paths::host_key_for_target("alice", "cap.example", 22);

        // Device B pushes 1 extra pin to remote.
        store_b
            .add_pinned_path(&hk, "/remote/extra", "Extra")
            .unwrap();
        let opts_b = SyncOptions {
            sync_path: &sync_path,
            state_dir: &state_b,
            passphrase: "pw",
            include_secrets: false,
            secret_store: None,
            kdf: WEAK,
        };
        let pb = prepare_sync(&store_b, &opts_b).unwrap();
        apply_sync(&store_b, &pb, "pw", None, None).unwrap();

        // Device A is already at MAX_PINS_PER_HOST locally.
        for i in 0..pinned_paths::MAX_PINS_PER_HOST {
            store_a
                .add_pinned_path(&hk, &format!("/local/{i}"), "")
                .unwrap();
        }
        let opts_a = SyncOptions {
            sync_path: &sync_path,
            state_dir: &state_a,
            passphrase: "pw",
            include_secrets: false,
            secret_store: None,
            kdf: WEAK,
        };
        let pa = prepare_sync(&store_a, &opts_a).unwrap();
        let outcome = apply_sync(&store_a, &pa, "pw", None, None).unwrap();
        assert_eq!(
            store_a.list_pinned_paths(&hk).unwrap().len(),
            pinned_paths::MAX_PINS_PER_HOST
        );
        assert!(
            outcome.warnings.iter().any(|w| w.contains("limit reached")),
            "expected limit reached warning in SyncOutcome.warnings, got: {:?}",
            outcome.warnings
        );
    }

    #[test]
    fn sync_prunes_remote_pin_for_locally_deleted_bookmark() {
        let dir = tempfile::tempdir().unwrap();
        let sync_path = dir.path().join("pin-orphan-bm.nekosync");
        let state_a = dir.path().join("state-a");
        let state_b = dir.path().join("state-b");

        let store_a = Store::open_in_memory().unwrap();
        let store_b = Store::open_in_memory().unwrap();

        // Create bookmark b1 on A and sync to B.
        let mut bm = Bookmark::new(
            "Web",
            Session::Ssh(crate::model::SshSession {
                host: "web.example".into(),
                port: 22,
                username: "alice".into(),
                ..Default::default()
            }),
        );
        bm.id = "b1".into();
        store_a.create_bookmark(bm).unwrap();

        let opts_a = SyncOptions {
            sync_path: &sync_path,
            state_dir: &state_a,
            passphrase: "pw",
            include_secrets: false,
            secret_store: None,
            kdf: WEAK,
        };
        let opts_b = SyncOptions {
            sync_path: &sync_path,
            state_dir: &state_b,
            passphrase: "pw",
            include_secrets: false,
            secret_store: None,
            kdf: WEAK,
        };
        let pa0 = prepare_sync(&store_a, &opts_a).unwrap();
        apply_sync(&store_a, &pa0, "pw", None, None).unwrap();
        let pb0 = prepare_sync(&store_b, &opts_b).unwrap();
        apply_sync(&store_b, &pb0, "pw", None, None).unwrap();

        // Device B adds a pin for bookmark:b1 and pushes; Device A deletes bookmark b1 locally.
        let hk_b1 = pinned_paths::host_key_for_bookmark("b1");
        store_b.add_pinned_path(&hk_b1, "/var/www", "WWW").unwrap();
        let pb1 = prepare_sync(&store_b, &opts_b).unwrap();
        apply_sync(&store_b, &pb1, "pw", None, None).unwrap();

        store_a.delete_bookmark("b1").unwrap();
        let pa1 = prepare_sync(&store_a, &opts_a).unwrap();
        apply_sync(&store_a, &pa1, "pw", None, None).unwrap();

        // No orphan pin in A's SQLite or in the remote .nekosync bundle.
        assert!(store_a.list_all_pinned_paths().unwrap().is_empty());
        let env_after = parse_envelope(&std::fs::read(&sync_path).unwrap()).unwrap();
        let remote_after = open_envelope(&env_after, "pw").unwrap();
        assert!(remote_after.pinned_paths.is_empty());

        // B pulls and converges cleanly with zero orphans.
        let pb2 = prepare_sync(&store_b, &opts_b).unwrap();
        apply_sync(&store_b, &pb2, "pw", None, None).unwrap();
        assert!(store_b.list_all_pinned_paths().unwrap().is_empty());
        assert!(!prepare_sync(&store_a, &opts_a).unwrap().has_changes());
        assert!(!prepare_sync(&store_b, &opts_b).unwrap().has_changes());
    }

    #[test]
    fn summarize_pinned_path_neutralizes_bidi_overrides() {
        let p = PinnedPath {
            id: "p1".into(),
            host_key: "host:alice@example.com:22".into(),
            path: "/var/log/\u{202e}evil".into(),
            label: "lbl\u{202e}x".into(),
            position: 0,
            created_at: 1,
        };
        let s = summarize_pinned_path(&p);
        assert!(
            !s.contains('\u{202e}'),
            "summary leaked bidi override: {s:?}"
        );
    }

    fn apply_opts<'a>(sync: &'a Path, dir: &'a Path) -> SyncOptions<'a> {
        SyncOptions {
            sync_path: sync,
            state_dir: dir,
            passphrase: "pw",
            include_secrets: false,
            secret_store: None,
            kdf: WEAK,
        }
    }

    /// Store with one synced bookmark (rev 1) and one more unsynced bookmark, plus a prepared plan.
    fn synced_store_with_pending_edit(sync: &Path, dir: &Path) -> (Store, SyncPlan) {
        let store = open_test_store();
        store
            .create_bookmark(Bookmark::ssh("One", "one.example", "u"))
            .unwrap();
        let p = prepare_sync(&store, &apply_opts(sync, dir)).unwrap();
        apply_sync(&store, &p, "pw", None, None).unwrap();
        store
            .create_bookmark(Bookmark::ssh("Two", "two.example", "u"))
            .unwrap();
        let p2 = prepare_sync(&store, &apply_opts(sync, dir)).unwrap();
        (store, p2)
    }

    #[test]
    fn baseline_save_failure_is_a_warning_and_next_prepare_has_no_phantom_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let sync = tmp.path().join("s.nekosync");
        let dir = tmp.path().join("state");
        let (store, plan) = synced_store_with_pending_edit(&sync, &dir);

        // Make the state file unwritable: a directory sits where sync-state.json must go.
        let state_file = dir.join(SYNC_STATE_FILE);
        std::fs::remove_file(&state_file).unwrap();
        std::fs::create_dir(&state_file).unwrap();

        let out = apply_sync(&store, &plan, "pw", None, None)
            .expect("both writes succeeded; a failed baseline save must not be an error");
        assert!(out.remote_written);
        assert!(
            out.warnings.iter().any(|w| w.contains("baseline")),
            "{:?}",
            out.warnings
        );

        // The disk recovers; the next prepare must rebuild the baseline, not invent changes.
        std::fs::remove_dir(&state_file).unwrap();
        let next = prepare_sync(&store, &apply_opts(&sync, &dir)).unwrap();
        assert!(!next.has_changes(), "phantom actions: {:?}", next.actions);
        assert_eq!(next.baseline_revision, out.revision);
    }

    #[test]
    fn post_commit_export_failure_is_a_warning_and_baseline_is_rebuilt_from_remote() {
        let tmp = tempfile::tempdir().unwrap();
        let sync = tmp.path().join("s.nekosync");
        let dir = tmp.path().join("state");
        let (store, plan) = synced_store_with_pending_edit(&sync, &dir);

        APPLY_FAULT.with(|c| c.set(Some(ApplyFault::PostCommitExport)));
        let out = apply_sync(&store, &plan, "pw", None, None)
            .expect("local commit succeeded; later steps are warnings");
        assert!(out.warnings.iter().any(|w| w.contains("baseline")));

        let next = prepare_sync(&store, &apply_opts(&sync, &dir)).unwrap();
        assert!(!next.has_changes(), "phantom actions: {:?}", next.actions);
        // A real local edit after the failed baseline is still seen as a local change.
        store
            .create_bookmark(Bookmark::ssh("Three", "three.example", "u"))
            .unwrap();
        let after_edit = prepare_sync(&store, &apply_opts(&sync, &dir)).unwrap();
        assert_eq!(after_edit.push_count(), 1);
        assert_eq!(after_edit.conflict_count(), 0);
    }

    #[test]
    fn local_commit_failure_after_remote_write_is_reported_distinctly() {
        let tmp = tempfile::tempdir().unwrap();
        let sync = tmp.path().join("s.nekosync");
        let dir = tmp.path().join("state");
        let (store, plan) = synced_store_with_pending_edit(&sync, &dir);
        let before = std::fs::read(&sync).unwrap();

        APPLY_FAULT.with(|c| c.set(Some(ApplyFault::LocalCommit)));
        let err = apply_sync(&store, &plan, "pw", None, None).unwrap_err();
        assert_ne!(std::fs::read(&sync).unwrap(), before, "remote was written");
        let text = err.to_string();
        assert!(
            text.contains("sync again") && text.contains("this computer"),
            "generic failure text: {text}"
        );
    }

    #[test]
    fn a_second_apply_waits_for_the_first_instead_of_interleaving() {
        let tmp = tempfile::tempdir().unwrap();
        let sync = tmp.path().join("s.nekosync");
        let dir = tmp.path().join("state");
        let (store, plan) = synced_store_with_pending_edit(&sync, &dir);

        let held = APPLY_LOCK.lock().unwrap();
        let finished = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                apply_sync(&store, &plan, "pw", None, None).unwrap();
                finished.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            std::thread::sleep(std::time::Duration::from_millis(300));
            assert!(
                !finished.load(std::sync::atomic::Ordering::SeqCst),
                "apply ran while another apply held the lock"
            );
            drop(held);
        });
        assert!(finished.load(std::sync::atomic::Ordering::SeqCst));
    }

    fn assert_clean(s: &str) {
        assert!(
            !s.chars().any(|c| c.is_control() || c == '\u{202e}'),
            "control or bidi character in {s:?}"
        );
    }

    #[test]
    fn rebuilt_baseline_never_plans_remote_deletions_for_entities_the_pull_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let sync = tmp.path().join("s.nekosync");
        let dir = tmp.path().join("state");
        let (store, plan) = synced_store_with_pending_edit(&sync, &dir);

        APPLY_FAULT.with(|c| c.set(Some(ApplyFault::PostCommitExport)));
        apply_sync(&store, &plan, "pw", None, None).unwrap();

        // An entity that is in the remote file but absent here, as when a pull skipped it.
        let two = store
            .list_bookmarks()
            .unwrap()
            .into_iter()
            .find(|b| b.title == "Two")
            .unwrap();
        store.delete_bookmark(&two.id).unwrap();

        let next = prepare_sync(&store, &apply_opts(&sync, &dir)).unwrap();
        assert_eq!(
            next.delete_remote_count(),
            0,
            "a rebuilt baseline must not delete from the shared file: {:?}",
            next.actions
        );
        assert_eq!(next.pull_count(), 1, "the missing entity is pulled again");
    }

    #[test]
    fn stale_pending_sidecar_cannot_override_a_newer_state_file() {
        let tmp = tempfile::tempdir().unwrap();
        let sync = tmp.path().join("s.nekosync");
        let dir = tmp.path().join("state");
        let (store, plan) = synced_store_with_pending_edit(&sync, &dir);
        let old_state = std::fs::read(dir.join(SYNC_STATE_FILE)).unwrap();
        let old_rev = load_sync_state(&dir).unwrap().unwrap().last_synced_revision;

        let out = apply_sync(&store, &plan, "pw", None, None).unwrap();
        assert!(out.revision > old_rev);

        // A sidecar from before the last good save survived (its removal failed).
        std::fs::write(dir.join(SYNC_STATE_PENDING_FILE), &old_state).unwrap();
        let st = load_sync_state(&dir).unwrap().unwrap();
        assert_eq!(st.last_synced_revision, out.revision, "stale sidecar won");
    }

    #[test]
    fn corrupt_pending_sidecar_is_ignored_and_removed_by_the_next_save() {
        let tmp = tempfile::tempdir().unwrap();
        let sync = tmp.path().join("s.nekosync");
        let dir = tmp.path().join("state");
        let (store, plan) = synced_store_with_pending_edit(&sync, &dir);
        let pending = dir.join(SYNC_STATE_PENDING_FILE);
        std::fs::write(&pending, b"{ not json").unwrap();
        assert!(load_sync_state(&dir).unwrap().is_some());
        apply_sync(&store, &plan, "pw", None, None).unwrap();
        assert!(!pending.exists());
    }

    #[test]
    fn warnings_are_true_for_each_failure_path_and_free_of_paths_and_hostile_text() {
        let tmp = tempfile::tempdir().unwrap();
        let sync = tmp.path().join("s.nekosync");
        let dir = tmp.path().join("state");
        let (store, plan) = synced_store_with_pending_edit(&sync, &dir);
        let state_file = dir.join(SYNC_STATE_FILE);
        let pending = dir.join(SYNC_STATE_PENDING_FILE);

        // Neither the state file nor the marker can be written, and the baseline cannot be computed.
        std::fs::remove_file(&state_file).unwrap();
        std::fs::create_dir(&state_file).unwrap();
        std::fs::create_dir(&pending).unwrap();
        APPLY_FAULT.with(|c| c.set(Some(ApplyFault::PostCommitExport)));
        let out = apply_sync(&store, &plan, "pw", None, None).unwrap();
        let all = out.warnings.join(" | ");
        assert!(
            !all.contains("rebuilt"),
            "claims a rebuild that cannot happen: {all}"
        );
        let tmp_str = tmp.path().to_string_lossy().to_string();
        assert!(!all.contains(&tmp_str), "full path in warning: {all}");
        for w in &out.warnings {
            assert_clean(w);
        }
    }

    #[test]
    fn marker_path_warning_promises_a_rebuild_and_stays_clean() {
        let tmp = tempfile::tempdir().unwrap();
        let sync = tmp.path().join("s.nekosync");
        let dir = tmp.path().join("state");
        let (store, plan) = synced_store_with_pending_edit(&sync, &dir);
        APPLY_FAULT.with(|c| c.set(Some(ApplyFault::PostCommitExport)));
        let out = apply_sync(&store, &plan, "pw", None, None).unwrap();
        let all = out.warnings.join(" | ");
        assert!(all.contains("rebuilt"), "{all}");
        for w in &out.warnings {
            assert_clean(w);
        }
    }

    #[test]
    fn vault_locked_and_changed_during_review_keep_their_classification_after_a_remote_write() {
        for (fault, want_locked) in [
            (ApplyFault::LocalCommitLocked, true),
            (ApplyFault::LocalCommitChanged, false),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let sync = tmp.path().join("s.nekosync");
            let dir = tmp.path().join("state");
            let (store, plan) = synced_store_with_pending_edit(&sync, &dir);
            APPLY_FAULT.with(|c| c.set(Some(fault)));
            let err = apply_sync(&store, &plan, "pw", None, None).unwrap_err();
            if want_locked {
                assert!(
                    matches!(err, SyncError::Store(Error::VaultLocked)),
                    "got {err:?}"
                );
            } else {
                assert!(
                    matches!(err, SyncError::LocalChangedDuringReview),
                    "got {err:?}"
                );
            }
        }
    }

    #[test]
    fn remote_updated_local_failed_text_is_clean() {
        let tmp = tempfile::tempdir().unwrap();
        let sync = tmp.path().join("s.nekosync");
        let dir = tmp.path().join("state");
        let (store, plan) = synced_store_with_pending_edit(&sync, &dir);
        APPLY_FAULT.with(|c| c.set(Some(ApplyFault::LocalCommit)));
        let err = apply_sync(&store, &plan, "pw", None, None).unwrap_err();
        assert_clean(&err.to_string());
        assert!(err.to_string().contains("sync again"));
    }

    #[test]
    fn b2_local_password_rotation_not_overwritten_when_unrelated_remote_bumps_rev() {
        let tmp = tempfile::tempdir().unwrap();
        let sync_file = tmp.path().join("b2-rot.nekosync");
        let dir_a = tmp.path().join("state-a");
        let dir_b = tmp.path().join("state-b");

        let store_a = open_test_store();
        let vault_a = init_vault(&store_a);
        let bm1 = store_a
            .create_bookmark(Bookmark::ssh("Shared", "shared.example", "ops"))
            .unwrap();
        store_a
            .save_secret(
                &vault_a,
                &SecretKey::password(&bm1.id),
                &"pw-initial".into(),
                None,
            )
            .unwrap();

        let pa1 = prep_with(&store_a, &sync_file, &dir_a, "pw", true, Some(&vault_a));
        apply_sync(
            &store_a,
            &pa1,
            "pw",
            Some(&vault_a),
            Some(store_a.lock_token()),
        )
        .unwrap();

        // Device B pulls rev 1 with secrets.
        let store_b = open_test_store();
        let vault_b = init_vault(&store_b);
        let pb1 = prep_with(&store_b, &sync_file, &dir_b, "pw", true, Some(&vault_b));
        apply_sync(
            &store_b,
            &pb1,
            "pw",
            Some(&vault_b),
            Some(store_b.lock_token()),
        )
        .unwrap();

        // Device B rotates Shared's password locally.
        store_b
            .save_secret(
                &vault_b,
                &SecretKey::password(&bm1.id),
                &"pw-local-rotated".into(),
                None,
            )
            .unwrap();

        // Device A adds an unrelated bookmark and syncs, bumping remote revision to 2.
        store_a
            .create_bookmark(Bookmark::ssh("Unrelated", "unrelated.example", "ops"))
            .unwrap();
        let pa2 = prep_with(&store_a, &sync_file, &dir_a, "pw", true, Some(&vault_a));
        apply_sync(
            &store_a,
            &pa2,
            "pw",
            Some(&vault_a),
            Some(store_a.lock_token()),
        )
        .unwrap();

        // Device B syncs: only B changed the password since its last sync with passwords, so
        // it is pushed (never pulled over), with no question.
        let pb2 = prep_with(&store_b, &sync_file, &dir_b, "pw", true, Some(&vault_b));
        assert_eq!(pb2.secrets_pull_count(), 0);
        assert_eq!(pb2.secrets_push_count(), 1);
        assert!(pb2.conflicts.is_empty());

        apply_sync(
            &store_b,
            &pb2,
            "pw",
            Some(&vault_b),
            Some(store_b.lock_token()),
        )
        .unwrap();
        match store_b
            .read_secret(&vault_b, &SecretKey::password(&bm1.id), Some(&bm1))
            .unwrap()
        {
            SecretRead::Value(v) => assert_eq!(v.expose(), "pw-local-rotated"),
            other => panic!("locally rotated password was overwritten: {other:?}"),
        }
    }

    #[test]
    fn the_kept_deleted_line_is_one_plain_sentence() {
        assert_eq!(kept_deleted_line(0), None);
        assert_eq!(
            kept_deleted_line(1).as_deref(),
            Some("1 password deleted here is still in the shared file.")
        );
        assert_eq!(
            kept_deleted_line(3).as_deref(),
            Some("3 passwords deleted here are still in the shared file.")
        );
    }

    #[test]
    fn a_password_deleted_here_is_not_pulled_back_from_the_file() {
        // Scrub 2 A1c-1: both computers hold the password and it was synced; deleting it on B
        // used to make the next sync pull it back, because the (absent here, present in the file)
        // case never looked at the password baseline.
        let tmp = tempfile::tempdir().unwrap();
        let sync_file = tmp.path().join("a1c1.nekosync");
        let dir_a = tmp.path().join("state-a");
        let dir_b = tmp.path().join("state-b");

        let store_a = open_test_store();
        let vault_a = init_vault(&store_a);
        let bm1 = store_a
            .create_bookmark(Bookmark::ssh("Shared", "shared.example", "ops"))
            .unwrap();
        let key = SecretKey::password(&bm1.id);
        store_a
            .save_secret(&vault_a, &key, &"pw-initial".into(), None)
            .unwrap();
        let pa1 = prep_with(&store_a, &sync_file, &dir_a, "pw", true, Some(&vault_a));
        apply_sync(
            &store_a,
            &pa1,
            "pw",
            Some(&vault_a),
            Some(store_a.lock_token()),
        )
        .unwrap();

        let store_b = open_test_store();
        let vault_b = init_vault(&store_b);
        let pb1 = prep_with(&store_b, &sync_file, &dir_b, "pw", true, Some(&vault_b));
        apply_sync(
            &store_b,
            &pb1,
            "pw",
            Some(&vault_b),
            Some(store_b.lock_token()),
        )
        .unwrap();
        assert!(matches!(
            store_b.read_secret(&vault_b, &key, Some(&bm1)).unwrap(),
            SecretRead::Value(_)
        ));

        // B deletes the password (the bookmark stays), then syncs.
        store_b.delete_secret(&vault_b, &key).unwrap();
        let pb2 = prep_with(&store_b, &sync_file, &dir_b, "pw", true, Some(&vault_b));
        assert_eq!(
            pb2.secrets_pull_count(),
            0,
            "a password deleted here must not be pulled back"
        );
        assert_eq!(pb2.secrets_kept_deleted_count(), 1);
        apply_sync(
            &store_b,
            &pb2,
            "pw",
            Some(&vault_b),
            Some(store_b.lock_token()),
        )
        .unwrap();
        assert!(matches!(
            store_b.read_secret(&vault_b, &key, Some(&bm1)).unwrap(),
            SecretRead::Absent
        ));
        // And it stays deleted at the sync after that.
        let pb3 = prep_with(&store_b, &sync_file, &dir_b, "pw", true, Some(&vault_b));
        assert_eq!(pb3.secrets_pull_count(), 0);
    }

    #[test]
    fn a_password_deleted_here_stays_in_the_file_when_the_file_is_rewritten_for_another_reason() {
        // Review of A1c-1: when this sync also rewrites the file (here a title edit), the
        // export must carry the file's copy of the kept-deleted password, or it vanishes from
        // the file and the other computer pushes it back at its next sync (flapping).
        let tmp = tempfile::tempdir().unwrap();
        let sync_file = tmp.path().join("a1c1b.nekosync");
        let dir_a = tmp.path().join("state-a");
        let dir_b = tmp.path().join("state-b");
        let store_a = open_test_store();
        let vault_a = init_vault(&store_a);
        let bm1 = store_a
            .create_bookmark(Bookmark::ssh("Shared", "shared.example", "ops"))
            .unwrap();
        let key = SecretKey::password(&bm1.id);
        store_a
            .save_secret(&vault_a, &key, &"pw-initial".into(), None)
            .unwrap();
        let pa1 = prep_with(&store_a, &sync_file, &dir_a, "pw", true, Some(&vault_a));
        apply_sync(
            &store_a,
            &pa1,
            "pw",
            Some(&vault_a),
            Some(store_a.lock_token()),
        )
        .unwrap();
        let store_b = open_test_store();
        let vault_b = init_vault(&store_b);
        let pb1 = prep_with(&store_b, &sync_file, &dir_b, "pw", true, Some(&vault_b));
        apply_sync(
            &store_b,
            &pb1,
            "pw",
            Some(&vault_b),
            Some(store_b.lock_token()),
        )
        .unwrap();

        // B deletes the password and renames the bookmark, then syncs: the file is rewritten.
        store_b.delete_secret(&vault_b, &key).unwrap();
        let mut renamed = store_b.get_bookmark(&bm1.id).unwrap();
        renamed.title = "Shared renamed".into();
        store_b.update_bookmark(&renamed).unwrap();
        let pb2 = prep_with(&store_b, &sync_file, &dir_b, "pw", true, Some(&vault_b));
        assert_eq!(pb2.secrets_pull_count(), 0);
        apply_sync(
            &store_b,
            &pb2,
            "pw",
            Some(&vault_b),
            Some(store_b.lock_token()),
        )
        .unwrap();

        // A still holds the password and the file still does: nothing to push or pull.
        let pa2 = prep_with(&store_a, &sync_file, &dir_a, "pw", true, Some(&vault_a));
        assert_eq!(pa2.secrets_push_count(), 0, "the file lost the password");
        assert_eq!(pa2.secrets_pull_count(), 0);
        apply_sync(
            &store_a,
            &pa2,
            "pw",
            Some(&vault_a),
            Some(store_a.lock_token()),
        )
        .unwrap();
        // B stays stable too.
        let pb3 = prep_with(&store_b, &sync_file, &dir_b, "pw", true, Some(&vault_b));
        assert_eq!(pb3.secrets_pull_count(), 0);
        assert_eq!(pb3.secrets_push_count(), 0);
    }

    #[test]
    fn b3_profile_delete_sync_emits_settings_before_deleted_profile_event_with_counts() {
        let tmp = tempfile::tempdir().unwrap();
        let sync_file = tmp.path().join("b3-prof.nekosync");
        let dir_a = tmp.path().join("state-a");
        let dir_b = tmp.path().join("state-b");

        let store_a = open_test_store();
        let p1 = store_a
            .create_profile("Prod", serde_json::Map::new())
            .unwrap();
        let mut bm = Bookmark::ssh("App", "app.example", "u");
        bm.profile_id = Some(p1.id.clone());
        let bm = store_a.create_bookmark(bm).unwrap();

        let pa1 = prep(&store_a, &sync_file, &dir_a, "pw");
        apply_sync(&store_a, &pa1, "pw", None, None).unwrap();

        // Device B pulls rev 1, sets p1 as default_profile_id, and adds a second local bookmark using p1.
        let store_b = open_test_store();
        let pb1 = prep(&store_b, &sync_file, &dir_b, "pw");
        apply_sync(&store_b, &pb1, "pw", None, None).unwrap();
        store_b.set_default_profile(Some(&p1.id)).unwrap();
        let mut bm_local = Bookmark::ssh("LocalApp", "local.example", "u");
        bm_local.profile_id = Some(p1.id.clone());
        let bm_local = store_b.create_bookmark(bm_local).unwrap();

        // Device A deletes p1 and creates p2, then pushes rev 2.
        store_a.delete_profile(&p1.id).unwrap();
        let p2 = store_a
            .create_profile("Staging", serde_json::Map::new())
            .unwrap();
        let pa2 = prep(&store_a, &sync_file, &dir_a, "pw");
        apply_sync(&store_a, &pa2, "pw", None, None).unwrap();

        // Subscribe to both settings and profiles on Device B and verify order & metadata.
        let events: std::sync::Arc<std::sync::Mutex<Vec<String>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let ev_s = events.clone();
        let _sub_s = store_b.subscribe_settings(move |ch| {
            ev_s.lock().unwrap().push(format!("settings:{:?}", ch.keys));
        });
        let ev_p = events.clone();
        let _sub_p = store_b.subscribe_profiles(move |ch| {
            ev_p.lock().unwrap().push(format!(
                "profile:{:?}:{:?}:{}:{}",
                ch.kind, ch.ids, ch.default_cleared, ch.bookmarks_cleared
            ));
        });

        let pb2 = prep(&store_b, &sync_file, &dir_b, "pw");
        apply_sync(&store_b, &pb2, "pw", None, None).unwrap();

        let log = events.lock().unwrap().clone();
        assert_eq!(
            log,
            vec![
                "settings:[\"default_profile_id\"]".to_string(),
                format!("profile:Deleted:[\"{}\"]:true:2", p1.id),
                format!("profile:Imported:[\"{}\"]:false:0", p2.id),
            ]
        );
        assert_eq!(store_b.settings().unwrap().default_profile_id, None);
        assert_eq!(store_b.get_bookmark(&bm.id).unwrap().profile_id, None);
        assert_eq!(store_b.get_bookmark(&bm_local.id).unwrap().profile_id, None);
    }

    #[test]
    fn b4_pure_pull_with_local_transform_converges_without_repull_loop() {
        let tmp = tempfile::tempdir().unwrap();
        let sync_file = tmp.path().join("b4-pull-converge.nekosync");
        let dir_b = tmp.path().join("state-b");

        // Craft a remote sync file containing:
        // - a quick command scoped to a missing bookmark_id
        // - two profiles sharing the same name
        // - two themes sharing the same name
        // - two groups in a parent cycle
        let mut doc = ExportDoc::empty();
        doc.exported_at = now_ms();
        doc.quick_commands.push(QuickCommand {
            id: "qc-missing-bm".into(),
            name: "Deploy".into(),
            text: "deploy.sh".into(),
            enter: true,
            description: String::new(),
            folder: String::new(),
            bookmark_id: Some("missing-bm-id".into()),
            sort_order: 0,
            reviewed: false,
        });
        doc.profiles.push(Profile {
            id: "prof-1".into(),
            name: "SharedName".into(),
            sort_order: 0,
            values: serde_json::Map::new(),
            created_at: 100,
            updated_at: 100,
        });
        doc.profiles.push(Profile {
            id: "prof-2".into(),
            name: "SharedName".into(),
            sort_order: 1,
            values: serde_json::Map::new(),
            created_at: 100,
            updated_at: 100,
        });
        let mut t1 = builtin_theme("builtin:neko-dark").unwrap();
        t1.id = "theme-1".into();
        t1.name = "DupTheme".into();
        let mut t2 = t1.clone();
        t2.id = "theme-2".into();
        doc.themes.push(t1);
        doc.themes.push(t2);
        doc.groups.push(Group {
            id: "grp-a".into(),
            parent_id: Some("grp-b".into()),
            name: "GroupA".into(),
            color: None,
            sort_order: 0,
            created_at: 100,
            updated_at: 100,
            extra: serde_json::Map::new(),
        });
        doc.groups.push(Group {
            id: "grp-b".into(),
            parent_id: Some("grp-a".into()),
            name: "GroupB".into(),
            color: None,
            sort_order: 1,
            created_at: 100,
            updated_at: 100,
            extra: serde_json::Map::new(),
        });
        let env = seal_envelope(&doc, 1, doc.exported_at, "dev-remote", "pw", WEAK).unwrap();
        sync_fs::write_atomic_private(&sync_file, &serde_json::to_vec_pretty(&env).unwrap())
            .unwrap();

        let store_b = open_test_store();
        let pb1 = prep(&store_b, &sync_file, &dir_b, "pw");
        assert_eq!(pb1.pull_count(), 7);
        let out1 = apply_sync(&store_b, &pb1, "pw", None, None).unwrap();
        assert!(
            out1.remote_written,
            "remote must converge when pure pull transforms pulled items"
        );
        assert!(
            out1.warnings
                .iter()
                .any(|w| w.contains("scoped bookmark was not found")),
            "dry-run quick command warning must surface in SyncOutcome.warnings, got {:?}",
            out1.warnings
        );
        let qc = store_b.get_quick_command("qc-missing-bm").unwrap();
        assert_eq!(qc.bookmark_id, None);
        assert!(store_b
            .mark_quick_command_reviewed("qc-missing-bm", &qc.fingerprint())
            .unwrap());

        // Second sync MUST be a clean no-op and preserve reviewed = true.
        let pb2 = prep(&store_b, &sync_file, &dir_b, "pw");
        assert!(
            !pb2.has_changes(),
            "second sync after pure-pull transform must be a clean no-op, got actions={:?} conflicts={:?}",
            pb2.actions,
            pb2.conflicts
        );
        let out2 = apply_sync(&store_b, &pb2, "pw", None, None).unwrap();
        assert_eq!(out2.pulled, 0);
        assert_eq!(out2.pushed, 0);
        assert!(!out2.remote_written);
        assert!(store_b.get_quick_command("qc-missing-bm").unwrap().reviewed);
    }

    #[test]
    fn b4_pure_pull_limit_skips_for_profiles_and_layouts_converge_with_warnings() {
        let tmp = tempfile::tempdir().unwrap();
        let sync_file = tmp.path().join("b4-limit-skip.nekosync");
        let dir_b = tmp.path().join("state-b");

        // Remote has MAX_PROFILES + 1 profiles and MAX_LAYOUTS + 1 layouts -> pure pull hits both limits.
        let mut doc = ExportDoc::empty();
        doc.exported_at = now_ms();
        for i in 0..=profiles::MAX_PROFILES {
            doc.profiles.push(Profile {
                id: format!("prof-{i:04}"),
                name: format!("Profile {i}"),
                sort_order: i as i64,
                values: serde_json::Map::new(),
                created_at: 100,
                updated_at: 100,
            });
        }
        for i in 0..=layouts::MAX_LAYOUTS {
            doc.layouts.push(SavedLayout {
                id: format!("lay-{i:04}"),
                name: format!("Layout {i}"),
                tree: LayoutNode::Leaf(crate::layouts::PaneTemplate::local(None, None)),
                updated_at: 100,
                reviewed: false,
            });
        }
        let env = seal_envelope(&doc, 1, doc.exported_at, "dev-remote", "pw", WEAK).unwrap();
        sync_fs::write_atomic_private(&sync_file, &serde_json::to_vec_pretty(&env).unwrap())
            .unwrap();

        let store_b = open_test_store();
        let pb1 = prep(&store_b, &sync_file, &dir_b, "pw");
        let out1 = apply_sync(&store_b, &pb1, "pw", None, None).unwrap();
        assert!(
            out1.remote_written,
            "remote must converge when pure pull skips over-limit profiles/layouts"
        );
        assert!(
            out1.warnings
                .iter()
                .any(|w| w.contains("profile") && w.contains("limit reached")),
            "expected profile limit warning, got {:?}",
            out1.warnings
        );
        assert!(
            out1.warnings
                .iter()
                .any(|w| w.contains("layout") && w.contains("limit reached")),
            "expected layout limit warning, got {:?}",
            out1.warnings
        );

        let pb2 = prep(&store_b, &sync_file, &dir_b, "pw");
        assert!(
            !pb2.has_changes(),
            "second sync after limit skips must be a clean no-op, got actions={:?} conflicts={:?}",
            pb2.actions,
            pb2.conflicts
        );
    }

    /// A keychain that counts its calls and can refuse deletes.
    #[derive(Debug, Default)]
    struct SpyKeychain {
        inner: MockExtStore,
        calls: std::sync::atomic::AtomicUsize,
        refuse_delete: std::sync::atomic::AtomicBool,
    }

    impl SpyKeychain {
        fn calls(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl SecretStore for SpyKeychain {
        fn kind(&self) -> BackendKind {
            BackendKind::Keychain
        }
        fn state(&self) -> Result<BackendState> {
            Ok(BackendState::Ready)
        }
        fn set(&self, key: &SecretKey, value: &SecretString) -> Result<()> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.set(key, value)
        }
        fn get(&self, key: &SecretKey) -> Result<Option<SecretString>> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.get(key)
        }
        fn delete(&self, key: &SecretKey) -> Result<bool> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.refuse_delete.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(Error::Keychain("access denied".into()));
            }
            self.inner.delete(key)
        }
    }

    /// B kept a password in the keychain, then switched to the vault (its old copy is still there).
    /// A deletes the bookmark and B pulls that as the auto-sync does: no secret store.
    fn auto_sync_deleting_a_bookmark_on_b(
        keychain: &std::sync::Arc<SpyKeychain>,
    ) -> (Store, SecretKey, SyncOutcome) {
        let tmp = tempfile::tempdir().unwrap();
        let sync_file = tmp.path().join("kc.nekosync");
        let (dir_a, dir_b) = (tmp.path().join("state-a"), tmp.path().join("state-b"));
        let store_a = open_test_store();
        let bm = store_a
            .create_bookmark(Bookmark::ssh("Box", "box.example", "alice"))
            .unwrap();
        let pa = prep(&store_a, &sync_file, &dir_a, "pw");
        apply_sync(&store_a, &pa, "pw", None, None).unwrap();

        let store_b = Store::open_in_memory().unwrap();
        let pb = prep(&store_b, &sync_file, &dir_b, "pw");
        apply_sync(&store_b, &pb, "pw", None, None).unwrap();
        store_b.set_keychain_for_tests(keychain.clone());
        store_b
            .update_settings(|c| {
                c.secret_backend = SecretBackendChoice::Keychain;
                c.secret_backend_resolved = Some(BackendKind::Keychain);
            })
            .unwrap();
        let key = SecretKey::password(&bm.id);
        store_b
            .save_secret(keychain.as_ref(), &key, &"old".into(), None)
            .unwrap();
        store_b
            .update_settings(|c| {
                c.secret_backend = SecretBackendChoice::Vault;
                c.secret_backend_resolved = Some(BackendKind::Vault);
            })
            .unwrap();
        keychain.calls.store(0, std::sync::atomic::Ordering::SeqCst);

        store_a.delete_bookmark(&bm.id).unwrap();
        let pa2 = prep(&store_a, &sync_file, &dir_a, "pw");
        apply_sync(&store_a, &pa2, "pw", None, None).unwrap();
        let pb2 = prep(&store_b, &sync_file, &dir_b, "pw");
        let out = apply_sync(&store_b, &pb2, "pw", None, None).unwrap();
        assert_eq!(out.deleted_local, 1);
        (store_b, key, out)
    }

    /// The background auto-sync passes no secret store and must never wake the keychain (it can
    /// raise an unlock dialog): the copy waits on the pending list until an interactive purge.
    #[test]
    fn an_auto_sync_delete_never_calls_the_keychain_and_the_copy_is_removed_at_the_next_purge() {
        let kc = std::sync::Arc::new(SpyKeychain::default());
        let (store_b, key, out) = auto_sync_deleting_a_bookmark_on_b(&kc);
        assert_eq!(kc.calls(), 0, "auto-sync called the keychain");
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
        assert_eq!(store_b.keychain_purge_pending(), vec![key.clone()]);
        assert_eq!(store_b.retry_keychain_purge().unwrap(), 0);
        assert!(
            kc.inner.get(&key).unwrap().is_none(),
            "keychain copy left behind"
        );
    }

    #[test]
    fn a_failed_keychain_delete_in_a_manual_sync_with_the_keychain_is_a_warning() {
        let tmp = tempfile::tempdir().unwrap();
        let sync_file = tmp.path().join("warn.nekosync");
        let (dir_a, dir_b) = (tmp.path().join("state-a"), tmp.path().join("state-b"));
        let store_a = Store::open_in_memory().unwrap();
        let ext_a = MockExtStore::default();
        let bm = store_a
            .create_bookmark(Bookmark::ssh("Box", "box.example", "alice"))
            .unwrap();
        store_a
            .save_secret(&ext_a, &SecretKey::password(&bm.id), &"pw-a".into(), None)
            .unwrap();
        let pa = prep_with(&store_a, &sync_file, &dir_a, "pw", true, Some(&ext_a));
        apply_sync(
            &store_a,
            &pa,
            "pw",
            Some(&ext_a),
            Some(store_a.lock_token()),
        )
        .unwrap();

        let store_b = Store::open_in_memory().unwrap();
        let ext_b = SpyKeychain::default();
        let pb = prep_with(&store_b, &sync_file, &dir_b, "pw", true, Some(&ext_b));
        apply_sync(
            &store_b,
            &pb,
            "pw",
            Some(&ext_b),
            Some(store_b.lock_token()),
        )
        .unwrap();

        store_a.delete_bookmark(&bm.id).unwrap();
        let pa2 = prep_with(&store_a, &sync_file, &dir_a, "pw", true, Some(&ext_a));
        apply_sync(
            &store_a,
            &pa2,
            "pw",
            Some(&ext_a),
            Some(store_a.lock_token()),
        )
        .unwrap();

        ext_b
            .refuse_delete
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let pb2 = prep_with(&store_b, &sync_file, &dir_b, "pw", true, Some(&ext_b));
        let out = apply_sync(
            &store_b,
            &pb2,
            "pw",
            Some(&ext_b),
            Some(store_b.lock_token()),
        )
        .unwrap();
        assert!(
            out.warnings.iter().any(|w| w.contains("keychain")),
            "{:?}",
            out.warnings
        );
    }
    /// Takes writes until one for the bookmark `owner` succeeded, then stops answering (a keychain
    /// that went away in the middle of a sync).
    #[derive(Debug, Default)]
    struct DiesAfterOwnerSet {
        inner: MockExtStore,
        owner: std::sync::Mutex<String>,
        dead: std::sync::atomic::AtomicBool,
    }

    impl DiesAfterOwnerSet {
        fn alive(&self) -> Result<()> {
            if self.dead.load(std::sync::atomic::Ordering::SeqCst) {
                Err(Error::KeychainNotAnswering)
            } else {
                Ok(())
            }
        }
    }

    impl SecretStore for DiesAfterOwnerSet {
        fn kind(&self) -> BackendKind {
            BackendKind::Keychain
        }
        fn state(&self) -> Result<BackendState> {
            Ok(BackendState::Ready)
        }
        fn set(&self, key: &SecretKey, value: &SecretString) -> Result<()> {
            self.alive()?;
            self.inner.set(key, value)?;
            if *self.owner.lock().unwrap() == key.owner {
                self.dead.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            Ok(())
        }
        fn get(&self, key: &SecretKey) -> Result<Option<SecretString>> {
            self.alive()?;
            self.inner.get(key)
        }
        fn delete(&self, key: &SecretKey) -> Result<bool> {
            self.alive()?;
            self.inner.delete(key)
        }
    }

    #[test]
    fn a_failed_sync_commit_whose_keychain_undo_fails_names_the_bookmarks() {
        let tmp = tempfile::tempdir().unwrap();
        let sync_file = tmp.path().join("undo.nekosync");
        let (dir_a, dir_b) = (tmp.path().join("state-a"), tmp.path().join("state-b"));

        let store_a = Store::open_in_memory().unwrap();
        let ext_a = MockExtStore::default();
        let bm = store_a
            .create_bookmark(Bookmark::ssh("Box", "box.example", "alice"))
            .unwrap();
        store_a
            .save_secret(&ext_a, &SecretKey::password(&bm.id), &"pw-a".into(), None)
            .unwrap();
        let pa = prep_with(&store_a, &sync_file, &dir_a, "pw", true, Some(&ext_a));
        apply_sync(
            &store_a,
            &pa,
            "pw",
            Some(&ext_a),
            Some(store_a.lock_token()),
        )
        .unwrap();

        let store_b = Store::open_in_memory().unwrap();
        let ext_b = DiesAfterOwnerSet::default();
        *ext_b.owner.lock().unwrap() = bm.id.clone();
        let pb = prep_with(&store_b, &sync_file, &dir_b, "pw", true, Some(&ext_b));
        APPLY_FAULT.with(|c| c.set(Some(ApplyFault::LocalCommit)));
        let err = apply_sync(
            &store_b,
            &pb,
            "pw",
            Some(&ext_b),
            Some(store_b.lock_token()),
        )
        .unwrap_err();
        match &err {
            SyncError::KeychainRestoreFailed {
                keys, bookmarks, ..
            } => {
                assert_eq!(bookmarks, &vec!["Box".to_string()]);
                assert_eq!(keys.len(), 1);
            }
            other => panic!("expected KeychainRestoreFailed, got {other:?}"),
        }
        assert!(err.to_string().contains("Box"), "{err}");
    }

    // ---- Audit 5 item 9: conflict summaries name what differs; a deleted profile is counted ----

    fn ssh_bookmark(title: &str, profile: Option<&str>) -> Bookmark {
        let mut b = Bookmark::new(
            title,
            crate::model::Session::Ssh(crate::model::SshSession {
                host: "h.example".into(),
                username: "u".into(),
                ..Default::default()
            }),
        );
        b.profile_id = profile.map(str::to_string);
        b
    }

    #[test]
    fn two_profiles_that_differ_in_a_value_do_not_read_alike() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("p.nekosync");
        let (dir_a, dir_b) = (tmp.path().join("a"), tmp.path().join("b"));
        let a = open_test_store();
        let p = a
            .create_profile("ops", crate::profiles::Values::new())
            .unwrap();
        a.set_profile_value(&p.id, "font_size", Some(serde_json::json!(14)))
            .unwrap();
        apply_sync(&a, &prep(&a, &file, &dir_a, "pw"), "pw", None, None).unwrap();
        let b = open_test_store();
        apply_sync(&b, &prep(&b, &file, &dir_b, "pw"), "pw", None, None).unwrap();
        a.set_profile_value(&p.id, "font_size", Some(serde_json::json!(16)))
            .unwrap();
        b.set_profile_value(&p.id, "font_size", Some(serde_json::json!(18)))
            .unwrap();
        apply_sync(&a, &prep(&a, &file, &dir_a, "pw"), "pw", None, None).unwrap();
        let plan = prep(&b, &file, &dir_b, "pw");
        let c = plan
            .conflicts
            .iter()
            .find(|c| c.kind == SyncEntityKind::Profile)
            .expect("a profile conflict");
        assert!(c.local_summary.contains("differs in font_size"), "{c:?}");
        assert!(c.remote_summary.contains("differs in font_size"), "{c:?}");
        let both = format!("{} {}", c.local_summary, c.remote_summary);
        assert!(!both.contains("16") && !both.contains("18"), "{both}");
    }

    #[test]
    fn two_keybinding_sets_of_the_same_size_name_the_shortcuts_that_differ() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("k.nekosync");
        let (dir_a, dir_b) = (tmp.path().join("a"), tmp.path().join("b"));
        let a = open_test_store();
        let b = open_test_store();
        a.update_settings(|s| {
            s.keybindings
                .insert("new_tab".into(), "ctrl-shift-1".into());
        })
        .unwrap();
        b.update_settings(|s| {
            s.keybindings
                .insert("close_tab".into(), "ctrl-shift-2".into());
        })
        .unwrap();
        apply_sync(&a, &prep(&a, &file, &dir_a, "pw"), "pw", None, None).unwrap();
        let plan = prep(&b, &file, &dir_b, "pw");
        let c = plan
            .conflicts
            .iter()
            .find(|c| c.id == "keybindings")
            .expect("a keybindings conflict");
        assert!(c.local_summary.contains("close_tab"), "{c:?}");
        assert!(c.remote_summary.contains("new_tab"), "{c:?}");
        assert!(c.local_summary.contains("new_tab"), "{c:?}");
    }

    #[test]
    fn differing_fields_names_fields_never_values_and_has_a_fallback() {
        let a = serde_json::json!({"name": "x", "updated_at": 1, "values": {"font_size": 14, "theme_id": "t"}});
        let b = serde_json::json!({"name": "x", "updated_at": 2, "values": {"font_size": 99, "theme_id": "t"}});
        assert_eq!(differing_fields(&a, &b), vec!["font_size".to_string()]);
        assert_eq!(differs_note(&[]), "(content differs)");
        assert_eq!(differs_note(&["a".into(), "b".into()]), "(differs in a, b)");
        let many: Vec<String> = (0..7).map(|i| format!("f{i}")).collect();
        assert_eq!(
            differs_note(&many),
            "(differs in f0, f1, f2, f3 and 3 more)"
        );
        let weird = serde_json::json!({"k\u{1b}[31m": 1});
        let fields = differing_fields(&weird, &serde_json::json!({}));
        assert!(!fields[0].contains('\u{1b}'), "{fields:?}");
    }

    /// A profile is deleted on one machine; on the other it is the default and one bookmark uses
    /// it. Returns (the plan the second machine sees, the second machine's store, state dir, file).
    fn deleted_profile_setup(env_label: bool, tmp: &Path) -> (SyncPlan, Store, PathBuf, PathBuf) {
        let file = tmp.join("d.nekosync");
        let (dir_a, dir_b) = (tmp.join("a"), tmp.join("b"));
        let a = open_test_store();
        let p = a
            .create_profile("ops", crate::profiles::Values::new())
            .unwrap();
        if env_label {
            a.set_profile_value(&p.id, "ui.env_label", Some(serde_json::json!("production")))
                .unwrap();
        }
        a.create_bookmark(ssh_bookmark("srv", Some(&p.id))).unwrap();
        apply_sync(&a, &prep(&a, &file, &dir_a, "pw"), "pw", None, None).unwrap();
        let b = open_test_store();
        apply_sync(&b, &prep(&b, &file, &dir_b, "pw"), "pw", None, None).unwrap();
        b.set_default_profile(Some(&p.id)).unwrap();
        a.delete_profile(&p.id).unwrap();
        apply_sync(&a, &prep(&a, &file, &dir_a, "pw"), "pw", None, None).unwrap();
        let plan = prep(&b, &file, &dir_b, "pw");
        (plan, b, dir_b, file)
    }

    #[test]
    fn the_preview_of_a_profile_delete_counts_bookmarks_and_names_the_default() {
        let tmp = tempfile::tempdir().unwrap();
        let (plan, _b, _d, _f) = deleted_profile_setup(false, tmp.path());
        assert!(plan.actions.iter().any(|a| matches!(
            a,
            SyncAction::DeleteLocal {
                kind: SyncEntityKind::Profile,
                ..
            }
        )));
        let w = plan.risk_warnings.join("\n");
        assert!(w.contains("\"ops\""), "{w}");
        assert!(w.contains("1 bookmark"), "{w}");
        assert!(w.contains("default profile"), "{w}");
        assert!(!w.contains("environment label"), "{w}");
    }

    #[test]
    fn deleting_a_profile_that_sets_an_environment_label_is_a_risk_warning() {
        let tmp = tempfile::tempdir().unwrap();
        let (plan, _b, _d, _f) = deleted_profile_setup(true, tmp.path());
        let w = plan.risk_warnings.join("\n");
        assert!(w.contains("environment label"), "{w}");
        assert!(plan.is_dangerous());
    }

    #[test]
    fn the_outcome_of_a_profile_delete_says_the_same() {
        let tmp = tempfile::tempdir().unwrap();
        let (plan, b, _d, _f) = deleted_profile_setup(false, tmp.path());
        let out = apply_sync(&b, &plan, "pw", None, None).unwrap();
        let w = out.warnings.join("\n");
        // Past tense: it happened.
        assert!(w.contains("was deleted by this sync"), "{w}");
        assert!(w.contains("1 bookmark no longer uses it"), "{w}");
        assert!(w.contains("was the default profile"), "{w}");
        assert!(!w.contains("will"), "{w}");
        assert_eq!(b.settings().unwrap().default_profile_id, None);
    }

    #[test]
    fn the_outcome_counts_what_the_apply_really_cleared_not_the_preview() {
        let mut doc = ExportDoc::empty();
        let p = crate::profiles::Profile {
            id: "p1".into(),
            name: "ops".into(),
            sort_order: 0,
            values: crate::profiles::Values::new(),
            created_at: 0,
            updated_at: 0,
        };
        doc.profiles.push(p);
        // Two bookmarks name the profile in the plan; the sync also deletes one of them, so the
        // apply cleared one.
        doc.bookmarks.push(ssh_bookmark("a", Some("p1")));
        doc.bookmarks.push(ssh_bookmark("b", Some("p1")));
        let preview = profile_delete_notes(&doc, &["p1"], None, None).join("\n");
        assert!(
            preview.contains("2 bookmarks will no longer use it"),
            "{preview}"
        );
        let done = ProfileDeleteDone {
            bookmarks_cleared: 1,
            default_cleared: false,
        };
        let w = profile_delete_notes(&doc, &["p1"], None, Some(done)).join("\n");
        assert!(w.contains("1 bookmark no longer uses it"), "{w}");
        assert!(!w.contains("2 bookmarks"), "{w}");
    }
    #[test]
    fn a_profile_nobody_uses_is_deleted_without_a_warning() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("q.nekosync");
        let (dir_a, dir_b) = (tmp.path().join("a"), tmp.path().join("b"));
        let a = open_test_store();
        let p = a
            .create_profile("idle", crate::profiles::Values::new())
            .unwrap();
        apply_sync(&a, &prep(&a, &file, &dir_a, "pw"), "pw", None, None).unwrap();
        let b = open_test_store();
        apply_sync(&b, &prep(&b, &file, &dir_b, "pw"), "pw", None, None).unwrap();
        a.delete_profile(&p.id).unwrap();
        apply_sync(&a, &prep(&a, &file, &dir_a, "pw"), "pw", None, None).unwrap();
        let plan = prep(&b, &file, &dir_b, "pw");
        assert!(plan.risk_warnings.is_empty(), "{:?}", plan.risk_warnings);
        let out = apply_sync(&b, &plan, "pw", None, None).unwrap();
        assert!(out.warnings.is_empty(), "{:?}", out.warnings);
    }

    mod model;
}
