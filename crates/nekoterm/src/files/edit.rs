//! Remote file "Edit in local editor": downloads a regular file into an owner-only temporary
//! folder, opens it strictly in a text editor, watches for changes with a 2-poll stability check
//! (only while edits are active), and safely uploads via atomic rename after verifying the remote
//! file did not change on the server while being edited (both before and mid-upload).

use crate::confirm::in_grace;
use crate::ui::flex::LayoutExt;
use crate::ui::modal::{ModalKey, dialog_footer, dialog_key, dialog_root, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::widgets::{Btn, checkbox};
use futures::future::BoxFuture;
use gpui::{
    Context, EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement, KeyDownEvent,
    ParentElement, Render, Styled, Window, div, px,
};
use nekoterm_core::ssh::sftp::{
    Attrs, Conflict, ConflictAction, ConflictDecision, ConflictPolicy, ConflictResolver,
    ControlToken, FileOutcome, FileType, LocalNameRules, Place, RemotePath, SftpClient, SftpError,
    Signal, TransferOptions, TransferResult, run_transfer, sanitize_component,
};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// Maximum file size allowed for "Edit in local editor" (10 MiB).
pub const MAX_EDIT_BYTES: u64 = 10 * 1024 * 1024;
/// Failed reads of one saved version that are retried quietly before the reason is shown.
pub const READ_RETRIES: u8 = 2;

/// How often active local temp files are polled for saved changes.
pub const EDIT_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Local modification stamp `(modified_time, byte_length)`.
pub type LocalStamp = (SystemTime, u64);

/// Decision of one 2-poll stability tick, pure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollStep {
    /// Unchanged or missing: do nothing.
    Idle,
    /// Changed since the last handled version: wait one more tick to confirm the save finished.
    Wait,
    /// Two consecutive ticks saw the exact same modified stamp: safe to read and upload.
    Read,
}

/// Pure 2-poll stability check (mirrors `settings_ui::json_view::poll_step`).
///
/// `handled` is the stamp of the file as last written by us or uploaded, `seen` is the stamp
/// observed on the previous tick, and `now` is the current file stamp (`None` if missing).
pub fn poll_step(
    handled: Option<LocalStamp>,
    seen: Option<LocalStamp>,
    now: Option<LocalStamp>,
) -> (PollStep, Option<LocalStamp>) {
    match now {
        None => (PollStep::Idle, None),
        Some(n) if Some(n) == handled => (PollStep::Idle, None),
        Some(n) if seen == Some(n) => (PollStep::Read, Some(n)),
        Some(n) => (PollStep::Wait, Some(n)),
    }
}

/// Validate whether an entry is eligible for local editing before downloading.
pub fn check_edit_candidate(
    raw_name: &[u8],
    kind: FileType,
    size: Option<u64>,
) -> Result<(), &'static str> {
    if kind != FileType::File {
        return Err("Only regular files can be edited locally.");
    }
    if size.is_some_and(|s| s > MAX_EDIT_BYTES) {
        return Err("File is too large to edit locally (limit is 10 MB).");
    }
    let raw_text = String::from_utf8_lossy(raw_name);
    if nekoterm_core::platform::is_dangerous_edit_extension(&raw_text) {
        return Err("Executable or launcher files cannot be opened in a local editor.");
    }
    if let Ok(sanitized) = sanitize_edit_filename(raw_name)
        && nekoterm_core::platform::is_dangerous_edit_extension(&sanitized)
    {
        return Err("Executable or launcher files cannot be opened in a local editor.");
    }
    Ok(())
}

/// Resolve the base directory for `edit-tmp` without ever falling back to `default_data_dir()`
/// under `--temporary` or to a shared predictable `/tmp/nekoterm` path.
pub fn resolve_edit_root(
    store_dir: Option<PathBuf>,
    default_dir: Option<PathBuf>,
    temporary: bool,
) -> Option<PathBuf> {
    if temporary {
        return None;
    }
    store_dir.or(default_dir)
}

/// Sanitize a remote file basename into a safe single-segment local file name while preserving
/// its extension (so the OS editor picks the right syntax highlighting).
pub fn sanitize_edit_filename(raw: &[u8]) -> Result<String, &'static str> {
    let mut sanitized = sanitize_component(raw, LocalNameRules::native())
        .map_err(|_| "That file name cannot be used on this computer.")?
        .name;
    // Normalize any backslash even on Unix so names are uniform across platforms.
    if sanitized.contains('\\') {
        sanitized = sanitized.replace('\\', "_");
    }
    if raw.len() > nekoterm_core::ssh::sftp::path::MAX_NAME_BYTES {
        // Re-construct keeping the extension from the full sanitized string if possible.
        let text = String::from_utf8_lossy(raw);
        let full_clean: String = text
            .chars()
            .map(|c| {
                if c.is_control()
                    || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
                    || c == '\u{FFFD}'
                {
                    '_'
                } else {
                    c
                }
            })
            .collect();
        if let Some(dot) = full_clean.rfind('.')
            && dot > 0
            && full_clean.len() - dot <= 16
        {
            let ext = &full_clean[dot..];
            let max_stem = nekoterm_core::ssh::sftp::path::MAX_NAME_BYTES.saturating_sub(ext.len());
            if max_stem > 0 {
                let mut stem = full_clean[..dot].to_string();
                if stem.len() > max_stem {
                    let mut cut = max_stem;
                    while !stem.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    stem.truncate(cut);
                }
                let combined = format!("{stem}{ext}");
                if let Ok(local) = sanitize_component(combined.as_bytes(), LocalNameRules::native())
                {
                    return Ok(local.name.replace('\\', "_"));
                }
            }
        }
    }
    Ok(sanitized)
}

/// Server-side baseline recorded when downloading (and updated after each successful upload).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemoteBaseline {
    pub size: Option<u64>,
    pub mtime: Option<u32>,
    pub mode: Option<u32>,
    pub remote_hash: [u8; 32],
    pub observed_at: SystemTime,
}

impl RemoteBaseline {
    pub fn from_attrs(a: &Attrs, remote_hash: [u8; 32], observed_at: SystemTime) -> RemoteBaseline {
        RemoteBaseline {
            size: a.size,
            mtime: a.mtime,
            mode: a.mode(),
            remote_hash,
            observed_at,
        }
    }

    /// Baseline for a download. `before` and `after` are the server attributes seen before the
    /// read and after it. If they differ, the file changed while it was being read and the bytes
    /// may be a mix of two versions, so no baseline is made (the caller refuses the download).
    pub fn from_download(
        before: &Attrs,
        after: &Attrs,
        remote_hash: [u8; 32],
        observed_at: SystemTime,
    ) -> Result<RemoteBaseline, EditStartError> {
        if before.size != after.size || before.mtime != after.mtime {
            return Err(EditStartError::Rejected(
                "The file changed on the server while it was being downloaded. Try again.",
            ));
        }
        Ok(RemoteBaseline::from_attrs(after, remote_hash, observed_at))
    }

    /// True when the content hash must be compared before an upload. Always: a server mtime has
    /// one-second steps, so a same-size change in the second of the baseline leaves size and mtime
    /// as they were, and whether the mtime is "close" to the moment we looked depends on the server
    /// clock and on how long the download took. A file being edited is at most [`MAX_EDIT_BYTES`]
    /// (the hash read is bounded by it too, and refuses more), so one more read is cheap. Size and
    /// mtime stay as the first check, which can only add a conflict (`matches_attrs`).
    pub fn needs_content_check(&self, _a: &Attrs) -> bool {
        true
    }

    /// True only when the remote entry is still a regular file with unchanged size and mtime.
    pub fn matches_attrs(&self, a: &Attrs) -> bool {
        a.is_file() && a.size == self.size && a.mtime == self.mtime
    }
}

/// SHA-256 digest of file bytes.
pub fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().into()
}

pub fn stamp_of(path: &Path) -> Option<LocalStamp> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.modified().ok()?, m.len()))
}

/// Errors that can occur when reading and snapshotting an edited local file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditReadError {
    TooLarge,
    ChangedDuringRead,
    Io(String),
    /// The copy for the upload could not be written (local temporary folder).
    Snapshot(String),
}

/// The reason a read error is shown with once it is lasting.
pub fn read_error_reason(e: &EditReadError) -> UnsentReason {
    match e {
        EditReadError::Snapshot(_) => UnsentReason::SnapshotFailed,
        _ => UnsentReason::ReadFailed,
    }
}

/// Read an edited local file up to `MAX_EDIT_BYTES`, verify its stamp did not change while reading,
/// and write an owner-only snapshot to `snap_path` so the uploader sees the exact hashed bytes.
pub fn read_edit_snapshot(
    path: &Path,
    expected_stamp: LocalStamp,
    snap_path: &Path,
) -> Result<[u8; 32], EditReadError> {
    use std::io::Read as _;
    if stamp_of(path) != Some(expected_stamp) {
        return Err(EditReadError::ChangedDuringRead);
    }
    let f = std::fs::File::open(path).map_err(|e| EditReadError::Io(e.to_string()))?;
    let mut buf = Vec::new();
    f.take(MAX_EDIT_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| EditReadError::Io(e.to_string()))?;
    if buf.len() as u64 > MAX_EDIT_BYTES {
        return Err(EditReadError::TooLarge);
    }
    if stamp_of(path) != Some(expected_stamp) {
        return Err(EditReadError::ChangedDuringRead);
    }
    let hash = sha256_bytes(&buf);
    write_owner_only_atomic(snap_path, &buf).map_err(|e| EditReadError::Snapshot(e.to_string()))?;
    Ok(hash)
}

fn is_allowed_os_symlink(cur: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        matches!(cur.to_str(), Some("/var" | "/tmp" | "/etc"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = cur;
        false
    }
}

fn is_reparse_point(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

fn inspect_dir_component(cur: &Path, created_here: bool, is_target: bool) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(cur)?;
    if meta.file_type().is_symlink() || is_reparse_point(&meta) {
        if !created_here && !is_target && is_allowed_os_symlink(cur) {
            return Ok(());
        }
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to use a symbolic link or junction as an edit directory",
        ));
    }
    if !meta.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "edit directory component is not a directory",
        ));
    }
    #[cfg(unix)]
    if (created_here || is_target) && {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions.
        meta.uid() != unsafe { libc::geteuid() }
    } {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "edit directory is not owned by the current user",
        ));
    }
    if created_here || is_target {
        nekoterm_core::platform::restrict_dir(cur);
    }
    Ok(())
}

/// Create a directory tree component-by-component with owner-only permissions (`0o700` at creation
/// time on Unix), inspecting each component via `symlink_metadata` and refusing symlinks/junctions.
pub fn create_owner_only_dir(path: &Path) -> std::io::Result<()> {
    let mut cur = PathBuf::new();
    let total = path.components().count();
    for (idx, comp) in path.components().enumerate() {
        cur.push(comp.as_os_str());
        if matches!(comp, Component::Prefix(_) | Component::RootDir) {
            continue;
        }
        let is_target = idx + 1 == total;
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&cur) {
            Ok(()) => inspect_dir_component(&cur, true, is_target)?,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                inspect_dir_component(&cur, false, is_target)?;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Write `bytes` to `path` via an owner-only temporary file in the same directory, then rename.
pub fn write_owner_only_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    create_owner_only_dir(dir)?;
    let nonce: u64 = nekoterm_store::util::random_bytes::<8>()
        .map(u64::from_le_bytes)
        .unwrap_or_else(|_| u64::from(std::process::id()));
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("edit.tmp");
    let tmp = dir.join(format!(".{name}.{}.{nonce:x}.tmp", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    nekoterm_core::platform::private_file(&mut opts);
    let mut f = opts.open(&tmp)?;
    let written = (|| {
        nekoterm_core::platform::restrict_file(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()
    })();
    drop(f);
    let done = written.and_then(|()| std::fs::rename(&tmp, path));
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

/// Details recorded when a save collided with a remote change on the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteConflict {
    /// The remote file was modified on the server since our baseline.
    Changed {
        size: Option<u64>,
        mtime: Option<u32>,
    },
    /// The remote file was removed on the server.
    Removed,
    /// The remote path is no longer a regular file (for example, replaced by a symlink or folder).
    NotAFile,
}

#[derive(Clone, Debug)]
pub struct ActiveConflict {
    pub local_stamp: LocalStamp,
    pub local_hash: [u8; 32],
    pub snapshot_path: PathBuf,
}

#[derive(Clone, Debug)]
pub struct EditSession {
    pub id: u64,
    pub epoch: u64,
    pub remote_path: RemotePath,
    pub display_name: String,
    pub local_path: PathBuf,
    pub remote_baseline: RemoteBaseline,
    pub local_handled: Option<LocalStamp>,
    pub local_seen: Option<LocalStamp>,
    pub local_hash: [u8; 32],
    pub in_flight: bool,
    pub conflict: Option<ActiveConflict>,
    /// Stamp of the local file when its content last matched the server: the downloaded file,
    /// then each successful upload. The file is unsent exactly when its stamp differs.
    pub uploaded: Option<LocalStamp>,
    /// Why the last saved version was not uploaded (cleared by an upload).
    pub unsent_reason: Option<UnsentReason>,
    /// The file's stamp at the last poll, so the bar can show a state without touching the disk.
    pub local_now: Option<LocalStamp>,
    /// An upload began on a connection that has since been replaced: if it fails, the file is
    /// uploaded again on the new connection.
    pub retry_when_idle: bool,
    /// Failed reads of the file at one stamp (see [`EditSession::read_error`]).
    pub read_errors: Option<(LocalStamp, u8)>,
    /// When the last upload of this file reached the server (None: none did).
    pub last_upload: Option<SystemTime>,
    /// The stamp of the version the last upload attempt carried.
    pub upload_stamp: Option<LocalStamp>,
    /// That attempt ended with a transport error: the server may have it.
    pub upload_unknown: bool,
    /// The edit's start was confirmed for Production (or the confirmation was given later, see
    /// [EditSession::confirm_prod]). A session that is not, uploads nothing while the
    /// browser's Production lock is on.
    pub prod_confirmed: bool,
    /// A Production question was asked in this lock-on period: later saves stay held quietly
    /// (no dialog per save). Cleared by a confirmation and when the lock goes off. A dismissed
    /// dialog cannot be seen (it has no cancel callback), so the edits bar's "Upload to
    /// Production..." action asks again whatever this says.
    pub prod_asked: bool,
}

/// Why a saved edit has not reached the server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnsentReason {
    /// Saved; the upload has not started yet (or waits for the connection).
    Saved,
    /// The upload failed (it is tried again when the file is saved again or the link is back).
    Failed,
    /// The server changed the file and the user chose not to overwrite it.
    Declined,
    /// The server entry is no longer a regular file.
    ServerChanged,
    /// The Production lock turned on after this edit started and the user has not confirmed
    /// uploading to Production.
    ProdLocked,
    /// The edited file is over the size limit.
    TooLarge,
    /// The saved file could not be read (a full disk, a file another program holds open).
    ReadFailed,
    /// The copy kept for the upload could not be written (the local temporary folder).
    SnapshotFailed,
}

impl UnsentReason {
    /// The sentence a toast says when a read error is lasting (no path or error text in it).
    pub fn toast_text(self) -> &'static str {
        match self {
            UnsentReason::SnapshotFailed => "Could not save a copy for upload.",
            _ => "Could not read the edited file.",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            UnsentReason::Saved => "saved, not uploaded yet",
            UnsentReason::Failed => "upload failed",
            UnsentReason::Declined => "server copy kept",
            UnsentReason::ServerChanged => "server entry changed",
            UnsentReason::ProdLocked => "Production lock turned on: confirm to keep uploading",
            UnsentReason::TooLarge => "over the 10 MB limit",
            UnsentReason::ReadFailed => "could not read the file",
            UnsentReason::SnapshotFailed => "could not save a copy for upload",
        }
    }
}

/// What a remote-edit session is, derived from its fields and the file's current stamp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditState {
    /// The local file matches what the server has.
    Synced,
    /// An upload is running.
    Uploading,
    /// The local file has changes the server does not have.
    NotUploaded(UnsentReason),
    /// The server changed the file too: waiting for the user's choice.
    Conflict,
}

impl EditState {
    pub fn label(self) -> String {
        match self {
            EditState::Synced => "uploaded".into(),
            EditState::Uploading => "uploading".into(),
            EditState::NotUploaded(r) => format!("NOT uploaded: {}", r.label()),
            EditState::Conflict => "NOT uploaded: server changed, waiting for you".into(),
        }
    }

    pub fn is_unsent(self) -> bool {
        !matches!(self, EditState::Synced)
    }
}

/// Pure: the state of one session. `current` is the local file's stamp now (`None`: the file is
/// gone, so nothing is left to lose); `uploaded` the stamp it had when it last matched the server.
pub fn derive_edit_state(
    in_flight: bool,
    has_conflict: bool,
    uploaded: Option<LocalStamp>,
    current: Option<LocalStamp>,
    reason: Option<UnsentReason>,
) -> EditState {
    if current.is_none() || (current == uploaded && !has_conflict) {
        EditState::Synced
    } else if has_conflict {
        EditState::Conflict
    } else if in_flight {
        EditState::Uploading
    } else {
        EditState::NotUploaded(reason.unwrap_or(UnsentReason::Saved))
    }
}

/// Pure: an upload of a remote edit is held while the browser's Production lock is on and the
/// session was not confirmed for Production (its start was before the lock, or never asked).
pub fn prod_hold_needed(lock_on: bool, confirmed: bool) -> bool {
    lock_on && !confirmed
}

impl EditSession {
    /// The Production lock is on and this session is not confirmed: hold the save at stamp
    /// (it is not read again until the next save or a confirmation) with its reason shown.
    /// Returns whether the question should be asked now (once per lock-on period).
    pub fn hold_for_prod(&mut self, stamp: LocalStamp) -> bool {
        self.in_flight = false;
        self.local_seen = None;
        self.local_handled = Some(stamp);
        self.local_now = Some(stamp);
        self.unsent_reason = Some(UnsentReason::ProdLocked);
        !std::mem::replace(&mut self.prod_asked, true)
    }

    /// The user confirmed uploading to Production. The caller checks that the lock is still on.
    /// The session counts as confirmed whatever its state is now (a save made while the question
    /// was open clears the reason until the next read decides, and the Yes must not be lost); the
    /// held save is picked up again only while it is still held for the lock, with no conflict
    /// and no upload running. Returns whether it picked the save up.
    pub fn confirm_prod(&mut self) -> bool {
        self.prod_confirmed = true;
        self.prod_asked = false;
        if self.unsent_reason != Some(UnsentReason::ProdLocked)
            || self.conflict.is_some()
            || self.in_flight
        {
            return false;
        }
        self.local_handled = self.uploaded;
        self.local_seen = None;
        self.unsent_reason = Some(UnsentReason::Saved);
        true
    }

    /// The lock is off again: a held save is picked up (nothing to confirm without the lock).
    pub fn release_prod_hold(&mut self) {
        self.prod_asked = false;
        // Each lock-on period asks once: what was confirmed in the last one does not carry over.
        self.prod_confirmed = false;
        if self.unsent_reason == Some(UnsentReason::ProdLocked)
            && self.conflict.is_none()
            && !self.in_flight
        {
            self.local_handled = self.uploaded;
            self.local_seen = None;
            self.unsent_reason = Some(UnsentReason::Saved);
        }
    }

    /// An upload ended, however it ended. Returns whether the connection was replaced while it
    /// ran (so a failure should leave the file for the new connection); the mark is spent here.
    pub fn end_upload(&mut self) -> bool {
        self.in_flight = false;
        std::mem::take(&mut self.retry_when_idle)
    }

    /// The conflict question was closed by a link change (it cannot be answered any more):
    /// drop the conflict and its snapshot, and mark the file as saved and not yet handled
    /// (`local_handled` back to `uploaded`, which is `None` when no upload was ever recorded, so
    /// the poll reads it either way), so the next poll uploads it again; the upload checks the
    /// server and asks again if it still differs. The old reason (`Declined`) is for the
    /// question that is gone. Not while an upload runs: an "Overwrite" upload reads that
    /// snapshot and ends the conflict itself. Returns whether the conflict was dropped.
    pub fn drop_conflict_to_reask(&mut self) -> bool {
        if self.in_flight {
            return false;
        }
        match self.conflict.take() {
            Some(c) => {
                let _ = std::fs::remove_file(&c.snapshot_path);
                self.local_handled = self.uploaded;
                self.local_seen = None;
                self.unsent_reason = Some(UnsentReason::Saved);
                true
            }
            None => false,
        }
    }

    /// A read of the saved file failed. The first `READ_RETRIES` failures of one stamp are quiet:
    /// the poll reads the same stamp again. Returns true when the failure is lasting (the stamp
    /// is then handled with `reason` shown, see [`EditSession::read_failed`]).
    pub fn read_error(&mut self, stamp: LocalStamp, reason: UnsentReason) -> bool {
        self.in_flight = false;
        self.local_seen = None;
        let n = match self.read_errors {
            Some((s, n)) if s == stamp => n.saturating_add(1),
            _ => 1,
        };
        self.read_errors = Some((stamp, n));
        if n <= READ_RETRIES {
            return false;
        }
        self.read_failed(stamp, reason);
        true
    }

    /// A read worked: failures counted so far no longer matter.
    pub fn read_succeeded(&mut self) {
        self.read_errors = None;
    }

    /// The saved file could not be read. The stamp is handled (the poll does not read it again,
    /// which would fail the same way every two seconds) and the reason is shown; a new save is a
    /// new stamp and is read again.
    pub fn read_failed(&mut self, stamp: LocalStamp, reason: UnsentReason) {
        self.in_flight = false;
        self.local_seen = None;
        self.local_handled = Some(stamp);
        self.local_now = Some(stamp);
        self.unsent_reason = Some(reason);
        self.read_errors = None;
    }

    /// `unsent_reason` is for the stamp in `local_handled`. When the file now has another stamp
    /// the reason belongs to an older save: forget it, so the bar says "saved, not uploaded yet"
    /// until this save is handled.
    pub fn forget_stale_reason(&mut self, now: Option<LocalStamp>) {
        if self.unsent_reason.is_some() && now.is_some() && now != self.local_handled {
            self.unsent_reason = None;
        }
    }

    /// The state against a stamp read now.
    pub fn state_at(&self, current: Option<LocalStamp>) -> EditState {
        derive_edit_state(
            self.in_flight,
            self.conflict.is_some(),
            self.uploaded,
            current,
            self.unsent_reason,
        )
    }

    /// The state against the stamp of the last poll (for drawing, no disk access).
    pub fn state(&self) -> EditState {
        self.state_at(self.local_now)
    }
}

#[derive(Debug)]
struct PendingDownload {
    id: u64,
    cancel: Arc<AtomicBool>,
    abort: Option<tokio::task::AbortHandle>,
}

struct ActiveUpload {
    epoch: u64,
    ctl: ControlToken,
    handle: tokio::task::JoinHandle<()>,
}

/// Resources returned by [`EditManager::stop_all`] so the caller can await cancelled upload tasks
/// before removing the previous `session_dir`.
#[derive(Debug)]
pub struct StopOutcome {
    pub old_session_dir: Option<PathBuf>,
    pub edit_tmp_root: PathBuf,
    pub upload_handles: Vec<tokio::task::JoinHandle<()>>,
}

/// Tracks active and pending remote-edit sessions for one [`FilesView`](super::FilesView).
pub struct EditManager {
    edit_tmp_root: PathBuf,
    #[cfg_attr(not(test), allow(dead_code))]
    ephemeral: bool,
    /// Where saved edits that never reached the server are moved (never swept).
    kept_root: PathBuf,
    /// Held while this process owns `session_dir`, so a later start can tell a left-over folder
    /// from a live one.
    lock: Option<std::fs::File>,
    /// When a folder with no lock last got its `alive` file written.
    last_beat: Option<std::time::Instant>,
    session_dir: PathBuf,
    next_id: u64,
    epoch: u64,
    pending: HashMap<RemotePath, PendingDownload>,
    sessions: Vec<EditSession>,
    active_uploads: HashMap<u64, ActiveUpload>,
    dir_created: bool,
    /// Where the files come from (host label, connection as `user@host:port`): written beside a
    /// file kept unsent, so it can be matched to its server later.
    origin: EditOrigin,
    /// This manager in the app-wide registry of edited remote files.
    owner: super::registry::OwnerId,
    registry: super::registry::SharedRegistry,
}

/// Where the edited files of a manager come from.
#[derive(Debug, Default, Clone)]
pub struct EditOrigin {
    /// The host label of the browser.
    pub host: String,
    /// `user@host:port` of the live connection (empty: not known).
    pub connection: String,
    /// The bookmark's name, when the connection came from one.
    pub bookmark: Option<String>,
}

fn random_session_id() -> String {
    match nekoterm_store::util::random_bytes::<8>() {
        Ok(b) => b.iter().map(|x| format!("{x:02x}")).collect(),
        Err(_) => {
            let t = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            format!("{}-{t:x}", std::process::id())
        }
    }
}

impl EditManager {
    pub fn new(data_dir: &Path) -> EditManager {
        let edit_tmp_root = data_dir.join("edit-tmp");
        let session_dir = edit_tmp_root.join(random_session_id());
        EditManager {
            edit_tmp_root,
            ephemeral: false,
            kept_root: data_dir.join("edit-kept"),
            lock: None,
            last_beat: None,
            session_dir,
            next_id: 0,
            epoch: 1,
            pending: HashMap::new(),
            sessions: Vec::new(),
            active_uploads: HashMap::new(),
            dir_created: false,
            origin: EditOrigin::default(),
            owner: super::registry::next_owner(),
            registry: super::registry::SharedRegistry::default(),
        }
    }

    /// Ephemeral root used under `--temporary` (never `default_data_dir()`, never predictable
    /// `/tmp/nekoterm`).
    pub fn new_ephemeral() -> EditManager {
        let edit_tmp_root = std::env::temp_dir().join(format!(
            "nekoterm-edit-{}-{}",
            std::process::id(),
            random_session_id()
        ));
        let session_dir = edit_tmp_root.join(random_session_id());
        let edit_tmp_root_for_kept = edit_tmp_root.join("kept");
        EditManager {
            edit_tmp_root,
            ephemeral: true,
            kept_root: edit_tmp_root_for_kept,
            lock: None,
            last_beat: None,
            session_dir,
            next_id: 0,
            epoch: 1,
            pending: HashMap::new(),
            sessions: Vec::new(),
            active_uploads: HashMap::new(),
            dir_created: false,
            origin: EditOrigin::default(),
            owner: super::registry::next_owner(),
            registry: super::registry::SharedRegistry::default(),
        }
    }

    /// Share the app-wide registry of edited remote files (a manager made alone has its own).
    /// Claims already taken move with the manager.
    pub fn use_registry(&mut self, registry: super::registry::SharedRegistry) {
        self.registry.with(|r| r.release_owner(self.owner));
        self.registry = registry;
    }

    /// How the browser that holds a claim is named in another browser's refusal.
    fn holder_label(&self) -> String {
        self.origin
            .bookmark
            .clone()
            .filter(|b| !b.is_empty())
            .or_else(|| Some(self.origin.connection.clone()).filter(|c| !c.is_empty()))
            .unwrap_or_else(|| self.origin.host.clone())
    }

    fn release_claim(&self, path: &RemotePath) {
        self.registry.with(|r| r.release(self.owner, path));
    }

    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    pub fn has_any(&self) -> bool {
        !self.sessions.is_empty() || !self.pending.is_empty()
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    pub fn sessions(&self) -> &[EditSession] {
        &self.sessions
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn session_dir(&self) -> &Path {
        &self.session_dir
    }

    /// Say where the files of this manager come from (called when an edit starts, and when the
    /// browser learns more). A change is written to the record of every running session, so a
    /// crash afterwards still leaves the sweep the current text.
    pub fn set_origin(&mut self, origin: EditOrigin) {
        let changed = self.origin.host != origin.host
            || self.origin.connection != origin.connection
            || self.origin.bookmark != origin.bookmark;
        self.origin = origin;
        if changed {
            // The claims on remote files carry the browser's name: they follow it.
            let holder = self.holder_label();
            self.registry.with(|r| r.relabel(self.owner, &holder));
            let ids: Vec<u64> = self.sessions.iter().map(|s| s.id).collect();
            for id in ids {
                self.write_origin_record(id);
            }
        }
    }

    /// The text of the `.origin` file for a session (see [origin_text]).
    fn origin_of(&self, s: &EditSession) -> String {
        origin_text(
            &self.origin.host,
            &self.origin.connection,
            self.origin.bookmark.as_deref(),
            &super::model::path_text(s.remote_path.as_bytes()),
            s.last_upload,
        )
    }

    /// Record the origin beside the session's marker, so the start-up sweep can carry it to the
    /// kept folder after a crash.
    fn write_origin_record(&self, id: u64) {
        let Some(s) = self.sessions.iter().find(|s| s.id == id) else {
            return;
        };
        let path = self.session_dir.join(format!("{id}{ORIGIN_SUFFIX}"));
        // Not synced to disk: this runs on the UI thread at each upload, and a torn record only
        // makes the sweep say "origin unknown".
        let _ = write_private_unsynced(&path, self.origin_of(s).as_bytes());
    }

    /// The edit of session id was started with the Production confirmation.
    pub fn mark_prod_confirmed(&mut self, id: u64) {
        if let Some(s) = self.find_by_id_mut(id) {
            s.prod_confirmed = true;
        }
    }

    /// The Production lock went off: every held save is picked up again.
    pub fn release_prod_holds(&mut self) {
        for s in &mut self.sessions {
            s.release_prod_hold();
        }
    }

    /// Write the marker the start-up sweep reads: its modified time is the stamp the file had when
    /// it last matched the server, so a later edit shows as a different file time.
    fn mark_synced_file(&self, id: u64) {
        let Some(s) = self.sessions.iter().find(|s| s.id == id) else {
            return;
        };
        let Some((mtime, _)) = s.uploaded else {
            return;
        };
        let path = self.session_dir.join(format!("{id}{SYNCED_SUFFIX}"));
        let done = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .and_then(|f| f.set_modified(mtime));
        if done.is_err() {
            let _ = std::fs::remove_file(&path);
        }
    }

    /// The saved file now matches the server (an upload landed, or the content is the same).
    pub fn mark_uploaded(&mut self, id: u64, stamp: LocalStamp) {
        if let Some(s) = self.find_by_id_mut(id) {
            s.uploaded = Some(stamp);
            s.retry_when_idle = false;
            s.unsent_reason = None;
            s.local_now = Some(stamp);
            s.last_upload = Some(SystemTime::now());
            s.upload_unknown = false;
        }
        self.mark_synced_file(id);
        self.write_origin_record(id);
    }

    /// Say why the saved version of `id` was not uploaded.
    #[cfg(test)]
    pub fn note_unsent(&mut self, id: u64, reason: UnsentReason) {
        if let Some(s) = self.find_by_id_mut(id) {
            s.unsent_reason = Some(reason);
        }
    }

    /// The connection is back: let every file with an unsent change be picked up and uploaded
    /// again (the upload still checks the server copy first).
    pub fn rearm_unsent(&mut self) {
        for s in &mut self.sessions {
            if s.in_flight {
                s.retry_when_idle = true;
                continue;
            }
            if s.conflict.is_some() {
                continue;
            }
            if s.uploaded.is_some()
                && s.local_handled != s.uploaded
                && matches!(
                    s.unsent_reason,
                    None | Some(UnsentReason::Saved | UnsentReason::Failed)
                )
            {
                s.local_handled = s.uploaded;
                s.local_seen = None;
                s.unsent_reason = Some(UnsentReason::Saved);
            }
        }
    }

    /// The unsent files (see [Self::unsent_files]) with where each came from and whether an
    /// upload of exactly this version was cut off (it may have reached the server): one still
    /// running, or one that ended with a transport error, and the file has not been saved again
    /// since. A newer save was never sent at all.
    pub fn unsent_keep_items(&self) -> Vec<KeepItem> {
        self.sessions
            .iter()
            .filter_map(|s| {
                let now = stamp_of(&s.local_path);
                s.state_at(now).is_unsent().then(|| KeepItem {
                    display: s.display_name.clone(),
                    path: s.local_path.clone(),
                    origin: self.origin_of(s),
                    interrupted: upload_cut_off(
                        self.active_uploads.contains_key(&s.id) || s.upload_unknown,
                        s.upload_stamp,
                        now,
                    ),
                })
            })
            .collect()
    }

    /// Sessions whose file has changes the server does not have, read from the disk now:
    /// display name and local path.
    pub fn unsent_files(&self) -> Vec<(String, PathBuf)> {
        self.sessions
            .iter()
            .filter(|s| s.state_at(stamp_of(&s.local_path)).is_unsent())
            .map(|s| (s.display_name.clone(), s.local_path.clone()))
            .collect()
    }

    /// Called on each poll. A folder this process could not lock (or whose lock is missing) says
    /// it is in use by rewriting an `alive` file now and then, so the sweep's age rule sees a
    /// live folder as new however long one edit lasts.
    pub fn heartbeat(&mut self) {
        if self.lock.is_some() || self.ephemeral || !self.dir_created {
            return;
        }
        let due = self
            .last_beat
            .is_none_or(|t| t.elapsed() >= HEARTBEAT_EVERY);
        if due && std::fs::write(self.session_dir.join(ALIVE_NAME), b"").is_ok() {
            self.last_beat = Some(std::time::Instant::now());
        }
    }

    /// Hold the lock that marks this session folder as owned by this process.
    fn hold_lock(&mut self) {
        if self.lock.is_some() || self.ephemeral {
            return;
        }
        if create_owner_only_dir(&self.session_dir).is_err() {
            return;
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        nekoterm_core::platform::private_file(&mut opts);
        if let Ok(f) = opts.open(self.session_dir.join(LOCK_NAME))
            && f.try_lock().is_ok()
        {
            self.lock = Some(f);
        }
    }

    /// Like [`Self::stop_all`], but saved edits the server does not have are moved to the kept
    /// folder first. When one could not be moved its session folder is left in place.
    pub fn stop_all_keeping(&mut self, now: SystemTime) -> (StopOutcome, KeepReport) {
        let files = self.unsent_keep_items();
        let report = keep_files(&files, &self.kept_root, "", now, true);
        let mut outcome = self.stop_all();
        if !report.failed.is_empty() {
            outcome.old_session_dir = None;
        }
        (outcome, report)
    }

    pub fn find_by_path(&self, path: &RemotePath) -> Option<&EditSession> {
        self.sessions.iter().find(|s| &s.remote_path == path)
    }

    pub fn is_pending(&self, path: &RemotePath) -> bool {
        self.pending.contains_key(path)
    }

    pub fn find_by_id_mut(&mut self, id: u64) -> Option<&mut EditSession> {
        self.sessions.iter_mut().find(|s| s.id == id)
    }

    /// Whether edit `id` is still open or being fetched.
    pub fn has_id(&self, id: u64) -> bool {
        self.sessions.iter().any(|s| s.id == id) || self.pending.values().any(|p| p.id == id)
    }

    /// Allocate a unique owner-only snapshot path inside the current session directory.
    pub fn next_snapshot_path(&mut self, id: u64) -> PathBuf {
        self.dir_created = true;
        self.session_dir
            .join("snaps")
            .join(format!("{id}-{}.snap", random_session_id()))
    }

    /// Reserve an edit id and local temp file path under `<edit_tmp_root>/<session-id>/<id>/`.
    pub fn begin_download(
        &mut self,
        remote_path: &RemotePath,
        raw_name: &[u8],
    ) -> Result<(u64, u64, PathBuf, Arc<AtomicBool>), String> {
        let sanitized = sanitize_edit_filename(raw_name)?;
        // One edit of a remote file in the whole app: another browser's edit is named.
        let server = super::registry::server_key(&self.origin.connection, &self.origin.host);
        let holder = self.holder_label();
        if let Err(other) = self
            .registry
            .with(|r| r.claim(self.owner, &server, remote_path, &holder))
        {
            return Err(super::registry::already_editing_text(
                &String::from_utf8_lossy(raw_name),
                &other,
            ));
        }
        self.next_id += 1;
        let id = self.next_id;
        let local_dir = self.session_dir.join(id.to_string());
        let local_path = local_dir.join(sanitized);
        let cancel = Arc::new(AtomicBool::new(false));
        self.pending.insert(
            remote_path.clone(),
            PendingDownload {
                id,
                cancel: cancel.clone(),
                abort: None,
            },
        );
        self.hold_lock();
        self.dir_created = true;
        Ok((id, self.epoch, local_path, cancel))
    }

    pub fn set_pending_abort(
        &mut self,
        remote_path: &RemotePath,
        id: u64,
        abort: tokio::task::AbortHandle,
    ) {
        if let Some(p) = self.pending.get_mut(remote_path)
            && p.id == id
        {
            p.abort = Some(abort);
        }
    }

    pub fn cancel_pending(&mut self, remote_path: &RemotePath, id: u64) {
        if self.pending.get(remote_path).is_some_and(|p| p.id == id)
            && let Some(p) = self.pending.remove(remote_path)
        {
            self.release_claim(remote_path);
            p.cancel.store(true, Ordering::SeqCst);
            if let Some(abort) = p.abort {
                abort.abort();
            }
        }
    }

    /// Record a finished initial download as an active edit session.
    /// Returns `false` if the edit epoch moved on (stopped/disconnected) before download completed.
    #[allow(clippy::too_many_arguments)]
    pub fn activate(
        &mut self,
        id: u64,
        epoch: u64,
        remote_path: RemotePath,
        display_name: String,
        local_path: PathBuf,
        remote_baseline: RemoteBaseline,
        local_stamp: Option<LocalStamp>,
        local_hash: [u8; 32],
    ) -> bool {
        if self.pending.get(&remote_path).is_some_and(|p| p.id == id) {
            self.pending.remove(&remote_path);
        }
        if epoch != self.epoch {
            // A late download of a stopped session: the claim is another session's when a newer
            // start for the same file has taken it since.
            if !self.pending.contains_key(&remote_path) && self.find_by_path(&remote_path).is_none()
            {
                self.release_claim(&remote_path);
            }
            if let Some(dir) = local_path.parent() {
                let _ = std::fs::remove_dir_all(dir);
            }
            return false;
        }
        self.sessions.push(EditSession {
            id,
            epoch,
            remote_path,
            display_name,
            local_path,
            remote_baseline,
            local_handled: local_stamp,
            local_seen: None,
            local_hash,
            in_flight: false,
            conflict: None,
            uploaded: local_stamp,
            unsent_reason: None,
            local_now: local_stamp,
            retry_when_idle: false,
            read_errors: None,
            last_upload: None,
            upload_stamp: None,
            upload_unknown: false,
            prod_confirmed: false,
            prod_asked: false,
        });
        self.mark_synced_file(id);
        self.write_origin_record(id);
        true
    }

    pub fn register_upload(
        &mut self,
        id: u64,
        epoch: u64,
        stamp: LocalStamp,
        ctl: ControlToken,
        handle: tokio::task::JoinHandle<()>,
    ) {
        if epoch == self.epoch
            && let Some(s) = self.sessions.iter_mut().find(|s| s.id == id)
        {
            s.upload_stamp = Some(stamp);
            s.upload_unknown = false;
            self.active_uploads
                .insert(id, ActiveUpload { epoch, ctl, handle });
        } else {
            ctl.cancel();
        }
    }

    pub fn finish_upload(&mut self, id: u64, epoch: u64) {
        if self
            .active_uploads
            .get(&id)
            .is_some_and(|u| u.epoch == epoch)
        {
            self.active_uploads.remove(&id);
        }
    }

    /// Stop all active and pending edits, aborting pending downloads, cancelling active upload
    /// tokens, bumping the epoch, and rotating `session_dir` so old cleanup cannot collide with a
    /// restarted session.
    pub fn stop_all(&mut self) -> StopOutcome {
        let had = self.dir_created
            || !self.sessions.is_empty()
            || !self.pending.is_empty()
            || !self.active_uploads.is_empty();
        self.epoch = self.epoch.wrapping_add(1);
        for (_, p) in self.pending.drain() {
            p.cancel.store(true, Ordering::SeqCst);
            if let Some(abort) = p.abort {
                abort.abort();
            }
        }
        let mut upload_handles = Vec::new();
        for (_, u) in self.active_uploads.drain() {
            u.ctl.cancel();
            upload_handles.push(u.handle);
        }
        self.sessions.clear();
        self.registry.with(|r| r.release_owner(self.owner));
        self.dir_created = false;
        self.lock = None;
        let old_session_dir = had.then(|| self.session_dir.clone());
        self.session_dir = self.edit_tmp_root.join(random_session_id());
        StopOutcome {
            old_session_dir,
            edit_tmp_root: self.edit_tmp_root.clone(),
            upload_handles,
        }
    }

    /// Remove all temp files belonging to this manager's session directory (and prune empty root).
    #[cfg(all(test, not(windows)))]
    pub fn cleanup_all_sync(&mut self) {
        let stop = self.stop_all();
        if let Some(dir) = stop.old_session_dir {
            cleanup_session_dir(&dir, &stop.edit_tmp_root);
        }
    }

    pub fn edit_tmp_root(&self) -> &Path {
        &self.edit_tmp_root
    }

    #[cfg(test)]
    pub fn is_ephemeral(&self) -> bool {
        self.ephemeral
    }
}

impl Drop for EditManager {
    fn drop(&mut self) {
        self.registry.with(|r| r.release_owner(self.owner));
    }
}

/// Remove a temp subdirectory/session directory and prune an empty `edit-tmp` parent.
pub fn cleanup_session_dir(dir: &Path, root: &Path) {
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir(root);
}

/// What a change of the connection does to the edit sessions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkStep {
    /// Nothing: sessions and files stay as they are.
    Nothing,
    /// The connection is back: files with unsent changes are uploaded again.
    Resume,
    /// The connection ended: stop, keeping every file the server does not have.
    StopKeepingUnsent,
}

/// Pure: the step for a link change. `was_up`: the link was up before.
pub fn link_step(was_up: bool, to: &super::Link) -> LinkStep {
    match to {
        super::Link::Connecting => LinkStep::Nothing,
        super::Link::Up if was_up => LinkStep::Nothing,
        super::Link::Up => LinkStep::Resume,
        super::Link::Down(_) => LinkStep::StopKeepingUnsent,
        // The sessions wait for the reconnect; uploads resume when the link is up again.
        super::Link::WaitingReconnect(_) => LinkStep::Nothing,
    }
}

/// What "Stop editing" does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopPlan {
    /// Every file matches the server: stop and remove the temporary files.
    JustStop,
    /// Some file has changes the server does not have: ask first.
    Ask,
}

/// Pure: `unsent` is the number of files with changes the server does not have.
pub fn stop_plan(unsent: usize) -> StopPlan {
    if unsent == 0 {
        StopPlan::JustStop
    } else {
        StopPlan::Ask
    }
}

/// The toast after stopping, naming what was kept and where.
pub fn stopped_text(lead: &str, report: &KeepReport) -> String {
    let unsent: Vec<&str> = report
        .kept
        .iter()
        .filter(|n| !report.interrupted.contains(n))
        .map(String::as_str)
        .collect();
    let mut text = match &report.dir {
        Some(dir) if !report.kept.is_empty() => {
            let mut t = lead.to_string();
            if !unsent.is_empty() {
                t.push_str(&format!(
                    " Not uploaded, kept in {}: {}.",
                    dir.display(),
                    unsent.join(", ")
                ));
            }
            if !report.interrupted.is_empty() {
                t.push_str(&format!(
                    " Upload interrupted (may have reached the server), kept in {}: {}.",
                    dir.display(),
                    report.interrupted.join(", ")
                ));
            }
            t
        }
        _ => format!("{lead} Removed temporary files."),
    };
    if !report.failed.is_empty() {
        text.push_str(&format!(
            " Could not move {}: left in the temporary folder.",
            report.failed.join(", ")
        ));
    }
    text
}

/// The file a process holds a lock on while it owns an `edit-tmp/<session>` folder.
pub const LOCK_NAME: &str = "owner.lock";
/// Per-file marker beside the files of a session folder (see `EditManager::mark_synced_file`).
const SYNCED_SUFFIX: &str = ".synced";
/// A session folder with no lock file (older versions) is swept only when this old.
const NO_LOCK_GRACE: Duration = Duration::from_secs(24 * 60 * 60);
/// Written by a folder without a lock to show it is in use.
const ALIVE_NAME: &str = "alive";
const HEARTBEAT_EVERY: Duration = Duration::from_secs(10 * 60);

/// The outcome of moving saved-but-unsent files to a kept folder.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct KeepReport {
    /// The folder the files went to (`None` when there was nothing to keep).
    pub dir: Option<PathBuf>,
    /// File names now in `dir`.
    pub kept: Vec<String>,
    /// Display names that could not be moved (their files were left where they were).
    pub failed: Vec<String>,
    /// The names in kept whose upload was running when they were kept.
    pub interrupted: Vec<String>,
}

/// One file to keep: what to call it, where it is, where it came from (the text of its
/// `.origin` file) and whether an upload of it was running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeepItem {
    pub display: String,
    pub path: PathBuf,
    pub origin: String,
    pub interrupted: bool,
}

/// Suffix of the record a session keeps in its `edit-tmp` folder (`<id>.origin`), so a sweep
/// after a crash can say where a recovered file came from.
pub const ORIGIN_SUFFIX: &str = ".origin";

/// Pure: the text beside a kept file. `last_upload`: when the server last got a version of it.
pub fn origin_text(
    host: &str,
    connection: &str,
    bookmark: Option<&str>,
    remote_path: &str,
    last_upload: Option<SystemTime>,
) -> String {
    // Names come from the server and the user's data: one line, no control, bidi or invisible
    // characters (the same filter as toasts), long paths allowed.
    let line = |s: &str| -> String {
        let t = crate::ui::display::display_text(s, 1024);
        if t.is_empty() {
            "unknown".to_string()
        } else {
            t
        }
    };
    let bookmark = bookmark
        .map(|b| format!("Bookmark: {}\n", line(b)))
        .unwrap_or_default();
    let last = match last_upload {
        Some(t) => {
            let (d, tm) = crate::streams::logging::date_time(t);
            format!("{d} {tm} UTC")
        }
        None => "never".to_string(),
    };
    format!(
        "This file was kept because its last saved version was not uploaded.\nHost: {}\n{bookmark}Connection: {}\nRemote path: {}\nLast upload: {last}\n",
        line(host),
        line(connection),
        line(remote_path)
    )
}

/// Pure: `user@host:port` of a live connection (an IPv6 address in brackets).
pub fn connection_text(user: &str, host: &str, port: u16) -> String {
    let who = if user.is_empty() {
        String::new()
    } else {
        format!("{user}@")
    };
    if host.contains(':') && !host.starts_with('[') {
        format!("{who}[{host}]:{port}")
    } else {
        format!("{who}{host}:{port}")
    }
}

/// Pure: a record written by [origin_text] that was written to the end (a torn or truncated
/// copy is not trusted: the note then says the origin is unknown).
pub fn origin_record_is_whole(text: &str) -> bool {
    text.ends_with('\n')
        && text
            .lines()
            .last()
            .is_some_and(|l| l.starts_with("Last upload: "))
}

/// Pure: an upload of the version `sent` was cut off when it is running or ended with a transport
/// error (`unsure`) and the file is still that version (`now`).
pub fn upload_cut_off(unsure: bool, sent: Option<LocalStamp>, now: Option<LocalStamp>) -> bool {
    unsure && sent.is_some() && sent == now
}

/// Pure: an upload that failed like this may have reached the server (the rename was sent and
/// the answer never came), as opposed to a refusal that says nothing was written.
pub fn upload_error_unsure(e: &SftpError) -> bool {
    matches!(
        e,
        SftpError::Timeout { .. }
            | SftpError::ConnectionLost(_)
            | SftpError::SessionClosed
            | SftpError::Ssh(_)
    )
}

/// The text for a file whose origin was not recorded (an older version, or a failed write).
pub const ORIGIN_UNKNOWN: &str = "This file was kept because its last saved version was not uploaded.\nOrigin: unknown (it was not recorded).\n";

/// What the toast says after the start-up sweep recovered files (None: nothing to say).
pub fn sweep_toast_text(r: &SweepReport) -> Option<String> {
    let mut parts = Vec::new();
    if r.recovered > 0 {
        parts.push(format!(
            "Recovered {} unsent edit file{} from an earlier run.",
            r.recovered,
            if r.recovered == 1 { "" } else { "s" }
        ));
    }
    if r.unannounced > 0 {
        parts.push(format!(
            "{} kept folder{} of unsent edits {} not announced when NekoTerm last closed.",
            r.unannounced,
            if r.unannounced == 1 { "" } else { "s" },
            if r.unannounced == 1 { "was" } else { "were" }
        ));
    }
    if parts.is_empty() && r.failed == 0 {
        return None;
    }
    if !parts.is_empty() {
        parts.push(
            "Each kept file has a .NAME.nekoterm-origin file next to it saying which server and path it came from."
                .into(),
        );
    }
    if r.failed > 0 {
        parts.push(format!(
            "{} left-over temporary folder{} could not be cleaned up and stays in edit-tmp.",
            r.failed,
            if r.failed == 1 { "" } else { "s" }
        ));
    }
    Some(parts.join(" "))
}

/// Where kept edits go (set by the first browser that knows the data folder).
static KEPT_ROOT_HINT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Remember where kept edits go, for the sentences that name it (the close question).
pub fn note_kept_root(data_dir: &Path) {
    let _ = KEPT_ROOT_HINT.set(data_dir.join("edit-kept"));
}

/// The folder kept edits go to, once a browser has said (`None` before, and under `--temporary`).
pub fn kept_root_hint() -> Option<&'static Path> {
    KEPT_ROOT_HINT.get().map(PathBuf::as_path)
}

/// A sweep message no window was open to show (it waits for the next window), with the markers
/// to clear once it has been shown.
type PendingSweepToast = (String, PathBuf, Vec<PathBuf>);
static PENDING_SWEEP_TOAST: Mutex<Option<PendingSweepToast>> = Mutex::new(None);

/// Keep a sweep message for the next window to show.
pub fn stash_sweep_toast(text: String, dir: PathBuf, markers: Vec<PathBuf>) {
    if let Ok(mut g) = PENDING_SWEEP_TOAST.lock() {
        *g = Some((text, dir, markers));
    }
}

/// The message a window should show now, once.
pub fn take_sweep_toast() -> Option<PendingSweepToast> {
    PENDING_SWEEP_TOAST.lock().ok().and_then(|mut g| g.take())
}

/// Move `files` (display name, path) into a new `<parent>/<prefix><date>-<time>` folder. An
/// existing file of the same name is never replaced.
pub fn keep_files(
    files: &[KeepItem],
    parent: &Path,
    prefix: &str,
    now: SystemTime,
    mark_unannounced: bool,
) -> KeepReport {
    let mut report = KeepReport::default();
    if files.is_empty() {
        return report;
    }
    let (date, time) = crate::streams::logging::date_time(now);
    let dir = parent.join(format!("{prefix}{date}-{time}"));
    if create_owner_only_dir(&dir).is_err() {
        report.failed = files.iter().map(|i| i.display.clone()).collect();
        return report;
    }
    for item in files {
        let (display, path) = (&item.display, &item.path);
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("edited-file")
            .to_string();
        // A name is used only when it and its sidecar are both free, and the sidecar is created
        // first without replacing anything: a kept file of the user is never overwritten, even
        // by one that is named like a sidecar.
        let mut n = 1;
        let (target, side) = loop {
            let kept_name = if n == 1 {
                name.clone()
            } else {
                format!("{n}-{name}")
            };
            n += 1;
            let target = dir.join(&kept_name);
            let side = dir.join(sidecar_name(&kept_name));
            if kept_name == UNANNOUNCED_NAME || taken(&target) || taken(&side) {
                continue;
            }
            match create_new_private(&side, item.origin.as_bytes()) {
                Ok(()) => break (target, Some(side)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                // No sidecar (the folder refuses it): the file is what matters.
                Err(_) => break (target, None),
            }
        };
        let moved = std::fs::rename(path, &target).or_else(|_| {
            std::fs::copy(path, &target).and_then(|_| {
                let _ = nekoterm_core::platform::restrict_file(&target);
                std::fs::remove_file(path)
            })
        });
        match moved {
            Ok(()) => {
                let kept_name = target
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&name)
                    .to_string();
                if item.interrupted {
                    report.interrupted.push(kept_name.clone());
                }
                report.kept.push(kept_name);
            }
            Err(_) => {
                if let Some(side) = side {
                    let _ = std::fs::remove_file(side);
                }
                report.failed.push(display.clone());
            }
        }
    }
    if !report.kept.is_empty() {
        if mark_unannounced {
            // Until a toast has told the user (`mark_announced`), the next start-up sweep will.
            let _ = create_new_private(&dir.join(UNANNOUNCED_NAME), b"");
        }
        report.dir = Some(dir);
    }
    report
}

/// The file beside a kept file that says where it came from. Leading dot and a suffix a remote
/// file is unlikely to have; a kept file of the same name is never replaced anyway
/// ([`keep_files`] picks names where both are free).
pub fn sidecar_name(kept_name: &str) -> String {
    format!(".{kept_name}.nekoterm-origin")
}

/// Marker in a kept folder that no toast has told the user about yet.
pub const UNANNOUNCED_NAME: &str = ".unannounced";

fn taken(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok()
}

/// Create `path` (owner-only) with `bytes`, failing when it exists.
fn create_new_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    nekoterm_core::platform::private_file(&mut opts);
    let mut f = opts.open(path)?;
    let _ = nekoterm_core::platform::restrict_file(path);
    f.write_all(bytes)
}

/// Write `path` (owner-only), replacing it, without syncing it to disk. Written to a temporary
/// file and renamed, so a crash in the middle leaves the old record whole.
fn write_private_unsynced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".tmp");
    let tmp = path.with_file_name(tmp_name);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    nekoterm_core::platform::private_file(&mut opts);
    let written = write_open_private(&opts, &tmp, bytes);
    let done = written.and_then(|()| std::fs::rename(&tmp, path));
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

/// Create `tmp` with `opts`, restrict it (best effort, as `create_new_private` does) and write.
fn write_open_private(
    opts: &std::fs::OpenOptions,
    tmp: &Path,
    bytes: &[u8],
) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut f = opts.open(tmp)?;
    let _ = nekoterm_core::platform::restrict_file(tmp);
    f.write_all(bytes)
}

/// Remove a marker; one that is already gone is fine, any other failure is logged (the next
/// start would then say the folder again).
fn remove_marker(path: &Path) {
    if let Err(e) = std::fs::remove_file(path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!("remote edit: could not remove a kept-folder marker: {e}");
    }
}

/// A toast has told the user about the kept folder `dir`: the next start need not.
pub fn mark_announced(dir: &Path) {
    remove_marker(&dir.join(UNANNOUNCED_NAME));
}

/// The markers of kept folders under `kept_root` that no toast announced (the window or app
/// closed first). They are not removed here: [`clear_markers`] does that once a toast has really
/// been shown, so a message nobody saw is repeated at the next start.
pub fn unannounced_markers(kept_root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(kept_root) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|e| e.path().join(UNANNOUNCED_NAME))
        .filter(|m| m.is_file())
        .collect()
}

/// Remove markers (see [`unannounced_markers`]).
pub fn clear_markers(markers: &[PathBuf]) {
    for m in markers {
        remove_marker(m);
    }
}

/// What the start-up sweep did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SweepReport {
    /// Session folders removed.
    pub removed: usize,
    /// Unsent files moved to the kept folder first.
    pub recovered: usize,
    /// Session folders that a running process owns (left alone).
    pub live: usize,
    /// Session folders that could not be cleaned (a file could not be kept, or removed): left
    /// in place, tried again at the next start.
    pub failed: usize,
    /// Kept folders from earlier runs that no toast had announced.
    pub unannounced: usize,
    /// Every marker the toast covers (those folders and the ones this sweep made); clear them
    /// with [`clear_markers`] after the toast was shown.
    pub markers: Vec<PathBuf>,
}

/// Remove `edit-tmp` session folders no running process owns (left by a crash or a kill). A file
/// edited after it last matched the server is moved to `kept_root` first. Never touches
/// `kept_root` itself.
pub fn sweep_stale_sessions(root: &Path, kept_root: &Path, now: SystemTime) -> SweepReport {
    let markers = unannounced_markers(kept_root);
    let mut report = SweepReport {
        unannounced: markers.len(),
        markers,
        ..SweepReport::default()
    };
    let Ok(entries) = std::fs::read_dir(root) else {
        return report;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&dir) else {
            continue;
        };
        if !meta.is_dir() || meta.file_type().is_symlink() {
            continue;
        }
        if !session_is_unowned(&dir, &meta, now) {
            report.live += 1;
            continue;
        }
        let unsent = unsent_in_stale_session(&dir);
        // Marked unannounced until a toast has been shown (the caller clears the markers).
        let kept = keep_files(&unsent, kept_root, "recovered-", now, true);
        if !kept.failed.is_empty() {
            report.failed += 1;
            continue;
        }
        if std::fs::remove_dir_all(&dir).is_ok() {
            report.removed += 1;
            report.recovered += kept.kept.len();
            // Counted in this toast, so this toast covers the folder. (When the session folder
            // could not be removed, the kept folder keeps its marker and the next start says it.)
            if let Some(d) = kept.dir.as_ref().filter(|_| !kept.kept.is_empty()) {
                report.markers.push(d.join(UNANNOUNCED_NAME));
            }
        } else {
            report.failed += 1;
        }
    }
    report
}

/// True for the first caller in this process: the start-up sweep runs once per app start, not
/// once per Files view (several windows and browsers share one data folder).
#[cfg_attr(test, allow(dead_code))]
pub fn claim_start_sweep() -> bool {
    static CLAIMED: AtomicBool = AtomicBool::new(false);
    !CLAIMED.swap(true, Ordering::SeqCst)
}

/// The start-up sweep of `data_dir/edit-tmp` (call it off the UI thread). Logs the counts (file
/// names and contents are never logged); the caller tells the user when files were recovered
/// ([`sweep_toast_text`]).
#[cfg_attr(test, allow(dead_code))]
pub fn run_start_sweep(data_dir: &Path) -> SweepReport {
    let r = sweep_stale_sessions(
        &data_dir.join("edit-tmp"),
        &data_dir.join("edit-kept"),
        SystemTime::now(),
    );
    eprintln!(
        "remote edit: start-up sweep removed {} left-over session folder(s), moved {} unsent file(s) to the kept folder, {} in use by another process",
        r.removed, r.recovered, r.live
    );
    r
}

/// How the "Editing locally" bar lists its files: files that need attention first (a conflict,
/// then not uploaded, then uploading), the rest after, each group in its own order.
pub fn bar_order(mut entries: Vec<(String, EditState)>) -> Vec<(String, EditState)> {
    let rank = |s: &EditState| match s {
        EditState::Conflict => 0,
        EditState::NotUploaded(_) => 1,
        EditState::Uploading => 2,
        EditState::Synced => 3,
    };
    entries.sort_by_key(|(_, s)| rank(s));
    entries
}

/// The tooltip of the bar: every file with its state, one per line.
pub fn bar_tooltip(entries: &[(String, EditState)]) -> String {
    entries
        .iter()
        .map(|(n, s)| format!("{n}: {}", s.label()))
        .collect::<Vec<_>>()
        .join("\n")
}
/// True when no running process owns the session folder: its lock can be taken, or it has no
/// lock file (an older version) and is old.
fn session_is_unowned(dir: &Path, meta: &std::fs::Metadata, now: SystemTime) -> bool {
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.join(LOCK_NAME))
    {
        // Dropping the handle releases the lock again.
        Ok(f) => f.try_lock().is_ok(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let alive = std::fs::metadata(dir.join(ALIVE_NAME))
                .ok()
                .and_then(|m| m.modified().ok());
            let newest = [meta.modified().ok(), alive].into_iter().flatten().max();
            newest
                .and_then(|m| now.duration_since(m).ok())
                .is_some_and(|age| age >= NO_LOCK_GRACE)
        }
        Err(_) => false,
    }
}

/// Files of a left-over session folder edited after they last matched the server: their
/// modified time differs from the one the marker was given then.
fn unsent_in_stale_session(dir: &Path) -> Vec<KeepItem> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in entries.flatten() {
        let sub = e.path();
        let Some(id) = e.file_name().to_str().map(str::to_string) else {
            continue;
        };
        // Only the numbered folders hold edited files (`snaps` holds upload copies).
        if id.parse::<u64>().is_err() || !sub.is_dir() {
            continue;
        }
        // No marker (a failed write, or a folder from an older version): nothing says the file
        // matches the server, so it counts as unsent and is kept.
        let marker = std::fs::metadata(dir.join(format!("{id}{SYNCED_SUFFIX}")))
            .ok()
            .and_then(|m| m.modified().ok());
        let Ok(files) = std::fs::read_dir(&sub) else {
            continue;
        };
        for f in files.flatten() {
            let p = f.path();
            let edited = std::fs::metadata(&p)
                .ok()
                .filter(|m| m.is_file())
                .and_then(|m| m.modified().ok())
                .is_some_and(|m| Some(m) != marker);
            if edited {
                // The origin the dead process recorded, if it did.
                let origin = std::fs::read_to_string(dir.join(format!("{id}{ORIGIN_SUFFIX}")))
                    .ok()
                    .filter(|t| origin_record_is_whole(t))
                    .unwrap_or_else(|| ORIGIN_UNKNOWN.to_string());
                out.push(KeepItem {
                    display: f.file_name().to_string_lossy().into_owned(),
                    path: p,
                    origin,
                    interrupted: false,
                });
            }
        }
    }
    out
}

#[derive(Debug)]
pub enum EditStartError {
    Rejected(&'static str),
    Cancelled,
    Sftp(SftpError),
    Io(String),
}

impl EditStartError {
    pub fn plain_message(&self) -> String {
        match self {
            EditStartError::Rejected(msg) => (*msg).to_string(),
            EditStartError::Cancelled => "Cancelled.".to_string(),
            EditStartError::Sftp(e) => super::board::plain_error(e),
            EditStartError::Io(msg) => format!("Could not write temporary file: {msg}"),
        }
    }
}

/// What the toast says when the local editor could not be started. `err` already names the
/// editor (`nekoterm_core::platform::open_in_editor`).
pub fn editor_failed_message(display_name: &str, err: &str) -> String {
    format!("Could not edit {display_name}: {err}")
}

pub struct DownloadedEdit {
    pub baseline: RemoteBaseline,
    pub local_stamp: Option<LocalStamp>,
    pub local_hash: [u8; 32],
    pub open_err: Option<String>,
}

async fn read_remote_bounded(
    client: &SftpClient,
    remote_path: &RemotePath,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<Vec<u8>, EditStartError> {
    if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
        return Err(EditStartError::Cancelled);
    }
    let attrs = client
        .lstat(remote_path)
        .await
        .map_err(EditStartError::Sftp)?;
    if !attrs.is_file() {
        return Err(EditStartError::Rejected(
            "Only regular files can be edited locally.",
        ));
    }
    if attrs.size.is_some_and(|s| s > MAX_EDIT_BYTES) {
        return Err(EditStartError::Rejected(
            "File is too large to edit locally (limit is 10 MB).",
        ));
    }

    let file = client
        .open_read(remote_path)
        .await
        .map_err(EditStartError::Sftp)?;
    let chunk_len = client.limits().read_len.clamp(4096, 255 * 1024);
    let mut buf = Vec::with_capacity(attrs.size.unwrap_or(0).min(MAX_EDIT_BYTES) as usize);
    let mut offset = 0u64;
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
            let _ = file.close().await;
            return Err(EditStartError::Cancelled);
        }
        let data = match file.read_at(offset, chunk_len).await {
            Ok(d) => d,
            Err(e) => {
                let _ = file.close().await;
                return Err(EditStartError::Sftp(e));
            }
        };
        if data.is_empty() {
            break;
        }
        if buf.len() as u64 + data.len() as u64 > MAX_EDIT_BYTES {
            let _ = file.close().await;
            return Err(EditStartError::Rejected(
                "File is too large to edit locally (limit is 10 MB).",
            ));
        }
        buf.extend_from_slice(&data);
        offset += data.len() as u64;
    }
    let _ = file.close().await;
    Ok(buf)
}

/// Download `remote_path` into `local_path` (in owner-only directories with owner-only file mode),
/// bounded to [`MAX_EDIT_BYTES`], and launch it strictly in a text editor via `open_in_editor`.
pub async fn download_for_edit(
    client: &SftpClient,
    remote_path: &RemotePath,
    local_path: &Path,
    edit_tmp_root: &Path,
    session_dir: &Path,
    cancel: Arc<AtomicBool>,
) -> Result<DownloadedEdit, EditStartError> {
    download_for_edit_with_opener(
        client,
        remote_path,
        local_path,
        edit_tmp_root,
        session_dir,
        cancel,
        nekoterm_core::platform::open_in_editor,
    )
    .await
}

async fn download_for_edit_with_opener(
    client: &SftpClient,
    remote_path: &RemotePath,
    local_path: &Path,
    edit_tmp_root: &Path,
    session_dir: &Path,
    cancel: Arc<AtomicBool>,
    open_in_editor: impl FnOnce(&Path) -> std::io::Result<()> + Send + 'static,
) -> Result<DownloadedEdit, EditStartError> {
    let before_attrs = client
        .lstat(remote_path)
        .await
        .map_err(EditStartError::Sftp)?;
    let buf = read_remote_bounded(client, remote_path, Some(&cancel)).await?;
    if cancel.load(Ordering::SeqCst) {
        return Err(EditStartError::Cancelled);
    }

    let final_attrs = client
        .lstat(remote_path)
        .await
        .map_err(EditStartError::Sftp)?;
    if !final_attrs.is_file() {
        return Err(EditStartError::Rejected(
            "Only regular files can be edited locally.",
        ));
    }
    let local_hash = sha256_bytes(&buf);
    let baseline =
        RemoteBaseline::from_download(&before_attrs, &final_attrs, local_hash, SystemTime::now())?;

    let lp = local_path.to_path_buf();
    let root = edit_tmp_root.to_path_buf();
    let sdir = session_dir.to_path_buf();
    let cancel_write = cancel.clone();
    let write_res =
        tokio::task::spawn_blocking(move || -> Result<Option<LocalStamp>, EditStartError> {
            if cancel_write.load(Ordering::SeqCst) {
                return Err(EditStartError::Cancelled);
            }
            create_owner_only_dir(&root).map_err(|e| EditStartError::Io(e.to_string()))?;
            create_owner_only_dir(&sdir).map_err(|e| EditStartError::Io(e.to_string()))?;
            if cancel_write.load(Ordering::SeqCst) {
                return Err(EditStartError::Cancelled);
            }
            write_owner_only_atomic(&lp, &buf).map_err(|e| EditStartError::Io(e.to_string()))?;
            if cancel_write.load(Ordering::SeqCst) {
                if let Some(dir) = lp.parent() {
                    let _ = std::fs::remove_dir_all(dir);
                }
                return Err(EditStartError::Cancelled);
            }
            Ok(stamp_of(&lp))
        })
        .await
        .map_err(|e| EditStartError::Io(e.to_string()))??;

    if cancel.load(Ordering::SeqCst) {
        if let Some(dir) = local_path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
        return Err(EditStartError::Cancelled);
    }

    let lp_open = local_path.to_path_buf();
    let cancel_open = cancel.clone();
    let open_res =
        tokio::task::spawn_blocking(move || -> Result<Option<String>, EditStartError> {
            if cancel_open.load(Ordering::SeqCst) {
                if let Some(dir) = lp_open.parent() {
                    let _ = std::fs::remove_dir_all(dir);
                }
                return Err(EditStartError::Cancelled);
            }
            Ok(open_in_editor(&lp_open).err().map(|e| e.to_string()))
        })
        .await
        .map_err(|e| EditStartError::Io(e.to_string()))??;

    Ok(DownloadedEdit {
        baseline,
        local_stamp: write_res,
        local_hash,
        open_err: open_res,
    })
}

#[derive(Debug)]
pub enum EditUploadOutcome {
    Uploaded {
        new_baseline: RemoteBaseline,
        warning: Option<String>,
    },
    Conflict(RemoteConflict),
}

struct EditConflictResolver {
    client: SftpClient,
    remote_path: RemotePath,
    /// `None`: user confirmed recreating after deletion (any existing file is a conflict).
    /// `Some((size, mtime))`: allow overwrite only if destination still matches `(size, mtime)`.
    expected: Option<(Option<u64>, Option<u32>)>,
    /// When `expected` lacks `size` or `mtime` (without override), also verify content hash.
    verify_hash: Option<[u8; 32]>,
    observed_conflict: Arc<Mutex<Option<RemoteConflict>>>,
    observed_error: Arc<Mutex<Option<SftpError>>>,
}

impl ConflictResolver for EditConflictResolver {
    fn resolve<'a>(&'a self, conflict: &'a Conflict) -> BoxFuture<'a, ConflictDecision> {
        Box::pin(async move {
            let deny = |c: RemoteConflict| {
                *self
                    .observed_conflict
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(c);
                ConflictDecision {
                    action: ConflictAction::Cancel,
                    apply_to_all: false,
                }
            };
            let Some((exp_size, exp_mtime)) = self.expected else {
                return deny(RemoteConflict::Changed {
                    size: conflict.destination_size,
                    mtime: conflict.destination_mtime,
                });
            };
            if conflict.destination_size != exp_size || conflict.destination_mtime != exp_mtime {
                return deny(RemoteConflict::Changed {
                    size: conflict.destination_size,
                    mtime: conflict.destination_mtime,
                });
            }
            if let Some(expected_hash) = self.verify_hash {
                match read_remote_bounded(&self.client, &self.remote_path, None).await {
                    Ok(bytes) => {
                        if sha256_bytes(&bytes) != expected_hash {
                            return deny(RemoteConflict::Changed {
                                size: conflict.destination_size,
                                mtime: conflict.destination_mtime,
                            });
                        }
                    }
                    Err(EditStartError::Rejected(_)) => {
                        return deny(RemoteConflict::Changed {
                            size: conflict.destination_size,
                            mtime: conflict.destination_mtime,
                        });
                    }
                    Err(EditStartError::Sftp(e)) if e.is_no_such_file() => {
                        return deny(RemoteConflict::Removed);
                    }
                    Err(EditStartError::Sftp(e)) => {
                        *self
                            .observed_error
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(e);
                        return ConflictDecision {
                            action: ConflictAction::Cancel,
                            apply_to_all: false,
                        };
                    }
                    Err(EditStartError::Io(m)) => {
                        *self
                            .observed_error
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            Some(SftpError::Internal(m));
                        return ConflictDecision {
                            action: ConflictAction::Cancel,
                            apply_to_all: false,
                        };
                    }
                    Err(EditStartError::Cancelled) => {
                        return ConflictDecision {
                            action: ConflictAction::Cancel,
                            apply_to_all: false,
                        };
                    }
                }
            }
            ConflictDecision {
                action: ConflictAction::Overwrite,
                apply_to_all: false,
            }
        })
    }
}

/// Safely upload an edited local snapshot back to `remote_path` via the SFTP engine's atomic
/// temp-file + `fsetstat` + rename path, refusing to clobber if the server file changed since
/// `expected` (both before transfer and mid-upload via `ConflictPolicy::Ask`).
///
/// When `expected_remote_override` is `Some(snapshot)`, the caller explicitly confirmed
/// overwriting the changed server state observed at `snapshot`; if the server changed *again*
/// after that confirmation, it still refuses rather than clobbering blindly.
#[allow(clippy::too_many_arguments)]
pub async fn upload_from_edit(
    client: &SftpClient,
    remote_path: &RemotePath,
    local_snapshot_path: &Path,
    local_hash: [u8; 32],
    expected: RemoteBaseline,
    expected_remote_override: Option<Option<(Option<u64>, Option<u32>)>>,
    resume_key: Vec<u8>,
    ctl: ControlToken,
) -> Result<EditUploadOutcome, SftpError> {
    let expected_mode = expected.mode;
    let ctl_after = ctl.clone();
    let first = upload_from_edit_once(
        client,
        remote_path,
        local_snapshot_path,
        local_hash,
        expected,
        expected_remote_override,
        resume_key,
        ctl,
    )
    .await;
    let Err(err) = first else {
        return first;
    };
    if matches!(err, SftpError::Cancelled) || ctl_after.signal() == Signal::Cancel {
        return Err(err);
    }
    // The error may have come after the rename landed (the final `lstat`): when the server copy
    // is our snapshot, it is uploaded, and the session needs its baseline.
    match landed_copy(client, remote_path, local_hash, expected_mode).await {
        Some((new_baseline, warning)) => Ok(EditUploadOutcome::Uploaded {
            new_baseline,
            warning,
        }),
        None => Err(err),
    }
}

/// The baseline of the server copy when its content is `local_hash` (see [`landed_baseline`]);
/// `None` when it is something else or cannot be read now.
async fn landed_copy(
    client: &SftpClient,
    remote_path: &RemotePath,
    local_hash: [u8; 32],
    expected_mode: Option<u32>,
) -> Option<(RemoteBaseline, Option<String>)> {
    let attrs = client.try_lstat(remote_path).await.ok()??;
    if !attrs.is_file() {
        return None;
    }
    let bytes = read_remote_bounded(client, remote_path, None).await.ok()?;
    landed_baseline(&attrs, &bytes, local_hash, expected_mode, SystemTime::now())
}

#[allow(clippy::too_many_arguments)]
async fn upload_from_edit_once(
    client: &SftpClient,
    remote_path: &RemotePath,
    local_snapshot_path: &Path,
    local_hash: [u8; 32],
    expected: RemoteBaseline,
    expected_remote_override: Option<Option<(Option<u64>, Option<u32>)>>,
    resume_key: Vec<u8>,
    ctl: ControlToken,
) -> Result<EditUploadOutcome, SftpError> {
    let current = client.try_lstat(remote_path).await?;
    match (&current, &expected_remote_override) {
        (None, Some(None)) => {
            // User confirmed recreating after server deletion.
        }
        (None, _) => return Ok(EditUploadOutcome::Conflict(RemoteConflict::Removed)),
        (Some(attrs), _) if !attrs.is_file() => {
            return Ok(EditUploadOutcome::Conflict(RemoteConflict::NotAFile));
        }
        (Some(attrs), Some(Some((exp_size, exp_mtime)))) => {
            if attrs.size != *exp_size || attrs.mtime != *exp_mtime {
                return Ok(EditUploadOutcome::Conflict(RemoteConflict::Changed {
                    size: attrs.size,
                    mtime: attrs.mtime,
                }));
            }
        }
        (Some(attrs), Some(None)) => {
            return Ok(EditUploadOutcome::Conflict(RemoteConflict::Changed {
                size: attrs.size,
                mtime: attrs.mtime,
            }));
        }
        (Some(attrs), None) => {
            if !expected.matches_attrs(attrs) {
                return Ok(EditUploadOutcome::Conflict(RemoteConflict::Changed {
                    size: attrs.size,
                    mtime: attrs.mtime,
                }));
            }
            if expected.needs_content_check(attrs) {
                match read_remote_bounded(client, remote_path, None).await {
                    Ok(remote_bytes) => {
                        if sha256_bytes(&remote_bytes) != expected.remote_hash {
                            return Ok(EditUploadOutcome::Conflict(RemoteConflict::Changed {
                                size: attrs.size,
                                mtime: attrs.mtime,
                            }));
                        }
                    }
                    Err(EditStartError::Rejected(_)) => {
                        return Ok(EditUploadOutcome::Conflict(RemoteConflict::Changed {
                            size: attrs.size,
                            mtime: attrs.mtime,
                        }));
                    }
                    Err(EditStartError::Sftp(e)) if e.is_no_such_file() => {
                        return Ok(EditUploadOutcome::Conflict(RemoteConflict::Removed));
                    }
                    Err(EditStartError::Sftp(e)) => return Err(e),
                    Err(EditStartError::Io(m)) => return Err(SftpError::Internal(m)),
                    Err(EditStartError::Cancelled) => return Err(SftpError::Cancelled),
                }
            }
        }
    }

    let expected_for_resolver = match expected_remote_override {
        Some(None) => None,
        Some(Some(snap)) => Some(snap),
        None => Some((expected.size, expected.mtime)),
    };
    let verify_hash = (expected_remote_override.is_none()
        && (expected.size.is_none() || expected.mtime.is_none()))
    .then_some(expected.remote_hash);

    let observed_conflict = Arc::new(Mutex::new(None));
    let observed_error = Arc::new(Mutex::new(None));
    let resolver = Arc::new(EditConflictResolver {
        client: client.clone(),
        remote_path: remote_path.clone(),
        expected: expected_for_resolver,
        verify_hash,
        observed_conflict: observed_conflict.clone(),
        observed_error: observed_error.clone(),
    });

    let opts = TransferOptions {
        conflict: ConflictPolicy::Ask,
        resolver: Some(resolver),
        preserve_permissions: false,
        preserve_mtime: false,
        remote_mode: expected.mode.map(|m| m & 0o7777),
        lenient_attributes: false,
        keep_partial_on_failure: false,
        resume_key,
        max_total_bytes: Some(MAX_EDIT_BYTES),
        ..TransferOptions::default()
    };
    let res = run_transfer(
        &Place::Local(local_snapshot_path.to_path_buf()),
        &Place::Remote(client.clone(), remote_path.clone()),
        opts,
        ctl,
        |_| {},
    )
    .await;

    let taken_err = observed_error
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(err) = taken_err {
        return Err(err);
    }
    let taken_conflict = observed_conflict
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(conflict) = taken_conflict {
        // Re-check kind in case the remote entry became a non-regular file or disappeared.
        let exact = match client.try_lstat(remote_path).await {
            Ok(None) => RemoteConflict::Removed,
            Ok(Some(a)) if !a.is_file() => RemoteConflict::NotAFile,
            _ => conflict,
        };
        return Ok(EditUploadOutcome::Conflict(exact));
    }
    match res? {
        TransferResult::File(FileOutcome::Cancelled) => return Err(SftpError::Cancelled),
        TransferResult::File(FileOutcome::Completed { .. }) => {}
        TransferResult::File(other) => {
            return Err(SftpError::Internal(format!(
                "unexpected edit upload outcome: {other:?}"
            )));
        }
        TransferResult::Tree { .. } => {
            return Err(SftpError::Internal(
                "unexpected tree outcome for edit upload".into(),
            ));
        }
    }

    let new_attrs = client.lstat(remote_path).await?;
    let new_baseline = RemoteBaseline::from_attrs(&new_attrs, local_hash, SystemTime::now());
    let warning = mode_warning(expected.mode, new_baseline.mode);

    Ok(EditUploadOutcome::Uploaded {
        new_baseline,
        warning,
    })
}

/// The note shown after an upload when the server copy's mode is not what the file had: special
/// bits lost, or wider group/other permissions kept.
pub fn mode_warning(expected_mode: Option<u32>, new_mode: Option<u32>) -> Option<String> {
    let exp_mode = expected_mode?;
    let exp_special = exp_mode & 0o7000;
    if exp_special != 0 && new_mode.is_none_or(|m| (m & 0o7000) != exp_special) {
        Some(format!(
            "Uploaded, but special permission bits ({exp_special:04o}) could not be preserved on the server."
        ))
    } else if (exp_mode & 0o007) == 0 && new_mode.is_some_and(|m| (m & !exp_mode & 0o077) != 0) {
        Some(
            "Uploaded, but the server kept wider group/other permissions than the original file."
                .to_string(),
        )
    } else {
        None
    }
}

/// The server copy `attrs` with content `remote_bytes` is the very file we meant to upload
/// (`local_hash`): an upload that reported an error after its rename landed. Then the copy is
/// ours and this is its baseline; without it the next save compares against the old baseline and
/// reports "changed on the server" for our own write.
pub fn landed_baseline(
    attrs: &Attrs,
    remote_bytes: &[u8],
    local_hash: [u8; 32],
    expected_mode: Option<u32>,
    now: SystemTime,
) -> Option<(RemoteBaseline, Option<String>)> {
    (attrs.is_file() && sha256_bytes(remote_bytes) == local_hash).then(|| {
        let baseline = RemoteBaseline::from_attrs(attrs, local_hash, now);
        let warning = mode_warning(expected_mode, baseline.mode);
        (baseline, warning)
    })
}

/// Choice emitted by [`EditConflictDialog`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditConflictChoice {
    Overwrite,
    Cancel,
}

/// Modal dialog asking whether to overwrite a remote file that changed while edited locally.
/// Tracked per edit session by [`FilesView`](super::FilesView) so duplicates never stack and
/// stale dialogs close on disconnect or pane close.
pub struct EditConflictDialog {
    message: String,
    /// The browser's Production lock is on: Overwrite needs the arming box (as in the transfer
    /// conflict dialog).
    prod_lock: bool,
    prod_armed: bool,
    focus: FocusHandle,
    cancel_focus: FocusHandle,
    confirm_focus: FocusHandle,
    opened: Instant,
    did_focus: bool,
    submitted: bool,
}

impl EventEmitter<EditConflictChoice> for EditConflictDialog {}

impl Focusable for EditConflictDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EditConflictDialog {
    pub fn new(message: String, prod_lock: bool, cx: &mut Context<Self>) -> EditConflictDialog {
        EditConflictDialog {
            prod_lock,
            prod_armed: false,
            message: crate::ui::display::display_text(&message, 500),
            focus: cx.focus_handle(),
            cancel_focus: cx.focus_handle().tab_stop(true),
            confirm_focus: cx.focus_handle().tab_stop(true),
            opened: Instant::now(),
            did_focus: false,
            submitted: false,
        }
    }

    /// Whether Overwrite may be chosen: the same rule as the transfer conflict dialog.
    pub fn overwrite_allowed(prod_lock: bool, prod_armed: bool) -> bool {
        super::dialogs::ConflictDialog::action_allowed(
            ConflictAction::Overwrite,
            prod_lock,
            prod_armed,
        )
    }

    /// The lock changed while the question is open: turning on needs the arming again.
    pub fn set_prod_lock(&mut self, prod_lock: bool, cx: &mut Context<Self>) {
        if self.prod_lock != prod_lock {
            self.prod_lock = prod_lock;
            self.prod_armed = false;
            cx.notify();
        }
    }

    pub(super) fn choose(&mut self, choice: EditConflictChoice, cx: &mut Context<Self>) {
        if self.submitted {
            return;
        }
        if choice == EditConflictChoice::Overwrite
            && !Self::overwrite_allowed(self.prod_lock, self.prod_armed)
        {
            return;
        }
        if choice == EditConflictChoice::Overwrite && in_grace(self.opened, Instant::now()) {
            return;
        }
        self.submitted = true;
        cx.emit(choice);
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            self.choose(EditConflictChoice::Cancel, cx);
            cx.stop_propagation();
        }
    }
}

impl Render for EditConflictDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.did_focus {
            self.did_focus = true;
            window.focus(&self.cancel_focus);
        }
        let p = palette::current(cx);
        let mut body = div().vbox().gap(px(8.0)).text_color(hsla(p.text));
        if self.prod_lock {
            body = body.child(
                div()
                    .text_color(hsla(p.danger))
                    .child("PROD LOCK: Overwriting a file on a Production host."),
            );
        }
        body = body.child(self.message.clone());
        if self.prod_lock {
            body = body.child(checkbox(
                "edit-conflict-prod-arm",
                "Allow overwriting on Production",
                self.prod_armed,
                true,
                &p,
                cx.listener(|this, _e, _w, cx| {
                    this.prod_armed = !this.prod_armed;
                    cx.notify();
                }),
            ));
        }
        let footer = dialog_footer()
            .child(
                Btn::secondary("edit-conflict-cancel", "Cancel", &p)
                    .on(cx.listener(|this, _e, _w, cx| this.choose(EditConflictChoice::Cancel, cx)))
                    .track_focus(&self.cancel_focus),
            )
            .child(
                Btn::danger("edit-conflict-overwrite", "Overwrite remote", &p)
                    .enabled(Self::overwrite_allowed(self.prod_lock, self.prod_armed))
                    .on(cx.listener(|this, _e, _w, cx| {
                        this.choose(EditConflictChoice::Overwrite, cx)
                    }))
                    .track_focus(&self.confirm_focus),
            )
            .into_any_element();
        dialog_root(
            "edit-conflict-dialog",
            &self.focus,
            cx.listener(Self::on_key),
        )
        .child(modal_frame(
            &p,
            window,
            "Remote file changed".to_string(),
            460.0,
            body.into_any_element(),
            Some(footer),
        ))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_failed_editor_start_says_which_editor_and_that_nothing_was_started() {
        let m = super::editor_failed_message("notes.txt", "the editor notepad.exe was not found.");
        assert!(m.starts_with("Could not edit notes.txt"), "{m}");
        assert_eq!(
            m,
            "Could not edit notes.txt: the editor notepad.exe was not found."
        );
        assert!(
            !m.contains("Downloaded"),
            "no copy is kept, so do not say so: {m}"
        );
        assert!(!m.contains("os error"), "{m}");
    }

    use super::*;
    use std::time::UNIX_EPOCH;

    fn st(secs: u64, len: u64) -> LocalStamp {
        (UNIX_EPOCH + Duration::from_secs(secs), len)
    }

    #[cfg(unix)]
    fn find_sftp_server() -> Option<&'static str> {
        let found = [
            "/usr/lib/openssh/sftp-server",
            "/usr/libexec/openssh/sftp-server",
            "/usr/lib/ssh/sftp-server",
            "/usr/libexec/sftp-server",
        ]
        .into_iter()
        .find(|p| Path::new(p).exists());
        if found.is_none() {
            assert!(
                std::env::var("NEKOTERM_SSH_TESTS").is_ok_and(|v| v == "skip"),
                "sftp-server not found (set NEKOTERM_SSH_TESTS=skip to run without it)"
            );
        }
        found
    }

    #[test]
    fn size_cap_and_kind_validation_rejects_oversized_and_non_regular_files() {
        assert!(check_edit_candidate(b"note.txt", FileType::File, Some(0)).is_ok());
        assert!(check_edit_candidate(b"note.txt", FileType::File, Some(MAX_EDIT_BYTES)).is_ok());
        assert!(check_edit_candidate(b"note.txt", FileType::File, None).is_ok());
        assert!(
            check_edit_candidate(b"note.txt", FileType::File, Some(MAX_EDIT_BYTES + 1)).is_err()
        );
        assert!(check_edit_candidate(b"dir", FileType::Dir, Some(0)).is_err());
        assert!(check_edit_candidate(b"link", FileType::Symlink, Some(10)).is_err());
        assert!(check_edit_candidate(b"fifo", FileType::Other, Some(10)).is_err());
        assert!(check_edit_candidate(b"unk", FileType::Unknown, Some(10)).is_err());
    }

    #[test]
    fn dangerous_extensions_are_refused_by_check_edit_candidate() {
        for bad in [
            b"payload.exe".as_slice(),
            b"run.bat",
            b"run.CMD",
            b"old.com",
            b"a.vbs",
            b"a.vbe",
            b"a.js",
            b"a.jse",
            b"a.wsf",
            b"a.wsh",
            b"a.hta",
            b"a.msi",
            b"a.msp",
            b"a.scr",
            b"a.pif",
            b"a.lnk",
            b"a.reg",
            b"a.ps1",
            b"a.cpl",
            b"a.msc",
            b"a.jar",
            b"a.dll",
            b"Evil.app",
            b"Inst.pkg",
            b"Disk.dmg",
            b"run.command",
            b"run.tool",
            b"term.terminal",
            b"site.inetloc",
            b"site.webloc",
            b"script.scpt",
            b"auto.workflow",
            b"auto.action",
            b"evil.desktop",
            b"Tool.AppImage",
        ] {
            let err = check_edit_candidate(bad, FileType::File, Some(10)).unwrap_err();
            assert!(err.contains("Executable or launcher"), "{bad:?}: {err}");
        }
        assert!(check_edit_candidate(b"deploy.sh", FileType::File, Some(10)).is_ok());
        assert!(check_edit_candidate(b".env", FileType::File, Some(10)).is_ok());
    }

    #[test]
    fn temporary_profile_never_resolves_to_default_data_dir() {
        let def = PathBuf::from("/home/someone/.local/share/nekoterm");
        assert_eq!(resolve_edit_root(None, Some(def.clone()), true), None);
        assert_eq!(
            resolve_edit_root(Some(PathBuf::from("/custom")), Some(def.clone()), true),
            None
        );
        assert_eq!(resolve_edit_root(None, Some(def.clone()), false), Some(def));

        let eph = EditManager::new_ephemeral();
        assert!(eph.is_ephemeral());
        assert_ne!(
            eph.edit_tmp_root(),
            std::env::temp_dir().join("nekoterm").as_path()
        );
    }

    #[cfg(unix)]
    #[test]
    fn create_owner_only_dir_refuses_planted_symlinks() {
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("outside");
        std::fs::create_dir(&target).unwrap();
        let link = d.path().join("edit-tmp");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let err = create_owner_only_dir(&link).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);

        let nested = link.join("session/1");
        let err = create_owner_only_dir(&nested).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn sanitized_temp_filename_preserves_extension_and_refuses_traversal() {
        assert_eq!(
            sanitize_edit_filename(b"config.toml").unwrap(),
            "config.toml"
        );
        assert_eq!(sanitize_edit_filename(b".env").unwrap(), ".env");
        let bidi = sanitize_edit_filename(b"notes\xe2\x80\xaetxt.rs").unwrap();
        assert!(bidi.ends_with(".rs"), "{bidi}");
        assert!(!bidi.contains('\u{202e}'));

        let long_name = format!("{}.json", "a".repeat(300));
        let truncated = sanitize_edit_filename(long_name.as_bytes()).unwrap();
        assert!(truncated.len() <= 255);
        assert!(truncated.ends_with(".json"), "{truncated}");

        for bad in [b"".as_slice(), b".", b"..", b"a/b", b"a\0b"] {
            assert!(sanitize_edit_filename(bad).is_err(), "{bad:?}");
        }
        let slash = sanitize_edit_filename(b"a\\b.txt").unwrap();
        assert!(!slash.contains('\\'));
        assert!(slash.ends_with(".txt"));
    }

    #[test]
    fn two_poll_stability_detection_requires_two_identical_ticks() {
        let handled = Some(st(10, 100));
        assert_eq!(poll_step(handled, None, handled), (PollStep::Idle, None));
        assert_eq!(poll_step(handled, None, None), (PollStep::Idle, None));

        let changed = Some(st(11, 105));
        let (step1, seen1) = poll_step(handled, None, changed);
        assert_eq!(step1, PollStep::Wait);
        assert_eq!(seen1, changed);

        let changed2 = Some(st(12, 108));
        let (step2, seen2) = poll_step(handled, seen1, changed2);
        assert_eq!(step2, PollStep::Wait);
        assert_eq!(seen2, changed2);

        let (step3, seen3) = poll_step(handled, seen2, changed2);
        assert_eq!(step3, PollStep::Read);
        assert_eq!(seen3, changed2);
    }

    fn file_attrs(size: u64, mtime: u32) -> Attrs {
        Attrs {
            size: Some(size),
            mtime: Some(mtime),
            permissions: Some(0o100_644),
            ..Attrs::default()
        }
    }

    fn epoch_secs(t: SystemTime) -> u32 {
        t.duration_since(UNIX_EPOCH).unwrap().as_secs() as u32
    }

    #[test]
    fn every_baseline_of_a_capped_file_is_hash_checked_before_an_upload() {
        // A same-size change in the same mtime second keeps size and mtime, so only the hash can
        // see it. That must hold however the clocks and the timing are: mtime close to the
        // baseline time, a server clock hours away from ours (either way), a baseline taken
        // long after the file was written.
        let observed = SystemTime::now();
        for mtime in [
            epoch_secs(observed),
            epoch_secs(observed) - 10,
            epoch_secs(observed) - 3600,
            epoch_secs(observed) + 3600,
        ] {
            let attrs = file_attrs(8, mtime);
            let base = RemoteBaseline::from_attrs(&attrs, sha256_bytes(b"v1-aaaaa"), observed);
            assert!(
                base.needs_content_check(&attrs),
                "mtime {mtime} must still be hash-checked (skewed clock case)"
            );
        }
    }

    #[test]
    fn download_whose_attrs_changed_during_the_read_is_refused() {
        let observed = SystemTime::now();
        let old = epoch_secs(observed) - 3600;
        let before = file_attrs(8, old);
        let after = file_attrs(9, old + 1);
        let res = RemoteBaseline::from_download(&before, &after, sha256_bytes(b"x"), observed);
        assert!(
            matches!(res, Err(EditStartError::Rejected(_))),
            "a download whose attributes moved during the read must be refused"
        );
        // Unchanged attrs stay trusted.
        let stable =
            RemoteBaseline::from_download(&before, &before, sha256_bytes(b"x"), observed).unwrap();
        assert!(stable.needs_content_check(&before));
    }

    #[test]
    fn remote_baseline_conflict_guard_detects_server_changes() {
        let base = RemoteBaseline {
            size: Some(42),
            mtime: Some(1_700_000_000),
            mode: Some(0o644),
            remote_hash: sha256_bytes(b"base"),
            observed_at: SystemTime::now(),
        };
        let same = Attrs {
            size: Some(42),
            mtime: Some(1_700_000_000),
            permissions: Some(0o100_644),
            ..Attrs::default()
        };
        assert!(base.matches_attrs(&same));

        let size_changed = Attrs {
            size: Some(43),
            ..same.clone()
        };
        assert!(!base.matches_attrs(&size_changed));

        let mtime_changed = Attrs {
            mtime: Some(1_700_000_001),
            ..same.clone()
        };
        assert!(!base.matches_attrs(&mtime_changed));

        let swapped_for_symlink = Attrs {
            permissions: Some(0o120_777),
            ..same
        };
        assert!(!base.matches_attrs(&swapped_for_symlink));
    }

    #[cfg(unix)]
    #[test]
    fn temp_files_and_dirs_are_owner_only_and_stop_all_rotates_session_dir() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let mut mgr = EditManager::new(dir.path());
        let first_session_dir = mgr.session_dir().to_path_buf();
        let remote = RemotePath::from("/srv/app.rs");
        let (id, epoch, local_path, _cancel) = mgr.begin_download(&remote, b"app.rs").unwrap();
        create_owner_only_dir(mgr.edit_tmp_root()).unwrap();
        create_owner_only_dir(mgr.session_dir()).unwrap();
        write_owner_only_atomic(&local_path, b"fn main() {}").unwrap();

        let dir_mode = std::fs::metadata(mgr.session_dir())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(dir_mode & 0o077, 0, "session dir mode: {dir_mode:o}");
        let file_mode = std::fs::metadata(&local_path).unwrap().permissions().mode();
        assert_eq!(file_mode & 0o077, 0, "temp file mode: {file_mode:o}");

        let ok = mgr.activate(
            id,
            epoch,
            remote.clone(),
            "app.rs".into(),
            local_path.clone(),
            RemoteBaseline {
                size: Some(12),
                mtime: Some(100),
                mode: Some(0o644),
                remote_hash: sha256_bytes(b"fn main() {}"),
                observed_at: SystemTime::now(),
            },
            stamp_of(&local_path),
            sha256_bytes(b"fn main() {}"),
        );
        assert!(ok);
        assert!(!mgr.is_empty());
        assert!(local_path.exists());

        mgr.cleanup_all_sync();
        assert!(mgr.is_empty());
        assert!(!local_path.exists());
        assert!(!first_session_dir.exists());
        assert_ne!(
            mgr.session_dir(),
            first_session_dir.as_path(),
            "stop_all must rotate session_dir"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelled_download_never_launches_editor_or_leaks_temp_file() {
        let Some(bin) = find_sftp_server() else {
            return;
        };
        let mut child = tokio::process::Command::new(bin)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (r, w) = (child.stdout.take().unwrap(), child.stdin.take().unwrap());
        let client = SftpClient::from_stream(
            tokio::io::join(r, w),
            nekoterm_core::ssh::sftp::SftpOptions::default(),
        )
        .await
        .unwrap();

        let d = tempfile::tempdir().unwrap();
        // Use a dangerous extension too so if open_in_editor were ever reached it would surface,
        // and verify cancellation returns Cancelled without creating the file.
        let remote_file = d.path().join("note.txt");
        std::fs::write(&remote_file, b"hello").unwrap();
        let mut mgr = EditManager::new(d.path());
        let (_id, _epoch, local_file, cancel) = mgr
            .begin_download(
                &RemotePath::from(remote_file.to_str().unwrap()),
                b"note.txt",
            )
            .unwrap();
        cancel.store(true, Ordering::SeqCst);

        let err = match download_for_edit_with_opener(
            &client,
            &RemotePath::from(remote_file.to_str().unwrap()),
            &local_file,
            mgr.edit_tmp_root(),
            mgr.session_dir(),
            cancel,
            |_| panic!("open_in_editor must not be called when cancelled"),
        )
        .await
        {
            Ok(_) => panic!("expected Cancelled"),
            Err(e) => e,
        };
        assert!(matches!(err, EditStartError::Cancelled), "{err:?}");
        assert!(!local_file.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn upload_from_edit_blocks_overwrite_when_remote_changed_and_uploads_when_unchanged() {
        let Some(bin) = find_sftp_server() else {
            return;
        };
        let mut child = tokio::process::Command::new(bin)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (r, w) = (child.stdout.take().unwrap(), child.stdin.take().unwrap());
        let client = SftpClient::from_stream(
            tokio::io::join(r, w),
            nekoterm_core::ssh::sftp::SftpOptions::default(),
        )
        .await
        .unwrap();

        let d = tempfile::tempdir().unwrap();
        let remote_file = d.path().join("note.txt");
        std::fs::write(&remote_file, b"v1").unwrap();
        let rp = RemotePath::from(remote_file.to_str().unwrap());

        let local_edit_dir = d.path().join("edit");
        let local_file = local_edit_dir.join("note.txt");
        let opened = Arc::new(std::sync::Mutex::new(None));
        let opened_rec = opened.clone();
        let dl = download_for_edit_with_opener(
            &client,
            &rp,
            &local_file,
            &local_edit_dir,
            &local_edit_dir,
            Arc::new(AtomicBool::new(false)),
            move |p| {
                *opened_rec.lock().unwrap() = Some(p.to_path_buf());
                Ok(())
            },
        )
        .await
        .unwrap();
        assert_eq!(
            opened.lock().unwrap().as_deref(),
            Some(local_file.as_path())
        );

        let snap1 = local_edit_dir.join("snap1");
        write_owner_only_atomic(&snap1, b"v2-local").unwrap();
        let out = upload_from_edit(
            &client,
            &rp,
            &snap1,
            sha256_bytes(b"v2-local"),
            dl.baseline,
            None,
            Vec::new(),
            ControlToken::new(),
        )
        .await
        .unwrap();
        let new_baseline = match out {
            EditUploadOutcome::Uploaded { new_baseline, .. } => new_baseline,
            other => panic!("expected Uploaded, got {other:?}"),
        };
        assert_eq!(std::fs::read(&remote_file).unwrap(), b"v2-local");

        // Same-size edit within 2s on server (same mtime & same size) -> caught via SHA-256 check!
        std::fs::write(&remote_file, b"v2-SERVR").unwrap();
        let snap2 = local_edit_dir.join("snap2");
        write_owner_only_atomic(&snap2, b"v4-local").unwrap();

        let conflict = upload_from_edit(
            &client,
            &rp,
            &snap2,
            sha256_bytes(b"v4-local"),
            new_baseline,
            None,
            Vec::new(),
            ControlToken::new(),
        )
        .await
        .unwrap();
        assert!(matches!(
            conflict,
            EditUploadOutcome::Conflict(RemoteConflict::Changed { .. })
        ));
        assert_eq!(
            std::fs::read(&remote_file).unwrap(),
            b"v2-SERVR",
            "same-size conflict within mtime window must not clobber"
        );

        // When baseline has size: None and mtime: None, same-size changed bytes are still caught.
        let opaque_baseline = RemoteBaseline {
            size: None,
            mtime: None,
            mode: Some(0o644),
            remote_hash: sha256_bytes(b"v2-local"),
            observed_at: UNIX_EPOCH,
        };
        let conflict_opaque = upload_from_edit(
            &client,
            &rp,
            &snap2,
            sha256_bytes(b"v4-local"),
            opaque_baseline,
            None,
            Vec::new(),
            ControlToken::new(),
        )
        .await
        .unwrap();
        assert!(matches!(
            conflict_opaque,
            EditUploadOutcome::Conflict(RemoteConflict::Changed { .. })
        ));
        assert_eq!(std::fs::read(&remote_file).unwrap(), b"v2-SERVR");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mid_upload_remote_change_returns_conflict_without_clobbering() {
        let Some(bin) = find_sftp_server() else {
            return;
        };
        let mut child = tokio::process::Command::new(bin)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (mut srv_out, mut srv_in) = (child.stdout.take().unwrap(), child.stdin.take().unwrap());
        let (cli_stream, proxy_stream) = tokio::io::duplex(256 * 1024);

        let d = tempfile::tempdir().unwrap();
        let remote_file = d.path().join("race.txt");
        std::fs::write(&remote_file, b"v1-remote").unwrap();
        let rp = RemotePath::from(remote_file.to_str().unwrap());

        let local_edit_dir = d.path().join("edit");
        create_owner_only_dir(&local_edit_dir).unwrap();
        let snap = local_edit_dir.join("snap");
        write_owner_only_atomic(&snap, b"v2-local-edit").unwrap();

        let race_target = remote_file.clone();
        let mutated = Arc::new(AtomicBool::new(false));
        let mutated_flag = mutated.clone();

        // Mutate the remote file right when the client sends FXP_EXTENDED (posix-rename) to publish,
        // triggering Pass::Again in the transfer engine and exercising ConflictPolicy::Ask mid-upload!
        // Actually mutate right before FXP_FSTAT/FXP_CLOSE (or on FXP_WRITE) so remote_publish's
        // try_lstat observes the new remote file and triggers Pass::Again!
        let proxy_task = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut pr, mut pw) = tokio::io::split(proxy_stream);
            let fwd_to_srv = async {
                let mut len_buf = [0u8; 4];
                while pr.read_exact(&mut len_buf).await.is_ok() {
                    let len = u32::from_be_bytes(len_buf) as usize;
                    let mut body = vec![0u8; len];
                    if pr.read_exact(&mut body).await.is_err() {
                        break;
                    }
                    // SSH_FXP_WRITE = 6: mutate remote target once upload data is being written.
                    if body.first() == Some(&6) && !mutated_flag.swap(true, Ordering::SeqCst) {
                        std::fs::write(&race_target, b"v3-concurrent-server-write").unwrap();
                    }
                    if srv_in.write_all(&len_buf).await.is_err()
                        || srv_in.write_all(&body).await.is_err()
                    {
                        break;
                    }
                }
            };
            let fwd_to_cli = async {
                let mut buf = [0u8; 16 * 1024];
                while let Ok(n) = srv_out.read(&mut buf).await {
                    if n == 0 || pw.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            };
            tokio::select! {
                _ = fwd_to_srv => {}
                _ = fwd_to_cli => {}
            }
        });

        let client =
            SftpClient::from_stream(cli_stream, nekoterm_core::ssh::sftp::SftpOptions::default())
                .await
                .unwrap();
        let init_attrs = client.lstat(&rp).await.unwrap();
        // Set observed_at in the past (>2s) so initial check trusts (size, mtime), then
        // mid-upload write mutates the target before publish.
        let baseline =
            RemoteBaseline::from_attrs(&init_attrs, sha256_bytes(b"v1-remote"), UNIX_EPOCH);

        let out = upload_from_edit(
            &client,
            &rp,
            &snap,
            sha256_bytes(b"v2-local-edit"),
            baseline,
            None,
            Vec::new(),
            ControlToken::new(),
        )
        .await
        .unwrap();
        assert!(mutated.load(Ordering::SeqCst));
        assert!(
            matches!(
                out,
                EditUploadOutcome::Conflict(RemoteConflict::Changed { .. })
            ),
            "mid-upload server change must return Conflict, got {out:?}"
        );
        assert_eq!(
            std::fs::read(&remote_file).unwrap(),
            b"v3-concurrent-server-write",
            "mid-upload conflict must never clobber concurrent server write"
        );

        drop(client);
        proxy_task.abort();
    }

    // ---- unsent edits (audit 3, S1-S3) ------------------------------------------------------

    fn edit_baseline() -> RemoteBaseline {
        RemoteBaseline {
            size: Some(5),
            mtime: Some(100),
            mode: Some(0o644),
            remote_hash: sha256_bytes(b"hello"),
            observed_at: SystemTime::now(),
        }
    }

    /// A manager with one active session on a file with content "hello".
    fn manager_with_file(
        data: &Path,
        name: &[u8],
    ) -> (EditManager, u64, PathBuf, Option<LocalStamp>) {
        let mut mgr = EditManager::new(data);
        let remote = RemotePath::from(format!("/srv/{}", String::from_utf8_lossy(name)).as_str());
        let (id, epoch, local_path, _c) = mgr.begin_download(&remote, name).unwrap();
        create_owner_only_dir(mgr.edit_tmp_root()).unwrap();
        create_owner_only_dir(mgr.session_dir()).unwrap();
        write_owner_only_atomic(&local_path, b"hello").unwrap();
        let stamp = stamp_of(&local_path);
        assert!(mgr.activate(
            id,
            epoch,
            remote,
            String::from_utf8_lossy(name).into_owned(),
            local_path.clone(),
            edit_baseline(),
            stamp,
            sha256_bytes(b"hello"),
        ));
        (mgr, id, local_path, stamp)
    }

    /// The user saves new content in the editor (a different modified time and length).
    fn user_saves(path: &Path, text: &[u8]) {
        std::fs::write(path, text).unwrap();
        let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_modified(SystemTime::now() + Duration::from_secs(30))
            .unwrap();
    }

    #[test]
    fn edit_state_for_each_combination() {
        let a = Some(st(10, 5));
        let b = Some(st(20, 7));
        // matches the server
        assert_eq!(
            derive_edit_state(false, false, a, a, None),
            EditState::Synced
        );
        // file gone: nothing to lose
        assert_eq!(
            derive_edit_state(false, false, a, None, None),
            EditState::Synced
        );
        // saved, nothing tried yet
        assert_eq!(
            derive_edit_state(false, false, a, b, None),
            EditState::NotUploaded(UnsentReason::Saved)
        );
        // a failure is named
        assert_eq!(
            derive_edit_state(false, false, a, b, Some(UnsentReason::Failed)),
            EditState::NotUploaded(UnsentReason::Failed)
        );
        // an upload running
        assert_eq!(
            derive_edit_state(true, false, a, b, None),
            EditState::Uploading
        );
        // the server changed too
        assert_eq!(
            derive_edit_state(false, true, a, b, None),
            EditState::Conflict
        );
        // conflict wins over an upload flag
        assert_eq!(
            derive_edit_state(true, true, a, b, None),
            EditState::Conflict
        );
        // never uploaded and no baseline stamp: kept, not guessed synced
        assert!(derive_edit_state(false, false, None, b, None).is_unsent());
        assert!(!EditState::Synced.is_unsent());
        assert!(EditState::Uploading.is_unsent());
        assert!(EditState::Conflict.label().contains("NOT uploaded"));
    }

    #[test]
    fn connecting_does_not_stop_and_down_keeps_unsent() {
        use super::super::Link;
        assert_eq!(link_step(true, &Link::Connecting), LinkStep::Nothing);
        assert_eq!(link_step(false, &Link::Connecting), LinkStep::Nothing);
        assert_eq!(
            link_step(true, &Link::Down("x".into())),
            LinkStep::StopKeepingUnsent
        );
        assert_eq!(link_step(false, &Link::Up), LinkStep::Resume);
        assert_eq!(link_step(true, &Link::Up), LinkStep::Nothing);
    }

    #[test]
    fn a_lost_link_waits_only_while_a_reconnect_is_pending() {
        use super::super::Link;
        assert_eq!(
            Link::lost("x".into(), true),
            Link::WaitingReconnect("x".into())
        );
        assert_eq!(Link::lost("x".into(), false), Link::Down("x".into()));
        assert!(Link::lost("x".into(), true).is_lost());
        assert!(Link::lost("x".into(), false).is_lost());
        assert!(!Link::Up.is_lost() && !Link::Connecting.is_lost());
        // the reconnect ended without a connection: the waiting link is down for good
        assert_eq!(
            Link::WaitingReconnect("x".into()).without_reconnect(),
            Some(Link::Down("x".into()))
        );
        assert_eq!(Link::Down("x".into()).without_reconnect(), None);
        assert_eq!(Link::Connecting.without_reconnect(), None);
        assert_eq!(Link::Up.without_reconnect(), None);
    }

    #[test]
    fn connection_lost_then_auto_reconnect_keeps_edit_sessions() {
        use super::super::Link;
        let data = tempfile::tempdir().unwrap();
        let (mut mgr, id, local, _s) = manager_with_file(data.path(), b"notes.txt");
        user_saves(&local, b"hello, edited");
        // The connection dropped and an automatic reconnect is scheduled: nothing is stopped.
        let lost = Link::lost("lost".into(), true);
        assert_eq!(link_step(true, &lost), LinkStep::Nothing);
        // A failed attempt that schedules the next one changes nothing either.
        let again = Link::lost("refused".into(), true);
        assert_eq!(link_step(false, &again), LinkStep::Nothing);
        assert_eq!(mgr.sessions().len(), 1);
        assert!(local.exists());
        assert_eq!(mgr.unsent_files().len(), 1);
        // The connection is back: the saved file is picked up again for upload.
        assert_eq!(link_step(false, &Link::Up), LinkStep::Resume);
        mgr.rearm_unsent();
        assert_eq!(mgr.sessions()[0].id, id);
        // Another drop, and this time the reconnect gives up: stop, keeping the unsent file.
        let gave_up = lost.without_reconnect().expect("down for good");
        assert_eq!(link_step(false, &gave_up), LinkStep::StopKeepingUnsent);
        let (stop, report) = mgr.stop_all_keeping(SystemTime::now());
        if let Some(dir) = &stop.old_session_dir {
            cleanup_session_dir(dir, &stop.edit_tmp_root);
        }
        let kept = report.dir.clone().expect("a kept folder");
        assert_eq!(
            std::fs::read(kept.join("notes.txt")).unwrap(),
            b"hello, edited"
        );
    }

    #[test]
    fn second_edit_of_same_remote_file_in_another_view_is_named() {
        use super::super::registry::SharedRegistry;
        let shared = SharedRegistry::default();
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let remote = RemotePath::from("/srv/notes.txt");
        let mut first = EditManager::new(dir_a.path());
        first.use_registry(shared.clone());
        first.set_origin(EditOrigin {
            host: "web".into(),
            connection: "amy@web.example:22".into(),
            bookmark: Some("Web box".into()),
        });
        let mut second = EditManager::new(dir_b.path());
        second.use_registry(shared.clone());
        second.set_origin(EditOrigin {
            host: "web".into(),
            connection: "bob@Web.example:22".into(),
            bookmark: None,
        });
        let (id, epoch, lp, _c) = first.begin_download(&remote, b"notes.txt").unwrap();
        // The second browser edits the same file on the same server: refused, and it says where.
        let err = second.begin_download(&remote, b"notes.txt").unwrap_err();
        assert!(
            err.contains("notes.txt") && err.contains("Web box"),
            "{err}"
        );
        // Another file, or the same path on another server, is fine.
        assert!(
            second
                .begin_download(&RemotePath::from("/srv/other.txt"), b"other.txt")
                .is_ok()
        );
        // The first one finishing its download keeps the claim.
        create_owner_only_dir(first.edit_tmp_root()).unwrap();
        create_owner_only_dir(first.session_dir()).unwrap();
        write_owner_only_atomic(&lp, b"hello").unwrap();
        assert!(first.activate(
            id,
            epoch,
            remote.clone(),
            "notes.txt".into(),
            lp.clone(),
            edit_baseline(),
            stamp_of(&lp),
            sha256_bytes(b"hello"),
        ));
        assert!(second.begin_download(&remote, b"notes.txt").is_err());
        // Once the first one stops, the second can take the file.
        let stop = first.stop_all();
        if let Some(d) = &stop.old_session_dir {
            cleanup_session_dir(d, &stop.edit_tmp_root);
        }
        assert!(second.begin_download(&remote, b"notes.txt").is_ok());
        // A manager that is dropped lets go too.
        drop(second);
        shared.with(|r| assert!(r.is_empty()));
    }

    #[test]
    fn a_late_download_of_a_stopped_session_keeps_the_claim_of_a_newer_start() {
        use super::super::registry::SharedRegistry;
        let shared = SharedRegistry::default();
        let dir = tempfile::tempdir().unwrap();
        let remote = RemotePath::from("/srv/notes.txt");
        let mut m = EditManager::new(dir.path());
        m.use_registry(shared.clone());
        m.set_origin(EditOrigin {
            host: "web".into(),
            connection: "amy@web.example:22".into(),
            bookmark: None,
        });
        let mut other = EditManager::new(dir.path());
        other.use_registry(shared.clone());
        other.set_origin(m.origin.clone());
        // begin A, stop, begin A again, then the first download finishes late (epoch 1).
        let (id1, epoch1, lp1, _c) = m.begin_download(&remote, b"notes.txt").unwrap();
        let stop = m.stop_all();
        if let Some(d) = &stop.old_session_dir {
            cleanup_session_dir(d, &stop.edit_tmp_root);
        }
        let (_id2, _epoch2, _lp2, _c) = m.begin_download(&remote, b"notes.txt").unwrap();
        assert!(!m.activate(
            id1,
            epoch1,
            remote.clone(),
            "notes.txt".into(),
            lp1,
            edit_baseline(),
            None,
            sha256_bytes(b"x"),
        ));
        assert!(
            other.begin_download(&remote, b"notes.txt").is_err(),
            "the newer download still holds the file"
        );
    }

    #[test]
    fn a_cancelled_or_late_download_gives_the_file_back() {
        use super::super::registry::SharedRegistry;
        let shared = SharedRegistry::default();
        let dir = tempfile::tempdir().unwrap();
        let remote = RemotePath::from("/srv/notes.txt");
        let mut m = EditManager::new(dir.path());
        m.use_registry(shared.clone());
        let (id, _epoch, _lp, _c) = m.begin_download(&remote, b"notes.txt").unwrap();
        m.cancel_pending(&remote, id);
        shared.with(|r| assert!(r.is_empty(), "a cancelled download holds nothing"));
        // A download that finishes after a stop (the epoch moved on) holds nothing either.
        let (id, epoch, lp, _c) = m.begin_download(&remote, b"notes.txt").unwrap();
        let stop = m.stop_all();
        if let Some(d) = &stop.old_session_dir {
            cleanup_session_dir(d, &stop.edit_tmp_root);
        }
        assert!(!m.activate(
            id,
            epoch,
            remote,
            "notes.txt".into(),
            lp,
            edit_baseline(),
            None,
            sha256_bytes(b"x"),
        ));
        shared.with(|r| assert!(r.is_empty()));
    }

    #[test]
    fn stop_editing_asks_when_something_is_unsent() {
        assert_eq!(stop_plan(0), StopPlan::JustStop);
        assert_eq!(stop_plan(1), StopPlan::Ask);
        assert_eq!(stop_plan(3), StopPlan::Ask);
    }

    #[test]
    fn failed_upload_then_link_down_keeps_the_file_and_names_it() {
        let data = tempfile::tempdir().unwrap();
        let (mut mgr, id, local, uploaded) = manager_with_file(data.path(), b"notes.txt");
        assert_eq!(mgr.sessions()[0].uploaded, uploaded);
        user_saves(&local, b"hello, edited");
        // the upload failed: the stamp is "handled" so it does not retry, and a reason is set
        let now_stamp = stamp_of(&local);
        mgr.find_by_id_mut(id).unwrap().local_handled = now_stamp;
        mgr.note_unsent(id, UnsentReason::Failed);
        assert_eq!(
            mgr.sessions()[0].state_at(now_stamp),
            EditState::NotUploaded(UnsentReason::Failed)
        );
        assert_eq!(mgr.unsent_files().len(), 1);

        let (stop, report) = mgr.stop_all_keeping(SystemTime::now());
        if let Some(dir) = &stop.old_session_dir {
            cleanup_session_dir(dir, &stop.edit_tmp_root);
        }
        let kept_dir = report.dir.clone().expect("a kept folder");
        assert!(kept_dir.starts_with(data.path().join("edit-kept")));
        assert_eq!(report.kept, vec!["notes.txt".to_string()]);
        assert!(report.failed.is_empty());
        assert_eq!(
            std::fs::read(kept_dir.join("notes.txt")).unwrap(),
            b"hello, edited"
        );
        assert!(!local.exists(), "the temporary copy is gone");
        let text = stopped_text("Disconnected: stopped local editing.", &report);
        assert!(text.contains("notes.txt"), "{text}");
        assert!(text.contains(&kept_dir.display().to_string()), "{text}");
    }

    #[test]
    fn synced_file_is_not_kept_on_stop() {
        let data = tempfile::tempdir().unwrap();
        let (mut mgr, _id, local, _s) = manager_with_file(data.path(), b"a.txt");
        let (stop, report) = mgr.stop_all_keeping(SystemTime::now());
        if let Some(dir) = &stop.old_session_dir {
            cleanup_session_dir(dir, &stop.edit_tmp_root);
        }
        assert_eq!(report, KeepReport::default());
        assert!(!local.exists());
        assert!(!data.path().join("edit-kept").exists());
        assert!(stopped_text("Stopped.", &report).contains("Removed"));
    }

    #[test]
    fn upload_marks_file_synced_and_rearm_retries_unsent() {
        let data = tempfile::tempdir().unwrap();
        let (mut mgr, id, local, _s) = manager_with_file(data.path(), b"a.txt");
        user_saves(&local, b"new");
        let st1 = stamp_of(&local).unwrap();
        mgr.find_by_id_mut(id).unwrap().local_handled = Some(st1);
        mgr.note_unsent(id, UnsentReason::Failed);
        mgr.rearm_unsent();
        let s = &mgr.sessions()[0];
        assert_eq!(
            s.local_handled, s.uploaded,
            "the poll sees the file as new again"
        );
        mgr.mark_uploaded(id, st1);
        assert_eq!(mgr.sessions()[0].state_at(Some(st1)), EditState::Synced);
        assert!(mgr.unsent_files().is_empty());
    }

    fn write_session(root: &Path, name: &str, file: &str, edited: bool, lock: bool) -> PathBuf {
        let dir = root.join(name);
        std::fs::create_dir_all(dir.join("1")).unwrap();
        let path = dir.join("1").join(file);
        std::fs::write(&path, b"hello").unwrap();
        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        let marker = dir.join(format!("1{SYNCED_SUFFIX}"));
        let m = std::fs::File::create(&marker).unwrap();
        m.set_modified(mtime).unwrap();
        if edited {
            user_saves(&path, b"edited");
        }
        if lock {
            std::fs::write(dir.join(LOCK_NAME), b"").unwrap();
        }
        dir
    }

    #[test]
    fn start_sweep_removes_unowned_folders_and_keeps_live_ones() {
        let data = tempfile::tempdir().unwrap();
        let root = data.path().join("edit-tmp");
        let kept = data.path().join("edit-kept");
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::write(kept.join("old.txt"), b"keep me").unwrap();
        let synced = write_session(&root, "dead-synced", "a.txt", false, true);
        let edited = write_session(&root, "dead-edited", "b.txt", true, true);
        // a live one: this process holds the lock
        let (mut mgr, _id, live_file, _s) = manager_with_file(data.path(), b"live.txt");
        // no lock file and fresh: an older version may own it, so it stays
        let fresh = write_session(&root, "fresh-nolock", "c.txt", false, false);

        let r = sweep_stale_sessions(&root, &kept, SystemTime::now());
        assert!(!synced.exists(), "unowned synced folder removed");
        assert!(!edited.exists(), "unowned edited folder removed");
        assert!(live_file.exists(), "a folder a live process owns stays");
        assert!(fresh.exists(), "a fresh folder without a lock stays");
        assert_eq!(r.removed, 2);
        assert_eq!(r.recovered, 1);
        assert_eq!(r.live, 2);
        // the edited file was moved, not lost; edit-kept itself is never swept
        let recovered: Vec<_> = std::fs::read_dir(&kept)
            .unwrap()
            .flatten()
            .filter(|e| e.path().is_dir())
            .collect();
        assert_eq!(recovered.len(), 1);
        assert_eq!(
            std::fs::read(recovered[0].path().join("b.txt")).unwrap(),
            b"edited"
        );
        assert_eq!(std::fs::read(kept.join("old.txt")).unwrap(), b"keep me");
        drop(mgr.stop_all());
    }

    #[test]
    fn sweep_keeps_a_file_with_no_marker_and_a_live_heartbeat_folder() {
        let data = tempfile::tempdir().unwrap();
        let root = data.path().join("edit-tmp");
        let kept = data.path().join("edit-kept");
        // lock present and free, but the marker is missing: the file might be unsent
        let nomarker = write_session(&root, "dead-nomarker", "m.txt", false, true);
        std::fs::remove_file(nomarker.join(format!("1{SYNCED_SUFFIX}"))).unwrap();
        std::fs::create_dir_all(nomarker.join("snaps")).unwrap();
        std::fs::write(nomarker.join("snaps").join("1-x.snap"), b"copy").unwrap();
        // no lock, but an alive file written just now
        let alive = write_session(&root, "nolock-alive", "n.txt", false, false);
        let later = SystemTime::now() + NO_LOCK_GRACE + Duration::from_secs(60);
        std::fs::write(alive.join(ALIVE_NAME), b"").unwrap();
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(alive.join(ALIVE_NAME))
            .unwrap();
        f.set_modified(later - Duration::from_secs(5)).unwrap();
        drop(f);
        let r = sweep_stale_sessions(&root, &kept, later);
        assert!(
            alive.exists(),
            "a folder that wrote its alive file is in use"
        );
        assert!(!nomarker.exists());
        assert_eq!(r.recovered, 1, "only the numbered file, not the snapshot");
        let moved: Vec<_> = std::fs::read_dir(&kept).unwrap().flatten().collect();
        assert_eq!(moved.len(), 1);
        assert!(moved[0].path().join("m.txt").exists());
    }

    #[test]
    fn link_back_retries_files_whose_upload_was_in_flight() {
        let data = tempfile::tempdir().unwrap();
        let (mut mgr, id, local, _s) = manager_with_file(data.path(), b"a.txt");
        user_saves(&local, b"new");
        let stamp = stamp_of(&local).unwrap();
        {
            let s = mgr.find_by_id_mut(id).unwrap();
            s.in_flight = true;
            s.local_handled = Some(stamp);
        }
        mgr.rearm_unsent();
        let s = &mgr.sessions()[0];
        assert!(
            s.retry_when_idle,
            "an upload on the old connection is marked"
        );
        assert!(s.in_flight);
        mgr.mark_uploaded(id, stamp);
        assert!(!mgr.sessions()[0].retry_when_idle);
    }

    #[test]
    fn retry_mark_is_spent_when_the_upload_ends_any_way() {
        let data = tempfile::tempdir().unwrap();
        let (mut mgr, id, local, _s) = manager_with_file(data.path(), b"a.txt");
        user_saves(&local, b"new");
        mgr.find_by_id_mut(id).unwrap().in_flight = true;
        mgr.rearm_unsent();
        assert!(mgr.sessions()[0].retry_when_idle);
        // The upload ends in a conflict (no mark_uploaded, no failure arm).
        let s = mgr.find_by_id_mut(id).unwrap();
        assert!(s.end_upload(), "the first end sees the mark");
        // A later upload on the same connection fails: it must not count as retryable.
        s.in_flight = true;
        assert!(!s.end_upload(), "the mark was spent by the first end");
        assert!(!s.retry_when_idle);
    }

    #[test]
    fn heartbeat_writes_alive_file_only_without_a_lock() {
        let data = tempfile::tempdir().unwrap();
        let (mut mgr, _id, _local, _s) = manager_with_file(data.path(), b"a.txt");
        mgr.heartbeat();
        assert!(
            !mgr.session_dir().join(ALIVE_NAME).exists(),
            "a locked folder needs no heartbeat"
        );
        mgr.lock = None;
        mgr.heartbeat();
        assert!(mgr.session_dir().join(ALIVE_NAME).exists());
    }

    #[test]
    fn no_lock_folder_is_swept_once_old_enough() {
        let data = tempfile::tempdir().unwrap();
        let root = data.path().join("edit-tmp");
        let kept = data.path().join("edit-kept");
        let old = write_session(&root, "old-nolock", "c.txt", false, false);
        let later = SystemTime::now() + NO_LOCK_GRACE + Duration::from_secs(60);
        let r = sweep_stale_sessions(&root, &kept, later);
        assert!(!old.exists());
        assert_eq!(r.removed, 1);
    }

    // ---- fixes found by the remote-edit model (specs/RemoteEdit.tla) ---------------------------

    #[test]
    fn conflict_closed_by_a_link_change_is_asked_again_after_the_next_upload() {
        let data = tempfile::tempdir().unwrap();
        let (mut mgr, id, local, _s) = manager_with_file(data.path(), b"a.txt");
        user_saves(&local, b"mine");
        let stamp = stamp_of(&local).unwrap();
        let snap = mgr.next_snapshot_path(id);
        create_owner_only_dir(snap.parent().unwrap()).unwrap();
        write_owner_only_atomic(&snap, b"mine").unwrap();
        {
            let s = mgr.find_by_id_mut(id).unwrap();
            s.local_handled = Some(stamp);
            s.unsent_reason = Some(UnsentReason::Declined);
            s.conflict = Some(ActiveConflict {
                local_stamp: stamp,
                local_hash: sha256_bytes(b"mine"),
                snapshot_path: snap.clone(),
            });
        }
        // The link change closed the question: the session drops the conflict.
        assert!(mgr.find_by_id_mut(id).unwrap().drop_conflict_to_reask());
        assert!(mgr.sessions()[0].conflict.is_none());
        assert_ne!(
            mgr.sessions()[0].unsent_reason,
            Some(UnsentReason::Declined),
            "the reason was for the question that is gone"
        );
        assert!(!snap.exists(), "the conflict's snapshot is removed");
        // The connection coming back picks the file up again (the upload checks the server).
        mgr.rearm_unsent();
        let s = &mgr.sessions()[0];
        assert_eq!(s.local_handled, s.uploaded);
        assert_eq!(
            s.state_at(Some(stamp)),
            EditState::NotUploaded(UnsentReason::Saved)
        );
    }

    #[test]
    fn a_conflict_with_an_upload_running_is_left_alone() {
        let data = tempfile::tempdir().unwrap();
        let (mut mgr, id, local, _s) = manager_with_file(data.path(), b"a.txt");
        user_saves(&local, b"mine");
        let stamp = stamp_of(&local).unwrap();
        let snap = mgr.next_snapshot_path(id);
        create_owner_only_dir(snap.parent().unwrap()).unwrap();
        write_owner_only_atomic(&snap, b"mine").unwrap();
        let s = mgr.find_by_id_mut(id).unwrap();
        s.in_flight = true; // an "Overwrite" upload reads this snapshot
        s.conflict = Some(ActiveConflict {
            local_stamp: stamp,
            local_hash: sha256_bytes(b"mine"),
            snapshot_path: snap.clone(),
        });
        assert!(!s.drop_conflict_to_reask());
        assert!(s.conflict.is_some());
        assert!(snap.exists());
    }

    #[test]
    fn a_read_error_is_shown_and_not_retried_until_the_next_save() {
        let data = tempfile::tempdir().unwrap();
        let (mut mgr, id, local, _s) = manager_with_file(data.path(), b"a.txt");
        user_saves(&local, b"mine");
        let stamp = stamp_of(&local).unwrap();
        let s = mgr.find_by_id_mut(id).unwrap();
        s.in_flight = true;
        s.local_seen = Some(stamp);
        s.read_failed(stamp, UnsentReason::ReadFailed);
        assert!(!s.in_flight);
        assert_eq!(
            s.state_at(Some(stamp)),
            EditState::NotUploaded(UnsentReason::ReadFailed)
        );
        // Polls see the same stamp: nothing is read again.
        let (step, _) = poll_step(s.local_handled, s.local_seen, Some(stamp));
        assert_eq!(step, PollStep::Idle);
        // A new save is a new stamp: read again.
        let newer = (stamp.0 + Duration::from_secs(5), stamp.1 + 1);
        let (step, seen) = poll_step(s.local_handled, s.local_seen, Some(newer));
        assert_eq!(step, PollStep::Wait);
        assert_eq!(
            poll_step(s.local_handled, seen, Some(newer)).0,
            PollStep::Read
        );
        assert_eq!(UnsentReason::ReadFailed.label(), "could not read the file");
    }

    #[test]
    fn a_new_save_does_not_show_the_reason_of_the_save_before() {
        let data = tempfile::tempdir().unwrap();
        let (mut mgr, id, local, _s) = manager_with_file(data.path(), b"a.txt");
        user_saves(&local, b"one");
        let first = stamp_of(&local).unwrap();
        let s = mgr.find_by_id_mut(id).unwrap();
        s.local_handled = Some(first);
        s.unsent_reason = Some(UnsentReason::Failed);
        // Same stamp: the reason still holds.
        s.forget_stale_reason(Some(first));
        assert_eq!(
            s.state_at(Some(first)),
            EditState::NotUploaded(UnsentReason::Failed)
        );
        // A newer stamp: the reason was for the older save.
        let second = (first.0 + Duration::from_secs(5), first.1 + 1);
        s.forget_stale_reason(Some(second));
        assert_eq!(
            s.state_at(Some(second)),
            EditState::NotUploaded(UnsentReason::Saved)
        );
        // A file that is gone changes nothing.
        s.unsent_reason = Some(UnsentReason::Failed);
        s.forget_stale_reason(None);
        assert_eq!(s.unsent_reason, Some(UnsentReason::Failed));
    }

    #[test]
    fn a_server_copy_equal_to_our_snapshot_is_ours_not_a_conflict() {
        let attrs = |perm: u32, size: u64| Attrs {
            size: Some(size),
            uid: None,
            gid: None,
            permissions: Some(perm),
            atime: None,
            mtime: Some(500),
        };
        let now = SystemTime::now();
        let hash = sha256_bytes(b"mine");
        let (b, w) =
            landed_baseline(&attrs(0o100644, 4), b"mine", hash, Some(0o644), now).expect("ours");
        assert_eq!(w, None, "same mode: no warning");
        assert_eq!(b.size, Some(4));
        assert_eq!(b.mtime, Some(500));
        assert_eq!(b.remote_hash, hash);
        assert_eq!(b.mode, Some(0o644));
        // Someone else's content, a folder: not ours.
        assert!(landed_baseline(&attrs(0o100644, 5), b"their", hash, Some(0o644), now).is_none());
        assert!(landed_baseline(&attrs(0o040755, 4), b"mine", hash, Some(0o644), now).is_none());
    }

    #[test]
    fn a_recovered_upload_warns_about_the_mode_like_a_normal_one() {
        let attrs = |perm: u32| Attrs {
            size: Some(4),
            uid: None,
            gid: None,
            permissions: Some(perm),
            atime: None,
            mtime: Some(500),
        };
        let now = SystemTime::now();
        let hash = sha256_bytes(b"mine");
        // The file had the setuid bit; the server copy lost it.
        let (_, w) =
            landed_baseline(&attrs(0o100755), b"mine", hash, Some(0o4755), now).expect("ours");
        assert!(w.is_some_and(|w| w.contains("4000")), "special bits lost");
        // The file was private; the server copy is group readable.
        let (_, w) =
            landed_baseline(&attrs(0o100640), b"mine", hash, Some(0o600), now).expect("ours");
        assert!(w.is_some_and(|w| w.contains("wider")));
        // No mode known: no warning.
        let (_, w) = landed_baseline(&attrs(0o100640), b"mine", hash, None, now).expect("ours");
        assert_eq!(w, None);
        assert_eq!(mode_warning(Some(0o644), Some(0o644)), None);
    }

    #[test]
    fn read_errors_are_retried_quietly_twice_then_shown() {
        let data = tempfile::tempdir().unwrap();
        let (mut mgr, id, local, _s) = manager_with_file(data.path(), b"a.txt");
        user_saves(&local, b"mine");
        let stamp = stamp_of(&local).unwrap();
        let s = mgr.find_by_id_mut(id).unwrap();
        for _ in 0..READ_RETRIES {
            s.in_flight = true;
            assert!(
                !s.read_error(stamp, UnsentReason::ReadFailed),
                "quiet retry"
            );
            assert!(!s.in_flight);
            assert_eq!(s.local_seen, None, "the poll reads the same stamp again");
            assert_ne!(s.local_handled, Some(stamp));
            assert_ne!(s.unsent_reason, Some(UnsentReason::ReadFailed));
        }
        assert!(s.read_error(stamp, UnsentReason::ReadFailed), "lasting");
        assert_eq!(s.local_handled, Some(stamp));
        assert_eq!(s.unsent_reason, Some(UnsentReason::ReadFailed));
        // A new stamp counts from one again; a success forgets the count.
        s.local_handled = None;
        let newer = (stamp.0 + Duration::from_secs(5), stamp.1 + 1);
        assert!(!s.read_error(newer, UnsentReason::ReadFailed));
        assert_eq!(s.read_errors, Some((newer, 1)));
        assert!(!s.read_error(newer, UnsentReason::ReadFailed));
        s.read_succeeded();
        assert!(!s.read_error(newer, UnsentReason::ReadFailed));
        assert_eq!(s.read_errors, Some((newer, 1)));
    }

    #[test]
    fn a_failed_snapshot_write_has_its_own_reason() {
        let data = tempfile::tempdir().unwrap();
        let (mut mgr, id, local, _s) = manager_with_file(data.path(), b"a.txt");
        user_saves(&local, b"mine");
        let stamp = stamp_of(&local).unwrap();
        // The copy cannot be written: its path is a folder.
        let bad = data.path().to_path_buf();
        assert!(matches!(
            read_edit_snapshot(&local, stamp, &bad),
            Err(EditReadError::Snapshot(_))
        ));
        let s = mgr.find_by_id_mut(id).unwrap();
        for _ in 0..=READ_RETRIES {
            s.read_error(stamp, UnsentReason::SnapshotFailed);
        }
        assert_eq!(
            s.state_at(Some(stamp)),
            EditState::NotUploaded(UnsentReason::SnapshotFailed)
        );
        assert_eq!(
            read_error_reason(&EditReadError::Snapshot(String::new())),
            UnsentReason::SnapshotFailed
        );
        assert_eq!(
            read_error_reason(&EditReadError::Io(String::new())),
            UnsentReason::ReadFailed
        );
        assert_eq!(
            UnsentReason::SnapshotFailed.toast_text(),
            "Could not save a copy for upload."
        );
        assert_eq!(
            UnsentReason::ReadFailed.toast_text(),
            "Could not read the edited file."
        );
        assert_eq!(
            UnsentReason::SnapshotFailed.label(),
            "could not save a copy for upload"
        );
    }

    #[test]
    fn a_dropped_conflict_without_an_upload_record_is_still_read_again() {
        let data = tempfile::tempdir().unwrap();
        let (mut mgr, id, local, _s) = manager_with_file(data.path(), b"a.txt");
        user_saves(&local, b"mine");
        let stamp = stamp_of(&local).unwrap();
        let snap = mgr.next_snapshot_path(id);
        create_owner_only_dir(snap.parent().unwrap()).unwrap();
        write_owner_only_atomic(&snap, b"mine").unwrap();
        let s = mgr.find_by_id_mut(id).unwrap();
        s.uploaded = None;
        s.local_handled = Some(stamp);
        s.unsent_reason = Some(UnsentReason::Declined);
        s.conflict = Some(ActiveConflict {
            local_stamp: stamp,
            local_hash: sha256_bytes(b"mine"),
            snapshot_path: snap,
        });
        assert!(s.drop_conflict_to_reask());
        assert_ne!(s.unsent_reason, Some(UnsentReason::Declined));
        assert_eq!(s.local_handled, None);
        let (step, _) = poll_step(s.local_handled, s.local_seen, Some(stamp));
        assert_eq!(step, PollStep::Wait, "the poll picks the file up again");
    }

    #[test]
    fn kept_file_records_host_and_remote_path() {
        let data = tempfile::tempdir().unwrap();
        let (mut mgr, _id, local, _s) = manager_with_file(data.path(), b"app.conf");
        mgr.set_origin(EditOrigin {
            host: "web prod".into(),
            // The live target, not the bookmark's key.
            connection: "deploy@web.example:22".into(),
            bookmark: Some("Web (prod)".into()),
        });
        user_saves(&local, b"edited");
        let (stop, report) = mgr.stop_all_keeping(SystemTime::now());
        if let Some(dir) = &stop.old_session_dir {
            cleanup_session_dir(dir, &stop.edit_tmp_root);
        }
        let dir = report.dir.expect("kept folder");
        let side_path = dir.join(sidecar_name("app.conf"));
        let side = std::fs::read_to_string(&side_path).unwrap();
        assert!(side.contains("Host: web prod"), "{side}");
        assert!(side.contains("Bookmark: Web (prod)"), "{side}");
        assert!(!side.contains("bookmark:"), "no bookmark key: {side}");
        assert!(side.contains("Connection: deploy@web.example:22"), "{side}");
        assert!(side.contains("Remote path: /srv/app.conf"), "{side}");
        assert!(side.contains("Last upload: never"), "{side}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&side_path).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "owner-only");
        }
        // The text is one line per value with no control characters.
        let t = origin_text("a\nb", "", None, "/x\r/y", Some(SystemTime::UNIX_EPOCH));
        assert_eq!(
            t.lines().filter(|l| l.starts_with("Host: ")).count(),
            1,
            "{t}"
        );
        assert!(t.contains("Connection: unknown\n"), "{t}");
        assert!(!t.contains('\r'), "{t}");
        assert!(t.contains("Last upload: 1970-01-01 000000 UTC"), "{t}");
        // Bidi and invisible characters from a hostile remote path do not reach the file.
        let t = origin_text("h", "c", None, "/srv/\u{202e}gpj.txt\u{200b}", None);
        assert!(!t.contains('\u{202e}') && !t.contains('\u{200b}'), "{t:?}");
    }

    #[test]
    fn a_stashed_sweep_message_carries_its_markers_and_a_record_rewrite_keeps_the_old_one_whole() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join(UNANNOUNCED_NAME);
        std::fs::write(&marker, b"").unwrap();
        stash_sweep_toast(
            "Recovered.".into(),
            tmp.path().to_path_buf(),
            vec![marker.clone()],
        );
        let (text, dir, markers) = take_sweep_toast().expect("stashed");
        assert_eq!((text.as_str(), dir.as_path()), ("Recovered.", tmp.path()));
        assert!(marker.exists(), "stashing does not clear it");
        assert!(take_sweep_toast().is_none(), "once");
        clear_markers(&markers);
        assert!(!marker.exists());
        // A rewrite replaces the record whole and leaves no temporary file behind.
        let rec = tmp.path().join("1.origin");
        write_private_unsynced(&rec, b"old\n").unwrap();
        write_private_unsynced(&rec, b"new\n").unwrap();
        assert_eq!(std::fs::read(&rec).unwrap(), b"new\n");
        assert!(!tmp.path().join("1.origin.tmp").exists());
    }

    #[test]
    fn a_recovered_folder_is_covered_by_the_toast_that_counts_it() {
        let data = tempfile::tempdir().unwrap();
        let root = data.path().join("edit-tmp");
        let kept = data.path().join("edit-kept");
        write_session(&root, "dead-edited", "b.txt", true, true);
        let r = sweep_stale_sessions(&root, &kept, SystemTime::now());
        // The session folder went, so the recovery is counted and its toast covers the folder.
        assert_eq!(r.markers.len(), 1);
        assert!(r.markers[0].is_file());
    }

    #[test]
    fn connection_text_brackets_ipv6_and_torn_records_are_not_trusted() {
        assert_eq!(
            connection_text("me", "web.example", 22),
            "me@web.example:22"
        );
        assert_eq!(connection_text("me", "fe80::1", 2222), "me@[fe80::1]:2222");
        assert_eq!(connection_text("me", "[::1]", 22), "me@[::1]:22");
        assert_eq!(connection_text("", "web.example", 22), "web.example:22");
        let whole = origin_text("h", "u@h:22", None, "/r", None);
        assert!(origin_record_is_whole(&whole));
        for cut in [5, whole.len() - 8, whole.len() - 1] {
            assert!(!origin_record_is_whole(&whole[..cut]), "cut at {cut}");
        }
    }

    #[test]
    fn a_torn_origin_record_becomes_origin_unknown_in_the_sweep_and_a_new_origin_rewrites_records()
    {
        let data = tempfile::tempdir().unwrap();
        let root = data.path().join("edit-tmp");
        let kept = data.path().join("edit-kept");
        let dead = write_session(&root, "dead", "b.txt", true, true);
        let whole = origin_text("h", "u@h:22", None, "/srv/b.txt", None);
        std::fs::write(
            dead.join(format!("1{ORIGIN_SUFFIX}")),
            &whole[..whole.len() - 12],
        )
        .unwrap();
        let r = sweep_stale_sessions(&root, &kept, SystemTime::now());
        assert_eq!(r.recovered, 1);
        let note = std::fs::read_dir(&kept)
            .unwrap()
            .flatten()
            .flat_map(|d| std::fs::read_dir(d.path()).unwrap().flatten())
            .find(|f| {
                f.file_name()
                    .to_string_lossy()
                    .ends_with(".nekoterm-origin")
            })
            .map(|f| std::fs::read_to_string(f.path()).unwrap())
            .expect("a note");
        assert!(note.contains("Origin: unknown"), "{note}");
        // A running session's record follows a later change of the origin (bookmark name arrives).
        let live = tempfile::tempdir().unwrap();
        let (mut mgr, id, _local, _s) = manager_with_file(live.path(), b"a.txt");
        mgr.set_origin(EditOrigin {
            host: "h".into(),
            connection: "u@h:22".into(),
            bookmark: None,
        });
        mgr.mark_uploaded(id, stamp_of(&_local).unwrap());
        let rec = mgr.session_dir().join(format!("{id}{ORIGIN_SUFFIX}"));
        assert!(!std::fs::read_to_string(&rec).unwrap().contains("Bookmark:"));
        mgr.set_origin(EditOrigin {
            host: "h".into(),
            connection: "u@h:22".into(),
            bookmark: Some("Prod web".into()),
        });
        let text = std::fs::read_to_string(&rec).unwrap();
        assert!(
            text.contains("Bookmark: Prod web") && origin_record_is_whole(&text),
            "{text}"
        );
    }

    #[test]
    fn kept_files_named_like_a_sidecar_both_survive() {
        let tmp = tempfile::tempdir().unwrap();
        let mk = |sub: &str, name: &str, text: &str| {
            let d = tmp.path().join(sub);
            std::fs::create_dir_all(&d).unwrap();
            let p = d.join(name);
            std::fs::write(&p, text).unwrap();
            KeepItem {
                display: name.into(),
                path: p,
                origin: origin_text("h", "u@h:22", None, "/r", None),
                interrupted: false,
            }
        };
        let victim = sidecar_name("x");
        // Either order: x first (its sidecar takes the name), or the sidecar-named file first.
        for (n, order) in [[0usize, 1], [1, 0]].into_iter().enumerate() {
            let items = [
                mk(&format!("a{n}"), "x", "mine"),
                mk(&format!("b{n}"), &victim, "other"),
            ];
            let parent = tmp.path().join(format!("kept{n}"));
            let ordered: Vec<KeepItem> = order.iter().map(|i| items[*i].clone()).collect();
            let r = keep_files(&ordered, &parent, "", SystemTime::now(), true);
            assert!(r.failed.is_empty());
            let dir = r.dir.unwrap();
            let all: Vec<(String, String)> = std::fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .filter(|e| e.path().is_file())
                .map(|e| {
                    (
                        e.file_name().to_string_lossy().into_owned(),
                        std::fs::read_to_string(e.path()).unwrap(),
                    )
                })
                .collect();
            assert!(all.iter().any(|(_, t)| t == "mine"), "x survived: {all:?}");
            assert!(
                all.iter().any(|(_, t)| t == "other"),
                "the other survived: {all:?}"
            );
            assert_eq!(
                all.iter()
                    .filter(|(_, t)| t.contains("Remote path"))
                    .count(),
                2,
                "both have a sidecar: {all:?}"
            );
        }
    }

    #[test]
    fn unannounced_kept_folder_is_reported_once_by_the_next_sweep() {
        let tmp = tempfile::tempdir().unwrap();
        let kept = tmp.path().join("edit-kept");
        let item = |sub: &str| {
            let p = tmp.path().join(sub);
            std::fs::write(&p, "t").unwrap();
            KeepItem {
                display: sub.into(),
                path: p,
                origin: ORIGIN_UNKNOWN.into(),
                interrupted: false,
            }
        };
        let t0 = SystemTime::now();
        // A toast covered the first folder; nothing covered the second (the window closed).
        let a = keep_files(&[item("a")], &kept, "", t0, true).dir.unwrap();
        mark_announced(&a);
        let later = t0 + Duration::from_secs(5);
        let b = keep_files(&[item("b")], &kept, "", later, true)
            .dir
            .unwrap();
        assert!(!a.join(UNANNOUNCED_NAME).exists());
        assert!(b.join(UNANNOUNCED_NAME).exists());
        let r = sweep_stale_sessions(&tmp.path().join("edit-tmp"), &kept, SystemTime::now());
        assert_eq!(r.unannounced, 1);
        let text = sweep_toast_text(&r).expect("a message");
        assert!(
            text.contains("1 kept folder of unsent edits was not announced"),
            "{text}"
        );
        // Nobody saw the toast (no window took it): the marker stays and the next sweep says it again.
        assert!(b.join(UNANNOUNCED_NAME).exists(), "kept until shown");
        let unseen = sweep_stale_sessions(&tmp.path().join("edit-tmp"), &kept, SystemTime::now());
        assert_eq!(unseen.unannounced, 1);
        clear_markers(&unseen.markers);
        assert!(!b.join(UNANNOUNCED_NAME).exists(), "cleared once reported");
        let again = sweep_stale_sessions(&tmp.path().join("edit-tmp"), &kept, SystemTime::now());
        assert_eq!(again.unannounced, 0);
        assert_eq!(sweep_toast_text(&again), None);
        // A folder the sweep could not clean is said too.
        let failed = SweepReport {
            failed: 2,
            ..SweepReport::default()
        };
        assert!(
            sweep_toast_text(&failed)
                .unwrap()
                .contains("2 left-over temporary folders")
        );
    }

    #[test]
    fn upload_outcome_unknown_counts_only_for_the_version_sent() {
        let a = (SystemTime::UNIX_EPOCH + Duration::from_secs(10), 3u64);
        let b = (SystemTime::UNIX_EPOCH + Duration::from_secs(20), 4u64);
        // Upload failed (link dropped) for the version still on disk: interrupted.
        assert!(upload_cut_off(true, Some(a), Some(a)));
        // Saved again after it: the newer version was never sent.
        assert!(!upload_cut_off(true, Some(a), Some(b)));
        // A plain refusal, or nothing running: not interrupted.
        assert!(!upload_cut_off(false, Some(a), Some(a)));
        assert!(!upload_cut_off(true, None, Some(a)));
        assert!(upload_error_unsure(&SftpError::ConnectionLost("x".into())));
        assert!(upload_error_unsure(&SftpError::SessionClosed));
        assert!(upload_error_unsure(&SftpError::Timeout { op: "rename" }));
        assert!(!upload_error_unsure(&SftpError::Protocol("x".into())));
    }

    #[test]
    fn a_failed_upload_then_down_is_interrupted_unless_saved_again() {
        let data = tempfile::tempdir().unwrap();
        let (mut mgr, id, local, _s) = manager_with_file(data.path(), b"a.txt");
        user_saves(&local, b"v2");
        let sent = stamp_of(&local).unwrap();
        // The upload of v2 failed with a lost connection (the Down came second).
        {
            let s = mgr.find_by_id_mut(id).unwrap();
            s.upload_stamp = Some(sent);
            s.upload_unknown = true;
            s.local_handled = Some(sent);
            s.unsent_reason = Some(UnsentReason::Failed);
        }
        assert!(mgr.unsent_keep_items()[0].interrupted, "v2 may have landed");
        // Saved again after the failure: that version never left this computer.
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(&local)
            .unwrap();
        f.set_len(1).unwrap();
        f.set_modified(SystemTime::now() + Duration::from_secs(90))
            .unwrap();
        drop(f);
        assert!(!mgr.unsent_keep_items()[0].interrupted);
    }

    #[test]
    fn mixed_report_names_interrupted_and_unsent_files_apart() {
        let tmp = tempfile::tempdir().unwrap();
        let mk = |name: &str, interrupted: bool| {
            let p = tmp.path().join(name);
            std::fs::write(&p, "t").unwrap();
            KeepItem {
                display: name.into(),
                path: p,
                origin: ORIGIN_UNKNOWN.into(),
                interrupted,
            }
        };
        let r = keep_files(
            &[mk("sent.txt", true), mk("held.txt", false)],
            &tmp.path().join("kept"),
            "",
            SystemTime::now(),
            true,
        );
        let text = stopped_text("Disconnected.", &r);
        assert!(text.contains("Not uploaded, kept in"), "{text}");
        assert!(text.contains("held.txt"), "{text}");
        assert!(
            text.contains("Upload interrupted (may have reached the server), kept in"),
            "{text}"
        );
        let (unsent, cut) = text.split_once("Upload interrupted").unwrap();
        assert!(
            unsent.contains("held.txt") && !unsent.contains("sent.txt"),
            "{text}"
        );
        assert!(cut.contains("sent.txt"), "{text}");
    }

    #[test]
    fn start_sweep_with_recovered_files_reports_a_count() {
        let data = tempfile::tempdir().unwrap();
        let root = data.path().join("edit-tmp");
        let kept = data.path().join("edit-kept");
        let edited = write_session(&root, "dead-edited", "b.txt", true, true);
        std::fs::write(
            edited.join(format!("1{ORIGIN_SUFFIX}")),
            origin_text("web prod", "u@h:22", None, "/srv/b.txt", None),
        )
        .unwrap();
        let other = write_session(&root, "dead-other", "c.txt", true, true);
        let r = sweep_stale_sessions(&root, &kept, SystemTime::now());
        assert_eq!(r.recovered, 2);
        assert_eq!(r.markers.len(), 2, "recovered folders wait for their toast");
        assert!(r.markers.iter().all(|m| m.is_file()));
        let text = sweep_toast_text(&r).expect("a message");
        assert!(text.contains("Recovered 2 unsent edit files"), "{text}");
        assert!(!other.exists());
        // The recorded origin travelled to the kept folder; the other says it is unknown.
        let mut sides = Vec::new();
        for d in std::fs::read_dir(&kept).unwrap().flatten() {
            for f in std::fs::read_dir(d.path()).unwrap().flatten() {
                if f.file_name()
                    .to_string_lossy()
                    .ends_with(".nekoterm-origin")
                {
                    sides.push(std::fs::read_to_string(f.path()).unwrap());
                }
            }
        }
        assert_eq!(sides.len(), 2);
        assert!(sides.iter().any(|s| s.contains("Remote path: /srv/b.txt")));
        assert!(sides.iter().any(|s| s.contains("Origin: unknown")));
        assert_eq!(sweep_toast_text(&SweepReport::default()), None);
    }

    #[tokio::test]
    async fn down_during_upload_labels_the_file_as_interrupted() {
        let data = tempfile::tempdir().unwrap();
        let (mut mgr, id, local, _s) = manager_with_file(data.path(), b"a.txt");
        user_saves(&local, b"new");
        let epoch = mgr.epoch();
        mgr.find_by_id_mut(id).unwrap().in_flight = true;
        let handle = tokio::spawn(std::future::pending::<()>());
        let stamp = stamp_of(&local).unwrap();
        mgr.register_upload(id, epoch, stamp, ControlToken::new(), handle);
        let (stop, report) = mgr.stop_all_keeping(SystemTime::now());
        if let Some(dir) = &stop.old_session_dir {
            cleanup_session_dir(dir, &stop.edit_tmp_root);
        }
        assert_eq!(report.kept, vec!["a.txt".to_string()]);
        assert_eq!(report.interrupted, vec!["a.txt".to_string()]);
        let text = stopped_text("Disconnected.", &report);
        assert!(
            text.contains("Upload interrupted (may have reached the server)"),
            "{text}"
        );
        assert!(!text.contains("Not uploaded"), "{text}");
        // A file not being uploaded keeps the plain wording.
        let plain = KeepReport {
            dir: report.dir.clone(),
            kept: vec!["b.txt".into()],
            ..KeepReport::default()
        };
        assert!(stopped_text("x", &plain).contains("Not uploaded, kept in"));
    }

    #[test]
    fn edits_bar_lists_unsent_files_first() {
        let e = |n: &str, s: EditState| (n.to_string(), s);
        let ordered = bar_order(vec![
            e("a", EditState::Synced),
            e("b", EditState::Synced),
            e("c", EditState::Synced),
            e("d", EditState::NotUploaded(UnsentReason::Failed)),
            e("e", EditState::Conflict),
            e("f", EditState::Uploading),
        ]);
        let names: Vec<&str> = ordered.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["e", "d", "f", "a", "b", "c"]);
        let tip = bar_tooltip(&ordered);
        assert_eq!(tip.lines().count(), 6, "every file is listed");
        assert!(tip.contains("d: NOT uploaded: upload failed"), "{tip}");
    }

    #[test]
    fn prod_lock_turned_on_mid_edit_holds_the_next_upload() {
        let data = tempfile::tempdir().unwrap();
        let (mut mgr, id, local, _s) = manager_with_file(data.path(), b"app.conf");
        // The edit was started with the lock off: not confirmed for Production.
        assert!(!mgr.sessions()[0].prod_confirmed);
        assert!(!prod_hold_needed(false, false), "lock off: nothing is held");
        user_saves(&local, b"edited");
        let stamp = stamp_of(&local).unwrap();
        let s = mgr.find_by_id_mut(id).unwrap();
        assert!(
            prod_hold_needed(true, s.prod_confirmed),
            "lock on, not confirmed"
        );
        assert!(s.hold_for_prod(stamp), "the first hold asks");
        assert!(!s.hold_for_prod(stamp), "and asks once");
        assert_eq!(
            s.state_at(Some(stamp)),
            EditState::NotUploaded(UnsentReason::ProdLocked)
        );
        assert_eq!(
            UnsentReason::ProdLocked.label(),
            "Production lock turned on: confirm to keep uploading"
        );
        assert_eq!(
            poll_step(s.local_handled, s.local_seen, Some(stamp)).0,
            PollStep::Idle,
            "the held save is not read again"
        );
        // No (or the dialog closed): it stays held, and a later save does not ask again (the
        // bar's action does).
        assert!(!s.prod_confirmed);
        assert_eq!(
            s.state_at(Some(stamp)),
            EditState::NotUploaded(UnsentReason::ProdLocked)
        );
        let newer = (stamp.0 + Duration::from_secs(5), stamp.1 + 1);
        assert!(!s.hold_for_prod(newer), "asked once per lock-on period");
        // The lock goes off and on again: asked again.
        s.release_prod_hold();
        assert!(!s.prod_confirmed);
        assert!(s.hold_for_prod(newer));
        // A Yes that comes while the reason is cleared (the user saved again with the question
        // open): the session is confirmed, nothing is picked up yet, and the next read uploads.
        s.unsent_reason = None;
        s.prod_asked = true;
        assert!(!s.confirm_prod(), "nothing held to pick up");
        assert!(s.prod_confirmed && !s.prod_asked);
        assert!(
            !prod_hold_needed(true, s.prod_confirmed),
            "the next read is not held"
        );
        s.prod_confirmed = false;
        // The same when an upload is running or the reason is another one.
        s.unsent_reason = Some(UnsentReason::Failed);
        assert!(!s.confirm_prod());
        assert!(s.prod_confirmed);
        s.prod_confirmed = false;
        s.unsent_reason = Some(UnsentReason::ProdLocked);
        // Yes: confirmed, and the file is picked up for upload again.
        assert!(s.confirm_prod());
        assert!(s.prod_confirmed);
        // Confirmed in this period; the lock goes off and on again: the next save is held again.
        let mut again = s.clone();
        again.release_prod_hold();
        assert!(prod_hold_needed(true, again.prod_confirmed));
        assert!(again.hold_for_prod(newer), "and asked once more");
        assert!(!prod_hold_needed(true, s.prod_confirmed));
        let (step, _) = poll_step(s.local_handled, Some(stamp), Some(stamp));
        assert_eq!(step, PollStep::Read, "the poll reads and uploads it");
    }

    #[test]
    fn rearm_unsent_respects_unsent_reason() {
        for reason in [None, Some(UnsentReason::Saved), Some(UnsentReason::Failed)] {
            let data = tempfile::tempdir().unwrap();
            let (mut mgr, id, local, uploaded) = manager_with_file(data.path(), b"a.txt");
            user_saves(&local, b"edited");
            let stamp = stamp_of(&local).unwrap();
            {
                let s = mgr.find_by_id_mut(id).unwrap();
                s.local_handled = Some(stamp);
                s.local_seen = Some(stamp);
                s.unsent_reason = reason;
            }
            mgr.rearm_unsent();
            let s = &mgr.sessions()[0];
            assert_eq!(
                s.local_handled, uploaded,
                "reason {reason:?} should be rearmed"
            );
            assert_eq!(s.local_seen, None);
            assert_eq!(s.unsent_reason, Some(UnsentReason::Saved));
        }

        for reason in [
            UnsentReason::Declined,
            UnsentReason::ServerChanged,
            UnsentReason::ProdLocked,
            UnsentReason::TooLarge,
            UnsentReason::ReadFailed,
            UnsentReason::SnapshotFailed,
        ] {
            let data = tempfile::tempdir().unwrap();
            let (mut mgr, id, local, _uploaded) = manager_with_file(data.path(), b"a.txt");
            user_saves(&local, b"edited");
            let stamp = stamp_of(&local).unwrap();
            {
                let s = mgr.find_by_id_mut(id).unwrap();
                s.local_handled = Some(stamp);
                s.local_seen = None;
                s.unsent_reason = Some(reason);
            }
            mgr.rearm_unsent();
            let s = &mgr.sessions()[0];
            assert_eq!(
                s.local_handled,
                Some(stamp),
                "reason {reason:?} must not be rearmed"
            );
            assert_eq!(
                s.unsent_reason,
                Some(reason),
                "reason {reason:?} must stay untouched"
            );
        }
    }

    #[test]
    fn edit_conflict_overwrite_under_prod_lock_needs_arming() {
        assert!(!EditConflictDialog::overwrite_allowed(true, false));
        assert!(EditConflictDialog::overwrite_allowed(true, true));
        assert!(EditConflictDialog::overwrite_allowed(false, false));
    }
    mod model;
}
