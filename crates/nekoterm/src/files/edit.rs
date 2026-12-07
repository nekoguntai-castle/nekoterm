//! Remote file "Edit in local editor": downloads a regular file into an owner-only temporary
//! folder, opens it strictly in a text editor, watches for changes with a 2-poll stability check
//! (only while edits are active), and safely uploads via atomic rename after verifying the remote
//! file did not change on the server while being edited (both before and mid-upload).

use crate::confirm::in_grace;
use crate::ui::modal::{ModalKey, dialog_key, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::widgets::{ButtonKind, button};
use futures::future::BoxFuture;
use gpui::{
    Context, EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement, KeyDownEvent,
    ParentElement, Render, Styled, Window, div, px,
};
use nekoterm_core::ssh::sftp::{
    Attrs, Conflict, ConflictAction, ConflictDecision, ConflictPolicy, ConflictResolver,
    ControlToken, FileOutcome, FileType, LocalNameRules, Place, RemotePath, SftpClient, SftpError,
    TransferOptions, TransferResult, run_transfer, sanitize_component,
};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// Maximum file size allowed for "Edit in local editor" (10 MiB).
pub const MAX_EDIT_BYTES: u64 = 10 * 1024 * 1024;

/// How often active local temp files are polled for saved changes.
pub const EDIT_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// How long after download/upload a matching remote `mtime` still triggers a content-hash check
/// (to catch same-size edits within the same 1-second SFTP v3 `mtime` tick).
const MTIME_HASH_WINDOW: Duration = Duration::from_secs(2);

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
    write_owner_only_atomic(snap_path, &buf).map_err(|e| EditReadError::Io(e.to_string()))?;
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
    session_dir: PathBuf,
    next_id: u64,
    epoch: u64,
    pending: HashMap<RemotePath, PendingDownload>,
    sessions: Vec<EditSession>,
    active_uploads: HashMap<u64, ActiveUpload>,
    dir_created: bool,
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
            session_dir,
            next_id: 0,
            epoch: 1,
            pending: HashMap::new(),
            sessions: Vec::new(),
            active_uploads: HashMap::new(),
            dir_created: false,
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
        EditManager {
            edit_tmp_root,
            ephemeral: true,
            session_dir,
            next_id: 0,
            epoch: 1,
            pending: HashMap::new(),
            sessions: Vec::new(),
            active_uploads: HashMap::new(),
            dir_created: false,
        }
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

    pub fn find_by_path(&self, path: &RemotePath) -> Option<&EditSession> {
        self.sessions.iter().find(|s| &s.remote_path == path)
    }

    pub fn is_pending(&self, path: &RemotePath) -> bool {
        self.pending.contains_key(path)
    }

    pub fn find_by_id_mut(&mut self, id: u64) -> Option<&mut EditSession> {
        self.sessions.iter_mut().find(|s| s.id == id)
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
    ) -> Result<(u64, u64, PathBuf, Arc<AtomicBool>), &'static str> {
        let sanitized = sanitize_edit_filename(raw_name)?;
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
        });
        true
    }

    pub fn register_upload(
        &mut self,
        id: u64,
        epoch: u64,
        ctl: ControlToken,
        handle: tokio::task::JoinHandle<()>,
    ) {
        if epoch == self.epoch && self.sessions.iter().any(|s| s.id == id) {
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
        self.dir_created = false;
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

/// Remove a temp subdirectory/session directory and prune an empty `edit-tmp` parent.
pub fn cleanup_session_dir(dir: &Path, root: &Path) {
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir(root);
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
    let baseline = RemoteBaseline::from_attrs(&final_attrs, local_hash, SystemTime::now());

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
            let within_mtime_window = attrs.mtime.is_some()
                && attrs.mtime == expected.mtime
                && expected
                    .observed_at
                    .elapsed()
                    .is_ok_and(|d| d <= MTIME_HASH_WINDOW);
            if expected.mtime.is_none() || expected.size.is_none() || within_mtime_window {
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
    let mut warning = None;
    if let Some(exp_mode) = expected.mode {
        let exp_special = exp_mode & 0o7000;
        if exp_special != 0
            && new_baseline
                .mode
                .is_none_or(|m| (m & 0o7000) != exp_special)
        {
            warning = Some(format!(
                "Uploaded, but special permission bits ({exp_special:04o}) could not be preserved on the server."
            ));
        } else if (exp_mode & 0o007) == 0
            && new_baseline
                .mode
                .is_some_and(|m| (m & !exp_mode & 0o077) != 0)
        {
            warning = Some(
                "Uploaded, but the server kept wider group/other permissions than the original file."
                    .to_string(),
            );
        }
    }

    Ok(EditUploadOutcome::Uploaded {
        new_baseline,
        warning,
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
    pub fn new(message: String, cx: &mut Context<Self>) -> EditConflictDialog {
        EditConflictDialog {
            message: crate::ui::display::display_text(&message, 500),
            focus: cx.focus_handle(),
            cancel_focus: cx.focus_handle().tab_stop(true),
            confirm_focus: cx.focus_handle().tab_stop(true),
            opened: Instant::now(),
            did_focus: false,
            submitted: false,
        }
    }

    fn choose(&mut self, choice: EditConflictChoice, cx: &mut Context<Self>) {
        if self.submitted {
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
        let body = div().text_color(hsla(p.text)).child(self.message.clone());
        let footer = div()
            .flex()
            .gap(px(8.0))
            .child(
                button(
                    "edit-conflict-cancel",
                    "Cancel",
                    ButtonKind::Secondary,
                    true,
                    &p,
                    cx.listener(|this, _e, _w, cx| this.choose(EditConflictChoice::Cancel, cx)),
                )
                .track_focus(&self.cancel_focus),
            )
            .child(
                button(
                    "edit-conflict-overwrite",
                    "Overwrite remote",
                    ButtonKind::Danger,
                    true,
                    &p,
                    cx.listener(|this, _e, _w, cx| this.choose(EditConflictChoice::Overwrite, cx)),
                )
                .track_focus(&self.confirm_focus),
            )
            .into_any_element();
        div()
            .id("edit-conflict-dialog")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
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
}
