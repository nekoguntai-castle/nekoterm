//! Directory comparison and sync planning (local folder vs. remote SFTP folder).
//!
//! Pure diffing (`diff_maps`), sync planning (`plan_sync`), and transfer spec construction
//! (`build_transfer_specs`, `build_mkdir_targets`) have no I/O or UI dependencies.
//!
//! Safety invariants:
//! * Symbolic links are NEVER followed or descended into on either side; they are recorded as
//!   [`DiffStatus::SkippedSymlink`] and always plan [`SyncOp::Skip`].
//! * [`DiffStatus::TypeConflict`] and [`DiffStatus::Same`] always plan [`SyncOp::Skip`].
//! * Destructive operations ([`SyncOp::DeleteRemote`], [`SyncOp::DeleteLocal`]) are ONLY emitted
//!   in Mirror modes when `allow_deletes == true`, and are ordered deepest-first (children before
//!   parent directories) so non-recursive directory removal can never wipe unchecked descendants.
//! * All relative paths use forward slashes and are validated against traversal (`..`), absolute
//!   paths, drive prefixes, backslashes, and NUL bytes.

use super::client::SftpClient;
use super::error::SftpError;
use super::localfs;
use super::path::{RemotePath, check_remote_name, join_local};
use super::queue::{EndpointId, Location, TransferSpec};
use super::transfer::{ConflictPolicy, SymlinkPolicy, TransferOptions};
use super::wire::FileType;
use crate::ssh::Untrusted;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::watch;

/// Cooperative cancellation token for directory comparison scans.
#[derive(Clone, Debug)]
pub struct CancellationToken {
    flag: Arc<AtomicBool>,
    tx: Arc<watch::Sender<bool>>,
}

impl Default for CancellationToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancellationToken {
    pub fn new() -> Self {
        let (tx, _) = watch::channel(false);
        Self {
            flag: Arc::new(AtomicBool::new(false)),
            tx: Arc::new(tx),
        }
    }

    /// Signal cancellation. Idempotent.
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Release);
        self.tx.send_replace(true);
    }

    /// True once [`cancel`](Self::cancel) has been called.
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    /// Resolves once [`cancel`](Self::cancel) has been called.
    pub async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        let mut rx = self.tx.subscribe();
        loop {
            if *rx.borrow_and_update() || self.is_cancelled() {
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    }
}

/// Limits and rules for comparing a local directory with a remote directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompareOptions {
    /// Allowed modification-time skew in seconds before one side is considered newer
    /// (default `2`, accommodating FAT/SFTP 1-second timestamp jitter).
    pub mtime_tolerance_secs: u64,
    /// Whether dot-prefixed entries (`.git`, `.env`, ...) are included in the walk.
    pub include_hidden: bool,
    /// Maximum directory recursion depth (0 = direct children of root only; default `16`).
    pub max_depth: usize,
    /// Maximum number of entries scanned per side before stopping cleanly with `truncated = true`.
    pub max_entries: usize,
}

impl Default for CompareOptions {
    fn default() -> Self {
        Self {
            mtime_tolerance_secs: 2,
            include_hidden: false,
            max_depth: 16,
            max_entries: 20_000,
        }
    }
}

/// Metadata collected for a regular file or directory during a scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryMeta {
    pub is_dir: bool,
    pub size: u64,
    pub mtime_secs: Option<i64>,
}

/// A scanned directory entry on either side (regular file/dir or symlink).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScannedEntry {
    Meta(EntryMeta),
    Symlink,
}

impl ScannedEntry {
    fn meta(self) -> Option<EntryMeta> {
        match self {
            ScannedEntry::Meta(m) => Some(m),
            ScannedEntry::Symlink => None,
        }
    }

    fn is_symlink(self) -> bool {
        matches!(self, ScannedEntry::Symlink)
    }
}

/// Comparison classification for a single relative path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffStatus {
    OnlyLocal,
    OnlyRemote,
    LocalNewer,
    RemoteNewer,
    /// Modification time is within tolerance or missing, while file sizes differ.
    SizeDiffers,
    /// One side is a file and the other is a directory.
    TypeConflict,
    Same,
    SkippedSymlink,
}

/// One row of a directory diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffEntry {
    /// Forward-slash relative path (`a/b/file.txt`), validated against traversal and NUL.
    pub rel_path: String,
    pub local: Option<EntryMeta>,
    pub remote: Option<EntryMeta>,
    pub status: DiffStatus,
}

/// Full result of [`compare_dirs`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompareResult {
    pub entries: Vec<DiffEntry>,
    pub truncated: bool,
    pub local_root: PathBuf,
    pub remote_root: RemotePath,
    pub scanned_local: usize,
    pub scanned_remote: usize,
}

/// Synchronization direction / strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncDirection {
    /// Upload `OnlyLocal`, `LocalNewer`, and `SizeDiffers` to remote.
    UploadChanges,
    /// Download `OnlyRemote`, `RemoteNewer`, and `SizeDiffers` to local.
    DownloadChanges,
    /// Upload `OnlyLocal`/`LocalNewer`, download `OnlyRemote`/`RemoteNewer`;
    /// `SizeDiffers` and `TypeConflict` default to `Skip` so the user decides.
    TwoWayNewest,
    /// `UploadChanges` plus `DeleteRemote` for `OnlyRemote` ONLY when `allow_deletes == true`.
    MirrorToRemote,
    /// `DownloadChanges` plus `DeleteLocal` for `OnlyLocal` ONLY when `allow_deletes == true`.
    MirrorToLocal,
}

impl SyncDirection {
    pub const ALL: [SyncDirection; 5] = [
        SyncDirection::UploadChanges,
        SyncDirection::DownloadChanges,
        SyncDirection::TwoWayNewest,
        SyncDirection::MirrorToRemote,
        SyncDirection::MirrorToLocal,
    ];

    pub const fn is_mirror(self) -> bool {
        matches!(
            self,
            SyncDirection::MirrorToRemote | SyncDirection::MirrorToLocal
        )
    }
}

/// Concrete operation planned for a single entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncOp {
    Upload,
    Download,
    DeleteRemote,
    DeleteLocal,
    Skip,
}

/// One planned synchronization step produced by [`plan_sync`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedAction {
    pub rel_path: String,
    pub op: SyncOp,
    pub is_dir: bool,
    pub bytes: u64,
    pub status: DiffStatus,
}

/// Validate a forward-slash relative path so it can never escape its root directory.
pub fn validate_rel_path(rel_path: &str) -> Result<(), SftpError> {
    let bad = |reason| {
        Err(SftpError::InvalidName {
            name: Untrusted::line(rel_path, 200),
            reason,
        })
    };
    if rel_path.is_empty() {
        return bad("empty relative path");
    }
    if rel_path.starts_with('/') || rel_path.ends_with('/') {
        return bad("relative path starts or ends with a slash");
    }
    if rel_path.contains('\0') {
        return bad("relative path contains NUL");
    }
    if rel_path.contains('\\') {
        return bad("relative path contains a backslash");
    }
    if Path::new(rel_path).is_absolute() {
        return bad("absolute path is not allowed");
    }
    let bytes = rel_path.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return bad("drive-prefixed path is not allowed");
    }
    for seg in rel_path.split('/') {
        check_remote_name(seg.as_bytes())?;
    }
    Ok(())
}

fn join_local_rel(root: &Path, rel_path: &str) -> Result<PathBuf, SftpError> {
    validate_rel_path(rel_path)?;
    let mut path = root.to_path_buf();
    for seg in rel_path.split('/') {
        path = join_local(&path, seg)?;
    }
    Ok(path)
}

fn join_remote_rel(root: &RemotePath, rel_path: &str) -> Result<RemotePath, SftpError> {
    validate_rel_path(rel_path)?;
    let mut path = root.clone();
    for seg in rel_path.split('/') {
        path = path.join(seg.as_bytes());
    }
    Ok(path)
}

fn rel_depth(rel_path: &str) -> usize {
    rel_path.bytes().filter(|&b| b == b'/').count()
}

/// Pure comparison of two scanned directory maps.
///
/// Entries with invalid relative paths (traversal, absolute, NUL, backslash) are discarded.
/// Results are sorted deterministically by `rel_path`.
pub fn diff_maps(
    local: BTreeMap<String, ScannedEntry>,
    remote: BTreeMap<String, ScannedEntry>,
    opts: &CompareOptions,
) -> Vec<DiffEntry> {
    let mut keys: BTreeSet<&str> = BTreeSet::new();
    for k in local.keys() {
        if validate_rel_path(k).is_ok() {
            keys.insert(k.as_str());
        }
    }
    for k in remote.keys() {
        if validate_rel_path(k).is_ok() {
            keys.insert(k.as_str());
        }
    }

    let mut out = Vec::with_capacity(keys.len());
    for key in keys {
        let l = local.get(key).copied();
        let r = remote.get(key).copied();
        let status = classify(l, r, opts.mtime_tolerance_secs);
        out.push(DiffEntry {
            rel_path: key.to_string(),
            local: l.and_then(ScannedEntry::meta),
            remote: r.and_then(ScannedEntry::meta),
            status,
        });
    }
    out
}

fn classify(
    local: Option<ScannedEntry>,
    remote: Option<ScannedEntry>,
    mtime_tolerance_secs: u64,
) -> DiffStatus {
    if local.is_some_and(ScannedEntry::is_symlink) || remote.is_some_and(ScannedEntry::is_symlink) {
        return DiffStatus::SkippedSymlink;
    }
    match (
        local.and_then(ScannedEntry::meta),
        remote.and_then(ScannedEntry::meta),
    ) {
        (Some(_), None) => DiffStatus::OnlyLocal,
        (None, Some(_)) => DiffStatus::OnlyRemote,
        (Some(l), Some(r)) => {
            if l.is_dir != r.is_dir {
                return DiffStatus::TypeConflict;
            }
            if l.is_dir && r.is_dir {
                return DiffStatus::Same;
            }
            match (l.mtime_secs, r.mtime_secs) {
                (Some(lm), Some(rm)) => {
                    let delta = lm.abs_diff(rm);
                    if delta > mtime_tolerance_secs {
                        if lm > rm {
                            DiffStatus::LocalNewer
                        } else {
                            DiffStatus::RemoteNewer
                        }
                    } else if l.size != r.size {
                        DiffStatus::SizeDiffers
                    } else {
                        DiffStatus::Same
                    }
                }
                _ => {
                    if l.size != r.size {
                        DiffStatus::SizeDiffers
                    } else {
                        DiffStatus::Same
                    }
                }
            }
        }
        (None, None) => DiffStatus::Same,
    }
}

/// Produce an execution-ordered sync plan from a diff.
///
/// Ordering guarantees:
/// * Transfers (`Upload` / `Download`) come first, ordered shallowest-first (parent dirs before
///   children).
/// * Deletes (`DeleteRemote` / `DeleteLocal`) come next, ordered deepest-first (children before
///   parent directories, files before directories at equal depth).
/// * `Skip` entries come last in path order.
pub fn plan_sync(
    entries: &[DiffEntry],
    direction: SyncDirection,
    allow_deletes: bool,
) -> Vec<PlannedAction> {
    let mut transfers = Vec::new();
    let mut deletes = Vec::new();
    let mut skips = Vec::new();

    for entry in entries {
        let op = match entry.status {
            DiffStatus::TypeConflict | DiffStatus::SkippedSymlink | DiffStatus::Same => {
                SyncOp::Skip
            }
            DiffStatus::OnlyLocal => match direction {
                SyncDirection::UploadChanges
                | SyncDirection::TwoWayNewest
                | SyncDirection::MirrorToRemote => SyncOp::Upload,
                SyncDirection::MirrorToLocal if allow_deletes => SyncOp::DeleteLocal,
                SyncDirection::DownloadChanges | SyncDirection::MirrorToLocal => SyncOp::Skip,
            },
            DiffStatus::OnlyRemote => match direction {
                SyncDirection::DownloadChanges
                | SyncDirection::TwoWayNewest
                | SyncDirection::MirrorToLocal => SyncOp::Download,
                SyncDirection::MirrorToRemote if allow_deletes => SyncOp::DeleteRemote,
                SyncDirection::UploadChanges | SyncDirection::MirrorToRemote => SyncOp::Skip,
            },
            DiffStatus::LocalNewer => match direction {
                SyncDirection::UploadChanges
                | SyncDirection::TwoWayNewest
                | SyncDirection::MirrorToRemote => SyncOp::Upload,
                SyncDirection::DownloadChanges | SyncDirection::MirrorToLocal => SyncOp::Skip,
            },
            DiffStatus::RemoteNewer => match direction {
                SyncDirection::DownloadChanges
                | SyncDirection::TwoWayNewest
                | SyncDirection::MirrorToLocal => SyncOp::Download,
                SyncDirection::UploadChanges | SyncDirection::MirrorToRemote => SyncOp::Skip,
            },
            DiffStatus::SizeDiffers => match direction {
                SyncDirection::UploadChanges | SyncDirection::MirrorToRemote => SyncOp::Upload,
                SyncDirection::DownloadChanges | SyncDirection::MirrorToLocal => SyncOp::Download,
                // Ambiguous in two-way mode: let the user choose explicitly.
                SyncDirection::TwoWayNewest => SyncOp::Skip,
            },
        };

        let (is_dir, bytes) = match op {
            SyncOp::Upload | SyncOp::DeleteLocal => {
                let m = entry.local;
                let dir = m.is_some_and(|x| x.is_dir);
                let sz = m.filter(|x| !x.is_dir).map_or(0, |x| x.size);
                (dir, sz)
            }
            SyncOp::Download | SyncOp::DeleteRemote => {
                let m = entry.remote;
                let dir = m.is_some_and(|x| x.is_dir);
                let sz = m.filter(|x| !x.is_dir).map_or(0, |x| x.size);
                (dir, sz)
            }
            SyncOp::Skip => {
                let dir = entry.local.or(entry.remote).is_some_and(|x| x.is_dir);
                (dir, 0)
            }
        };

        let action = PlannedAction {
            rel_path: entry.rel_path.clone(),
            op,
            is_dir,
            bytes,
            status: entry.status,
        };

        match op {
            SyncOp::Upload | SyncOp::Download => transfers.push(action),
            SyncOp::DeleteRemote | SyncOp::DeleteLocal => deletes.push(action),
            SyncOp::Skip => skips.push(action),
        }
    }

    // Parent dirs before children; dirs before sibling files at the same depth.
    transfers.sort_by(|a, b| {
        rel_depth(&a.rel_path)
            .cmp(&rel_depth(&b.rel_path))
            .then_with(|| b.is_dir.cmp(&a.is_dir))
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });

    // Children before parent dirs; files before directories at the same depth.
    deletes.sort_by(|a, b| {
        rel_depth(&b.rel_path)
            .cmp(&rel_depth(&a.rel_path))
            .then_with(|| a.is_dir.cmp(&b.is_dir))
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });

    skips.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

    transfers.extend(deletes);
    transfers.extend(skips);
    transfers
}

/// Convert checked [`PlannedAction`]s into:
/// * file [`TransferSpec`]s with [`ConflictPolicy::Overwrite`] (parent-before-child order; parent
///   directories are created automatically by the transfer engine);
/// * remote paths to delete (deepest-first, validated against traversal);
/// * local paths to delete (deepest-first, validated against traversal).
///
/// Any action with an invalid relative path is silently rejected. Directory transfer actions are
/// not turned into recursive `TransferSpec`s (so unchecked children inside a directory are never
/// copied implicitly); use [`build_mkdir_targets`] to create checked empty directories.
pub fn build_transfer_specs(
    actions: &[PlannedAction],
    local_root: &Path,
    remote_root: &RemotePath,
    endpoint: EndpointId,
    base_opts: &TransferOptions,
) -> (Vec<TransferSpec>, Vec<RemotePath>, Vec<PathBuf>) {
    let mut transfer_rows: Vec<(usize, &str, TransferSpec)> = Vec::new();
    let mut remote_del_rows: Vec<(usize, bool, &str, RemotePath)> = Vec::new();
    let mut local_del_rows: Vec<(usize, bool, &str, PathBuf)> = Vec::new();

    let mut overwrite_opts = base_opts.clone();
    overwrite_opts.conflict = ConflictPolicy::Overwrite;
    overwrite_opts.resolver = None;
    overwrite_opts.symlinks = SymlinkPolicy::Skip;

    for action in actions {
        match action.op {
            SyncOp::Upload if !action.is_dir => {
                let (Ok(local_p), Ok(remote_p)) = (
                    join_local_rel(local_root, &action.rel_path),
                    join_remote_rel(remote_root, &action.rel_path),
                ) else {
                    continue;
                };
                transfer_rows.push((
                    rel_depth(&action.rel_path),
                    action.rel_path.as_str(),
                    TransferSpec {
                        source: Location::Local(local_p),
                        destination: Location::Remote(endpoint, remote_p),
                        options: overwrite_opts.clone(),
                        priority: 0,
                    },
                ));
            }
            SyncOp::Download if !action.is_dir => {
                let (Ok(local_p), Ok(remote_p)) = (
                    join_local_rel(local_root, &action.rel_path),
                    join_remote_rel(remote_root, &action.rel_path),
                ) else {
                    continue;
                };
                transfer_rows.push((
                    rel_depth(&action.rel_path),
                    action.rel_path.as_str(),
                    TransferSpec {
                        source: Location::Remote(endpoint, remote_p),
                        destination: Location::Local(local_p),
                        options: overwrite_opts.clone(),
                        priority: 0,
                    },
                ));
            }
            SyncOp::DeleteRemote => {
                let Ok(remote_p) = join_remote_rel(remote_root, &action.rel_path) else {
                    continue;
                };
                remote_del_rows.push((
                    rel_depth(&action.rel_path),
                    action.is_dir,
                    action.rel_path.as_str(),
                    remote_p,
                ));
            }
            SyncOp::DeleteLocal => {
                let Ok(local_p) = join_local_rel(local_root, &action.rel_path) else {
                    continue;
                };
                local_del_rows.push((
                    rel_depth(&action.rel_path),
                    action.is_dir,
                    action.rel_path.as_str(),
                    local_p,
                ));
            }
            _ => {}
        }
    }

    transfer_rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    remote_del_rows.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(b.2))
    });
    local_del_rows.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(b.2))
    });

    (
        transfer_rows.into_iter().map(|(_, _, s)| s).collect(),
        remote_del_rows.into_iter().map(|(_, _, _, p)| p).collect(),
        local_del_rows.into_iter().map(|(_, _, _, p)| p).collect(),
    )
}

/// Extract checked directory-creation targets (shallowest-first) for `Upload` / `Download`
/// directory actions so empty folders selected by the user are created too.
pub fn build_mkdir_targets(
    actions: &[PlannedAction],
    local_root: &Path,
    remote_root: &RemotePath,
) -> (Vec<RemotePath>, Vec<PathBuf>) {
    let mut remote_dirs: Vec<(usize, &str, RemotePath)> = Vec::new();
    let mut local_dirs: Vec<(usize, &str, PathBuf)> = Vec::new();

    for action in actions {
        if !action.is_dir {
            continue;
        }
        match action.op {
            SyncOp::Upload => {
                if let Ok(rp) = join_remote_rel(remote_root, &action.rel_path) {
                    remote_dirs.push((rel_depth(&action.rel_path), action.rel_path.as_str(), rp));
                }
            }
            SyncOp::Download => {
                if let Ok(lp) = join_local_rel(local_root, &action.rel_path) {
                    local_dirs.push((rel_depth(&action.rel_path), action.rel_path.as_str(), lp));
                }
            }
            _ => {}
        }
    }

    remote_dirs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    local_dirs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));

    (
        remote_dirs.into_iter().map(|(_, _, p)| p).collect(),
        local_dirs.into_iter().map(|(_, _, p)| p).collect(),
    )
}

/// Compare a local directory against a remote SFTP directory asynchronously.
///
/// The local walk runs on Tokio's blocking pool via `localfs` so the async executor is never
/// blocked; the remote walk uses `client.read_dir` and `lstat`. Neither side ever follows
/// symlinks.
pub async fn compare_dirs(
    client: &SftpClient,
    local_root: &Path,
    remote_root: &RemotePath,
    opts: &CompareOptions,
    cancel: &CancellationToken,
) -> Result<CompareResult, SftpError> {
    if cancel.is_cancelled() {
        return Err(SftpError::Cancelled);
    }

    let local_fut = walk_local(local_root.to_path_buf(), opts.clone(), cancel.clone());
    let remote_fut = walk_remote(client, remote_root, opts, cancel);

    let (local_scan, remote_scan) = tokio::try_join!(local_fut, remote_fut)?;

    if cancel.is_cancelled() {
        return Err(SftpError::Cancelled);
    }

    let entries = diff_maps(local_scan.entries, remote_scan.entries, opts);
    Ok(CompareResult {
        entries,
        truncated: local_scan.truncated || remote_scan.truncated,
        local_root: local_root.to_path_buf(),
        remote_root: remote_root.clone(),
        scanned_local: local_scan.scanned,
        scanned_remote: remote_scan.scanned,
    })
}

struct WalkScan {
    entries: BTreeMap<String, ScannedEntry>,
    truncated: bool,
    scanned: usize,
}

async fn walk_local(
    root: PathBuf,
    opts: CompareOptions,
    cancel: CancellationToken,
) -> Result<WalkScan, SftpError> {
    let root_for_err = root.clone();
    let res = tokio::task::spawn_blocking(move || walk_local_blocking(&root, &opts, &cancel))
        .await
        .map_err(|e| SftpError::Internal(format!("local scan task failed: {e}")))?;
    res.map_err(|e| match e {
        LocalWalkErr::Cancelled => SftpError::Cancelled,
        LocalWalkErr::Io(err) => SftpError::local("list", &root_for_err, &err),
    })
}

enum LocalWalkErr {
    Cancelled,
    Io(std::io::Error),
}

fn walk_local_blocking(
    root: &Path,
    opts: &CompareOptions,
    cancel: &CancellationToken,
) -> Result<WalkScan, LocalWalkErr> {
    if cancel.is_cancelled() {
        return Err(LocalWalkErr::Cancelled);
    }
    let root_dir = localfs::Dir::open_root(root).map_err(LocalWalkErr::Io)?;
    let mut entries = BTreeMap::new();
    let mut scanned = 0usize;
    let mut truncated = false;

    let mut stack: Vec<(localfs::Dir, String, usize)> = vec![(root_dir, String::new(), 0)];

    while let Some((dir, prefix, depth)) = stack.pop() {
        if cancel.is_cancelled() {
            return Err(LocalWalkErr::Cancelled);
        }
        let mut iter = match dir.list() {
            Ok(it) => it,
            Err(e) if depth == 0 => return Err(LocalWalkErr::Io(e)),
            Err(_) => continue,
        };
        let mut subdirs: Vec<(std::ffi::OsString, String)> = Vec::new();
        loop {
            if cancel.is_cancelled() {
                return Err(LocalWalkErr::Cancelled);
            }
            let batch = match iter.next_batch(&dir, 256) {
                Ok(b) if b.is_empty() => break,
                Ok(b) => b,
                Err(e) if depth == 0 => return Err(LocalWalkErr::Io(e)),
                Err(_) => break,
            };
            for (os_name, meta) in batch {
                let Some(name) = os_name.to_str() else {
                    continue;
                };
                if !opts.include_hidden && name.starts_with('.') {
                    continue;
                }
                let rel = if prefix.is_empty() {
                    name.to_string()
                } else {
                    format!("{prefix}/{name}")
                };
                if validate_rel_path(&rel).is_err() {
                    continue;
                }
                if scanned >= opts.max_entries {
                    truncated = true;
                    return Ok(WalkScan {
                        entries,
                        truncated,
                        scanned,
                    });
                }
                scanned += 1;
                match meta.kind {
                    localfs::Kind::Symlink => {
                        entries.insert(rel, ScannedEntry::Symlink);
                    }
                    localfs::Kind::Dir => {
                        entries.insert(
                            rel.clone(),
                            ScannedEntry::Meta(EntryMeta {
                                is_dir: true,
                                size: 0,
                                mtime_secs: meta.mtime.map(i64::from),
                            }),
                        );
                        if depth < opts.max_depth {
                            subdirs.push((os_name, rel));
                        } else {
                            truncated = true;
                        }
                    }
                    localfs::Kind::File => {
                        entries.insert(
                            rel,
                            ScannedEntry::Meta(EntryMeta {
                                is_dir: false,
                                size: meta.size,
                                mtime_secs: meta.mtime.map(i64::from),
                            }),
                        );
                    }
                    localfs::Kind::Other => {}
                }
            }
        }
        // Push in reverse deterministic order so stack DFS visits alphabetically.
        subdirs.sort_by(|a, b| b.1.cmp(&a.1));
        for (os_name, rel) in subdirs {
            if cancel.is_cancelled() {
                return Err(LocalWalkErr::Cancelled);
            }
            if let Ok(child) = dir.open_child(&os_name) {
                stack.push((child, rel, depth + 1));
            }
        }
    }

    Ok(WalkScan {
        entries,
        truncated,
        scanned,
    })
}

async fn walk_remote(
    client: &SftpClient,
    root: &RemotePath,
    opts: &CompareOptions,
    cancel: &CancellationToken,
) -> Result<WalkScan, SftpError> {
    let mut entries = BTreeMap::new();
    let mut scanned = 0usize;
    let mut truncated = false;

    let mut stack: Vec<(RemotePath, String, usize)> = vec![(root.clone(), String::new(), 0)];

    while let Some((dir_path, prefix, depth)) = stack.pop() {
        if cancel.is_cancelled() {
            return Err(SftpError::Cancelled);
        }
        let mut rd = match tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(SftpError::Cancelled),
            r = client.read_dir(&dir_path) => r,
        } {
            Ok(r) => r,
            Err(e) if depth == 0 || e.is_transient() || e.ends_session() || e.lost_session() => {
                return Err(e);
            }
            Err(_) => continue,
        };

        let mut subdirs: Vec<(RemotePath, String)> = Vec::new();
        let mut hit_cap = false;

        loop {
            let batch = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    rd.close().await;
                    return Err(SftpError::Cancelled);
                }
                r = rd.next_batch() => r,
            };
            let batch = match batch {
                Ok(Some(b)) => b,
                Ok(None) => break,
                Err(e)
                    if depth == 0 || e.is_transient() || e.ends_session() || e.lost_session() =>
                {
                    rd.close().await;
                    return Err(e);
                }
                Err(_) => break,
            };

            for item in batch {
                let raw = item.name.as_bytes();
                if check_remote_name(raw).is_err() {
                    continue;
                }
                let Ok(name) = std::str::from_utf8(raw) else {
                    continue;
                };
                if !opts.include_hidden && name.starts_with('.') {
                    continue;
                }
                let rel = if prefix.is_empty() {
                    name.to_string()
                } else {
                    format!("{prefix}/{name}")
                };
                if validate_rel_path(&rel).is_err() {
                    continue;
                }
                if scanned >= opts.max_entries {
                    truncated = true;
                    hit_cap = true;
                    break;
                }
                scanned += 1;

                let child_path = dir_path.join(raw);
                let mut attrs = item.attrs;
                let mut ft = attrs.file_type();
                if ft == FileType::Unknown {
                    // Use `lstat` (never `stat`) so symlinks are never followed.
                    let lstat = tokio::select! {
                        biased;
                        () = cancel.cancelled() => {
                            rd.close().await;
                            return Err(SftpError::Cancelled);
                        }
                        r = client.lstat(&child_path) => r,
                    };
                    match lstat {
                        Ok(a) => {
                            ft = a.file_type();
                            attrs = a;
                        }
                        Err(e) if e.is_transient() || e.ends_session() || e.lost_session() => {
                            rd.close().await;
                            return Err(e);
                        }
                        Err(_) => continue,
                    }
                }

                if attrs.is_symlink() || ft == FileType::Symlink {
                    entries.insert(rel, ScannedEntry::Symlink);
                } else if ft == FileType::Dir {
                    entries.insert(
                        rel.clone(),
                        ScannedEntry::Meta(EntryMeta {
                            is_dir: true,
                            size: 0,
                            mtime_secs: attrs.mtime.map(i64::from),
                        }),
                    );
                    if depth < opts.max_depth {
                        subdirs.push((child_path, rel));
                    } else {
                        truncated = true;
                    }
                } else if ft == FileType::File {
                    entries.insert(
                        rel,
                        ScannedEntry::Meta(EntryMeta {
                            is_dir: false,
                            size: attrs.size.unwrap_or(0),
                            mtime_secs: attrs.mtime.map(i64::from),
                        }),
                    );
                }
            }

            if hit_cap {
                break;
            }
        }

        rd.close().await;
        if hit_cap {
            return Ok(WalkScan {
                entries,
                truncated,
                scanned,
            });
        }

        subdirs.sort_by(|a, b| b.1.cmp(&a.1));
        for (child_path, rel) in subdirs {
            stack.push((child_path, rel, depth + 1));
        }
    }

    Ok(WalkScan {
        entries,
        truncated,
        scanned,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(size: u64, mtime_secs: Option<i64>) -> ScannedEntry {
        ScannedEntry::Meta(EntryMeta {
            is_dir: false,
            size,
            mtime_secs,
        })
    }

    fn dir(mtime_secs: Option<i64>) -> ScannedEntry {
        ScannedEntry::Meta(EntryMeta {
            is_dir: true,
            size: 0,
            mtime_secs,
        })
    }

    #[test]
    fn diff_maps_covers_all_status_variants() {
        let mut local = BTreeMap::new();
        let mut remote = BTreeMap::new();

        local.insert("only_local.txt".into(), file(10, Some(100)));
        remote.insert("only_remote.txt".into(), file(20, Some(100)));

        local.insert("local_newer.txt".into(), file(50, Some(200)));
        remote.insert("local_newer.txt".into(), file(50, Some(100)));

        local.insert("remote_newer.txt".into(), file(50, Some(100)));
        remote.insert("remote_newer.txt".into(), file(50, Some(200)));

        local.insert("size_differs.txt".into(), file(100, Some(100)));
        remote.insert("size_differs.txt".into(), file(200, Some(101)));

        local.insert("size_differs_no_mtime.txt".into(), file(100, None));
        remote.insert("size_differs_no_mtime.txt".into(), file(200, Some(100)));

        local.insert("type_conflict".into(), dir(Some(100)));
        remote.insert("type_conflict".into(), file(12, Some(100)));

        local.insert("same_file.txt".into(), file(42, Some(100)));
        remote.insert("same_file.txt".into(), file(42, Some(102)));

        local.insert("same_dir".into(), dir(Some(100)));
        remote.insert("same_dir".into(), dir(Some(500)));

        local.insert("local_link".into(), ScannedEntry::Symlink);
        remote.insert("remote_link".into(), ScannedEntry::Symlink);
        local.insert("link_vs_file".into(), ScannedEntry::Symlink);
        remote.insert("link_vs_file".into(), file(5, Some(100)));

        let diff = diff_maps(local, remote, &CompareOptions::default());
        let by_path: BTreeMap<&str, DiffStatus> = diff
            .iter()
            .map(|e| (e.rel_path.as_str(), e.status))
            .collect();

        assert_eq!(by_path["only_local.txt"], DiffStatus::OnlyLocal);
        assert_eq!(by_path["only_remote.txt"], DiffStatus::OnlyRemote);
        assert_eq!(by_path["local_newer.txt"], DiffStatus::LocalNewer);
        assert_eq!(by_path["remote_newer.txt"], DiffStatus::RemoteNewer);
        assert_eq!(by_path["size_differs.txt"], DiffStatus::SizeDiffers);
        assert_eq!(
            by_path["size_differs_no_mtime.txt"],
            DiffStatus::SizeDiffers
        );
        assert_eq!(by_path["type_conflict"], DiffStatus::TypeConflict);
        assert_eq!(by_path["same_file.txt"], DiffStatus::Same);
        assert_eq!(by_path["same_dir"], DiffStatus::Same);
        assert_eq!(by_path["local_link"], DiffStatus::SkippedSymlink);
        assert_eq!(by_path["remote_link"], DiffStatus::SkippedSymlink);
        assert_eq!(by_path["link_vs_file"], DiffStatus::SkippedSymlink);
    }

    #[test]
    fn mtime_tolerance_boundary_is_inclusive() {
        let opts = CompareOptions {
            mtime_tolerance_secs: 2,
            ..CompareOptions::default()
        };
        let mut local = BTreeMap::new();
        let mut remote = BTreeMap::new();

        // Exactly at boundary (diff == 2): treated as within tolerance.
        local.insert("eq_same_size.txt".into(), file(10, Some(102)));
        remote.insert("eq_same_size.txt".into(), file(10, Some(100)));

        local.insert("eq_diff_size.txt".into(), file(10, Some(102)));
        remote.insert("eq_diff_size.txt".into(), file(11, Some(100)));

        // Just past boundary (diff == 3): newer wins.
        local.insert("gt_local.txt".into(), file(10, Some(103)));
        remote.insert("gt_local.txt".into(), file(10, Some(100)));

        local.insert("gt_remote.txt".into(), file(10, Some(100)));
        remote.insert("gt_remote.txt".into(), file(10, Some(103)));

        let diff = diff_maps(local, remote, &opts);
        let by_path: BTreeMap<&str, DiffStatus> = diff
            .iter()
            .map(|e| (e.rel_path.as_str(), e.status))
            .collect();

        assert_eq!(by_path["eq_same_size.txt"], DiffStatus::Same);
        assert_eq!(by_path["eq_diff_size.txt"], DiffStatus::SizeDiffers);
        assert_eq!(by_path["gt_local.txt"], DiffStatus::LocalNewer);
        assert_eq!(by_path["gt_remote.txt"], DiffStatus::RemoteNewer);
    }

    #[test]
    fn diff_maps_rejects_traversal_and_invalid_keys() {
        let mut local = BTreeMap::new();
        local.insert("../escape.txt".into(), file(1, Some(10)));
        local.insert("/etc/passwd".into(), file(1, Some(10)));
        local.insert("a/b/..".into(), file(1, Some(10)));
        local.insert("a\0b".into(), file(1, Some(10)));
        local.insert("a\\b".into(), file(1, Some(10)));
        local.insert("C:evil.txt".into(), file(1, Some(10)));
        local.insert("good/file.txt".into(), file(1, Some(10)));

        let diff = diff_maps(local, BTreeMap::new(), &CompareOptions::default());
        assert_eq!(diff.len(), 1);
        assert_eq!(diff[0].rel_path, "good/file.txt");
    }

    fn sample_entries() -> Vec<DiffEntry> {
        let mut local = BTreeMap::new();
        let mut remote = BTreeMap::new();
        local.insert("only_local.txt".into(), file(10, Some(100)));
        remote.insert("only_remote.txt".into(), file(20, Some(100)));
        local.insert("local_newer.txt".into(), file(30, Some(200)));
        remote.insert("local_newer.txt".into(), file(30, Some(100)));
        local.insert("remote_newer.txt".into(), file(40, Some(100)));
        remote.insert("remote_newer.txt".into(), file(40, Some(200)));
        local.insert("size_diff.txt".into(), file(50, Some(100)));
        remote.insert("size_diff.txt".into(), file(60, Some(100)));
        local.insert("conflict".into(), dir(Some(100)));
        remote.insert("conflict".into(), file(5, Some(100)));
        local.insert("same.txt".into(), file(70, Some(100)));
        remote.insert("same.txt".into(), file(70, Some(100)));
        local.insert("sym".into(), ScannedEntry::Symlink);
        diff_maps(local, remote, &CompareOptions::default())
    }

    #[test]
    fn plan_sync_all_five_modes_and_delete_safety() {
        let entries = sample_entries();
        let ops_of = |dir: SyncDirection, del: bool| -> BTreeMap<String, SyncOp> {
            plan_sync(&entries, dir, del)
                .into_iter()
                .map(|a| (a.rel_path, a.op))
                .collect()
        };

        // UploadChanges: never deletes even if allow_deletes = true.
        for del in [false, true] {
            let m = ops_of(SyncDirection::UploadChanges, del);
            assert_eq!(m["only_local.txt"], SyncOp::Upload);
            assert_eq!(m["local_newer.txt"], SyncOp::Upload);
            assert_eq!(m["size_diff.txt"], SyncOp::Upload);
            assert_eq!(m["only_remote.txt"], SyncOp::Skip);
            assert_eq!(m["remote_newer.txt"], SyncOp::Skip);
            assert_eq!(m["conflict"], SyncOp::Skip);
            assert_eq!(m["same.txt"], SyncOp::Skip);
            assert_eq!(m["sym"], SyncOp::Skip);
        }

        // DownloadChanges: never deletes even if allow_deletes = true.
        for del in [false, true] {
            let m = ops_of(SyncDirection::DownloadChanges, del);
            assert_eq!(m["only_remote.txt"], SyncOp::Download);
            assert_eq!(m["remote_newer.txt"], SyncOp::Download);
            assert_eq!(m["size_diff.txt"], SyncOp::Download);
            assert_eq!(m["only_local.txt"], SyncOp::Skip);
            assert_eq!(m["local_newer.txt"], SyncOp::Skip);
            assert_eq!(m["conflict"], SyncOp::Skip);
            assert_eq!(m["same.txt"], SyncOp::Skip);
            assert_eq!(m["sym"], SyncOp::Skip);
        }

        // TwoWayNewest: SizeDiffers and TypeConflict default to Skip, never deletes.
        for del in [false, true] {
            let m = ops_of(SyncDirection::TwoWayNewest, del);
            assert_eq!(m["only_local.txt"], SyncOp::Upload);
            assert_eq!(m["local_newer.txt"], SyncOp::Upload);
            assert_eq!(m["only_remote.txt"], SyncOp::Download);
            assert_eq!(m["remote_newer.txt"], SyncOp::Download);
            assert_eq!(m["size_diff.txt"], SyncOp::Skip);
            assert_eq!(m["conflict"], SyncOp::Skip);
            assert_eq!(m["same.txt"], SyncOp::Skip);
            assert_eq!(m["sym"], SyncOp::Skip);
        }

        // MirrorToRemote without allow_deletes: NO deletes!
        let m_no = ops_of(SyncDirection::MirrorToRemote, false);
        assert_eq!(m_no["only_local.txt"], SyncOp::Upload);
        assert_eq!(m_no["local_newer.txt"], SyncOp::Upload);
        assert_eq!(m_no["size_diff.txt"], SyncOp::Upload);
        assert_eq!(m_no["only_remote.txt"], SyncOp::Skip);
        assert_eq!(m_no["conflict"], SyncOp::Skip);
        assert_eq!(m_no["sym"], SyncOp::Skip);

        // MirrorToRemote with allow_deletes: DeleteRemote for OnlyRemote only.
        let m_yes = ops_of(SyncDirection::MirrorToRemote, true);
        assert_eq!(m_yes["only_local.txt"], SyncOp::Upload);
        assert_eq!(m_yes["only_remote.txt"], SyncOp::DeleteRemote);
        assert_eq!(m_yes["remote_newer.txt"], SyncOp::Skip);
        assert_eq!(m_yes["conflict"], SyncOp::Skip);
        assert_eq!(m_yes["sym"], SyncOp::Skip);

        // MirrorToLocal without allow_deletes: NO deletes!
        let l_no = ops_of(SyncDirection::MirrorToLocal, false);
        assert_eq!(l_no["only_remote.txt"], SyncOp::Download);
        assert_eq!(l_no["only_local.txt"], SyncOp::Skip);
        assert_eq!(l_no["conflict"], SyncOp::Skip);
        assert_eq!(l_no["sym"], SyncOp::Skip);

        // MirrorToLocal with allow_deletes: DeleteLocal for OnlyLocal only.
        let l_yes = ops_of(SyncDirection::MirrorToLocal, true);
        assert_eq!(l_yes["only_remote.txt"], SyncOp::Download);
        assert_eq!(l_yes["only_local.txt"], SyncOp::DeleteLocal);
        assert_eq!(l_yes["local_newer.txt"], SyncOp::Skip);
        assert_eq!(l_yes["conflict"], SyncOp::Skip);
        assert_eq!(l_yes["sym"], SyncOp::Skip);
    }

    #[test]
    fn plan_sync_orders_transfers_parent_first_and_deletes_children_first() {
        let mut local = BTreeMap::new();
        local.insert("up".into(), dir(Some(10)));
        local.insert("up/sub".into(), dir(Some(10)));
        local.insert("up/sub/leaf.txt".into(), file(5, Some(10)));

        let mut remote = BTreeMap::new();
        remote.insert("del".into(), dir(Some(10)));
        remote.insert("del/sub".into(), dir(Some(10)));
        remote.insert("del/sub/leaf.txt".into(), file(5, Some(10)));

        let diff = diff_maps(local, remote, &CompareOptions::default());
        let plan = plan_sync(&diff, SyncDirection::MirrorToRemote, true);

        let uploads: Vec<&str> = plan
            .iter()
            .filter(|a| a.op == SyncOp::Upload)
            .map(|a| a.rel_path.as_str())
            .collect();
        assert_eq!(uploads, vec!["up", "up/sub", "up/sub/leaf.txt"]);

        let deletes: Vec<&str> = plan
            .iter()
            .filter(|a| a.op == SyncOp::DeleteRemote)
            .map(|a| a.rel_path.as_str())
            .collect();
        assert_eq!(deletes, vec!["del/sub/leaf.txt", "del/sub", "del"]);
    }

    #[test]
    fn build_transfer_specs_sets_overwrite_orders_deletes_and_rejects_traversal() {
        let actions = vec![
            PlannedAction {
                rel_path: "a/b/file.txt".into(),
                op: SyncOp::Upload,
                is_dir: false,
                bytes: 12,
                status: DiffStatus::OnlyLocal,
            },
            PlannedAction {
                rel_path: "a".into(),
                op: SyncOp::Upload,
                is_dir: true,
                bytes: 0,
                status: DiffStatus::OnlyLocal,
            },
            PlannedAction {
                rel_path: "down.txt".into(),
                op: SyncOp::Download,
                is_dir: false,
                bytes: 34,
                status: DiffStatus::OnlyRemote,
            },
            PlannedAction {
                rel_path: "../evil.txt".into(),
                op: SyncOp::Upload,
                is_dir: false,
                bytes: 99,
                status: DiffStatus::OnlyLocal,
            },
            PlannedAction {
                rel_path: "/abs/evil.txt".into(),
                op: SyncOp::DeleteRemote,
                is_dir: false,
                bytes: 0,
                status: DiffStatus::OnlyRemote,
            },
            PlannedAction {
                rel_path: "old".into(),
                op: SyncOp::DeleteRemote,
                is_dir: true,
                bytes: 0,
                status: DiffStatus::OnlyRemote,
            },
            PlannedAction {
                rel_path: "old/child.txt".into(),
                op: SyncOp::DeleteRemote,
                is_dir: false,
                bytes: 5,
                status: DiffStatus::OnlyRemote,
            },
            PlannedAction {
                rel_path: "local_old".into(),
                op: SyncOp::DeleteLocal,
                is_dir: true,
                bytes: 0,
                status: DiffStatus::OnlyLocal,
            },
            PlannedAction {
                rel_path: "local_old/nested/f.txt".into(),
                op: SyncOp::DeleteLocal,
                is_dir: false,
                bytes: 5,
                status: DiffStatus::OnlyLocal,
            },
        ];

        let local_root = PathBuf::from("local_root");
        let remote_root = RemotePath::from("/srv/root");
        let ep = EndpointId(7);
        let base = TransferOptions {
            conflict: ConflictPolicy::Ask,
            ..TransferOptions::default()
        };

        let (specs, remote_dels, local_dels) =
            build_transfer_specs(&actions, &local_root, &remote_root, ep, &base);

        // Only file transfers (not dir `a`, not `../evil.txt`), ordered shallowest-first.
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].options.conflict, ConflictPolicy::Overwrite);
        assert_eq!(specs[0].options.symlinks, SymlinkPolicy::Skip);
        assert_eq!(
            specs[0].source,
            Location::Remote(ep, RemotePath::from("/srv/root/down.txt"))
        );
        assert_eq!(
            specs[0].destination,
            Location::Local(local_root.join("down.txt"))
        );
        assert_eq!(
            specs[1].source,
            Location::Local(local_root.join("a").join("b").join("file.txt"))
        );
        assert_eq!(
            specs[1].destination,
            Location::Remote(ep, RemotePath::from("/srv/root/a/b/file.txt"))
        );

        // Remote deletes: deepest-first, traversal rejected.
        assert_eq!(
            remote_dels,
            vec![
                RemotePath::from("/srv/root/old/child.txt"),
                RemotePath::from("/srv/root/old"),
            ]
        );

        // Local deletes: deepest-first.
        assert_eq!(
            local_dels,
            vec![
                local_root.join("local_old").join("nested").join("f.txt"),
                local_root.join("local_old"),
            ]
        );

        // Checked empty dirs extracted separately.
        let (rmk, lmk) = build_mkdir_targets(&actions, &local_root, &remote_root);
        assert_eq!(rmk, vec![RemotePath::from("/srv/root/a")]);
        assert!(lmk.is_empty());
    }

    #[tokio::test]
    async fn walk_local_respects_hidden_depth_entries_and_cancel() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("visible.txt"), b"hello").unwrap();
        std::fs::write(root.join(".hidden"), b"secret").unwrap();
        std::fs::create_dir_all(root.join(".hidden_dir")).unwrap();
        std::fs::write(root.join(".hidden_dir/inside.txt"), b"x").unwrap();
        std::fs::create_dir_all(root.join("a/b/c")).unwrap();
        std::fs::write(root.join("a/one.txt"), b"1").unwrap();
        std::fs::write(root.join("a/b/two.txt"), b"22").unwrap();
        std::fs::write(root.join("a/b/c/three.txt"), b"333").unwrap();

        // Default: include_hidden = false.
        let cancel = CancellationToken::new();
        let scan = walk_local(
            root.to_path_buf(),
            CompareOptions::default(),
            cancel.clone(),
        )
        .await
        .unwrap();
        assert!(!scan.truncated);
        assert!(scan.entries.contains_key("visible.txt"));
        assert!(scan.entries.contains_key("a/b/c/three.txt"));
        assert!(!scan.entries.contains_key(".hidden"));
        assert!(!scan.entries.contains_key(".hidden_dir"));
        assert!(!scan.entries.contains_key(".hidden_dir/inside.txt"));

        // include_hidden = true.
        let scan_hidden = walk_local(
            root.to_path_buf(),
            CompareOptions {
                include_hidden: true,
                ..CompareOptions::default()
            },
            cancel.clone(),
        )
        .await
        .unwrap();
        assert!(scan_hidden.entries.contains_key(".hidden"));
        assert!(scan_hidden.entries.contains_key(".hidden_dir/inside.txt"));

        // max_depth = 1: includes root children and `a/*`, truncates at `a/b`.
        let scan_depth = walk_local(
            root.to_path_buf(),
            CompareOptions {
                max_depth: 1,
                ..CompareOptions::default()
            },
            cancel.clone(),
        )
        .await
        .unwrap();
        assert!(scan_depth.truncated);
        assert!(scan_depth.entries.contains_key("a/one.txt"));
        assert!(scan_depth.entries.contains_key("a/b"));
        assert!(!scan_depth.entries.contains_key("a/b/two.txt"));

        // max_entries = 2: sets truncated cleanly without error.
        let scan_cap = walk_local(
            root.to_path_buf(),
            CompareOptions {
                max_entries: 2,
                ..CompareOptions::default()
            },
            cancel.clone(),
        )
        .await
        .unwrap();
        assert!(scan_cap.truncated);
        assert_eq!(scan_cap.scanned, 2);

        // Cancelled token returns SftpError::Cancelled.
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let err = walk_local(root.to_path_buf(), CompareOptions::default(), cancelled)
            .await
            .err();
        assert_eq!(err, Some(SftpError::Cancelled));
    }

    #[tokio::test]
    async fn walk_local_records_symlink_and_never_descends() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), b"nope").unwrap();

        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside, root.join("link_dir")).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_dir(&outside, root.join("link_dir")).is_ok();

        if !linked {
            // Unprivileged Windows without Developer Mode cannot create symlinks;
            // pure symlink handling is already covered by `diff_maps_covers_all_status_variants`.
            return;
        }

        let scan = walk_local(
            root.clone(),
            CompareOptions::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(scan.entries.get("link_dir"), Some(&ScannedEntry::Symlink));
        assert!(
            !scan.entries.contains_key("link_dir/secret.txt"),
            "symlink directory must never be descended into"
        );
    }
}
