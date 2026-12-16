//! Directory comparison and sync planning (local folder vs. remote SFTP folder).
//!
//! Pure diffing (`diff_maps`), sync planning (`plan_sync`, `plan_sync_result`), transfer spec
//! construction (`build_transfer_specs`, `build_mkdir_targets`), and `localfs::Dir`-rooted local
//! operations (`local_mkdir_rel`, `local_remove_rel`) have no UI dependencies.
//!
//! Safety invariants:
//! * Symbolic links (and Windows reparse points / NTFS directory junctions) are NEVER followed or
//!   descended into on either side; they are recorded as [`DiffStatus::SkippedSymlink`] and always
//!   plan [`SyncOp::Skip`].
//! * [`DiffStatus::TypeConflict`], [`DiffStatus::NameConflict`], [`DiffStatus::UnsafeLocalName`],
//!   [`DiffStatus::SkippedSymlink`], and [`DiffStatus::Same`] always plan [`SyncOp::Skip`].
//! * Destructive operations ([`SyncOp::DeleteRemote`], [`SyncOp::DeleteLocal`]) are ONLY emitted
//!   in Mirror modes when `allow_deletes == true` AND the scan is neither truncated nor incomplete,
//!   and are ordered deepest-first (children before parent directories) so non-recursive directory
//!   removal can never wipe unchecked descendants.
//! * All relative paths use forward slashes and are validated against traversal (`..`), absolute
//!   paths, drive prefixes, backslashes, and NUL bytes; local-filesystem safety rules
//!   ([`LocalNameRules`]) catch case/Unicode-folding collisions and unsafe Windows names upfront.

use super::client::SftpClient;
use super::error::SftpError;
use super::localfs;
use super::path::{
    LocalNameRules, RemotePath, check_remote_name, fold_key, join_local, sanitize_component,
};
use super::queue::{EndpointId, Location, TransferSpec};
use super::transfer::{ConflictPolicy, DestExpect, SymlinkPolicy, TransferOptions};
use super::wire::FileType;
use crate::ssh::Untrusted;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::watch;

/// Cooperative cancellation token for directory comparison scans and sync operations.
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

struct CancelOnDrop(CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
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
    /// Local filesystem naming rules used to detect case/Unicode collisions and unsafe local names.
    pub local_rules: LocalNameRules,
}

impl Default for CompareOptions {
    fn default() -> Self {
        Self {
            mtime_tolerance_secs: 2,
            include_hidden: false,
            max_depth: 16,
            max_entries: 20_000,
            local_rules: LocalNameRules::native(),
        }
    }
}

/// Metadata collected for a regular file or directory during a scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryMeta {
    pub is_dir: bool,
    pub size: u64,
    /// False when the server's listing did not say (`size` is then 0 and means nothing).
    pub size_known: bool,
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
    /// Multiple paths collide under the local filesystem's case or Unicode-normalisation rules.
    NameConflict,
    /// A path segment cannot be written safely on the local filesystem (e.g., Windows reserved
    /// device name, forbidden character, ADS colon, trailing dot/space, or 8.3 short alias).
    UnsafeLocalName,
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
    /// True when `max_depth` or `max_entries` cut off scanning on either side.
    pub truncated: bool,
    /// True when any subdirectory or entry could not be listed, opened, `lstat`'d, or decoded.
    pub incomplete: bool,
    /// Count of unreadable/skipped subdirectories or entries encountered during scanning.
    pub skipped_errors: usize,
    pub local_root: PathBuf,
    pub remote_root: RemotePath,
    pub scanned_local: usize,
    pub scanned_remote: usize,
}

impl CompareResult {
    /// Mirror deletes are permitted ONLY when the scan saw both trees completely without
    /// hitting depth/entry limits or skipping unreadable entries.
    pub fn allows_mirror_deletes(&self) -> bool {
        !self.truncated && !self.incomplete
    }
}

/// Synchronization direction / strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncDirection {
    /// Upload `OnlyLocal`, `LocalNewer`, and `SizeDiffers` to remote.
    UploadChanges,
    /// Download `OnlyRemote`, `RemoteNewer`, and `SizeDiffers` to local.
    DownloadChanges,
    /// Upload `OnlyLocal`/`LocalNewer`, download `OnlyRemote`/`RemoteNewer`;
    /// `SizeDiffers` and conflicts default to `Skip` so the user decides.
    TwoWayNewest,
    /// `UploadChanges` plus `DeleteRemote` for `OnlyRemote` ONLY when `allow_deletes == true`
    /// and the scan is complete.
    MirrorToRemote,
    /// `DownloadChanges` plus `DeleteLocal` for `OnlyLocal` ONLY when `allow_deletes == true`
    /// and the scan is complete.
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

/// One planned synchronization step produced by [`plan_sync`] / [`plan_sync_result`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedAction {
    pub rel_path: String,
    pub op: SyncOp,
    pub is_dir: bool,
    pub bytes: u64,
    pub status: DiffStatus,
    /// What the scan saw at the path this action deletes (size and mtime), so the delete can
    /// skip an item that changed since. `None` for actions that delete nothing.
    pub scanned: Option<EntryMeta>,
    /// What the scan saw at the destination of a file copy (nothing, or size and mtime), so the
    /// copy only replaces exactly that. None for actions that copy no file.
    pub dest_scanned: Option<DestExpect>,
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

/// True when every segment of `rel_path` passes `validate_rel_path` AND is unchanged by
/// [`sanitize_component`] under `rules` (catching Windows reserved device names, forbidden
/// characters, nested colons/ADS, trailing dots/spaces, 8.3 short aliases, control/bidi chars,
/// and overlong components).
pub fn is_safe_local_rel_path(rel_path: &str, rules: LocalNameRules) -> bool {
    if validate_rel_path(rel_path).is_err() {
        return false;
    }
    rel_path
        .split('/')
        .all(|seg| matches!(sanitize_component(seg.as_bytes(), rules), Ok(clean) if !clean.changed))
}

fn folded_rel_path(rel_path: &str, rules: LocalNameRules) -> String {
    let mut out = String::with_capacity(rel_path.len());
    for (i, seg) in rel_path.split('/').enumerate() {
        if i > 0 {
            out.push('/');
        }
        out.push_str(&fold_key(seg, rules));
    }
    out
}

fn join_local_rel(
    root: &Path,
    rel_path: &str,
    rules: LocalNameRules,
) -> Result<PathBuf, SftpError> {
    if !is_safe_local_rel_path(rel_path, rules) {
        return Err(SftpError::InvalidName {
            name: Untrusted::line(rel_path, 200),
            reason: "relative path is not safe on the local file system",
        });
    }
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
/// Case/Unicode-folding collisions under `opts.local_rules` are marked [`DiffStatus::NameConflict`],
/// and paths unsafe for the local filesystem are marked [`DiffStatus::UnsafeLocalName`].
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

    // Detect case-folded / Unicode-normalisation collisions across both sides and ancestor dirs.
    let mut colliding_folded: HashSet<String> = HashSet::new();
    if opts.local_rules.case_insensitive || opts.local_rules.unicode_insensitive {
        let mut by_folded: HashMap<String, BTreeSet<&str>> = HashMap::new();
        for &k in &keys {
            // Record the path itself and every ancestor prefix so a colliding parent directory
            // (`Dir` vs `dir`) also protects all descendants below it.
            for (i, b) in k.bytes().enumerate() {
                if b == b'/' {
                    let prefix = &k[..i];
                    by_folded
                        .entry(folded_rel_path(prefix, opts.local_rules))
                        .or_default()
                        .insert(prefix);
                }
            }
            by_folded
                .entry(folded_rel_path(k, opts.local_rules))
                .or_default()
                .insert(k);
        }
        for (folded, spellings) in by_folded {
            if spellings.len() > 1 {
                colliding_folded.insert(folded);
            }
        }
    }

    let is_colliding = |k: &str| -> bool {
        if colliding_folded.is_empty() {
            return false;
        }
        for (i, b) in k.bytes().enumerate() {
            if b == b'/' && colliding_folded.contains(&folded_rel_path(&k[..i], opts.local_rules)) {
                return true;
            }
        }
        colliding_folded.contains(&folded_rel_path(k, opts.local_rules))
    };

    let mut out = Vec::with_capacity(keys.len());
    for key in keys {
        let l = local.get(key).copied();
        let r = remote.get(key).copied();
        let status =
            if l.is_some_and(ScannedEntry::is_symlink) || r.is_some_and(ScannedEntry::is_symlink) {
                DiffStatus::SkippedSymlink
            } else if !is_safe_local_rel_path(key, opts.local_rules) {
                DiffStatus::UnsafeLocalName
            } else if is_colliding(key) {
                DiffStatus::NameConflict
            } else {
                classify_meta(
                    l.and_then(ScannedEntry::meta),
                    r.and_then(ScannedEntry::meta),
                    opts.mtime_tolerance_secs,
                )
            };
        out.push(DiffEntry {
            rel_path: key.to_string(),
            local: l.and_then(ScannedEntry::meta),
            remote: r.and_then(ScannedEntry::meta),
            status,
        });
    }
    out
}

fn classify_meta(
    local: Option<EntryMeta>,
    remote: Option<EntryMeta>,
    mtime_tolerance_secs: u64,
) -> DiffStatus {
    match (local, remote) {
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

/// Produce an execution-ordered sync plan from a [`CompareResult`], forcing `allow_deletes = false`
/// whenever the scan was truncated or incomplete.
pub fn plan_sync_result(
    result: &CompareResult,
    direction: SyncDirection,
    allow_deletes: bool,
) -> Vec<PlannedAction> {
    let safe_deletes = allow_deletes && result.allows_mirror_deletes();
    plan_sync(&result.entries, direction, safe_deletes)
}

/// What a scan saw at a copy's destination, as the stamp the transfer checks.
fn dest_expect(seen: Option<EntryMeta>) -> DestExpect {
    match seen {
        None => DestExpect::Absent,
        Some(m) => DestExpect::File {
            size: m.size_known.then_some(m.size),
            mtime_secs: m.mtime_secs,
        },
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
            DiffStatus::TypeConflict
            | DiffStatus::NameConflict
            | DiffStatus::UnsafeLocalName
            | DiffStatus::SkippedSymlink
            | DiffStatus::Same => SyncOp::Skip,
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
            scanned: match op {
                SyncOp::DeleteLocal => entry.local,
                SyncOp::DeleteRemote => entry.remote,
                _ => None,
            },
            dest_scanned: if is_dir {
                None
            } else {
                match op {
                    SyncOp::Upload => Some(dest_expect(entry.remote)),
                    SyncOp::Download => Some(dest_expect(entry.local)),
                    _ => None,
                }
            },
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
/// * local paths to delete (deepest-first, validated against traversal and `base_opts.name_rules`).
///
/// Any action with an invalid or locally unsafe relative path is rejected. Directory transfer
/// actions are not turned into recursive `TransferSpec`s (so unchecked children inside a directory
/// are never copied implicitly); use [`build_mkdir_targets`] / [`local_mkdir_rel`] to create
/// checked empty directories.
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

    let rules = base_opts.name_rules;
    let mut overwrite_opts = base_opts.clone();
    overwrite_opts.conflict = ConflictPolicy::Overwrite;
    overwrite_opts.resolver = None;
    overwrite_opts.symlinks = SymlinkPolicy::Skip;
    overwrite_opts.follow_top_level_symlink = false;

    for action in actions {
        match action.op {
            SyncOp::Upload if !action.is_dir => {
                let (Ok(local_p), Ok(remote_p)) = (
                    join_local_rel(local_root, &action.rel_path, rules),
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
                        options: TransferOptions {
                            expect_destination: action.dest_scanned,
                            ..overwrite_opts.clone()
                        },
                        priority: 0,
                    },
                ));
            }
            SyncOp::Download if !action.is_dir => {
                let (Ok(local_p), Ok(remote_p)) = (
                    join_local_rel(local_root, &action.rel_path, rules),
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
                        options: TransferOptions {
                            expect_destination: action.dest_scanned,
                            ..overwrite_opts.clone()
                        },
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
                let Ok(local_p) = join_local_rel(local_root, &action.rel_path, rules) else {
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
    let rules = LocalNameRules::native();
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
                if let Ok(lp) = join_local_rel(local_root, &action.rel_path, rules) {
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

/// Create `rel_path` (and any missing parents) beneath `root` using `localfs::Dir`, stepping
/// component-by-component with `open_child` so symbolic links and Windows reparse points/junctions
/// below `root` are NEVER traversed.
pub fn local_mkdir_rel(root: &Path, rel_path: &str) -> io::Result<()> {
    if !is_safe_local_rel_path(rel_path, LocalNameRules::native()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unsafe or invalid relative path",
        ));
    }
    let mut cur = localfs::Dir::open_root(root)?;
    for seg in rel_path.split('/') {
        let os = OsStr::new(seg);
        match cur.lstat(os)? {
            Some(m) if m.kind == localfs::Kind::Dir => {
                cur = cur.open_child(os)?;
            }
            Some(m) if m.kind == localfs::Kind::Symlink => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing to traverse a symbolic link",
                ));
            }
            Some(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "a file exists at this path",
                ));
            }
            None => {
                match cur.mkdir(os) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e),
                }
                cur = cur.open_child(os)?;
            }
        }
    }
    Ok(())
}

/// Remove a single file or empty directory at `rel_path` beneath `root` using `localfs::Dir`,
/// stepping through parent directories with `open_child` (never following symlinks or Windows
/// reparse points/junctions) and refusing to remove symlinks.
///
/// Returns `Ok(true)` if an item was removed, `Ok(false)` if it was already absent.
pub fn local_remove_rel(root: &Path, rel_path: &str) -> io::Result<bool> {
    Ok(remove_rel_inner(root, rel_path, None)? == RemoveOutcome::Removed)
}

fn remove_rel_inner(
    root: &Path,
    rel_path: &str,
    scanned: Option<&EntryMeta>,
) -> io::Result<RemoveOutcome> {
    if !is_safe_local_rel_path(rel_path, LocalNameRules::native()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unsafe or invalid relative path",
        ));
    }
    let parts: Vec<&str> = rel_path.split('/').collect();
    let Some((&leaf, parents)) = parts.split_last() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty relative path",
        ));
    };
    let mut cur = match localfs::Dir::open_root(root) {
        Ok(d) => d,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(RemoveOutcome::Gone),
        Err(e) => return Err(e),
    };
    for &seg in parents {
        match cur.open_child(OsStr::new(seg)) {
            Ok(next) => cur = next,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(RemoveOutcome::Gone),
            Err(e) => return Err(e),
        }
    }
    let leaf_os = OsStr::new(leaf);
    let Some(meta) = cur.lstat(leaf_os)? else {
        return Ok(RemoveOutcome::Gone);
    };
    let now = match meta.kind {
        localfs::Kind::File => NowKind::File,
        localfs::Kind::Dir => NowKind::Dir,
        _ => NowKind::Other,
    };
    if let Some(scanned) = scanned
        && changed_since_scan(scanned, now, Some(meta.size), meta.mtime.map(i64::from))
    {
        return Ok(RemoveOutcome::SkippedChanged);
    }
    match meta.kind {
        localfs::Kind::Symlink => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refused to delete symbolic link",
        )),
        localfs::Kind::Dir => match cur.remove_dir(leaf_os) {
            Ok(()) => Ok(RemoveOutcome::Removed),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(RemoveOutcome::Gone),
            Err(e) => Err(e),
        },
        _ => match cur.remove_file(leaf_os) {
            Ok(()) => Ok(RemoveOutcome::Removed),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(RemoveOutcome::Gone),
            Err(e) => Err(e),
        },
    }
}

/// True when what is at the path now no longer matches what the scan saw, so a delete planned
/// from the scan must not run: another kind of thing (a folder replaced by a file, a file by a
/// folder or a link), or for a file another size or mtime. A folder that is still a folder is not
/// "changed" (its delete is non-recursive and fails by itself when it still has content).
pub fn changed_since_scan(
    scanned: &EntryMeta,
    now: NowKind,
    size: Option<u64>,
    mtime_secs: Option<i64>,
) -> bool {
    match (scanned.is_dir, now) {
        (true, NowKind::Dir) => false,
        (false, NowKind::File) => size != Some(scanned.size) || mtime_secs != scanned.mtime_secs,
        _ => true,
    }
}

/// What kind of thing is at a path now, for [`changed_since_scan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NowKind {
    File,
    Dir,
    /// A symbolic link or anything else.
    Other,
}

/// Remembers the paths a batch of deletes left alone, so a directory that still holds one of them
/// is skipped quietly instead of failing as "not empty".
#[derive(Debug, Default)]
pub struct KeptTracker {
    kept: Vec<Vec<u8>>,
}

impl KeptTracker {
    pub fn note_kept(&mut self, path: &[u8]) {
        self.kept.push(path.to_vec());
    }

    /// True when a kept path lies below `dir` (`dir` itself does not count).
    pub fn blocks_dir(&self, dir: &[u8]) -> bool {
        self.kept
            .iter()
            .any(|k| k.len() > dir.len() && k.starts_with(dir) && k[dir.len()] == b'/')
    }
}

/// Result of [`local_remove_batch`].
#[derive(Debug, Default)]
pub struct LocalRemoveBatch {
    pub removed: usize,
    pub skipped_changed: usize,
    pub errors: Vec<(String, io::Error)>,
}

/// Remove `items` (deepest first, each with what the scan saw) under `root`. An item that changed
/// since the scan is left alone, and so is a directory that still holds one.
pub fn local_remove_batch(
    root: &Path,
    items: Vec<(String, Option<EntryMeta>)>,
    cancelled: impl Fn() -> bool,
) -> LocalRemoveBatch {
    let mut out = LocalRemoveBatch::default();
    let mut kept = KeptTracker::default();
    for (rel, scanned) in items {
        if cancelled() {
            break;
        }
        if kept.blocks_dir(rel.as_bytes()) {
            kept.note_kept(rel.as_bytes());
            continue;
        }
        match local_remove_rel_checked(root, &rel, scanned.as_ref()) {
            Ok(RemoveOutcome::Removed) => out.removed += 1,
            Ok(RemoveOutcome::Gone) => {}
            Ok(RemoveOutcome::SkippedChanged) => {
                out.skipped_changed += 1;
                kept.note_kept(rel.as_bytes());
            }
            Err(e) => out.errors.push((rel, e)),
        }
    }
    out
}

/// What the scan saw at each remote path the actions delete, for [`changed_since_scan`] right
/// before the delete runs. Paths that fail validation are left out (they are never deleted).
pub fn remote_delete_scans(
    actions: &[PlannedAction],
    remote_root: &RemotePath,
) -> std::collections::HashMap<RemotePath, EntryMeta> {
    actions
        .iter()
        .filter(|a| a.op == SyncOp::DeleteRemote)
        .filter_map(|a| {
            let meta = a.scanned?;
            Some((join_remote_rel(remote_root, &a.rel_path).ok()?, meta))
        })
        .collect()
}

/// What [`local_remove_rel_checked`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoveOutcome {
    Removed,
    /// Nothing was there.
    Gone,
    /// The item changed since the scan; it was left alone.
    SkippedChanged,
}

/// [`local_remove_rel`], but an item whose size or mtime differs from `scanned` is left alone.
pub fn local_remove_rel_checked(
    root: &Path,
    rel_path: &str,
    scanned: Option<&EntryMeta>,
) -> io::Result<RemoveOutcome> {
    remove_rel_inner(root, rel_path, scanned)
}

/// Compare a local directory against a remote SFTP directory asynchronously.
///
/// The local walk runs on Tokio's blocking pool via `localfs` so the async executor is never
/// blocked; the remote walk uses `client.read_dir` and `lstat`. Neither side ever follows
/// symlinks. A child cancellation guard ensures that an early error on either side (or dropping
/// the future) cancels the blocking local walk immediately.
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

    let scan_cancel = CancellationToken::new();
    let _cancel_guard = CancelOnDrop(scan_cancel.clone());

    let local_fut = walk_local(local_root.to_path_buf(), opts.clone(), scan_cancel.clone());
    let remote_fut = walk_remote(client, remote_root, opts, &scan_cancel);

    let (local_scan, remote_scan) = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            scan_cancel.cancel();
            return Err(SftpError::Cancelled);
        }
        res = async { tokio::try_join!(local_fut, remote_fut) } => match res {
            Ok(pair) => pair,
            Err(e) => {
                scan_cancel.cancel();
                return Err(e);
            }
        }
    };

    if cancel.is_cancelled() {
        return Err(SftpError::Cancelled);
    }

    let entries = diff_maps(local_scan.entries, remote_scan.entries, opts);
    let skipped_errors = local_scan
        .skipped_errors
        .saturating_add(remote_scan.skipped_errors);
    Ok(CompareResult {
        entries,
        truncated: local_scan.truncated || remote_scan.truncated,
        incomplete: local_scan.incomplete || remote_scan.incomplete || skipped_errors > 0,
        skipped_errors,
        local_root: local_root.to_path_buf(),
        remote_root: remote_root.clone(),
        scanned_local: local_scan.scanned,
        scanned_remote: remote_scan.scanned,
    })
}

struct WalkScan {
    entries: BTreeMap<String, ScannedEntry>,
    truncated: bool,
    incomplete: bool,
    skipped_errors: usize,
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
    Io(io::Error),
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
    let mut incomplete = false;
    let mut skipped_errors = 0usize;

    let mut stack: Vec<(localfs::Dir, String, usize)> = vec![(root_dir, String::new(), 0)];

    while let Some((dir, prefix, depth)) = stack.pop() {
        if cancel.is_cancelled() {
            return Err(LocalWalkErr::Cancelled);
        }
        let mut iter = match dir.list() {
            Ok(it) => it,
            Err(e) if depth == 0 => return Err(LocalWalkErr::Io(e)),
            Err(_) => {
                incomplete = true;
                skipped_errors = skipped_errors.saturating_add(1);
                continue;
            }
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
                Err(_) => {
                    incomplete = true;
                    skipped_errors = skipped_errors.saturating_add(1);
                    break;
                }
            };
            for (os_name, meta) in batch {
                let Some(name) = os_name.to_str() else {
                    incomplete = true;
                    skipped_errors = skipped_errors.saturating_add(1);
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
                    incomplete = true;
                    skipped_errors = skipped_errors.saturating_add(1);
                    continue;
                }
                if scanned >= opts.max_entries {
                    truncated = true;
                    return Ok(WalkScan {
                        entries,
                        truncated,
                        incomplete,
                        skipped_errors,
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
                                size_known: true,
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
                                size_known: true,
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
            match dir.open_child(&os_name) {
                Ok(child) => stack.push((child, rel, depth + 1)),
                Err(_) => {
                    incomplete = true;
                    skipped_errors = skipped_errors.saturating_add(1);
                }
            }
        }
    }

    Ok(WalkScan {
        entries,
        truncated,
        incomplete,
        skipped_errors,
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
    let mut incomplete = false;
    let mut skipped_errors = 0usize;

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
            Err(_) => {
                incomplete = true;
                skipped_errors = skipped_errors.saturating_add(1);
                continue;
            }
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
                Err(_) => {
                    incomplete = true;
                    skipped_errors = skipped_errors.saturating_add(1);
                    break;
                }
            };

            for item in batch {
                let raw = item.name.as_bytes();
                if check_remote_name(raw).is_err() {
                    incomplete = true;
                    skipped_errors = skipped_errors.saturating_add(1);
                    continue;
                }
                let Ok(name) = std::str::from_utf8(raw) else {
                    incomplete = true;
                    skipped_errors = skipped_errors.saturating_add(1);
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
                    incomplete = true;
                    skipped_errors = skipped_errors.saturating_add(1);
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
                        Err(_) => {
                            incomplete = true;
                            skipped_errors = skipped_errors.saturating_add(1);
                            continue;
                        }
                    }
                }

                if attrs.is_symlink() || ft == FileType::Symlink {
                    entries.insert(rel, ScannedEntry::Symlink);
                } else if ft == FileType::Dir {
                    entries.insert(
                        rel.clone(),
                        ScannedEntry::Meta(EntryMeta {
                            size_known: true,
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
                            size_known: attrs.size.is_some(),
                            mtime_secs: attrs.mtime.map(i64::from),
                        }),
                    );
                }
            }

            if hit_cap {
                break;
            }
        }

        let rejected = rd.rejected().0;
        if rejected > 0 {
            incomplete = true;
            skipped_errors = skipped_errors.saturating_add(rejected);
        }
        rd.close().await;
        if hit_cap {
            return Ok(WalkScan {
                entries,
                truncated,
                incomplete,
                skipped_errors,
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
        incomplete,
        skipped_errors,
        scanned,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(size: u64, mtime_secs: Option<i64>) -> ScannedEntry {
        ScannedEntry::Meta(EntryMeta {
            size_known: true,
            is_dir: false,
            size,
            mtime_secs,
        })
    }

    fn dir(mtime_secs: Option<i64>) -> ScannedEntry {
        ScannedEntry::Meta(EntryMeta {
            size_known: true,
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

        let opts = CompareOptions {
            local_rules: LocalNameRules::UNIX,
            ..CompareOptions::default()
        };
        let diff = diff_maps(local, remote, &opts);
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
            local_rules: LocalNameRules::UNIX,
            ..CompareOptions::default()
        };
        let mut local = BTreeMap::new();
        let mut remote = BTreeMap::new();

        local.insert("eq_same_size.txt".into(), file(10, Some(102)));
        remote.insert("eq_same_size.txt".into(), file(10, Some(100)));

        local.insert("eq_diff_size.txt".into(), file(10, Some(102)));
        remote.insert("eq_diff_size.txt".into(), file(11, Some(100)));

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

    #[test]
    fn diff_maps_flags_case_and_unicode_collisions_as_name_conflict() {
        // Case-insensitive (Windows/NTFS): Foo.txt vs foo.txt must NEVER pair Download + DeleteLocal.
        let mut local = BTreeMap::new();
        let mut remote = BTreeMap::new();
        local.insert("Foo.txt".into(), file(10, Some(100)));
        remote.insert("foo.txt".into(), file(20, Some(200)));
        // Multiple remote files colliding under local rules.
        remote.insert("README".into(), file(5, Some(100)));
        remote.insert("readme".into(), file(6, Some(100)));
        // Colliding parent directories protect descendants too.
        local.insert("Dir".into(), dir(Some(100)));
        local.insert("Dir/a.txt".into(), file(1, Some(100)));
        remote.insert("dir".into(), dir(Some(100)));
        remote.insert("dir/b.txt".into(), file(2, Some(100)));
        // Unrelated file remains unaffected.
        remote.insert("safe.txt".into(), file(3, Some(100)));

        let win_opts = CompareOptions {
            local_rules: LocalNameRules::WINDOWS,
            ..CompareOptions::default()
        };
        let diff = diff_maps(local, remote, &win_opts);
        let by_path: BTreeMap<&str, DiffStatus> = diff
            .iter()
            .map(|e| (e.rel_path.as_str(), e.status))
            .collect();

        for colliding in [
            "Foo.txt",
            "foo.txt",
            "README",
            "readme",
            "Dir",
            "Dir/a.txt",
            "dir",
            "dir/b.txt",
        ] {
            assert_eq!(
                by_path[colliding],
                DiffStatus::NameConflict,
                "{colliding} must be NameConflict"
            );
        }
        assert_eq!(by_path["safe.txt"], DiffStatus::OnlyRemote);

        // Even MirrorToLocal with allow_deletes=true skips every NameConflict!
        for act in plan_sync(&diff, SyncDirection::MirrorToLocal, true) {
            if act.rel_path == "safe.txt" {
                assert_eq!(act.op, SyncOp::Download);
            } else {
                assert_eq!(act.op, SyncOp::Skip, "{} must plan Skip", act.rel_path);
            }
        }

        // macOS NFC vs NFD collision.
        let mut mac_local = BTreeMap::new();
        let mut mac_remote = BTreeMap::new();
        mac_local.insert("\u{00E9}t\u{00E9}.txt".into(), file(10, Some(100)));
        mac_remote.insert("e\u{0301}te\u{0301}.txt".into(), file(10, Some(200)));
        let mac_opts = CompareOptions {
            local_rules: LocalNameRules::MACOS,
            ..CompareOptions::default()
        };
        let mac_diff = diff_maps(mac_local, mac_remote, &mac_opts);
        assert_eq!(mac_diff.len(), 2);
        assert!(
            mac_diff
                .iter()
                .all(|e| e.status == DiffStatus::NameConflict)
        );
    }

    #[test]
    fn diff_maps_flags_windows_unsafe_local_names_as_skip() {
        let bad_names = [
            "CON",
            "NUL.txt",
            "dir/C:foo",
            "dir/file:ads",
            "foo.",
            "bar ",
            "a<b",
            "REPORT~1.TXT",
        ];
        let mut remote = BTreeMap::new();
        for n in bad_names {
            remote.insert(n.to_string(), file(10, Some(100)));
        }
        remote.insert("ok/clean.txt".into(), file(10, Some(100)));

        let win_opts = CompareOptions {
            local_rules: LocalNameRules::WINDOWS,
            ..CompareOptions::default()
        };
        let diff = diff_maps(BTreeMap::new(), remote, &win_opts);
        let by_path: BTreeMap<&str, DiffStatus> = diff
            .iter()
            .map(|e| (e.rel_path.as_str(), e.status))
            .collect();

        for n in bad_names {
            assert_eq!(
                by_path.get(n),
                Some(&DiffStatus::UnsafeLocalName),
                "{n} must be classified as UnsafeLocalName"
            );
        }
        assert_eq!(by_path["ok/clean.txt"], DiffStatus::OnlyRemote);

        // All UnsafeLocalName rows plan Skip in every mode.
        for dir_mode in SyncDirection::ALL {
            for act in plan_sync(&diff, dir_mode, true) {
                if act.rel_path != "ok/clean.txt" {
                    assert_eq!(
                        act.op,
                        SyncOp::Skip,
                        "{} must plan Skip in {dir_mode:?}",
                        act.rel_path
                    );
                }
            }
        }
    }

    #[test]
    fn plan_sync_result_blocks_mirror_deletes_on_truncated_or_incomplete_scans() {
        let mut local = BTreeMap::new();
        let mut remote = BTreeMap::new();
        local.insert("only_local.txt".into(), file(10, Some(100)));
        remote.insert("only_remote.txt".into(), file(20, Some(100)));
        let entries = diff_maps(local, remote, &CompareOptions::default());

        let base = CompareResult {
            entries,
            truncated: false,
            incomplete: false,
            skipped_errors: 0,
            local_root: PathBuf::from("local"),
            remote_root: RemotePath::from("/remote"),
            scanned_local: 1,
            scanned_remote: 1,
        };

        // Complete scan allows mirror deletes when allow_deletes == true.
        assert!(base.allows_mirror_deletes());
        let ok_remote = plan_sync_result(&base, SyncDirection::MirrorToRemote, true);
        assert!(ok_remote.iter().any(|a| a.op == SyncOp::DeleteRemote));
        let ok_local = plan_sync_result(&base, SyncDirection::MirrorToLocal, true);
        assert!(ok_local.iter().any(|a| a.op == SyncOp::DeleteLocal));

        // Truncated scan forces ZERO deletes even with allow_deletes == true.
        let truncated = CompareResult {
            truncated: true,
            ..base.clone()
        };
        assert!(!truncated.allows_mirror_deletes());
        for dir_mode in [SyncDirection::MirrorToRemote, SyncDirection::MirrorToLocal] {
            let plan = plan_sync_result(&truncated, dir_mode, true);
            assert!(
                !plan
                    .iter()
                    .any(|a| matches!(a.op, SyncOp::DeleteRemote | SyncOp::DeleteLocal)),
                "truncated scan must never emit deletes in {dir_mode:?}"
            );
        }

        // Incomplete scan forces ZERO deletes even with allow_deletes == true.
        let incomplete = CompareResult {
            incomplete: true,
            skipped_errors: 1,
            ..base
        };
        assert!(!incomplete.allows_mirror_deletes());
        for dir_mode in [SyncDirection::MirrorToRemote, SyncDirection::MirrorToLocal] {
            let plan = plan_sync_result(&incomplete, dir_mode, true);
            assert!(
                !plan
                    .iter()
                    .any(|a| matches!(a.op, SyncOp::DeleteRemote | SyncOp::DeleteLocal)),
                "incomplete scan must never emit deletes in {dir_mode:?}"
            );
        }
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
        diff_maps(
            local,
            remote,
            &CompareOptions {
                local_rules: LocalNameRules::UNIX,
                ..CompareOptions::default()
            },
        )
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

        let m_no = ops_of(SyncDirection::MirrorToRemote, false);
        assert_eq!(m_no["only_local.txt"], SyncOp::Upload);
        assert_eq!(m_no["local_newer.txt"], SyncOp::Upload);
        assert_eq!(m_no["size_diff.txt"], SyncOp::Upload);
        assert_eq!(m_no["only_remote.txt"], SyncOp::Skip);
        assert_eq!(m_no["conflict"], SyncOp::Skip);
        assert_eq!(m_no["sym"], SyncOp::Skip);

        let m_yes = ops_of(SyncDirection::MirrorToRemote, true);
        assert_eq!(m_yes["only_local.txt"], SyncOp::Upload);
        assert_eq!(m_yes["only_remote.txt"], SyncOp::DeleteRemote);
        assert_eq!(m_yes["remote_newer.txt"], SyncOp::Skip);
        assert_eq!(m_yes["conflict"], SyncOp::Skip);
        assert_eq!(m_yes["sym"], SyncOp::Skip);

        let l_no = ops_of(SyncDirection::MirrorToLocal, false);
        assert_eq!(l_no["only_remote.txt"], SyncOp::Download);
        assert_eq!(l_no["only_local.txt"], SyncOp::Skip);
        assert_eq!(l_no["conflict"], SyncOp::Skip);
        assert_eq!(l_no["sym"], SyncOp::Skip);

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

    fn scanned_file(size: u64, mtime: i64) -> EntryMeta {
        EntryMeta {
            size_known: true,
            is_dir: false,
            size,
            mtime_secs: Some(mtime),
        }
    }

    #[test]
    fn planned_deletes_carry_what_the_scan_saw() {
        let meta = scanned_file(7, 1_700_000_000);
        let entries = vec![
            DiffEntry {
                rel_path: "gone.txt".into(),
                local: None,
                remote: Some(meta),
                status: DiffStatus::OnlyRemote,
            },
            DiffEntry {
                rel_path: "stale.txt".into(),
                local: Some(meta),
                remote: None,
                status: DiffStatus::OnlyLocal,
            },
        ];
        let plan = plan_sync(&entries, SyncDirection::MirrorToRemote, true);
        let del = plan.iter().find(|a| a.rel_path == "gone.txt").unwrap();
        assert_eq!(del.op, SyncOp::DeleteRemote);
        assert_eq!(del.scanned, Some(meta));
        let plan = plan_sync(&entries, SyncDirection::MirrorToLocal, true);
        let del = plan.iter().find(|a| a.rel_path == "stale.txt").unwrap();
        assert_eq!(del.op, SyncOp::DeleteLocal);
        assert_eq!(del.scanned, Some(meta));
    }

    #[test]
    fn planned_copies_carry_the_destination_the_scan_saw() {
        let (l, r) = (scanned_file(7, 100), scanned_file(9, 50));
        let entries = vec![
            DiffEntry {
                rel_path: "new.txt".into(),
                local: Some(l),
                remote: None,
                status: DiffStatus::OnlyLocal,
            },
            DiffEntry {
                rel_path: "newer.txt".into(),
                local: Some(l),
                remote: Some(r),
                status: DiffStatus::LocalNewer,
            },
            DiffEntry {
                rel_path: "down.txt".into(),
                local: Some(l),
                remote: Some(r),
                status: DiffStatus::RemoteNewer,
            },
        ];
        let up = plan_sync(&entries, SyncDirection::UploadChanges, false);
        let new = up.iter().find(|a| a.rel_path == "new.txt").unwrap();
        assert_eq!(new.dest_scanned, Some(DestExpect::Absent));
        let newer = up.iter().find(|a| a.rel_path == "newer.txt").unwrap();
        assert_eq!(
            newer.dest_scanned,
            Some(DestExpect::File {
                size: Some(9),
                mtime_secs: Some(50)
            })
        );
        let down = plan_sync(&entries, SyncDirection::DownloadChanges, false);
        let d = down.iter().find(|a| a.rel_path == "down.txt").unwrap();
        assert_eq!(
            d.dest_scanned,
            Some(DestExpect::File {
                size: Some(7),
                mtime_secs: Some(100)
            })
        );
        // A delete or a skip has no destination to protect.
        let mirror = plan_sync(&entries, SyncDirection::MirrorToRemote, true);
        assert!(
            mirror
                .iter()
                .filter(|a| !matches!(a.op, SyncOp::Upload))
                .all(|a| a.dest_scanned.is_none())
        );
    }

    #[test]
    fn sync_copy_specs_carry_the_destination_stamp_into_their_options() {
        let stamp = DestExpect::File {
            size: Some(9),
            mtime_secs: Some(50),
        };
        let copy = |rel: &str, op| PlannedAction {
            rel_path: rel.into(),
            op,
            is_dir: false,
            bytes: 1,
            status: DiffStatus::LocalNewer,
            scanned: None,
            dest_scanned: Some(stamp),
        };
        let actions = vec![
            copy("up.txt", SyncOp::Upload),
            copy("down.txt", SyncOp::Download),
        ];
        let (specs, _, _) = build_transfer_specs(
            &actions,
            &PathBuf::from("local_root"),
            &RemotePath::from("/srv/root"),
            EndpointId(7),
            &TransferOptions::default(),
        );
        assert_eq!(specs.len(), 2);
        assert!(
            specs
                .iter()
                .all(|s| s.options.expect_destination == Some(stamp))
        );
    }

    #[test]
    fn changed_since_scan_compares_size_and_mtime_of_files_only() {
        let m = scanned_file(7, 100);
        assert!(!changed_since_scan(&m, NowKind::File, Some(7), Some(100)));
        assert!(changed_since_scan(&m, NowKind::File, Some(8), Some(100)));
        assert!(changed_since_scan(&m, NowKind::File, Some(7), Some(101)));
        assert!(changed_since_scan(&m, NowKind::File, None, Some(100)));
        let dir = EntryMeta {
            size_known: true,
            is_dir: true,
            size: 0,
            mtime_secs: Some(100),
        };
        assert!(!changed_since_scan(
            &dir,
            NowKind::Dir,
            Some(4096),
            Some(999)
        ));
    }

    #[test]
    fn a_local_file_changed_since_the_scan_survives_its_planned_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let f = root.join("victim.txt");
        std::fs::write(&f, b"old").unwrap();
        let md = std::fs::metadata(&f).unwrap();
        let mtime = md
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let scanned = EntryMeta {
            size_known: true,
            is_dir: false,
            size: md.len(),
            mtime_secs: Some(mtime),
        };
        // Changed after the scan: longer content.
        std::fs::write(&f, b"new and longer content").unwrap();
        let out = local_remove_rel_checked(&root, "victim.txt", Some(&scanned)).unwrap();
        assert_eq!(out, RemoveOutcome::SkippedChanged);
        assert!(f.exists(), "a file changed after the scan was deleted");

        // Unchanged since a fresh look: removed.
        let md = std::fs::metadata(&f).unwrap();
        let fresh = EntryMeta {
            size_known: true,
            is_dir: false,
            size: md.len(),
            mtime_secs: md
                .modified()
                .unwrap()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|d| d.as_secs() as i64),
        };
        let out = local_remove_rel_checked(&root, "victim.txt", Some(&fresh)).unwrap();
        assert_eq!(out, RemoveOutcome::Removed);
        assert!(!f.exists());
    }

    #[test]
    fn a_kind_change_since_the_scan_counts_as_changed() {
        let dir = EntryMeta {
            size_known: true,
            is_dir: true,
            size: 0,
            mtime_secs: Some(100),
        };
        let file = scanned_file(7, 100);
        assert!(!changed_since_scan(&dir, NowKind::Dir, Some(0), Some(999)));
        assert!(changed_since_scan(&dir, NowKind::File, Some(7), Some(100)));
        assert!(changed_since_scan(&dir, NowKind::Other, None, None));
        assert!(changed_since_scan(&file, NowKind::Dir, Some(7), Some(100)));
        assert!(changed_since_scan(
            &file,
            NowKind::Other,
            Some(7),
            Some(100)
        ));
        assert!(!changed_since_scan(
            &file,
            NowKind::File,
            Some(7),
            Some(100)
        ));
    }

    #[test]
    fn a_folder_replaced_by_a_file_since_the_scan_is_not_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let f = root.join("was_a_folder");
        std::fs::write(&f, b"precious").unwrap();
        let md = std::fs::metadata(&f).unwrap();
        let scanned_dir = EntryMeta {
            size_known: true,
            is_dir: true,
            size: 0,
            mtime_secs: md
                .modified()
                .unwrap()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|d| d.as_secs() as i64),
        };
        let out = local_remove_rel_checked(&root, "was_a_folder", Some(&scanned_dir)).unwrap();
        assert_eq!(out, RemoveOutcome::SkippedChanged);
        assert_eq!(std::fs::read(&f).unwrap(), b"precious");
    }

    #[test]
    fn a_folder_that_keeps_a_changed_child_is_skipped_without_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        std::fs::create_dir(root.join("d")).unwrap();
        let child = root.join("d").join("c.txt");
        std::fs::write(&child, b"old").unwrap();
        let md = std::fs::metadata(&child).unwrap();
        let child_scan = EntryMeta {
            size_known: true,
            is_dir: false,
            size: md.len(),
            mtime_secs: md
                .modified()
                .unwrap()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|d| d.as_secs() as i64),
        };
        let dir_scan = EntryMeta {
            size_known: true,
            is_dir: true,
            size: 0,
            mtime_secs: None,
        };
        std::fs::write(&child, b"changed after the scan").unwrap();
        let batch = local_remove_batch(
            &root,
            vec![
                ("d/c.txt".to_string(), Some(child_scan)),
                ("d".to_string(), Some(dir_scan)),
            ],
            || false,
        );
        assert_eq!(batch.skipped_changed, 1);
        assert_eq!(batch.removed, 0);
        assert!(
            batch.errors.is_empty(),
            "the folder must not fail as not empty: {:?}",
            batch.errors
        );
        assert!(child.exists());
    }

    #[test]
    fn kept_tracker_blocks_only_folders_above_a_kept_path() {
        let mut k = KeptTracker::default();
        k.note_kept(b"a/b/c.txt");
        assert!(k.blocks_dir(b"a/b"));
        assert!(k.blocks_dir(b"a"));
        assert!(!k.blocks_dir(b"a/b/c.txt"));
        assert!(!k.blocks_dir(b"a/bc"));
        assert!(!k.blocks_dir(b"x"));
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
                scanned: None,
                dest_scanned: None,
            },
            PlannedAction {
                rel_path: "a".into(),
                op: SyncOp::Upload,
                is_dir: true,
                bytes: 0,
                status: DiffStatus::OnlyLocal,
                scanned: None,
                dest_scanned: None,
            },
            PlannedAction {
                rel_path: "down.txt".into(),
                op: SyncOp::Download,
                is_dir: false,
                bytes: 34,
                status: DiffStatus::OnlyRemote,
                scanned: None,
                dest_scanned: None,
            },
            PlannedAction {
                rel_path: "../evil.txt".into(),
                op: SyncOp::Upload,
                is_dir: false,
                bytes: 99,
                status: DiffStatus::OnlyLocal,
                scanned: None,
                dest_scanned: None,
            },
            PlannedAction {
                rel_path: "/abs/evil.txt".into(),
                op: SyncOp::DeleteRemote,
                is_dir: false,
                bytes: 0,
                status: DiffStatus::OnlyRemote,
                scanned: None,
                dest_scanned: None,
            },
            PlannedAction {
                rel_path: "old".into(),
                op: SyncOp::DeleteRemote,
                is_dir: true,
                bytes: 0,
                status: DiffStatus::OnlyRemote,
                scanned: None,
                dest_scanned: None,
            },
            PlannedAction {
                rel_path: "old/child.txt".into(),
                op: SyncOp::DeleteRemote,
                is_dir: false,
                bytes: 5,
                status: DiffStatus::OnlyRemote,
                scanned: None,
                dest_scanned: None,
            },
            PlannedAction {
                rel_path: "local_old".into(),
                op: SyncOp::DeleteLocal,
                is_dir: true,
                bytes: 0,
                status: DiffStatus::OnlyLocal,
                scanned: None,
                dest_scanned: None,
            },
            PlannedAction {
                rel_path: "local_old/nested/f.txt".into(),
                op: SyncOp::DeleteLocal,
                is_dir: false,
                bytes: 5,
                status: DiffStatus::OnlyLocal,
                scanned: None,
                dest_scanned: None,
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

        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].options.conflict, ConflictPolicy::Overwrite);
        assert_eq!(specs[0].options.symlinks, SymlinkPolicy::Skip);
        assert!(!specs[0].options.follow_top_level_symlink);
        assert!(!specs[1].options.follow_top_level_symlink);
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

        assert_eq!(
            remote_dels,
            vec![
                RemotePath::from("/srv/root/old/child.txt"),
                RemotePath::from("/srv/root/old"),
            ]
        );

        assert_eq!(
            local_dels,
            vec![
                local_root.join("local_old").join("nested").join("f.txt"),
                local_root.join("local_old"),
            ]
        );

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

        let cancel = CancellationToken::new();
        let scan = walk_local(
            root.to_path_buf(),
            CompareOptions::default(),
            cancel.clone(),
        )
        .await
        .unwrap();
        assert!(!scan.truncated);
        assert!(!scan.incomplete);
        assert!(scan.entries.contains_key("visible.txt"));
        assert!(scan.entries.contains_key("a/b/c/three.txt"));
        assert!(!scan.entries.contains_key(".hidden"));
        assert!(!scan.entries.contains_key(".hidden_dir"));
        assert!(!scan.entries.contains_key(".hidden_dir/inside.txt"));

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

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let err = walk_local(root.to_path_buf(), CompareOptions::default(), cancelled)
            .await
            .err();
        assert_eq!(err, Some(SftpError::Cancelled));
    }

    #[tokio::test]
    async fn walk_local_and_local_ops_refuse_symlinks_and_windows_junctions() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("precious.txt"), b"keep").unwrap();

        // 1. Always verify `local_mkdir_rel` / `local_remove_rel` traversal & non-recursive safety.
        assert!(local_mkdir_rel(&root, "../escape").is_err());
        assert!(local_mkdir_rel(&root, "/abs").is_err());
        assert!(local_remove_rel(&root, "../outside/precious.txt").is_err());
        assert!(outside.join("precious.txt").exists());

        local_mkdir_rel(&root, "safe/sub").unwrap();
        std::fs::write(root.join("safe/sub/keep.txt"), b"1").unwrap();
        // Removing non-empty parent dir fails without deleting unchecked child!
        assert!(local_remove_rel(&root, "safe/sub").is_err());
        assert!(root.join("safe/sub/keep.txt").exists());
        // Removing child first then parent succeeds.
        assert!(local_remove_rel(&root, "safe/sub/keep.txt").unwrap());
        assert!(local_remove_rel(&root, "safe/sub").unwrap());
        assert!(local_remove_rel(&root, "safe").unwrap());
        assert!(!root.join("safe").exists());

        // 2. Symlink / Windows NTFS junction safety.
        let link_path = root.join("link_dir");
        #[cfg(unix)]
        let linked = {
            std::os::unix::fs::symlink(&outside, &link_path).unwrap();
            true
        };
        #[cfg(windows)]
        let linked = {
            // NTFS directory junctions do not require elevation on standard Windows, though
            // restricted sandboxes may deny FSCTL_SET_REPARSE_POINT.
            let j_ok = std::process::Command::new("cmd")
                .args([
                    "/c",
                    "mklink",
                    "/J",
                    &link_path.to_string_lossy(),
                    &outside.to_string_lossy(),
                ])
                .output()
                .is_ok_and(|o| o.status.success());
            j_ok || std::os::windows::fs::symlink_dir(&outside, &link_path).is_ok()
        };
        if !linked {
            eprintln!("skipped junction check: process lacks privilege to create reparse points");
            return;
        }

        // Walker records it as Symlink and NEVER descends into `outside`.
        let scan = walk_local(
            root.clone(),
            CompareOptions::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(scan.entries.get("link_dir"), Some(&ScannedEntry::Symlink));
        assert!(
            !scan.entries.contains_key("link_dir/precious.txt"),
            "symlink/junction directory must never be descended into"
        );

        // `local_mkdir_rel` refuses to traverse through the link/junction.
        assert!(local_mkdir_rel(&root, "link_dir/escaped").is_err());
        assert!(!outside.join("escaped").exists());

        // `local_remove_rel` refuses to delete the link itself or anything through it.
        assert!(local_remove_rel(&root, "link_dir").is_err());
        assert!(local_remove_rel(&root, "link_dir/precious.txt").is_err());
        assert!(outside.join("precious.txt").exists());
    }

    #[tokio::test]
    async fn cancel_on_drop_cancels_child_token_immediately_on_early_peer_error() {
        let child = CancellationToken::new();
        let observed = child.clone();
        let peer_err = async { Err::<(), SftpError>(SftpError::ConnectionLost("dropped".into())) };
        let slow_walk = {
            let tok = child.clone();
            async move {
                tok.cancelled().await;
                Err::<(), SftpError>(SftpError::Cancelled)
            }
        };

        let res: Result<((), ()), SftpError> = {
            let _guard = CancelOnDrop(child.clone());
            tokio::try_join!(slow_walk, peer_err)
        };
        assert!(matches!(res, Err(SftpError::ConnectionLost(_))));
        assert!(
            observed.is_cancelled(),
            "child token must be cancelled immediately when peer fails"
        );
    }

    #[tokio::test]
    async fn top_level_run_transfer_skips_symlink_when_policy_is_skip() {
        use super::super::engine::run_transfer;
        use super::super::transfer::{ControlToken, FileOutcome, Place, SkipReason};

        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target_dir");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("secret.txt"), b"nope").unwrap();

        let link_path = tmp.path().join("link_src");
        #[cfg(unix)]
        let linked = {
            std::os::unix::fs::symlink(&target, &link_path).unwrap();
            true
        };
        #[cfg(windows)]
        let linked = {
            let j_ok = std::process::Command::new("cmd")
                .args([
                    "/c",
                    "mklink",
                    "/J",
                    &link_path.to_string_lossy(),
                    &target.to_string_lossy(),
                ])
                .output()
                .is_ok_and(|o| o.status.success());
            j_ok || std::os::windows::fs::symlink_dir(&target, &link_path).is_ok()
        };
        if !linked {
            eprintln!("skipped: process lacks privilege to create test symlink/junction");
            return;
        }

        let dst = tmp.path().join("dest");
        let opts = TransferOptions {
            follow_top_level_symlink: false,
            ..TransferOptions::default()
        };
        let res = run_transfer(
            &Place::Local(link_path),
            &Place::Local(dst.clone()),
            opts,
            ControlToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(
            res,
            super::super::engine::TransferResult::File(FileOutcome::Skipped(SkipReason::Symlink))
        );
        assert!(!dst.exists(), "skipped symlink must not create destination");
    }

    #[tokio::test]
    async fn default_transfer_options_follow_top_level_symlink_but_skip_nested_symlinks() {
        use super::super::engine::{TransferResult, run_transfer};
        use super::super::transfer::{ControlToken, Place};

        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target_dir");
        let outside = tmp.path().join("outside_dir");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(target.join("plain.txt"), b"hello").unwrap();
        std::fs::write(outside.join("secret.txt"), b"nope").unwrap();

        let top_link = tmp.path().join("top_link");
        let nested_link = target.join("nested_link");

        #[cfg(unix)]
        let linked = {
            std::os::unix::fs::symlink(&target, &top_link).unwrap();
            std::os::unix::fs::symlink(&outside, &nested_link).unwrap();
            true
        };
        #[cfg(windows)]
        let linked = {
            let mk_j = |link: &Path, dst: &Path| {
                std::process::Command::new("cmd")
                    .args([
                        "/c",
                        "mklink",
                        "/J",
                        &link.to_string_lossy(),
                        &dst.to_string_lossy(),
                    ])
                    .output()
                    .is_ok_and(|o| o.status.success())
                    || std::os::windows::fs::symlink_dir(dst, link).is_ok()
            };
            mk_j(&top_link, &target) && mk_j(&nested_link, &outside)
        };
        if !linked {
            eprintln!("skipped: process lacks privilege to create test symlink/junction");
            return;
        }

        let dst = tmp.path().join("copied");
        let opts = TransferOptions {
            symlinks: SymlinkPolicy::Skip,
            follow_top_level_symlink: true,
            ..TransferOptions::default()
        };
        let res = run_transfer(
            &Place::Local(top_link),
            &Place::Local(dst.clone()),
            opts,
            ControlToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        match res {
            TransferResult::Tree { report, .. } => {
                assert_eq!(report.files_completed, 1);
                assert_eq!(report.files_skipped, 1);
            }
            other => panic!("expected tree transfer following top-level link, got {other:?}"),
        }
        assert_eq!(std::fs::read(dst.join("plain.txt")).unwrap(), b"hello");
        assert!(
            !dst.join("nested_link").exists(),
            "nested symlink inside followed top-level directory must be skipped"
        );
    }
}
