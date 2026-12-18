//! Moving one file: options, conflict handling, resume, atomic replace, and the pipelined
//! pump. Directions are not special-cased: a [`Place`] is a local path or a path on an SFTP
//! session, and a copy is "read from one, write to the other", so upload, download and
//! remote-to-remote copy share every line below.
//!
//! # Memory
//!
//! The pipeline is sized in *bytes in flight* ([`TransferOptions::pipeline_bytes`], default
//! 4 MiB), not in requests: the number of requests is `bytes / chunk` (at most
//! [`TransferOptions::pipeline_depth`]), so a server that only takes 32 KiB requests gets 128
//! of them and a long fat link still fills. The reader keeps at most that many chunk *slots*
//! outstanding or buffered (a short reply is appended to its slot and the rest asked for, so
//! replies of one byte cannot multiply requests or buffers), the channel to the writer holds
//! half as many, and the writer has at most that many writes in flight. Peak memory per file
//! is therefore about `2.5 x pipeline_bytes` (10 MiB by default) whatever the file size or
//! either side's speed, and a tree multiplies it by `tree_concurrency`.
//!
//! # Hostile sizes
//!
//! The announced size is a *bound*, never an allocation: nothing is preallocated from it,
//! no read is issued past it, and an early EOF is an error ([`SftpError::SizeMismatch`]). A
//! file announced as size 0 (or without a size) is read until EOF but never beyond
//! [`TransferOptions::max_unknown_size`].

use super::client::{SftpClient, SftpFile};
use super::error::SftpError;
use super::localfs;
use super::partial::{
    Decision, FileState, Recorded, ResumeCheckpoint, Stamp, TempFiles, identity, is_partial_name,
    owned, partial_matches_identity, stamp_matches, temp_name,
};
use super::path::{LocalNameRules, NameSet, RemotePath, with_suffix};
use super::progress::Tracker;
use super::pump::{
    Prefetch, PrefetchState, PumpConfig, PumpEnd, Reader, SendBarrier, Writer,
    chunk_size as pump_chunk_size, pump,
};
use super::wire::{Attrs, FileType, OpenFlags};
use crate::ssh::Untrusted;
use bytes::Bytes;
use futures_util::future::{BoxFuture, FutureExt};
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::future::Future;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::watch;

// ---- options -----------------------------------------------------------------------------------

/// What to do when the destination already exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictPolicy {
    Overwrite,
    Skip,
    /// Keep both: the new file gets `name (1).ext`.
    Rename,
    /// Ask the [`ConflictResolver`].
    Ask,
}

/// An answer to a conflict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictAction {
    Overwrite,
    Skip,
    Rename,
    /// Stop the whole transfer.
    Cancel,
    /// Nobody can answer now (no window is attached to ask in, or nobody answered in time): stop
    /// the transfer and keep it as "waiting for an answer" until someone can. Never a skip, and
    /// never sticky ([`ConflictDecision::apply_to_all`] is ignored for it).
    Wait,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConflictDecision {
    pub action: ConflictAction,
    /// Use this answer for every further conflict of the same transfer.
    pub apply_to_all: bool,
}

/// What the resolver is told. Names are display-safe.
#[derive(Debug, Clone)]
pub struct Conflict {
    pub destination: Untrusted,
    pub source_size: Option<u64>,
    pub destination_size: Option<u64>,
    pub source_mtime: Option<u32>,
    pub destination_mtime: Option<u32>,
}

/// Called (possibly from several tasks at once) when a destination exists and the policy is
/// [`ConflictPolicy::Ask`]. The transfer waits for the answer; while it waits, pause and
/// cancel still work.
pub trait ConflictResolver: Send + Sync {
    fn resolve<'a>(&'a self, conflict: &'a Conflict) -> BoxFuture<'a, ConflictDecision>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymlinkPolicy {
    /// Recreate the link at the destination (never followed locally).
    CopyLink,
    /// Transfer what the link points at (loops are detected and cut).
    Follow,
    Skip,
}

/// What to do with names a remote server chose when they are written to another remote server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteNames {
    /// Replace control and bidi characters, `\` and `:` (a name from server A must not mean
    /// something else on a Windows server B). The default.
    Sanitize,
    /// Pass names through unchanged (only the separator and NUL checks remain).
    Verbatim,
}

/// What a directory scan saw at the destination of a copy it planned. A copy made from a scan may
/// only replace (or create) exactly that: a compare-and-set, checked when the transfer looks at the
/// destination. The time is in whole seconds (what a server reports).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestExpect {
    /// Nothing was there.
    Absent,
    /// A regular file. A field the scan did not have (a server that leaves the size or the time out of
    /// a listing) is None and is not compared.
    File {
        size: Option<u64>,
        mtime_secs: Option<i64>,
    },
}

impl DestExpect {
    /// Is what is there now still what the scan saw? A folder, a link or any other kind of thing
    /// never matches a file; nothing matches only [`DestExpect::Absent`].
    pub fn matches(&self, now: Option<&Info>) -> bool {
        match (self, now) {
            (DestExpect::Absent, None) => true,
            (DestExpect::File { size, mtime_secs }, Some(i)) => {
                i.kind == FileType::File
                    && size.is_none_or(|s| i.size == Some(s))
                    && mtime_secs.is_none_or(|m| i.mtime.map(i64::from) == Some(m))
            }
            _ => false,
        }
    }
}

#[derive(Clone)]
pub struct TransferOptions {
    /// Most requests in flight per file (default 256); the bytes limit below usually binds first.
    pub pipeline_depth: usize,
    /// Bytes in flight per file (default 4 MiB): requests = `pipeline_bytes / chunk`, capped by
    /// `pipeline_depth`. Memory per file is proportional to this, not to the request count.
    pub pipeline_bytes: u64,
    /// Bytes per request, before the server's `limits@openssh.com` (default 255 KiB: the
    /// largest data block OpenSSH's sftp-server accepts).
    pub chunk_size: u32,
    pub conflict: ConflictPolicy,
    pub resolver: Option<Arc<dyn ConflictResolver>>,
    /// Set the destination's modification time to the source's.
    pub preserve_mtime: bool,
    /// Copy permission bits (only where the destination OS has them). By default they are
    /// *masked*: setuid, setgid and sticky are never copied, and on a local destination the
    /// process umask applies (on a remote one group and other write are dropped), so a
    /// hostile server cannot make files it sends world-writable.
    pub preserve_permissions: bool,
    /// With `preserve_permissions`: copy the nine permission bits exactly, umask and all
    /// (setuid, setgid and sticky are still never copied).
    pub exact_permissions: bool,
    /// Explicit POSIX permission bits (`0o7777`, including special bits) to apply to a remote
    /// destination handle via `fsetstat` before publishing. Overrides `preserve_permissions` /
    /// `exact_permissions` when `Some`. Default `None`.
    pub remote_mode: Option<u32>,
    /// Do not fail a transfer because the modification time or permissions could not be set
    /// (some SFTP-only servers refuse `setstat`). Off by default: a failure is an error.
    pub lenient_attributes: bool,
    /// Names a *remote* source server picks for files that go to a *remote* destination.
    pub remote_to_remote_names: RemoteNames,
    /// Policy for symbolic links encountered inside walked directory trees.
    pub symlinks: SymlinkPolicy,
    /// Whether `run_transfer` follows a symbolic link named directly as the top-level source.
    ///
    /// Defaults to `true` (matching single-file/folder downloads where the user explicitly
    /// picked a link while `symlinks: SymlinkPolicy::Skip` still skips nested links inside a
    /// walked tree). Set to `false` (for example in directory sync) to skip symlinks even at
    /// the top-level target.
    pub follow_top_level_symlink: bool,
    /// Bytes at the end of our own temporary file compared with the source before it is continued. The first
    /// 64 KiB are always compared as well (so 0 means "head only", never "size only").
    pub resume_check_bytes: usize,
    /// Bandwidth limit in bytes per second.
    pub rate_limit: Option<u64>,
    /// Minimum time between progress events.
    pub progress_interval: Duration,
    /// Files moved at once inside a tree (default 4).
    pub tree_concurrency: usize,
    pub max_depth: usize,
    /// Most entries a tree transfer will visit.
    pub max_tree_entries: u64,
    /// Largest file read without an announced size.
    pub max_unknown_size: u64,
    /// Keep the partial file when a transfer fails (so a later attempt can resume it).
    pub keep_partial_on_failure: bool,
    /// Stop a tree at its first failure instead of collecting failures.
    pub fail_fast: bool,
    /// Rules for names created locally (default: those of this OS).
    pub name_rules: LocalNameRules,
    /// `fsync` the destination before the rename.
    pub fsync: bool,
    /// A secret mixed into the names of temporary files (see `partial.rs`), so that another
    /// local user cannot predict them. Empty (the default) keeps the names predictable, which
    /// the engine defends against (resumed temporary files must be plain, single-link files of
    /// ours) but cannot prevent: the GUI layer should keep one random key per installation and
    /// pass it here. Changing the key abandons partial files made under the old one. The GUI
    /// (`files/mod.rs`, `files/edit.rs`) always sets one (the profile's stored key, or a random one in
    /// private and temporary profiles); the empty default is reachable only from library callers.
    pub resume_key: Vec<u8>,
    /// Optional persisted checkpoint from an earlier interrupted run of this transfer. Verified
    /// against `identity(...)` (including `resume_key`), regular non-symlink status, local file
    /// identity, size bound (`<= acked` and `<= source size`), and head and tail bytes before resuming;
    /// falls back cleanly to a fresh temporary file without touching foreign files on any mismatch.
    pub resume_checkpoint: Option<ResumeCheckpoint>,
    /// Stop a transfer attempt that would move more than this many bytes (announced sizes of
    /// the files it is about to copy are added up front, bytes actually moved are checked as
    /// they go, so a server that lies about sizes is stopped too). Default `None`: no limit
    /// beyond the 16 GiB per file of `max_unknown_size`. There is no free-space check: a full
    /// disk fails the write like any other error.
    pub max_total_bytes: Option<u64>,
    /// What a scan saw at the destination of this file copy. When set and the destination is
    /// something else now, the file is not copied: it is skipped as [`SkipReason::ChangedSinceScan`]
    /// and what is there is left alone, whatever the conflict policy says. For one file (directory
    /// sync gives each file its own). Default `None`: no check.
    pub expect_destination: Option<DestExpect>,
}

impl Default for TransferOptions {
    fn default() -> Self {
        TransferOptions {
            pipeline_depth: 256,
            pipeline_bytes: 4 * 1024 * 1024,
            chunk_size: 255 * 1024,
            conflict: ConflictPolicy::Overwrite,
            resolver: None,
            preserve_mtime: true,
            preserve_permissions: true,
            exact_permissions: false,
            remote_mode: None,
            lenient_attributes: false,
            remote_to_remote_names: RemoteNames::Sanitize,
            symlinks: SymlinkPolicy::Skip,
            follow_top_level_symlink: true,
            resume_check_bytes: 64 * 1024,
            rate_limit: None,
            progress_interval: Duration::from_millis(100),
            tree_concurrency: 4,
            max_depth: 64,
            max_tree_entries: 5_000_000,
            max_unknown_size: 16 * 1024 * 1024 * 1024,
            keep_partial_on_failure: true,
            fail_fast: false,
            name_rules: LocalNameRules::native(),
            fsync: false,
            resume_key: Vec::new(),
            resume_checkpoint: None,
            max_total_bytes: None,
            expect_destination: None,
        }
    }
}

impl std::fmt::Debug for TransferOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransferOptions")
            .field("pipeline_depth", &self.pipeline_depth)
            .field("pipeline_bytes", &self.pipeline_bytes)
            .field("chunk_size", &self.chunk_size)
            .field("conflict", &self.conflict)
            .field("symlinks", &self.symlinks)
            .field("follow_top_level_symlink", &self.follow_top_level_symlink)
            .finish_non_exhaustive()
    }
}

// ---- control -----------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    Run,
    Pause,
    Cancel,
}

/// Pause, resume and cancel one running operation. Cancel is final.
#[derive(Clone)]
pub struct ControlToken {
    tx: Arc<watch::Sender<Signal>>,
    rx: watch::Receiver<Signal>,
    /// A token made for one file of a tree also stops (as a cancel) when this turns true: the
    /// user skipped that file. The signal of the whole transfer still applies.
    skip: Option<watch::Receiver<bool>>,
    /// Called when the attempt cancels its own transfer ([`ControlToken::cancel_by_attempt`]), so
    /// the owner of the token can record that as the user's intent instead of reading it back.
    on_self_cancel: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Called when the attempt stops its own transfer because nobody can answer a conflict
    /// ([`ControlToken::wait_by_attempt`]), with the name the question is about.
    on_self_wait: Option<Arc<dyn Fn(Untrusted) + Send + Sync>>,
}

impl Default for ControlToken {
    fn default() -> Self {
        ControlToken::new()
    }
}

impl ControlToken {
    pub fn new() -> ControlToken {
        let (tx, rx) = watch::channel(Signal::Run);
        ControlToken {
            tx: Arc::new(tx),
            rx,
            skip: None,
            on_self_cancel: None,
            on_self_wait: None,
        }
    }
    /// Have `f` called whenever the attempt stops itself to wait for an answer.
    pub(crate) fn on_self_wait(mut self, f: Arc<dyn Fn(Untrusted) + Send + Sync>) -> ControlToken {
        self.on_self_wait = Some(f);
        self
    }
    /// Stop the whole transfer because a conflict cannot be answered now, and tell the owner of
    /// the token which name the question is about.
    /// The token is paused directly, not through the owner's intent: the intent stays what the user
    /// asked for. That is safe because the owner records the wait (`awaiting`) and `finish` reads it
    /// only when no user pause or cancel is in force; a user resume while the attempt stops clears the
    /// record (`TransferQueue::resume`), so a stale pause of the token cannot outlive the attempt.
    pub(crate) fn wait_by_attempt(&self, name: Untrusted) {
        self.pause();
        if let Some(f) = &self.on_self_wait {
            f(name);
        }
    }
    /// Have `f` called whenever the attempt itself cancels the transfer (a conflict answered
    /// "cancel"). Not called for a cancel made through [`ControlToken::cancel`].
    pub(crate) fn on_self_cancel(mut self, f: Arc<dyn Fn() + Send + Sync>) -> ControlToken {
        self.on_self_cancel = Some(f);
        self
    }
    /// Cancel the whole transfer on the attempt's own decision, and tell the owner of the token.
    pub(crate) fn cancel_by_attempt(&self) {
        self.cancel();
        if let Some(f) = &self.on_self_cancel {
            f();
        }
    }
    /// A token for one file of this transfer, and the switch that cancels only that file.
    pub(crate) fn for_file(&self) -> (ControlToken, Arc<watch::Sender<bool>>) {
        let (tx, rx) = watch::channel(false);
        (
            ControlToken {
                tx: self.tx.clone(),
                rx: self.rx.clone(),
                skip: Some(rx),
                on_self_cancel: self.on_self_cancel.clone(),
                on_self_wait: self.on_self_wait.clone(),
            },
            Arc::new(tx),
        )
    }
    pub fn signal(&self) -> Signal {
        if self.skip.as_ref().is_some_and(|s| *s.borrow()) {
            return Signal::Cancel;
        }
        *self.rx.borrow()
    }
    /// The signal of the whole transfer, not counting a skipped file.
    pub(crate) fn transfer_signal(&self) -> Signal {
        *self.rx.borrow()
    }
    pub fn pause(&self) {
        self.tx.send_if_modified(|s| {
            if *s == Signal::Run {
                *s = Signal::Pause;
                true
            } else {
                false
            }
        });
    }
    pub fn resume(&self) {
        self.tx.send_if_modified(|s| {
            if *s == Signal::Pause {
                *s = Signal::Run;
                true
            } else {
                false
            }
        });
    }
    pub fn cancel(&self) {
        self.tx.send_if_modified(|s| {
            if *s != Signal::Cancel {
                *s = Signal::Cancel;
                true
            } else {
                false
            }
        });
    }
    /// Resolves when the whole transfer is cancelled (a skipped file does not count).
    pub async fn wait_cancel(&self) {
        let mut rx = self.rx.clone();
        loop {
            if *rx.borrow_and_update() == Signal::Cancel {
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    }
    /// Resolves with `Pause` or `Cancel` as soon as one is requested.
    pub async fn wait_stop(&self) -> Signal {
        let mut rx = self.rx.clone();
        let mut sk = self.skip.clone();
        loop {
            if sk.as_ref().is_some_and(|s| *s.borrow()) {
                return Signal::Cancel;
            }
            let s = *rx.borrow_and_update();
            if s != Signal::Run {
                return s;
            }
            let mut sk_gone = false;
            match sk.as_mut() {
                Some(k) => {
                    tokio::select! {
                        r = rx.changed() => if r.is_err() { return Signal::Cancel },
                        r = k.changed() => sk_gone = r.is_err(),
                    }
                }
                None => {
                    if rx.changed().await.is_err() {
                        return Signal::Cancel;
                    }
                }
            }
            if sk_gone {
                sk = None;
            }
        }
    }
}

/// Which files of a tree the user skipped, and a handle on the ones running. The queue keeps one
/// per transfer so a skip lasts across attempts. Paths are relative to the transfer root, as in
/// [`FileEvent`].
#[derive(Clone, Default)]
pub struct FileControl {
    inner: Arc<Mutex<FcInner>>,
}

#[derive(Default)]
struct FcInner {
    skipped: HashSet<String>,
    running: HashMap<String, Arc<watch::Sender<bool>>>,
}

impl FileControl {
    pub fn new() -> FileControl {
        FileControl::default()
    }
    /// Detached copy preserving skipped paths without aliasing live `running` cancellation handles.
    pub(crate) fn fork_skipped(&self) -> FileControl {
        let skipped = self.lock().skipped.clone();
        FileControl {
            inner: Arc::new(Mutex::new(FcInner {
                skipped,
                running: HashMap::new(),
            })),
        }
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, FcInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    /// Skip the file `path` (relative to the transfer root): now if it is running (its partial
    /// file is removed), or when its turn comes. Skipping a file that is already finished does
    /// nothing.
    pub fn skip(&self, path: &str) {
        let mut g = self.lock();
        g.skipped.insert(path.to_string());
        if let Some(tx) = g.running.get(path) {
            tx.send_replace(true);
        }
    }
    /// Register a starting file; `None` when it was skipped already.
    pub(crate) fn begin(&self, path: &str, ctl: &ControlToken) -> Option<ControlToken> {
        let mut g = self.lock();
        if g.skipped.contains(path) {
            return None;
        }
        let (token, tx) = ctl.for_file();
        g.running.insert(path.to_string(), tx);
        Some(token)
    }
    pub(crate) fn end(&self, path: &str) {
        self.lock().running.remove(path);
    }
}

/// Everything a running file or tree transfer shares.
#[derive(Clone)]
pub(crate) struct Run {
    pub opts: Arc<TransferOptions>,
    pub ctl: ControlToken,
    pub tracker: Arc<Tracker>,
    /// Serialises questions: one dialog at a time per transfer, whatever the tree concurrency.
    pub ask: Arc<tokio::sync::Mutex<()>>,
    /// What this transfer created and completed (across attempts).
    pub temps: TempFiles,
    /// The process umask, read once per transfer (reading it costs a system call or two).
    pub umask: u32,
    /// Per-file events inside a tree (and for a single file).
    pub files: Option<Arc<dyn Fn(FileEvent) + Send + Sync>>,
    /// Files the user skipped, and the running ones.
    pub fctl: FileControl,
    /// How the events of this run name its file (the label inside a tree); `None` for a single
    /// file, which is named by its source.
    pub label: Option<Untrusted>,
}

impl Run {
    /// Has this attempt moved more than `max_total_bytes`?
    pub(crate) fn over_cap(&self) -> bool {
        self.opts.max_total_bytes.is_some_and(|c| {
            self.tracker
                .counters
                .bytes_done
                .load(std::sync::atomic::Ordering::Relaxed)
                > c
        })
    }
    pub(crate) fn emit(&self, e: FileEvent) {
        if let Some(f) = &self.files {
            f(e);
        }
    }
}

/// What happened to one file of a transfer (for a progress list in a GUI). `path` is the
/// file's path relative to the transfer root, in full (`sub/dir/name`; for a single file, the
/// source as shown), made safe to display: the name a server chose is untrusted text.
#[derive(Debug, Clone, PartialEq)]
pub enum FileEvent {
    Started {
        path: Untrusted,
    },
    /// `destination` is the path actually written (it differs from the requested one after a
    /// "keep both" answer or when a name had to be changed for this file system).
    Completed {
        path: Untrusted,
        bytes: u64,
        destination: Untrusted,
    },
    Skipped {
        path: Untrusted,
        reason: SkipReason,
    },
    /// The file continues a partial file of an earlier attempt: `from` bytes were already there
    /// and are not sent again. Said once per file, before its bytes move.
    Resumed {
        path: Untrusted,
        from: u64,
    },
    Failed {
        path: Untrusted,
        error: SftpError,
    },
}

/// Await `f`, unless a pause or cancel arrives first.
pub(crate) async fn or_stop<T>(
    ctl: &ControlToken,
    f: impl Future<Output = T>,
) -> Result<T, Signal> {
    tokio::select! {
        biased;
        s = ctl.wait_stop() => Err(s),
        v = f => Ok(v),
    }
}

// ---- places ------------------------------------------------------------------------------------

/// One end of a transfer.
#[derive(Clone)]
pub enum Place {
    Local(PathBuf),
    Remote(SftpClient, RemotePath),
    /// A local entry reached through its open parent directory, made by the tree walk of a local
    /// source (no component below the source root is ever resolved through a symbolic link).
    /// Not something to construct: use [`Place::Local`].
    LocalIn(LocalChild),
}

/// See [`Place::LocalIn`].
#[derive(Clone)]
pub struct LocalChild {
    dir: Arc<localfs::Dir>,
    name: OsString,
}

impl LocalChild {
    pub(crate) fn new(dir: Arc<localfs::Dir>, name: OsString) -> LocalChild {
        LocalChild { dir, name }
    }
    pub(crate) fn dir(&self) -> &Arc<localfs::Dir> {
        &self.dir
    }
    pub(crate) fn name(&self) -> &OsStr {
        &self.name
    }
    pub(crate) fn path(&self) -> PathBuf {
        self.dir.path().join(&self.name)
    }
}

impl std::fmt::Debug for Place {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Place({})", self.display())
    }
}

/// What is known about a source or destination file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Info {
    pub kind: FileType,
    pub size: Option<u64>,
    pub mtime: Option<u32>,
    pub mode: Option<u32>,
    /// Device and inode of a local file: which file it is, not what it looks like. `None` for a
    /// remote file (SFTP v3 has no such thing) and where the OS has none.
    pub id: Option<(u64, u64)>,
    /// The part of the modification time below one second (local files; `None` for a remote
    /// file, whose time has whole seconds).
    pub nanos: Option<u32>,
}

impl Info {
    pub(crate) fn from_attrs(a: &Attrs) -> Info {
        Info {
            kind: a.file_type(),
            size: a.size,
            mtime: a.mtime,
            mode: a.mode(),
            id: None,
            nanos: None,
        }
    }
    pub(crate) fn from_lmeta(m: &localfs::Meta) -> Info {
        let kind = match m.kind {
            localfs::Kind::File => FileType::File,
            localfs::Kind::Dir => FileType::Dir,
            localfs::Kind::Symlink => FileType::Symlink,
            localfs::Kind::Other => FileType::Other,
        };
        Info {
            kind,
            size: Some(m.size),
            mtime: m.mtime,
            mode: m.mode,
            id: m.id,
            nanos: m.nanos,
        }
    }
    pub(crate) fn from_meta(m: &std::fs::Metadata) -> Info {
        let ft = m.file_type();
        #[cfg(windows)]
        let is_reparse = {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
            (m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
        };
        #[cfg(not(windows))]
        let is_reparse = false;
        let kind = if ft.is_symlink() || is_reparse {
            FileType::Symlink
        } else if ft.is_dir() {
            FileType::Dir
        } else if ft.is_file() {
            FileType::File
        } else {
            FileType::Other
        };
        Info {
            kind,
            size: Some(m.len()),
            mtime: localfs::mtime_secs(m),
            mode: localfs::mode_of(m),
            id: localfs::id_of(m),
            nanos: localfs::nanos_of(m),
        }
    }
}

impl Place {
    pub fn display(&self) -> Untrusted {
        match self {
            Place::Local(p) => Untrusted::line(&p.display().to_string(), 200),
            Place::Remote(_, p) => p.display(),
            Place::LocalIn(c) => Untrusted::line(&c.path().display().to_string(), 200),
        }
    }

    /// The bytes that name this place (for identity hashes).
    pub(crate) fn key_bytes(&self) -> Vec<u8> {
        match self {
            Place::Local(p) => localfs::name_bytes(p.as_os_str()),
            Place::Remote(_, p) => p.as_bytes().to_vec(),
            Place::LocalIn(c) => localfs::name_bytes(c.path().as_os_str()),
        }
    }

    /// Who serves this place (part of a resume identity).
    pub(crate) fn server(&self) -> String {
        match self {
            Place::Local(_) | Place::LocalIn(_) => "local".to_string(),
            Place::Remote(c, _) => c.identity().to_string(),
        }
    }

    /// `lstat`: `None` when nothing is there.
    pub async fn lstat(&self) -> Result<Option<Info>, SftpError> {
        match self {
            Place::LocalIn(c) => {
                let n = c.name.clone();
                match localfs::on_dir(&c.dir, move |d| d.lstat(&n)).await {
                    Ok(m) => Ok(m.as_ref().map(Info::from_lmeta)),
                    Err(e) => Err(SftpError::local("stat", &c.path(), &e)),
                }
            }
            Place::Local(p) => match tokio::fs::symlink_metadata(p).await {
                Ok(m) => Ok(Some(Info::from_meta(&m))),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(SftpError::local("stat", p, &e)),
            },
            Place::Remote(c, p) => Ok(c.try_lstat(p).await?.map(|a| Info::from_attrs(&a))),
        }
    }

    /// `stat` (following links).
    pub async fn stat(&self) -> Result<Option<Info>, SftpError> {
        match self {
            Place::LocalIn(c) => match tokio::fs::metadata(c.path()).await {
                Ok(m) => Ok(Some(Info::from_meta(&m))),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(SftpError::local("stat", &c.path(), &e)),
            },
            Place::Local(p) => match tokio::fs::metadata(p).await {
                Ok(m) => Ok(Some(Info::from_meta(&m))),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(SftpError::local("stat", p, &e)),
            },
            Place::Remote(c, p) => Ok(c.try_stat(p).await?.map(|a| Info::from_attrs(&a))),
        }
    }

    /// Read up to `len` bytes at `offset` (fewer only at the end of the file).
    pub(crate) async fn read_range(&self, offset: u64, len: usize) -> Result<Vec<u8>, SftpError> {
        match self {
            Place::LocalIn(c) => {
                let n = c.name.clone();
                let f = localfs::on_dir(&c.dir, move |d| d.open_read(&n))
                    .await
                    .map_err(|e| SftpError::local("open", &c.path(), &e))?;
                let mut f = tokio::fs::File::from_std(f);
                f.seek(SeekFrom::Start(offset))
                    .await
                    .map_err(|e| SftpError::local("seek", &c.path(), &e))?;
                let mut buf = Vec::with_capacity(len);
                f.take(len as u64)
                    .read_to_end(&mut buf)
                    .await
                    .map_err(|e| SftpError::local("read", &c.path(), &e))?;
                Ok(buf)
            }
            Place::Local(p) => {
                let pp = p.clone();
                let f = localfs::blocking(move || localfs::open_read(&pp, true))
                    .await
                    .map_err(|e| SftpError::local("open", p, &e))?;
                let mut f = tokio::fs::File::from_std(f);
                f.seek(SeekFrom::Start(offset))
                    .await
                    .map_err(|e| SftpError::local("seek", p, &e))?;
                let mut buf = Vec::with_capacity(len);
                f.take(len as u64)
                    .read_to_end(&mut buf)
                    .await
                    .map_err(|e| SftpError::local("read", p, &e))?;
                Ok(buf)
            }
            Place::Remote(c, p) => {
                let f = c.open_read(p).await?;
                let mut out = Vec::with_capacity(len);
                let mut off = offset;
                while out.len() < len {
                    let want = u32::try_from(len - out.len()).unwrap_or(u32::MAX);
                    let b = f.read_at(off, want).await?;
                    if b.is_empty() {
                        break;
                    }
                    off += b.len() as u64;
                    out.extend_from_slice(&b);
                }
                let _ = f.close().await;
                Ok(out)
            }
        }
    }
}

// ---- results -----------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// The conflict policy (or the user) said to keep the existing file.
    Existing,
    /// A symbolic link and the policy says skip (or it could not be recreated).
    Symlink,
    /// Finished (or deliberately kept) by an earlier attempt of the same transfer and still in
    /// place. Inside a tree this is not announced again and not counted again.
    FinishedEarlier,
    /// The user skipped this file ([`FileControl::skip`]).
    UserSkipped,
    /// The policy was "ask", but the transfer was run with nobody to ask (no resolver): the file
    /// there was kept, and that is not a success. (A queued transfer waits instead.)
    NoAnswer,
    /// A symbolic link of the source tree whose name is taken at the destination (a file, a
    /// directory or another link). A link never replaces anything, whatever the conflict policy.
    LinkNameTaken,
    /// The destination is not what the scan that planned this copy saw
    /// ([`TransferOptions::expect_destination`]): it was changed, created or removed since. It was
    /// left as it is.
    ChangedSinceScan,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileOutcome {
    Completed {
        bytes: u64,
        /// Offset the transfer continued from (0 for a fresh copy).
        resumed_from: u64,
        /// The name actually written (differs from the request after a conflict rename).
        destination: Untrusted,
    },
    Skipped(SkipReason),
    /// Stopped by a pause request; the partial file is kept.
    Paused,
    /// Stopped by a cancel request; the partial file was removed.
    Cancelled,
}

// ---- destinations ------------------------------------------------------------------------------

/// Where a file goes: a name inside an open local directory (never resolved through a path), or
/// a path on an SFTP session.
#[derive(Clone)]
pub(crate) enum Dest {
    Local {
        dir: Arc<localfs::Dir>,
        name: OsString,
    },
    Remote(SftpClient, RemotePath),
}

impl std::fmt::Debug for Dest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Dest({})", self.display())
    }
}

impl Dest {
    pub(crate) fn display(&self) -> Untrusted {
        match self {
            Dest::Local { dir, name } => {
                Untrusted::line(&dir.path().join(name).display().to_string(), 200)
            }
            Dest::Remote(_, p) => p.display(),
        }
    }
    fn shown_path(&self) -> PathBuf {
        match self {
            Dest::Local { dir, name } => dir.path().join(name),
            Dest::Remote(_, p) => PathBuf::from(String::from_utf8_lossy(p.as_bytes()).into_owned()),
        }
    }
    pub(crate) fn key_bytes(&self) -> Vec<u8> {
        match self {
            Dest::Local { dir, name } => {
                // The directory's path, a separator, the name: one allocation (`Path::join` and a copy made two).
                let mut v = localfs::name_bytes(dir.path().as_os_str());
                if !v.ends_with(b"/") {
                    v.push(b'/');
                }
                v.extend_from_slice(&localfs::name_bytes(name));
                v
            }
            Dest::Remote(c, p) => {
                let mut v = c.identity().as_bytes().to_vec();
                v.push(0);
                v.extend_from_slice(p.as_bytes());
                v
            }
        }
    }
    /// A remote destination whose session is closed cannot be cleaned up.
    pub(crate) fn is_usable(&self) -> bool {
        match self {
            Dest::Local { .. } => true,
            Dest::Remote(c, _) => !c.is_closed(),
        }
    }
    pub(crate) fn name_bytes(&self) -> Vec<u8> {
        match self {
            Dest::Local { name, .. } => localfs::name_bytes(name),
            Dest::Remote(_, p) => p.file_name().map(<[u8]>::to_vec).unwrap_or_default(),
        }
    }
    /// Another name in the same directory.
    pub(crate) fn sibling(&self, name: &[u8]) -> Dest {
        match self {
            Dest::Local { dir, .. } => Dest::Local {
                dir: dir.clone(),
                name: localfs::os_name(name),
            },
            Dest::Remote(c, p) => Dest::Remote(
                c.clone(),
                match p.parent() {
                    Some(par) => par.join(name),
                    None => RemotePath::new(name.to_vec()),
                },
            ),
        }
    }

    /// Build the destination for a single named file (the top level of a transfer).
    pub(crate) async fn for_place(
        p: &Place,
        ensure_parent: bool,
        inflight: &Arc<localfs::Inflight>,
    ) -> Result<Dest, SftpError> {
        let by_path;
        let p = if let Place::LocalIn(c) = p {
            by_path = Place::Local(c.path());
            &by_path
        } else {
            p
        };
        match p {
            Place::Local(path) => {
                let Some(name) = path.file_name().map(OsStr::to_os_string) else {
                    return Err(SftpError::Local {
                        op: "open",
                        path: path.display().to_string(),
                        message: "no file name".into(),
                        transient: false,
                    });
                };
                let parent = path
                    .parent()
                    .filter(|q| !q.as_os_str().is_empty())
                    .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
                let pp = parent.clone();
                let tracker = inflight.clone();
                let dir = localfs::blocking_in(inflight, move || {
                    if ensure_parent {
                        std::fs::create_dir_all(&pp)?;
                    }
                    localfs::Dir::open_root_tracked(&pp, &tracker)
                })
                .await
                .map_err(|e| SftpError::local("mkdir", &parent, &e))?;
                Ok(Dest::Local {
                    dir: Arc::new(dir),
                    name,
                })
            }
            Place::Remote(c, path) => {
                if ensure_parent && let Some(par) = path.parent() {
                    c.mkdir_all(par, None).await?;
                }
                Ok(Dest::Remote(c.clone(), path.clone()))
            }
            Place::LocalIn(_) => Err(SftpError::Internal(
                "a walked entry is not a destination".into(),
            )),
        }
    }

    pub(crate) async fn lstat(&self) -> Result<Option<Info>, SftpError> {
        match self {
            Dest::Local { dir, name } => {
                let n = name.clone();
                match localfs::on_dir(dir, move |d| d.lstat(&n)).await {
                    Ok(m) => Ok(m.as_ref().map(Info::from_lmeta)),
                    Err(e) => Err(SftpError::local("stat", &self.shown_path(), &e)),
                }
            }
            Dest::Remote(c, p) => Ok(c.try_lstat(p).await?.map(|a| Info::from_attrs(&a))),
        }
    }

    pub(crate) async fn remove_file(&self) -> Result<(), SftpError> {
        match self {
            Dest::Local { dir, name } => {
                let n = name.clone();
                match localfs::on_dir(dir, move |d| d.remove_file(&n)).await {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(e) => Err(SftpError::local("remove", &self.shown_path(), &e)),
                }
            }
            Dest::Remote(c, p) => match c.remove_file(p).await {
                Ok(()) => Ok(()),
                Err(e) if e.is_no_such_file() => Ok(()),
                Err(e) => Err(e),
            },
        }
    }

    /// Read up to `len` bytes at `offset` (fewer only at the end of the file).
    pub(crate) async fn read_range(&self, offset: u64, len: usize) -> Result<Vec<u8>, SftpError> {
        match self {
            Dest::Local { dir, name } => {
                let n = name.clone();
                let shown = self.shown_path();
                let f = localfs::on_dir(dir, move |d| d.open_read(&n))
                    .await
                    .map_err(|e| SftpError::local("open", &shown, &e))?;
                let mut f = tokio::fs::File::from_std(f);
                f.seek(SeekFrom::Start(offset))
                    .await
                    .map_err(|e| SftpError::local("seek", &shown, &e))?;
                let mut buf = Vec::with_capacity(len);
                f.take(len as u64)
                    .read_to_end(&mut buf)
                    .await
                    .map_err(|e| SftpError::local("read", &shown, &e))?;
                Ok(buf)
            }
            Dest::Remote(c, p) => remote_read_range(c, p, offset, len).await,
        }
    }
}

async fn remote_read_range(
    c: &SftpClient,
    p: &RemotePath,
    offset: u64,
    len: usize,
) -> Result<Vec<u8>, SftpError> {
    let f = c.open_read(p).await?;
    let mut out = Vec::with_capacity(len);
    let mut off = offset;
    while out.len() < len {
        let want = u32::try_from(len - out.len()).unwrap_or(u32::MAX);
        let b = f.read_at(off, want).await?;
        if b.is_empty() {
            break;
        }
        off += b.len() as u64;
        out.extend_from_slice(&b);
    }
    let _ = f.close().await;
    Ok(out)
}

// ---- conflicts ---------------------------------------------------------------------------------

enum Halt {
    Stop(Signal),
    Fail(SftpError),
}

/// What was decided: an action, or `None` when the policy is "ask" and there is nobody to ask.
async fn decide(
    run: &Run,
    dst: &Dest,
    src: &Info,
    existing: &Info,
) -> Result<Option<ConflictAction>, Halt> {
    let policy = run.opts.conflict;
    match policy {
        ConflictPolicy::Overwrite => return Ok(Some(ConflictAction::Overwrite)),
        ConflictPolicy::Skip => return Ok(Some(ConflictAction::Skip)),
        ConflictPolicy::Rename => return Ok(Some(ConflictAction::Rename)),
        ConflictPolicy::Ask => {}
    }
    let sticky = || run.temps.sticky();
    if let Some(a) = sticky() {
        return Ok(Some(a));
    }
    let Some(resolver) = run.opts.resolver.clone() else {
        // Ask without anybody to ask: what is there is kept, and the file says it was not answered.
        return Ok(None);
    };
    // One question at a time, however many files hit a conflict together; the answer to the
    // first may already settle the rest.
    let _turn = match or_stop(&run.ctl, run.ask.lock()).await {
        Ok(g) => g,
        Err(s) => return Err(Halt::Stop(s)),
    };
    if let Some(a) = sticky() {
        return Ok(Some(a));
    }
    let conflict = Conflict {
        destination: dst.display(),
        source_size: src.size,
        destination_size: existing.size,
        source_mtime: src.mtime,
        destination_mtime: existing.mtime,
    };
    // Where panics unwind (the test profiles), a panic in the resolver fails this transfer and
    // leaves no permits behind. The release build aborts instead (`panic = "abort"`).
    let asked =
        std::panic::AssertUnwindSafe(async { resolver.resolve(&conflict).await }).catch_unwind();
    let d = match or_stop(&run.ctl, asked).await {
        Ok(Ok(d)) => d,
        Ok(Err(_)) => {
            return Err(Halt::Fail(SftpError::Internal(
                "the conflict resolver panicked".into(),
            )));
        }
        Err(s) => return Err(Halt::Stop(s)),
    };
    if d.apply_to_all && d.action != ConflictAction::Wait {
        run.temps.set_sticky(d.action);
    }
    Ok(Some(d.action))
}

async fn free_name(
    dst: &Dest,
    names: Option<&Arc<Mutex<NameSet>>>,
    rules: LocalNameRules,
) -> Result<Dest, SftpError> {
    let name = lossy(&dst.name_bytes());
    for n in 1..10_000u32 {
        let cand = with_suffix(&name, n);
        if let Some(ns) = names
            && !ns
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .reserve_generated(&cand, rules)
        {
            continue;
        }
        let d = dst.sibling(cand.as_bytes());
        if d.lstat().await?.is_none() {
            return Ok(d);
        }
    }
    Err(SftpError::Limit("no free name for a renamed copy"))
}

fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

// ---- the file transfer -------------------------------------------------------------------------

/// The name of the temporary file an earlier pass registered, and the identity it was created with.
type Reused = (Vec<u8>, Option<(u64, u64)>, u64);

/// How many temporary names are tried before a file gives up.
const MAX_TEMP_NAMES: u32 = 64;

/// How many times one file goes back to the conflict question because the destination changed
/// under it (a file appeared at the final name, or the one decided about was replaced).
const MAX_PASSES: usize = 6;

/// One pass over a file: finished, or the destination is not what the decision was about and the
/// question has to be asked again.
enum Pass {
    Done(FileOutcome),
    Again,
    /// The source is not what the caller's facts said (it changed before the copy began, or while it was
    /// read, and nothing was published): go again from the start with these facts.
    Replan(Info),
}

/// How many times a file is started again because its source changed, before it fails with
/// [`SftpError::SourceChanged`].
const MAX_REPLANS: usize = 2;

fn differs<T: PartialEq>(a: Option<T>, b: Option<T>) -> bool {
    matches!((a, b), (Some(x), Some(y)) if x != y)
}

/// Did the source change between these two looks (size, modification time; only what both know)?
fn source_moved(a: &Info, b: &Info) -> bool {
    differs(a.size, b.size) || differs(a.mtime, b.mtime) || differs(a.nanos, b.nanos)
}

/// `base` with the size and times of `seen`.
fn replanned(base: &Info, seen: &Info) -> Info {
    Info {
        size: seen.size.or(base.size),
        mtime: seen.mtime.or(base.mtime),
        nanos: seen.nanos,
        ..base.clone()
    }
}

/// What an open remote handle says the file is (`fstat`; a server that cannot say: `None`, the
/// check is skipped there). A lost session or transient error is propagated.
pub(crate) async fn remote_reader_info(f: &SftpFile) -> Result<Option<Info>, SftpError> {
    remote_reader_info_notifying(f, || {}).await
}

async fn remote_reader_info_notifying(
    f: &SftpFile,
    on_sent: impl FnOnce(),
) -> Result<Option<Info>, SftpError> {
    match f.fstat_notifying(on_sent).await {
        Ok(a) => Ok(Some(Info::from_attrs(&a))),
        Err(e) if e.lost_session() || e.is_transient() => Err(e),
        Err(_) => Ok(None),
    }
}

/// Polls the open-time `fstat` ahead of the offset-0 `read_at` so both go on the wire in the
/// same round-trip (`FXP_FSTAT` strictly before `FXP_READ(0)` even under session contention),
/// and completes as soon as `fstat` finishes without waiting for `read_at(0)` to reply.
struct FstatAndPrefetch<'a> {
    fstat: BoxFuture<'a, Result<Option<Info>, SftpError>>,
    fstat_sent: Arc<AtomicBool>,
    read: Option<BoxFuture<'a, Result<Bytes, SftpError>>>,
    read_polled: bool,
    read_ready: Option<Result<Bytes, SftpError>>,
}

impl<'a> Future for FstatAndPrefetch<'a> {
    type Output = (Result<Option<Info>, SftpError>, PrefetchState<'a>);

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.as_mut().get_mut();
        match this.fstat.as_mut().poll(cx) {
            Poll::Pending => {
                // Only poll `read_at(0)` once `FXP_FSTAT` has entered the session writer channel,
                // preventing `READ(0)` from overtaking `FSTAT` #1 under semaphore or channel
                // contention. In the uncontended case both still enqueue on poll 1.
                if this.fstat_sent.load(Ordering::Acquire)
                    && let Some(read) = this.read.as_mut()
                {
                    this.read_polled = true;
                    if let Poll::Ready(res) = read.as_mut().poll(cx) {
                        this.read_ready = Some(res);
                        this.read = None;
                    }
                }
                Poll::Pending
            }
            Poll::Ready(fstat_res) => {
                if let Some(res) = this.read_ready.take() {
                    return Poll::Ready((fstat_res, PrefetchState::Ready(res)));
                }
                let Some(mut read) = this.read.take() else {
                    return Poll::Ready((
                        fstat_res,
                        PrefetchState::Ready(Err(SftpError::Internal(
                            "prefetch future polled after completion".into(),
                        ))),
                    ));
                };
                // Polling `read` once here also lets it immediately consume a permit freed by
                // `fstat` (e.g. under `max_inflight == 1`) and enqueue `FXP_READ(0)` before
                // local destination setup runs.
                if fstat_res.is_ok()
                    && this.read_polled
                    && let Poll::Ready(res) = read.as_mut().poll(cx)
                {
                    return Poll::Ready((fstat_res, PrefetchState::Ready(res)));
                }
                Poll::Ready((fstat_res, PrefetchState::Inflight(read)))
            }
        }
    }
}

/// What the open source handle says it is (`fstat`; a server that cannot say: `None`, the check is
/// skipped there). A lost session is an error.
async fn reader_info(r: &Reader) -> Result<Option<Info>, SftpError> {
    match r {
        Reader::Local(f) => match f.metadata().await {
            Ok(m) => Ok(Some(Info::from_meta(&m))),
            Err(_) => Ok(None),
        },
        Reader::Remote(f) => remote_reader_info(f).await,
    }
}

/// The source at the end of a read, if it is not what it was at the start.
/// Uses `at_end` (pipelined by `pump` on a remote reader) when present.
async fn source_changed(
    reader: &Reader,
    at_open: &Option<Info>,
    at_end: Option<Result<Option<Info>, SftpError>>,
) -> Result<Option<Info>, SftpError> {
    let Some(first) = at_open else {
        return Ok(None);
    };
    let now = match at_end {
        Some(r) => r?,
        None => reader_info(reader).await?,
    };
    Ok(now
        .filter(|now| source_moved(first, now))
        .map(|now| replanned(first, &now)))
}

/// Transfer one file from `src` to `dst`. `src_info` is what the caller knows of the source;
/// `names` is the directory's name set when the file is one of a tree (temporary names are
/// reserved in it). `follow_src`: the source may be reached through a link (the user named
/// it, or the policy is Follow); otherwise a link swapped in after the listing is refused.
fn rewind_bytes(tracker: &Tracker, n: u64) {
    let _ = tracker.counters.bytes_done.fetch_update(
        std::sync::atomic::Ordering::Relaxed,
        std::sync::atomic::Ordering::Relaxed,
        |c| Some(c.saturating_sub(n)),
    );
}

pub(crate) async fn transfer_file(
    run: &Run,
    src: &Place,
    dst: &Dest,
    src_info: &Info,
    names: Option<&Arc<Mutex<NameSet>>>,
    follow_src: bool,
) -> Result<FileOutcome, SftpError> {
    transfer_file_counted(run, src, dst, src_info, names, follow_src)
        .await
        .0
}

pub(crate) async fn transfer_file_counted(
    run: &Run,
    src: &Place,
    dst: &Dest,
    src_info: &Info,
    names: Option<&Arc<Mutex<NameSet>>>,
    follow_src: bool,
) -> (Result<FileOutcome, SftpError>, u64) {
    let (mut passes, mut replans) = (0, 0);
    let mut info = src_info.clone();
    let mut counted = 0u64;
    loop {
        match transfer_pass(run, src, dst, &info, names, follow_src, &mut counted).await {
            Ok(Pass::Done(o)) => return (Ok(o), counted),
            Ok(Pass::Again) => {
                passes += 1;
                if passes >= MAX_PASSES {
                    return (
                        Err(SftpError::Conflict {
                            path: dst.display(),
                        }),
                        counted,
                    );
                }
            }
            Ok(Pass::Replan(i)) => {
                replans += 1;
                if replans > MAX_REPLANS {
                    return (
                        Err(SftpError::SourceChanged {
                            path: src.display(),
                        }),
                        counted,
                    );
                }
                info = i;
            }
            Err(e) => return (Err(e), counted),
        }
    }
}

async fn transfer_pass(
    run: &Run,
    src: &Place,
    dst: &Dest,
    src_info: &Info,
    names: Option<&Arc<Mutex<NameSet>>>,
    follow_src: bool,
    counted: &mut u64,
) -> Result<Pass, SftpError> {
    let o = &*run.opts;
    if let Err(s) = precheck(run) {
        return Ok(Pass::Done(stopped(s)));
    }
    if let (Some(cap), Some(size)) = (o.max_total_bytes, src_info.size)
        && size > cap
    {
        return Err(SftpError::Limit(
            "the file is larger than the configured total limit",
        ));
    }
    let rules = if matches!(dst, Dest::Local { .. }) {
        o.name_rules
    } else {
        LocalNameRules::UNIX
    };
    let src_key = src.key_bytes();
    let server = src.server();
    let ident_req = identity(
        &dst.name_bytes(),
        &src_key,
        src_info.size,
        src_info.mtime,
        &server,
        &o.resume_key,
    );
    let size = src_info.size.filter(|s| *s > 0);

    // 1. What is at the destination, and what does the ledger remember about it? Everything the
    // ledger remembers is checked against what is there now (see the module notes of `partial`).
    let at_dst = dst.lstat().await?;
    if at_dst.as_ref().is_some_and(|e| e.kind == FileType::Dir) {
        // A copy planned from a scan never saw a folder here: say what happened, not "exists".
        if o.expect_destination.is_some() {
            return Ok(Pass::Done(FileOutcome::Skipped(
                SkipReason::ChangedSinceScan,
            )));
        }
        return Err(SftpError::Exists {
            path: dst.display(),
        });
    }
    let mut final_dst = dst.clone();
    // The conflict answer to remember (only when there was a conflict to answer).
    let mut decided: Option<Decision> = None;
    let mut settled = false;
    // The file the answer was about, which publishing may replace (and nothing else).
    let mut replace: Option<Stamp> = None;
    let (recorded, st0) = run.temps.lookup(dst, &ident_req);
    match recorded {
        Recorded::Finished { name, stamp } => {
            // The name that was written, not the one that was asked for.
            let now = dst.sibling(&name).lstat().await?;
            if now.as_ref().is_some_and(|i| stamp.matches(i)) {
                return Ok(Pass::Done(FileOutcome::Skipped(
                    SkipReason::FinishedEarlier,
                )));
            }
            // Gone or changed since: an ordinary destination again.
            run.temps.forget_done(dst);
        }
        Recorded::Kept { about } => {
            if about.is_none() || stamp_matches(&about, at_dst.as_ref()) {
                return Ok(Pass::Done(FileOutcome::Skipped(
                    SkipReason::FinishedEarlier,
                )));
            }
            run.temps.forget_done(dst);
        }
        Recorded::Nothing => {}
    }
    // A publishing rename whose answer was lost (a connection dropped, a cancel): the temporary
    // file is gone and the final name looks like what we were publishing. It was published.
    if let Some(FileState::Temp {
        ident,
        temp,
        final_,
        publishing: Some(st),
        ..
    }) = st0.clone()
        && ident == ident_req
    {
        let fin = dst.sibling(&final_.name_bytes());
        let now = if fin.key_bytes() == dst.key_bytes() {
            at_dst.clone()
        } else {
            fin.lstat().await?
        };
        let tdest = dst.sibling(&temp.name_bytes());
        let tinfo = if now.as_ref().is_some_and(|i| st.matches(i)) {
            tdest.lstat().await?
        } else {
            None
        };
        // Our file may have two names: the link that publishes it worked and the removal of the
        // temporary name did not. The same inode (locally), or the same stamp (a server has no inode),
        // is our own published copy: finish by removing the temporary name, it is not a conflict.
        let two_names = match (&tinfo, &now) {
            (Some(t), Some(n)) if t.kind == FileType::File => match (t.id, n.id) {
                (Some(a), Some(b)) => a == b,
                _ => st.matches(t),
            },
            _ => false,
        };
        if now.as_ref().is_some_and(|i| st.matches(i)) && (tinfo.is_none() || two_names) {
            if two_names {
                tdest.remove_file().await?;
            }
            run.temps
                .finish(dst, &ident_req, fin.name_bytes(), st.clone());
            let size = st.size.unwrap_or(0);
            return Ok(Pass::Done(FileOutcome::Completed {
                bytes: size,
                resumed_from: size,
                destination: fin.display(),
            }));
        }
    }
    // A copy planned from a scan may only replace (or create) what the scan saw. Anything else is
    // somebody's newer work: left alone, whatever the conflict policy is.
    if let Some(expect) = &o.expect_destination
        && !expect.matches(at_dst.as_ref())
    {
        if !run.temps.remove_partial_of(dst).await {
            return Err(SftpError::ConnectionLost(
                "the partial file of a skipped file could not be removed".into(),
            ));
        }
        return Ok(Pass::Done(FileOutcome::Skipped(
            SkipReason::ChangedSinceScan,
        )));
    }
    match st0.clone() {
        Some(FileState::Temp {
            ident,
            final_,
            decided: Some(d),
            ..
        }) if ident == ident_req => {
            // The question was answered in an earlier attempt. The answer is about a file: it
            // stands only while that file is what is there, and a "keep both" name only while it is still free.
            let about_ok = stamp_matches(&d.about, at_dst.as_ref());
            let name_ok = match (&d.action, &d.chosen) {
                (ConflictAction::Rename, Some(n)) => dst.sibling(n).lstat().await?.is_none(),
                _ => true,
            };
            if about_ok && name_ok {
                // (The name, not the Dest: the session of the earlier attempt may be gone.)
                final_dst = dst.sibling(&final_.name_bytes());
                if d.action == ConflictAction::Overwrite {
                    replace = at_dst.as_ref().map(Stamp::of);
                }
                decided = Some(d);
                settled = true;
            }
        }
        _ => {}
    }
    if let Some(ex) = at_dst.clone()
        && !settled
    {
        let a = match decide(run, dst, src_info, &ex).await {
            Ok(a) => a,
            Err(Halt::Stop(s)) => return Ok(Pass::Done(stopped(s))),
            Err(Halt::Fail(e)) => return Err(e),
        };
        let about = Some(Stamp::of(&ex));
        match a {
            None | Some(ConflictAction::Skip) => {
                let reason = if a.is_none() {
                    SkipReason::NoAnswer
                } else {
                    SkipReason::Existing
                };
                // A partial file of an earlier attempt must not be forgotten by this: if it cannot be
                // removed now (the session died) the file fails and is tried again.
                if !run.temps.remove_partial_of(dst).await {
                    return Err(SftpError::ConnectionLost(
                        "the partial file of a skipped file could not be removed".into(),
                    ));
                }
                run.temps.keep(dst, &ident_req, about);
                return Ok(Pass::Done(FileOutcome::Skipped(reason)));
            }
            Some(ConflictAction::Cancel) => {
                run.ctl.cancel_by_attempt();
                return Ok(Pass::Done(FileOutcome::Cancelled));
            }
            Some(ConflictAction::Wait) => {
                // The partial file stays; the question is asked again when somebody can answer.
                run.ctl.wait_by_attempt(dst.display());
                return Ok(Pass::Done(FileOutcome::Paused));
            }
            Some(a @ ConflictAction::Rename) => {
                final_dst = free_name(dst, names, rules).await?;
                decided = Some(Decision {
                    action: a,
                    about,
                    chosen: Some(final_dst.name_bytes()),
                });
            }
            Some(a @ ConflictAction::Overwrite) => {
                replace = about.clone();
                decided = Some(Decision {
                    action: a,
                    about,
                    chosen: None,
                });
            }
        }
    }

    // A server without `posix-rename` cannot replace a file atomically: refused now, before anything is
    // read or written (replacing there would mean removing the file first, or moving it aside).
    if replace.is_some()
        && let Dest::Remote(c, _) = &final_dst
        && !c.extensions().posix_rename
    {
        // (A finished temporary file of an earlier pass, made while nothing was there, is of no use: it could
        // never be published.)
        let _ = run.temps.remove_partial_of(dst).await;
        return Err(SftpError::ReplaceUnavailable {
            path: final_dst.display(),
        });
    }

    // A server whose plain rename replaces cannot publish a new file without risking one nobody decided
    // about, unless it has a hard link to publish with: found out (once per session) before anything is written.
    if replace.is_none()
        && let Dest::Remote(c, fp) = &final_dst
    {
        if let Some(dir) = fp.parent() {
            ensure_rename_probe(&run.temps, c, &dir).await?;
        }
        if c.rename_replaces() == Some(true) && !c.extensions().hardlink {
            let _ = run.temps.remove_partial_of(dst).await;
            return Err(SftpError::NoReplaceUnavailable {
                path: final_dst.display(),
            });
        }
    }

    // The temporary file this same file already has in the ledger (an earlier attempt, or a second
    // pass over it after a conflict found while publishing): its name, and the identity it was
    // created with. It is continued, or its finished copy published again, not copied again.
    let reuse: Option<Reused> = match st0 {
        Some(FileState::Temp {
            ident: i,
            temp: t,
            final_: f,
            id,
            acked,
            ..
        }) if i == ident_req
            && f.name_bytes() == final_dst.name_bytes()
            && is_partial_name(&t.name_bytes()) =>
        {
            Some((t.name_bytes(), id, acked))
        }
        _ => None,
    };

    // 2. Open the source.
    let reader = open_reader(src, follow_src).await?;
    // What the open handle says the source is: the listing may be stale (the file was rewritten since).
    // Not what the caller was told: plan again with the handle's facts. Looked at again at the end of the read.
    // For a fresh remote-to-local download with a known non-zero size, pipeline `fstat` ahead of
    // the offset-0 read on the wire, returning as soon as `fstat` finishes so a slow or silenced
    // `READ(0)` never starves later chunks, pause, or `source_moved` replanning. Restrict to
    // `Dest::Local` so an in-flight prefetch waiter on `SftpClient`'s semaphore can never deadlock
    // remote destination setup (`cand.lstat`/`open_writer`) on a same-session `max_inflight == 1`
    // remote-to-remote copy. Skip prefetching when resuming.
    let has_seeded_checkpoint =
        reuse.is_none() && o.resume_checkpoint.as_ref().is_some_and(|cp| cp.acked > 0);
    let may_prefetch = matches!(&final_dst, Dest::Local { .. })
        && reuse.as_ref().is_none_or(|(_, _, acked)| *acked == 0)
        && !has_seeded_checkpoint;
    let (at_open, prefetched) = match (&reader, size) {
        (Reader::Remote(file), Some(total)) if may_prefetch => {
            let chunk = pump_chunk_size(o, &reader, None);
            let first_len = total.min(u64::from(chunk)) as u32;
            let fstat_sent = Arc::new(AtomicBool::new(false));
            let fstat_sent2 = fstat_sent.clone();
            let read_barrier = SendBarrier::new();
            let mut read_permit = read_barrier.track();
            let op = FstatAndPrefetch {
                fstat: Box::pin(remote_reader_info_notifying(file, move || {
                    fstat_sent2.store(true, Ordering::Release);
                })),
                fstat_sent,
                read: Some(Box::pin(async move {
                    file.read_at_notifying(0, first_len, move || {
                        read_permit.mark_sent();
                    })
                    .await
                })),
                read_polled: false,
                read_ready: None,
            };
            let (info_res, state) = match or_stop(&run.ctl, op).await {
                Ok(v) => v,
                Err(sig) => {
                    close_reader(&reader).await;
                    return Ok(Pass::Done(stopped(sig)));
                }
            };
            let at_open = match info_res {
                Ok(i) => i,
                Err(e) => {
                    drop(state);
                    close_reader(&reader).await;
                    return Err(e);
                }
            };
            (
                at_open,
                Some(Prefetch {
                    want: first_len,
                    state,
                    barrier: read_barrier,
                }),
            )
        }
        _ => {
            let info_res = match or_stop(&run.ctl, reader_info(&reader)).await {
                Ok(r) => r,
                Err(sig) => {
                    close_reader(&reader).await;
                    return Ok(Pass::Done(stopped(sig)));
                }
            };
            let at_open = match info_res {
                Ok(i) => i,
                Err(e) => {
                    close_reader(&reader).await;
                    return Err(e);
                }
            };
            (at_open, None)
        }
    };
    if let Some(h) = &at_open
        && source_moved(src_info, h)
    {
        drop(prefetched);
        close_reader(&reader).await;
        return Ok(Pass::Replan(replanned(src_info, h)));
    }

    // 3. Where does writing start, and under which name? Always a temporary file beside the final
    // name; the final name is only ever written by the publishing rename.
    let ident = identity(
        &final_dst.name_bytes(),
        &src_key,
        src_info.size,
        src_info.mtime,
        &server,
        &o.resume_key,
    );
    // Cross-restart resume: when the in-memory ledger has no temporary file for `dst` yet,
    // validate an optional persisted `ResumeCheckpoint` against `ident` (which binds source path,
    // size, mtime, server identity, destination name, and durable `resume_key`), regular
    // non-symlink status, local file identity, size <= acked & <= total, and tail integrity.
    // A mismatch never modifies or deletes the existing file; we fall through to a fresh name.
    struct SeededTemp {
        cand: Dest,
        info: Info,
        id: Option<(u64, u64)>,
        start: u64,
        expect: Option<(u64, u64)>,
    }
    let mut seeded: Option<SeededTemp> = None;
    if reuse.is_none()
        && let Some(cp) = &o.resume_checkpoint
        && cp.acked > 0
        && partial_matches_identity(
            &cp.partial_name,
            &final_dst.name_bytes(),
            &ident,
            MAX_TEMP_NAMES,
        )
        && (cp.local_id.is_some() || matches!(final_dst, Dest::Remote(..)))
    {
        let cand = final_dst.sibling(&cp.partial_name);
        if !run.temps.is_not_ours(&cand)
            && let Some(i) = cand.lstat().await?
            && owned(&cand, cp.local_id, &i)
            && let Some(total) = size
            && let Some(actual) = i.size
            && actual > 0
            && actual <= cp.acked
            && actual <= total
            && tail_matches(src, &cand, actual, o.resume_check_bytes).await?
        {
            if let Some(ns) = names {
                ns.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .reserve(&lossy(&cp.partial_name), rules);
            }
            let expect = if matches!(cand, Dest::Local { .. }) {
                cp.local_id
            } else {
                None
            };
            seeded = Some(SeededTemp {
                cand,
                info: i,
                id: cp.local_id,
                start: actual,
                expect,
            });
        }
    }
    // The name of the temporary file. The ledger's own file first (when it is still there and still ours);
    // otherwise the first name where nothing is: a file at a name the ledger does not record as ours (left
    // by an earlier run, planted, or somebody's after a failed exchange) is never removed or written
    // through, the next `-N` name is used.
    let mut reuse_name = reuse.as_ref().map(|(n, _, _)| n.clone());
    let mut bump = 0u32;
    let seeded_remote_seen = seeded
        .as_ref()
        .and_then(|s| matches!(s.cand, Dest::Remote(..)).then_some((s.start, s.info.mtime)));
    let from_seeded = seeded.is_some();
    let (temp, at_temp, start, expect_id) = if let Some(s) = seeded {
        (s.cand, Some((s.info, s.id)), s.start, s.expect)
    } else {
        loop {
            let (t, reused) = match reuse_name.take() {
                Some(n) => (n, true),
                None => {
                    if bump > MAX_TEMP_NAMES {
                        return Err(SftpError::Conflict {
                            path: dst.display(),
                        });
                    }
                    bump += 1;
                    (temp_name(&final_dst.name_bytes(), &ident, bump - 1), false)
                }
            };
            let cand = final_dst.sibling(&t);
            if run.temps.is_not_ours(&cand) {
                continue;
            }
            if let Some(ns) = names {
                // (Taken already by the first pass: fine; free in an attempt with a fresh name set: reserved.)
                let free = ns
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .reserve(&lossy(&t), rules);
                if !free && !reused {
                    continue;
                }
            }
            match cand.lstat().await? {
                None => break (cand, None, 0, None),
                Some(i) => match run.temps.owns_temp(&cand) {
                    // The ledger knows the name, and the file is what it wrote so far (a regular file, with the identity
                    // recorded where there is one, and, for a remote file, not longer than the source: somebody who
                    // extended it made it theirs).
                    Some(id)
                        if owned(&cand, id, &i)
                            && !(matches!(cand, Dest::Remote(..))
                                && matches!((i.size, size), (Some(have), Some(total)) if have > total)) =>
                    {
                        let mut start = 0u64;
                        let mut expect_id: Option<(u64, u64)> = None;
                        if reused
                            && let Some((_, rid, acked)) = &reuse
                            && let Some(total) = size
                            // A local file is continued only if its identity was recorded (a remote one has none).
                            && (rid.is_some() || matches!(cand, Dest::Remote(..)))
                            // The file's size is the highest offset written; what was acknowledged is what the ledger
                            // recorded (every write below it succeeded): the resume starts at the smaller of the two.
                            && let Some(have) = i.size.map(|h| h.min(*acked)).filter(|h| *h > 0 && *h <= total)
                        {
                            if tail_matches(src, &cand, have, o.resume_check_bytes).await? {
                                start = have;
                                expect_id = *rid;
                            } else if matches!(cand, Dest::Remote(..)) {
                                // The bytes at the name are not the ones we wrote: it is somebody's now, and left as it
                                // is. (A local file with the recorded identity is ours whatever it holds: it is started
                                // again, the old file replaced.)
                                run.temps.disown_temp(dst, &cand);
                                continue;
                            }
                        }
                        break (cand, Some((i, id)), start, expect_id);
                    }
                    // Recorded as ours, but not what we wrote (another kind of file, another identity, longer than the
                    // source): never removed or continued, by this attempt or by any later one; the copy starts under
                    // the next name. (Marked and dropped from the ledger, so that nothing supersedes or sweeps it.)
                    Some(_) => {
                        run.temps.disown_temp(dst, &cand);
                        continue;
                    }
                    // Not recorded: not ours, left alone.
                    None => continue,
                },
            }
        }
    };
    // What may be removed at the temporary name to start it again: only the file the ledger records
    // as ours. For a cross-restart seeded checkpoint, pass `None` so `fresh_remote` (or local
    // `fresh`) uses `CREAT | EXCL` only and never unlinks a file that appeared or changed meanwhile.
    let owned = if from_seeded {
        None
    } else {
        at_temp.as_ref().map(|(_, id)| *id)
    };
    let remote_seen = seeded_remote_seen.or_else(|| run.temps.remote_seen(dst));

    // 4. Open the temporary file. The ledger learns of it *before* it exists.
    run.temps.begin_temp(
        dst,
        &ident_req,
        temp.clone(),
        final_dst.clone(),
        decided.clone(),
    );
    run.temps.set_acked(dst, start);
    // The most this engine will write to the name: a remote file larger than that is not ours.
    let bound = size.unwrap_or(o.max_unknown_size);
    run.temps.set_bound(dst, bound);
    let (writer, start, id) = match open_writer(
        &temp,
        (&run.temps, dst),
        start,
        expect_id,
        owned.map(|id| (id, bound)),
        remote_seen,
    )
    .await
    {
        Ok(w) => w,
        // Something is at our temporary name that we did not make, and appeared meanwhile: it is never
        // touched, the name is not used again, and the file asks again (with the next name).
        Err(SftpError::Conflict { .. }) => {
            run.temps.disown_temp(dst, &temp);
            return Ok(Pass::Again);
        }
        // The directory or the server does not let us create the temporary name. The destination is
        // not touched: there is no other way a file is written.
        Err(SftpError::AtomicUnavailable { .. }) => {
            if start == 0 {
                run.temps.discard(dst);
            }
            return Err(SftpError::AtomicUnavailable {
                path: final_dst.display(),
            });
        }
        Err(e) => return Err(e),
    };
    run.temps.set_id(dst, id);
    run.temps.set_acked(dst, start);
    if start > 0 {
        // A resume is never silent: the consumer is told where it continued from.
        run.emit(FileEvent::Resumed {
            path: run.label.clone().unwrap_or_else(|| src.display()),
            from: start,
        });
    }
    // (What a remote temporary file looked like when a pause left it is a fact for the next open only.)
    run.temps.set_remote_seen(dst, None);
    // A partial file of ours that this entry replaced (another source, another name) goes now, not never.
    let sessions: Vec<SftpClient> = match &final_dst {
        Dest::Remote(c, _) => vec![c.clone()],
        Dest::Local { .. } => Vec::new(),
    };
    run.temps.sweep_superseded(&sessions).await;

    let extra = start.saturating_sub(*counted);
    if extra > 0 {
        run.tracker.add_bytes(extra);
        *counted = start;
    } else if start < *counted {
        rewind_bytes(&run.tracker, *counted - start);
        *counted = start;
    }
    let (res, out) = pump(
        run,
        &reader,
        &writer,
        PumpConfig {
            start,
            size,
            prefetched: if start == 0 { prefetched } else { None },
            pipeline_end_fstat: at_open.is_some(),
            live_acked: run.temps.live_acked_handle(dst),
        },
    )
    .await;
    let bytes_written = out.written;
    *counted = bytes_written;
    // Whatever the outcome (done, failed, a lost connection, a pause, a cancel): the contiguous end of what
    // was acknowledged. The file may be longer (pipelined writes leave what is beyond a failed one).
    run.temps.set_acked(dst, bytes_written);

    // A source that changed while it was read is a mixed or short copy: not published (see `source_changed`).
    let res = match res {
        Ok(PumpEnd::Done) => match source_changed(&reader, &at_open, out.at_end).await {
            Ok(None) => Ok(PumpEnd::Done),
            Ok(Some(i)) => {
                close_writer(&writer).await;
                close_reader(&reader).await;
                let _ = run.temps.remove_partial_of(dst).await;
                if *counted > 0 {
                    rewind_bytes(&run.tracker, *counted);
                    *counted = 0;
                }
                return Ok(Pass::Replan(i));
            }
            Err(e) => Err(e),
        },
        // A source that got shorter is a source that changed.
        Err(SftpError::SizeMismatch {
            path,
            expected,
            actual,
        }) => {
            if let Ok(Some(i)) = source_changed(&reader, &at_open, out.at_end).await {
                close_writer(&writer).await;
                close_reader(&reader).await;
                let _ = run.temps.remove_partial_of(dst).await;
                if *counted > 0 {
                    rewind_bytes(&run.tracker, *counted);
                    *counted = 0;
                }
                return Ok(Pass::Replan(i));
            }
            Err(SftpError::SizeMismatch {
                path,
                expected,
                actual,
            })
        }
        other => other,
    };
    match res {
        Ok(PumpEnd::Done) => {}
        Ok(PumpEnd::Stopped(sig)) => {
            if sig != Signal::Cancel
                && let Writer::Remote(f) = &writer
                && let Ok(a) = f.fstat().await
                && let Some(size) = a.size
            {
                run.temps.set_remote_seen(dst, Some((size, a.mtime)));
            }
            close_writer(&writer).await;
            close_reader(&reader).await;
            if sig == Signal::Cancel {
                let gone = run.temps.remove_partial_of(dst).await;
                if run.ctl.transfer_signal() != Signal::Cancel {
                    // Only this file was cancelled (the user skipped it).
                    if gone {
                        run.temps.keep(dst, &ident_req, None);
                    } else if !dst.is_usable() {
                        // The session is dead: the partial file is still there. Fail the file so
                        // the queue retries on a new session (the ledger still knows the file).
                        return Err(SftpError::ConnectionLost(
                            "the partial file of a skipped file could not be removed".into(),
                        ));
                    }
                }
                return Ok(Pass::Done(FileOutcome::Cancelled));
            }
            // Paused: the entry stays, the next attempt continues the temporary file.
            return Ok(Pass::Done(FileOutcome::Paused));
        }
        Err(e) => {
            close_writer(&writer).await;
            close_reader(&reader).await;
            if !o.keep_partial_on_failure {
                // (If it cannot be removed now the entry stays and a clean-up or the next attempt finds it.)
                let _ = run.temps.remove_partial_of(dst).await;
            }
            return Err(e);
        }
    }

    // 5. Finish: attributes, flush, publish (never over a file that was not decided about).
    let ctx = Publishing {
        run,
        dst,
        replace: replace.as_ref(),
        wrote: bytes_written,
    };
    let fin = finish(&ctx, writer, &temp, &final_dst, src_info).await;
    close_reader(&reader).await;
    match fin {
        Ok(Fin::Done(stamp)) => {
            run.temps
                .finish(dst, &ident_req, final_dst.name_bytes(), stamp);
            Ok(Pass::Done(FileOutcome::Completed {
                bytes: bytes_written,
                resumed_from: start,
                destination: final_dst.display(),
            }))
        }
        // A file is at the final name that was not there, or not that one, when the answer was given:
        // the finished temporary file stays (the ledger has it), and the question is asked again.
        Ok(Fin::Exists) => Ok(Pass::Again),
        Err(e) => {
            if !o.keep_partial_on_failure
                || matches!(
                    e,
                    SftpError::ReplaceUnavailable { .. } | SftpError::NoReplaceUnavailable { .. }
                )
            {
                let _ = run.temps.remove_partial_of(dst).await;
            }
            Err(e)
        }
    }
}

/// The bytes of a local name, as the file system has them (never a lossy copy: the user is told where their
/// file is, and a name that is not valid text must still lead to it).
fn os_name_bytes(n: &std::ffi::OsStr) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        n.as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        n.to_string_lossy().into_owned().into_bytes()
    }
}

fn precheck(run: &Run) -> Result<(), Signal> {
    match run.ctl.signal() {
        Signal::Run => Ok(()),
        s => Err(s),
    }
}

fn stopped(s: Signal) -> FileOutcome {
    if s == Signal::Cancel {
        FileOutcome::Cancelled
    } else {
        FileOutcome::Paused
    }
}

/// Bytes at the start of a partial file compared with the source before it is continued, whatever
/// `resume_check_bytes` says. Size, mtime and the tail alone cannot see a source that was rewritten
/// in place (same size, same mtime) and differs only in the part the tail does not cover.
const RESUME_HEAD_BYTES: usize = 64 * 1024;

/// Do the first `RESUME_HEAD_BYTES` and the last `n` bytes of `dst[..have]` equal the same ranges of
/// `src`? With `n == 0` the head is still compared (`have == 0`: nothing to compare, the copy
/// starts from the beginning). One read of each file, or two when head and tail are apart.
async fn tail_matches(src: &Place, dst: &Dest, have: u64, n: usize) -> Result<bool, SftpError> {
    if have == 0 {
        return Ok(true);
    }
    let head = usize::try_from(have).map_or(RESUME_HEAD_BYTES, |h| h.min(RESUME_HEAD_BYTES));
    let tail = usize::try_from(have).map_or(n, |h| h.min(n));
    let tail_off = have - tail as u64;
    // Head and tail touch or overlap: one read covers both.
    let ranges: Vec<(u64, usize)> = if tail == 0 || tail_off <= head as u64 {
        // `tail == 0`: the head only. Otherwise the tail starts inside the head or right at its end, so
        // `[0, have)` is one range (`have <= head + tail`).
        vec![(
            0,
            if tail == 0 {
                head
            } else {
                head.max(usize::try_from(have).unwrap_or(head))
            },
        )]
    } else {
        vec![(0, head), (tail_off, tail)]
    };
    for (off, len) in ranges {
        let (a, b) = tokio::join!(src.read_range(off, len), dst.read_range(off, len));
        // A read that failed because the session is gone says nothing about the file: the attempt
        // fails and is retried, it does not decide that the file is not ours. (A file that cannot be
        // opened or is too short does not match.)
        for r in [&a, &b] {
            if let Err(e) = r
                && (e.lost_session() || e.is_transient())
            {
                return Err(e.clone());
            }
        }
        if !matches!((a, b), (Ok(a), Ok(b)) if a.len() == len && a == b) {
            return Ok(false);
        }
    }
    Ok(true)
}

async fn open_reader(src: &Place, follow: bool) -> Result<Reader, SftpError> {
    match src {
        Place::LocalIn(c) => {
            // Through the open parent directory, never following a link at the name.
            let n = c.name.clone();
            let f = localfs::on_dir(&c.dir, move |d| d.open_read(&n))
                .await
                .map_err(|e| SftpError::local("open", &c.path(), &e))?;
            Ok(Reader::Local(tokio::fs::File::from_std(f)))
        }
        Place::Local(p) => {
            // A link swapped in after the listing is not followed unless the policy says so.
            let pp = p.clone();
            let f = localfs::blocking(move || localfs::open_read(&pp, !follow))
                .await
                .map_err(|e| SftpError::local("open", p, &e))?;
            Ok(Reader::Local(tokio::fs::File::from_std(f)))
        }
        Place::Remote(c, p) => Ok(Reader::Remote(c.open_read(p).await?)),
    }
}

/// Open the temporary file `target` for writing from `start`. With `start > 0` the existing file is
/// continued, but only if it is the file we made: a regular file with one link owned by us (a hard
/// link, or a file of somebody else, planted at our predictable name is replaced and the file
/// restarted), and `expect_id` (when known) must still be its identity. A file that is gone or
/// is not ours restarts from nothing. Returns the offset writing really starts at and what
/// identifies the file (from the open handle).
///
/// [`SftpError::AtomicUnavailable`]: the file cannot be created (permission denied).
async fn open_writer(
    target: &Dest,
    record: (&TempFiles, &Dest),
    start: u64,
    expect_id: Option<(u64, u64)>,
    owned: Option<(Option<(u64, u64)>, u64)>,
    remote_seen: Option<(u64, Option<u32>)>,
) -> Result<(Writer, u64, Option<(u64, u64)>), SftpError> {
    match target {
        Dest::Local { dir, name } => {
            let shown = target.shown_path();
            let n = name.clone();
            let (temps, key) = (record.0.clone(), record.1.clone());
            let (file, start, id) = localfs::on_dir(dir, move |d| {
                let fresh = |d: &localfs::Dir| -> std::io::Result<(std::fs::File, u64)> {
                    // Only the file the ledger records as ours (same identity) is replaced, never written through;
                    // anything else at the name is left alone (the caller uses another name).
                    match d.lstat(&n)? {
                        Some(m) if m.kind == localfs::Kind::Dir => {
                            return Err(std::io::Error::other("is a directory"));
                        }
                        // (Only a file with the identity the ledger recorded: with none recorded, whatever is
                        // there is not ours.)
                        Some(m)
                            if m.kind == localfs::Kind::File
                                && owned.is_some_and(|(id, _)| match (id, m.id) {
                                    (Some(a), Some(b)) => a == b,
                                    (None, Some(_)) => false,
                                    (_, None) => true,
                                }) =>
                        {
                            d.remove_file(&n)?
                        }
                        Some(_) => {
                            return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists));
                        }
                        None => {}
                    }
                    #[cfg(test)]
                    open_temp_hook(&n);
                    Ok((d.create_new(&n)?, 0))
                };
                let (f, s) = if start > 0 {
                    #[cfg(test)]
                    open_temp_hook(&n);
                    match d.open_write(&n) {
                        Ok(f)
                            if expect_id.is_some_and(|e| localfs::file_id(&f) != Some(e))
                                || !localfs::is_plain_own_file(&f) =>
                        {
                            // Not the file we made: left alone.
                            drop(f);
                            return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists));
                        }
                        Ok(f) => (f, start),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => fresh(d)?,
                        // A link where the partial file was (the open never follows one): not ours, started again.
                        Err(e) if localfs::refused_a_link(&e) => {
                            return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists));
                        }
                        Err(e) => return Err(e),
                    }
                } else {
                    fresh(d)?
                };
                let id = localfs::file_id(&f);
                // (Recorded here, by the work that made the file: a cancel that drops the caller must not leave a
                // file the ledger cannot tell is its own.)
                temps.set_id(&key, id);
                Ok((f, s, id))
            })
            .await
            .map_err(|e| {
                if e.to_string() == "is a directory" {
                    SftpError::Exists {
                        path: target.display(),
                    }
                } else if e.kind() == std::io::ErrorKind::AlreadyExists {
                    SftpError::Conflict {
                        path: target.display(),
                    }
                } else if e.kind() == std::io::ErrorKind::PermissionDenied {
                    SftpError::AtomicUnavailable {
                        path: target.display(),
                    }
                } else {
                    SftpError::local("create", &shown, &e)
                }
            })?;
            let mut f = tokio::fs::File::from_std(file);
            if start > 0 {
                f.set_len(start)
                    .await
                    .map_err(|e| SftpError::local("truncate", &shown, &e))?;
                f.seek(SeekFrom::Start(start))
                    .await
                    .map_err(|e| SftpError::local("seek", &shown, &e))?;
            }
            Ok((Writer::Local { file: f, shown }, start, id))
        }
        Dest::Remote(c, p) => {
            let refused = |e: SftpError| {
                if e.is_permission_denied() {
                    SftpError::AtomicUnavailable {
                        path: target.display(),
                    }
                } else {
                    e
                }
            };
            // A resume continues a regular file that lstat shows (a link is never continued), and the
            // open handle must be that same file: the same size and modification time as lstat saw,
            // and, after a pause, what the ledger recorded when it left the file. The open itself cannot
            // refuse links in SFTP v3, so this comparison is the guard; what it cannot see is a hard link
            // to somebody's file planted at the name with identical size and time (a directory that
            // other accounts can write to is trusted: see the README).
            let mut resumed = None;
            if start > 0
                && let Some(a) = c.try_lstat(p).await?
            {
                // (Not a regular file any more: not ours, and left alone.)
                if a.file_type() != FileType::File {
                    return Err(SftpError::Conflict { path: p.display() });
                }
                match c.open_file(p, OpenFlags::WRITE, &Attrs::default()).await {
                    Ok(f) => {
                        let h = match f.fstat().await {
                            Ok(h) => h,
                            Err(e) => {
                                let _ = f.close().await;
                                return Err(e);
                            }
                        };
                        let same = matches!(h.file_type(), FileType::File | FileType::Unknown)
                            && h.size == a.size
                            && h.mtime == a.mtime
                            && remote_seen.is_none_or(|(sz, mt)| {
                                h.size == Some(sz) && (mt.is_none() || h.mtime == mt)
                            });
                        if same {
                            resumed = Some(f);
                        } else {
                            // Not the file we looked at, or not what a pause left: somebody's, left alone.
                            let _ = f.close().await;
                            return Err(SftpError::Conflict { path: p.display() });
                        }
                    }
                    Err(e) if e.is_no_such_file() => {}
                    Err(e) => return Err(refused(e)),
                }
            }
            let (f, start) = match resumed {
                Some(f) => (f, start),
                None => (
                    fresh_remote(c, p, owned.map(|(_, b)| b))
                        .await
                        .map_err(refused)?,
                    0,
                ),
            };
            Ok((Writer::Remote(f), start, None))
        }
    }
}

/// Does this remote directory treat names that differ only in case as one file (a Windows or macOS
/// server, a case-insensitive volume)? Asked of the directory, once, when a tree enters it: a file with a
/// lower-case name of ours is created and its upper-case spelling is looked up; the probe file is
/// removed. `None` when it cannot be tried (a directory we cannot write in): the rules stay as they were.
pub(crate) async fn remote_folds_case(
    temps: &TempFiles,
    c: &SftpClient,
    dir: &RemotePath,
) -> Option<bool> {
    // (Detached like the rename probe.)
    let guard = temps.inflight().enter();
    let (t, c2, d) = (temps.clone(), c.clone(), dir.clone());
    tokio::spawn(async move {
        let _guard = guard;
        let _gate = c2.probe_gate().await;
        case_probe(&t, &c2, &d).await
    })
    .await
    .unwrap_or(None)
}

async fn case_probe(temps: &TempFiles, c: &SftpClient, dir: &RemotePath) -> Option<bool> {
    remove_old_probes(temps, c).await;
    let name = String::from_utf8(probe_name()).ok()?;
    let (lower, upper) = (
        dir.join(name.as_bytes()),
        dir.join(name.to_uppercase().as_bytes()),
    );
    let attrs = Attrs {
        permissions: Some(0o600),
        ..Attrs::default()
    };
    let flags = OpenFlags::WRITE
        .or(OpenFlags::CREATE)
        .or(OpenFlags::EXCLUSIVE);
    let probe = Dest::Remote(c.clone(), lower.clone());
    temps.note_probe(probe.clone());
    let f = c.open_file(&lower, flags, &attrs).await.ok()?;
    let _ = f.close().await;
    let same = c.try_lstat(&upper).await.ok().map(|a| a.is_some());
    // (Forgotten only when it is gone: a refused removal leaves the file to the next probe or the clean-up,
    // and `find_orphans` lists it, the name being of our form.)
    if match c.remove_file(&lower).await {
        Ok(()) => true,
        Err(e) => e.is_no_such_file(),
    } {
        temps.forget_probe(&probe);
    }
    same
}

/// Probe files an earlier probe left (its connection was lost between creating and removing them): removed
/// through this session when it is the same server, otherwise left for the clean-up.
pub(crate) async fn remove_old_probes(temps: &TempFiles, c: &SftpClient) {
    for d in temps.take_probes() {
        match &d {
            Dest::Remote(old, p) if old.identity() == c.identity() => {
                let cl = if old.is_closed() { c } else { old };
                match cl.remove_file(p.clone()).await {
                    Ok(()) => {}
                    Err(e) if e.is_no_such_file() => {}
                    Err(_) => temps.note_probe(d.clone()),
                }
            }
            _ => temps.note_probe(d.clone()),
        }
    }
}

/// Create the remote temporary file `p` that did not exist: `CREATE | EXCLUSIVE`, so a link or a file planted
/// at the (predictable, visible) name is never written through. When the name is taken, it is removed (a link
/// is removed, not its target) and the create is tried again, a few times, only if `limit` is given (the caller
/// found the ledger's own file there) and the file is a regular file no larger than that (the largest size the
/// engine itself writes to the name). Anything else is `Conflict`, untouched (the caller uses another name).
async fn fresh_remote(
    c: &SftpClient,
    p: &RemotePath,
    limit: Option<u64>,
) -> Result<SftpFile, SftpError> {
    let attrs = Attrs {
        permissions: Some(0o600),
        ..Attrs::default()
    };
    let flags = OpenFlags::WRITE
        .or(OpenFlags::CREATE)
        .or(OpenFlags::EXCLUSIVE);
    for _ in 0..4 {
        let e = match c.open_file(p, flags, &attrs).await {
            Ok(f) => return Ok(f),
            Err(e) => e,
        };
        if e.lost_session() || e.is_transient() {
            return Err(e);
        }
        match c.try_lstat(p).await? {
            // Not there: the refusal is about something else (permission, a full disk).
            None => return Err(e),
            Some(a) if a.file_type() == FileType::Dir => {
                return Err(SftpError::Exists { path: p.display() });
            }
            // The ledger's own file, as far as a remote file can be told: a regular file of at most the size the
            // engine writes to this name.
            Some(a)
                if a.file_type() == FileType::File
                    && matches!((a.size, limit), (Some(s), Some(l)) if s <= l) =>
            {
                c.remove_file(p).await.map_err(|_| e)?
            }
            // Anything else (a link, a larger file, no limit): somebody else's, left alone (the caller uses another name).
            Some(_) => return Err(SftpError::Conflict { path: p.display() }),
        }
    }
    Err(SftpError::Conflict { path: p.display() })
}

async fn close_writer(w: &Writer) {
    match w {
        Writer::Local { .. } => {}
        Writer::Remote(f) => {
            let _ = f.close().await;
        }
    }
}

async fn close_reader(r: &Reader) {
    if let Reader::Remote(f) = r {
        let _ = f.close().await;
    }
}

/// The permission bits a downloaded file gets: the source's, minus what the umask takes (or
/// exactly as sent when asked), and never setuid, setgid or sticky.
pub(crate) fn local_file_mode(o: &TransferOptions, src_mode: Option<u32>, um: u32) -> u32 {
    match (o.preserve_permissions, src_mode) {
        (true, Some(m)) => {
            let m = m & 0o777;
            if o.exact_permissions { m } else { m & !um }
        }
        _ => 0o666 & !um,
    }
}

/// The same for a file sent to a server, whose umask we do not know: group and other write go.
/// When [`TransferOptions::remote_mode`] is set, it wins and keeps `0o7777` (including special bits).
fn remote_file_mode(o: &TransferOptions, src_mode: Option<u32>) -> u32 {
    if let Some(m) = o.remote_mode {
        return m & 0o7777;
    }
    match (o.preserve_permissions, src_mode) {
        (true, Some(m)) => {
            let m = m & 0o777;
            if o.exact_permissions { m } else { m & !0o022 }
        }
        _ => 0o644,
    }
}

/// A [`Stamp`] as the local file system's own record (for the no-replace checks of a rename).
fn stamp_meta(s: &Stamp) -> localfs::Meta {
    let kind = match s.kind {
        FileType::File => localfs::Kind::File,
        FileType::Dir => localfs::Kind::Dir,
        FileType::Symlink => localfs::Kind::Symlink,
        _ => localfs::Kind::Other,
    };
    localfs::Meta {
        kind,
        size: s.size.unwrap_or(0),
        mtime: s.mtime,
        mode: None,
        id: s.id,
        nanos: s.nanos,
    }
}

/// What publishing a file needs to know.
struct Publishing<'a> {
    run: &'a Run,
    /// The requested destination (the ledger's key).
    dst: &'a Dest,
    /// The file the answer was about: the only one that may be replaced.
    replace: Option<&'a Stamp>,
    /// How many bytes this engine wrote to the temporary file and had acknowledged (what the file must measure).
    wrote: u64,
}

/// How a finished file ended up.
enum Fin {
    /// Published; the stamp is what the file looks like now.
    Done(Stamp),
    /// Something is at the final name that was not decided about; nothing was replaced.
    Exists,
}

/// Test hook: runs on the blocking pool right after a local file was published, with its final
/// name (a test registers one for a name of its own, so tests running together do not see it).
#[cfg(test)]
type PublishHook = std::sync::Arc<dyn Fn(&std::ffi::OsStr) + Send + Sync>;
#[cfg(test)]
static AFTER_LOCAL_PUBLISH: std::sync::Mutex<Option<PublishHook>> = std::sync::Mutex::new(None);

/// Test record: final names of local files whose data was fsynced before the publishing rename.
#[cfg(test)]
static FSYNCED_LOCAL: std::sync::Mutex<Vec<std::ffi::OsString>> = std::sync::Mutex::new(Vec::new());

/// Test hook: runs on the blocking pool at two points of a local publish ("before_check": before the look at the
/// temporary name, "after_check": between that look and the rename), with the final name.
#[cfg(test)]
type StageHook = std::sync::Arc<dyn Fn(&std::ffi::OsStr, &str) + Send + Sync>;
#[cfg(test)]
static LOCAL_PUBLISH_STAGE: std::sync::Mutex<Option<StageHook>> = std::sync::Mutex::new(None);

/// Test hook: for a final name, what a publish does just before its exchange (see
/// `localfs::arm_failed_give_back`); one entry per test, keyed by name.
#[cfg(all(test, unix))]
type SwapHook = std::sync::Arc<dyn Fn() + Send + Sync>;
#[cfg(all(test, unix))]
static FAIL_GIVE_BACK_FOR: std::sync::Mutex<Vec<(String, SwapHook)>> =
    std::sync::Mutex::new(Vec::new());

/// Test hook: runs between the look at a new local temporary name and the exclusive create of it.
#[cfg(test)]
static OPEN_TEMP: std::sync::Mutex<Option<StageHook>> = std::sync::Mutex::new(None);

#[cfg(test)]
fn open_temp_hook(name: &std::ffi::OsStr) {
    let hook = OPEN_TEMP.lock().unwrap().clone();
    if let Some(h) = hook {
        h(name, "create");
    }
}

#[cfg(test)]
fn stage_hook(name: &std::ffi::OsStr, stage: &str) {
    let hook = LOCAL_PUBLISH_STAGE.lock().unwrap().clone();
    if let Some(h) = hook {
        h(name, stage);
    }
}

/// Attributes, flush, publish. The stamp it returns is read back from the open file: a file
/// system may round what was set, and a server may ignore it.
async fn finish(
    p: &Publishing<'_>,
    writer: Writer,
    target: &Dest,
    final_dst: &Dest,
    src: &Info,
) -> Result<Fin, SftpError> {
    let run = p.run;
    let o = &*run.opts;
    match writer {
        Writer::Local { mut file, shown } => {
            file.flush()
                .await
                .map_err(|e| SftpError::local("write", &shown, &e))?;
            let std_file = file.into_std().await;
            let mode = local_file_mode(o, src.mode, run.umask);
            let mtime = if o.preserve_mtime { src.mtime } else { None };
            // A rename over an existing file is fsynced even by default: a crash right after "Completed"
            // must not leave the old name pointing at an empty file. A new name needs none.
            let (fsync, lenient) = (o.fsync || p.replace.is_some(), o.lenient_attributes);
            let (Dest::Local { dir, name: tname }, Dest::Local { name: fname, .. }) =
                (target, final_dst)
            else {
                return Err(SftpError::Internal(
                    "local writer without a local destination".into(),
                ));
            };
            let (tname, fname) = (tname.clone(), fname.clone());
            let replace = p.replace.map(stamp_meta);
            // The publishing rename runs on the blocking pool and finishes even if this future is dropped (a
            // cancel): the ledger is told what the file will look like under its final name before it happens.
            let (temps, key) = (run.temps.clone(), p.dst.clone());
            let r = localfs::on_dir(dir, move |d| {
                // Attributes go on the open file, before the name is published: nothing here
                // resolves a path, so a swapped name cannot redirect them.
                let mut soft: Option<(&'static str, std::io::Error)> = None;
                if let Some(m) = mtime {
                    let t = std::time::UNIX_EPOCH + Duration::from_secs(u64::from(m));
                    if let Err(e) = std_file.set_modified(t) {
                        soft = Some(("set mtime", e));
                    }
                }
                if let Err(e) = localfs::set_file_mode(&std_file, mode) {
                    soft.get_or_insert(("set permissions", e));
                }
                if let (Some((what, e)), false) = (&soft, lenient) {
                    return Err(std::io::Error::new(e.kind(), format!("{what}: {e}")));
                }
                if fsync {
                    std_file.sync_all()?;
                    #[cfg(test)]
                    FSYNCED_LOCAL
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(fname.clone());
                }
                let seen = std_file.metadata().ok().map(|m| localfs::meta_from_std(&m));
                drop(std_file);
                if let Some(m) = &seen {
                    temps.set_publishing(
                        &key,
                        Some(Stamp {
                            kind: FileType::File,
                            size: Some(m.size),
                            mtime: m.mtime,
                            id: m.id,
                            nanos: m.nanos,
                        }),
                    );
                }
                // The temporary name must still be the file we wrote: somebody may have put a link or another
                // file there since (publishing renames the *name*, so it would publish the replacement). If
                // not, nothing is published and the file is started again. (A look and a rename are two
                // steps, and the time between them is all that is left.)
                #[cfg(test)]
                stage_hook(&fname, "before_check");
                if let Some(m) = &seen {
                    let still = matches!(
                        d.lstat(&tname)?,
                        Some(n) if n.kind == localfs::Kind::File && (m.id.is_none() || n.id == m.id)
                    );
                    if !still {
                        return Ok((seen, localfs::Publish::Exists(None)));
                    }
                }
                #[cfg(test)]
                stage_hook(&fname, "after_check");
                #[cfg(all(test, unix))]
                {
                    let armed = FAIL_GIVE_BACK_FOR
                        .lock()
                        .unwrap()
                        .iter()
                        .find(|(n, _)| fname == n.as_str())
                        .map(|(_, h)| h.clone());
                    if let Some(h) = armed {
                        localfs::arm_failed_give_back(Box::new(move || h()));
                    }
                }
                let published = d.publish(&tname, &fname, replace.as_ref())?;
                #[cfg(all(test, unix))]
                localfs::disarm_failed_give_back();
                // What is at the final name must be the file we wrote. A link swapped in at the temporary
                // name after the look above was published by the rename; the link (never what it points
                // at) is taken away again and the file is started again. (Only a link: anything else at the
                // name may be somebody's new file.)
                if published == localfs::Publish::Done
                    && let Some(m) = &seen
                    && m.id.is_some()
                    && let Some(n) = d.lstat(&fname)?
                    && n.kind == localfs::Kind::Symlink
                {
                    let _ = d.remove_file(&fname);
                    return Ok((seen, localfs::Publish::Exists(None)));
                }
                #[cfg(test)]
                {
                    let hook = AFTER_LOCAL_PUBLISH.lock().unwrap().clone();
                    if let Some(h) = hook {
                        h(&fname);
                    }
                }
                if fsync && published == localfs::Publish::Done {
                    d.sync()?;
                }
                Ok((seen, published))
            })
            .await;
            let (seen, published) = match r.map_err(|e| SftpError::local("finish", &shown, &e))? {
                (_, localfs::Publish::Exists(_)) => {
                    run.temps.set_publishing(p.dst, None);
                    return Ok(Fin::Exists);
                }
                (seen, pb) => (seen, pb),
            };
            if let localfs::Publish::NotRestored(kept) = &published {
                // The exchange put our file at the final name but could not give the displaced file back; it is
                // somebody's. Normally it was renamed to a name that says what it is (and that no start of ours
                // would delete); the ledger keeps where, for the caller to tell the user. If even that failed it
                // sits at our temporary name: never ours again, never deleted.
                let at = match kept {
                    Some(k) => final_dst.sibling(&os_name_bytes(k)),
                    None => {
                        run.temps.mark_not_ours(target);
                        target.clone()
                    }
                };
                run.temps.note_displaced(final_dst.display(), at.display());
            }
            Ok(Fin::Done(match seen {
                Some(m) => Stamp {
                    kind: FileType::File,
                    size: Some(m.size),
                    mtime: m.mtime,
                    id: m.id,
                    nanos: m.nanos,
                },
                // Could not read it back: a stamp that matches nothing, so it is looked at again.
                None => Stamp {
                    kind: FileType::File,
                    size: None,
                    mtime: None,
                    id: None,
                    nanos: None,
                },
            }))
        }
        Writer::Remote(f) => {
            let attrs = Attrs {
                permissions: Some(remote_file_mode(o, src.mode)),
                atime: if o.preserve_mtime { src.mtime } else { None },
                mtime: if o.preserve_mtime { src.mtime } else { None },
                ..Attrs::default()
            };
            // (Only through the handle. A server that refuses `fsetstat` on a handle fails the file unless
            // `lenient_attributes` is set: setting them by path could land on a link planted at the name.)
            if let Err(e) = f.set_attrs(&attrs).await
                && !o.lenient_attributes
            {
                let _ = f.close().await;
                return Err(e);
            }
            if o.fsync || p.replace.is_some() {
                match f.fsync().await {
                    Ok(()) | Err(SftpError::Unsupported { .. }) => {}
                    Err(e) => {
                        let _ = f.close().await;
                        return Err(e);
                    }
                }
            }
            // What the server says the file is, after everything was set: the next attempt
            // compares the destination with this, not with what we asked for.
            let stamp = match f.fstat().await {
                Ok(a) => {
                    let mut i = Info::from_attrs(&a);
                    i.kind = FileType::File;
                    Stamp::of(&i)
                }
                Err(e) => {
                    let _ = f.close().await;
                    return Err(e);
                }
            };
            f.close().await?;
            // The temporary file must be exactly as long as what this engine wrote and had acknowledged (not the
            // source's stat size, which a file under /proc or a log reports as 0): more means somebody extended it
            // (a resume refuses such a file, this catches it between our last write and now), less means it was cut.
            let refuse = |why: &'static str| {
                // Not ours any more: never published, never removed (by this or a later attempt), the copy goes on
                // under another name.
                let _ = why;
                run.temps.set_publishing(p.dst, None);
                run.temps.disown_temp(p.dst, target);
            };
            if matches!(stamp.size, Some(have) if have != p.wrote) {
                refuse("size");
                return Ok(Fin::Exists);
            }
            if let (Dest::Remote(c, tp), Dest::Remote(_, fp)) = (target, final_dst) {
                run.temps.set_publishing(p.dst, Some(stamp.clone()));
                match remote_publish(p, c, tp, fp, &stamp).await {
                    Ok(Pub::Done) => {}
                    Ok(Pub::Exists) => {
                        run.temps.set_publishing(p.dst, None);
                        return Ok(Fin::Exists);
                    }
                    Ok(Pub::TempChanged) => {
                        refuse("temporary name");
                        return Ok(Fin::Exists);
                    }
                    Err(e) => {
                        // A refusal that did not publish is not a publish in doubt; only a lost session leaves
                        // the question open (the next attempt looks for our file at the final name).
                        if !(e.lost_session() || e.is_transient()) {
                            run.temps.set_publishing(p.dst, None);
                        }
                        return Err(e);
                    }
                }
            }
            Ok(Fin::Done(stamp))
        }
    }
}

/// What a remote publish did.
enum Pub {
    Done,
    /// Something is at the final name that was not decided about; nothing was changed.
    Exists,
    /// The temporary name is not the file we wrote any more (a link or another file swapped in); nothing was
    /// published and the name is not ours.
    TempChanged,
}

/// Publish the remote temporary file `tp` as `fp`. [`Pub::Exists`]: something is at `fp` that was not
/// decided about (nothing was changed). Without `p.replace` nothing at `fp` is ever replaced (see
/// [`publish_new`]); with it only the file it describes is, by `posix-rename`. A server without it
/// cannot replace a file atomically (the only way left is to remove the file first, or move it aside
/// and hope the connection survives), so that is refused with [`SftpError::ReplaceUnavailable`] (a
/// transfer notices before it writes: see `transfer_pass`).
async fn remote_publish(
    p: &Publishing<'_>,
    c: &SftpClient,
    tp: &RemotePath,
    fp: &RemotePath,
    written: &Stamp,
) -> Result<Pub, SftpError> {
    let Some(st) = p.replace else {
        return publish_new(&p.run.temps, c, tp, fp, written).await;
    };
    // The look at the temporary name comes first: nothing sits between the look at the target and the rename.
    if c.extensions().posix_rename && !temp_is_what_we_wrote(c, tp, written).await? {
        return Ok(Pub::TempChanged);
    }
    match c.try_lstat(fp).await?.map(|a| Info::from_attrs(&a)) {
        None => return publish_new(&p.run.temps, c, tp, fp, written).await,
        Some(i) if !st.matches(&i) || i.kind != FileType::File => return Ok(Pub::Exists),
        Some(_) => {}
    }
    if c.extensions().posix_rename {
        // (Straight to `posix-rename`: the look at the target above is the engine's own, and the source is
        // our temporary name, never the target.)
        c.posix_rename_direct(tp, fp).await?;
        return Ok(Pub::Done);
    }
    Err(SftpError::ReplaceUnavailable {
        path: Dest::Remote(c.clone(), fp.clone()).display(),
    })
}

/// Publish under a name nobody decided about: it must fail if the name is taken. A plain
/// `SSH_FXP_RENAME` does that on most servers; some replace, which the session probe finds out
/// ([`ensure_rename_probe`]). There the file is published with `hardlink@openssh.com` (which fails when
/// the target exists) and the temporary name is removed; without it the file fails
/// ([`SftpError::NoReplaceUnavailable`]) rather than risk replacing a file.
async fn publish_new(
    temps: &TempFiles,
    c: &SftpClient,
    tp: &RemotePath,
    fp: &RemotePath,
    written: &Stamp,
) -> Result<Pub, SftpError> {
    if let Some(dir) = fp.parent() {
        ensure_rename_probe(temps, c, &dir).await?;
    }
    if !temp_is_what_we_wrote(c, tp, written).await? {
        return Ok(Pub::TempChanged);
    }
    if c.rename_replaces() == Some(true) {
        if !c.extensions().hardlink {
            return Err(SftpError::NoReplaceUnavailable {
                path: Dest::Remote(c.clone(), fp.clone()).display(),
            });
        }
        return match c.hardlink(tp, fp).await {
            Ok(()) => {
                // Our file has two names until this works; if it does not, the next attempt recognises
                // its own published copy and finishes by removing the temporary name.
                c.remove_file(tp).await?;
                Ok(Pub::Done)
            }
            Err(SftpError::Exists { .. }) => Ok(Pub::Exists),
            Err(e) => Err(e),
        };
    }
    match c.rename(tp.clone(), fp.clone(), false).await {
        Ok(()) => Ok(Pub::Done),
        Err(SftpError::Exists { .. }) => Ok(Pub::Exists),
        Err(e) => Err(e),
    }
}

/// Just before the remote publish (a rename or a hard link works on the *name*): is the temporary name still a
/// regular file of the size the open handle last reported? `false`: a link or another file was swapped in, and
/// nothing is published. (The modification time is not compared: a server may set it when the handle is
/// closed. What is left is the time between this look and the rename, and a regular file of the same size
/// swapped in: see the README.)
async fn temp_is_what_we_wrote(
    c: &SftpClient,
    tp: &RemotePath,
    written: &Stamp,
) -> Result<bool, SftpError> {
    Ok(match c.try_lstat(tp).await? {
        Some(a) => {
            let i = Info::from_attrs(&a);
            i.kind == FileType::File && !differs(i.size, written.size)
        }
        None => false,
    })
}

fn probe_name() -> Vec<u8> {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
    // (The form of our temporary names, so a probe file that survives is listed by `find_orphans`.)
    format!(".probe.{:016x}.nekopart", h.finish()).into_bytes()
}

/// Once per session: does a plain rename onto an existing file replace it? Two temporary files of ours are
/// created in `dir` (which holds our temporary file already: it is writable), one is renamed onto the
/// other with the plain rename, the answer is recorded on the session, and both are removed. Nothing of
/// anybody else's is involved. When the files cannot be made (no permission) nothing is recorded and the
/// next publish asks again; only a lost session is an error.
async fn ensure_rename_probe(
    temps: &TempFiles,
    c: &SftpClient,
    dir: &RemotePath,
) -> Result<(), SftpError> {
    if c.rename_replaces().is_some() {
        return Ok(());
    }
    // Detached, and counted in the ledger's in-flight work: a cancel that drops the caller does not drop the
    // probe half way (two stray files), and the clean-up that follows waits for it.
    let guard = temps.inflight().enter();
    let (t, c2, d) = (temps.clone(), c.clone(), dir.clone());
    tokio::spawn(async move {
        let _guard = guard;
        let _gate = c2.probe_gate().await;
        // (Another file probed while this one waited?)
        if c2.rename_replaces().is_some() {
            return Ok(());
        }
        rename_probe(&t, &c2, &d).await
    })
    .await
    .unwrap_or(Ok(()))
}

async fn rename_probe(
    temps: &TempFiles,
    c: &SftpClient,
    dir: &RemotePath,
) -> Result<(), SftpError> {
    remove_old_probes(temps, c).await;
    let (a, b) = (dir.join(&probe_name()), dir.join(&probe_name()));
    let (da, db) = (
        Dest::Remote(c.clone(), a.clone()),
        Dest::Remote(c.clone(), b.clone()),
    );
    // (Noted before they exist, forgotten once removed: a connection that dies in between leaves them to
    // the next probe or the clean-up.)
    temps.note_probe(da.clone());
    temps.note_probe(db.clone());
    let attrs = Attrs {
        permissions: Some(0o600),
        ..Attrs::default()
    };
    let flags = OpenFlags::WRITE
        .or(OpenFlags::CREATE)
        .or(OpenFlags::EXCLUSIVE);
    let mut outcome: Result<Option<bool>, SftpError> = Ok(None);
    let mut made = 0;
    for n in [&a, &b] {
        match c.open_file(n, flags, &attrs).await {
            Ok(f) => {
                let _ = f.close().await;
                made += 1;
            }
            Err(e) if e.lost_session() || e.is_transient() => {
                outcome = Err(e);
                break;
            }
            Err(_) => break,
        }
    }
    if made == 2 && outcome.is_ok() {
        outcome = match c.rename_plain(&a, &b).await {
            Ok(()) => Ok(Some(true)),
            Err(e) if e.lost_session() || e.is_transient() => Err(e),
            Err(_) => Ok(Some(false)),
        };
    }
    // (Removal is best effort: a name left behind is ours, hidden, and listed by `find_orphans`.)
    let mut removed = true;
    for n in [&a, &b] {
        removed &= match c.remove_file(n).await {
            Ok(()) => true,
            Err(e) => e.is_no_such_file(),
        };
    }
    if removed {
        temps.forget_probe(&da);
        temps.forget_probe(&db);
    }
    if let Some(r) = outcome? {
        c.set_rename_replaces(r);
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn run_for_tests() -> Run {
        Run {
            opts: Arc::new(TransferOptions {
                name_rules: LocalNameRules::UNIX,
                ..TransferOptions::default()
            }),
            ctl: ControlToken::new(),
            tracker: Arc::new(Tracker::new(Duration::from_secs(1), Box::new(|_| {}))),
            ask: Arc::new(tokio::sync::Mutex::new(())),
            temps: TempFiles::new(),
            umask: 0o022,
            files: None,
            fctl: FileControl::new(),
            label: None,
        }
    }

    /// Finding 16: the walk saw a regular file; by the time it is opened a link stands there.
    #[tokio::test]
    async fn a_source_that_became_a_link_is_refused_unless_following_is_allowed() {
        let d = tempfile::tempdir().unwrap();
        let secret = d.path().join("secret");
        std::fs::write(&secret, b"TOP SECRET").unwrap();
        let link = d.path().join("swapped");
        std::os::unix::fs::symlink(&secret, &link).unwrap();
        let info = Info {
            kind: FileType::File,
            size: Some(10),
            mtime: None,
            mode: Some(0o644),
            id: None,
            nanos: None,
        };
        let run = run_for_tests();
        let out = d.path().join("out");
        let dst = Dest::for_place(&Place::Local(out.clone()), true, &Arc::default())
            .await
            .unwrap();
        let r = transfer_file(&run, &Place::Local(link.clone()), &dst, &info, None, false).await;
        assert!(matches!(r, Err(SftpError::Local { .. })), "{r:?}");
        assert!(!out.exists(), "the secret was copied");
        let r = transfer_file(&run, &Place::Local(link), &dst, &info, None, true)
            .await
            .unwrap();
        assert!(matches!(r, FileOutcome::Completed { .. }), "{r:?}");
        assert_eq!(std::fs::read(&out).unwrap(), b"TOP SECRET");
    }

    /// A cancel lands after the local publishing rename ran and before the ledger was told the file
    /// is finished (the run is dropped at the end of the grace period while the rename's blocking
    /// job is still going). The ledger was told what the file would look like before the rename,
    /// so the clean-up that follows records it as finished: continuing the transfer copies nothing
    /// again. Before, the entry was dropped (its temporary file is gone) and "keep both" copied
    /// the file a second time under the next free name.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_cancel_after_the_local_publish_does_not_lead_to_a_second_copy() {
        use super::super::engine::{TransferHooks, TransferResult, run_transfer_with};
        let d = tempfile::tempdir().unwrap();
        let (src, dst) = (d.path().join("src"), d.path().join("hookme-publish"));
        std::fs::write(&src, vec![7u8; 5000]).unwrap();
        std::fs::write(&dst, b"USER").unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let tx = std::sync::Mutex::new(tx);
        *AFTER_LOCAL_PUBLISH.lock().unwrap() = Some(Arc::new(move |n: &std::ffi::OsStr| {
            if n == "hookme-publish (1)" {
                let _ = tx.lock().unwrap().send(());
                std::thread::sleep(Duration::from_millis(900));
            }
        }));
        let opts = || TransferOptions {
            conflict: ConflictPolicy::Rename,
            name_rules: LocalNameRules::UNIX,
            ..TransferOptions::default()
        };
        let temps = TempFiles::new();
        let ctl = ControlToken::new();
        let first = tokio::spawn({
            let (s, t, c) = (src.clone(), dst.clone(), ctl.clone());
            let h = TransferHooks {
                temps: temps.clone(),
                ..TransferHooks::default()
            };
            async move { run_transfer_with(&Place::Local(s), &Place::Local(t), opts(), c, h).await }
        });
        tokio::task::spawn_blocking(move || rx.recv_timeout(Duration::from_secs(10)))
            .await
            .unwrap()
            .expect("the local publish never ran");
        ctl.cancel();
        let r = first.await.unwrap().unwrap();
        assert!(
            matches!(r, TransferResult::File(FileOutcome::Cancelled)),
            "{r:?}"
        );
        let cr = temps.remove_all(Duration::from_secs(10)).await;
        assert_eq!(cr.failed, 0, "{cr:?}");
        *AFTER_LOCAL_PUBLISH.lock().unwrap() = None;
        let r = run_transfer_with(
            &Place::Local(src),
            &Place::Local(dst.clone()),
            opts(),
            ControlToken::new(),
            TransferHooks {
                temps: temps.clone(),
                ..TransferHooks::default()
            },
        )
        .await
        .unwrap();
        assert!(
            matches!(
                r,
                TransferResult::File(FileOutcome::Skipped(SkipReason::FinishedEarlier))
            ),
            "{r:?}"
        );
        let mut names: Vec<String> = std::fs::read_dir(d.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["hookme-publish", "hookme-publish (1)", "src"]);
        assert_eq!(std::fs::read(&dst).unwrap(), b"USER");
    }

    /// What the engine would use for `out` from `src` (size 5000, mtime 1_000_000), to set a scene by hand.
    async fn scene(
        d: &Path,
        conflict: ConflictPolicy,
    ) -> (Run, Place, Dest, Info, PathBuf, String) {
        let src = d.join("src");
        std::fs::write(&src, vec![7u8; 5000]).unwrap();
        // (The time the handle will say, or the copy is planned again with another identity and another temporary name.)
        std::fs::File::options()
            .write(true)
            .open(&src)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000))
            .unwrap();
        let info = Info {
            kind: FileType::File,
            size: Some(5000),
            mtime: Some(1_000_000),
            mode: Some(0o644),
            id: None,
            nanos: None,
        };
        let mut run = run_for_tests();
        run.opts = Arc::new(TransferOptions {
            conflict,
            name_rules: LocalNameRules::UNIX,
            ..TransferOptions::default()
        });
        let out = d.join("out");
        let dst = Dest::for_place(&Place::Local(out.clone()), true, &Arc::default())
            .await
            .unwrap();
        let place = Place::Local(src);
        let ident = identity(
            &dst.name_bytes(),
            &place.key_bytes(),
            info.size,
            info.mtime,
            &place.server(),
            b"",
        );
        let tname = String::from_utf8(temp_name(&dst.name_bytes(), &ident, 0)).unwrap();
        (run, place, dst, info, out, tname)
    }

    /// Review 5: the link that publishes a file worked and removing the temporary name did not: the
    /// file has two names. The next attempt must see its own published copy (same inode) and finish by
    /// removing the temporary name; it is not a conflict (with "keep both" it used to become `out (1)`).
    #[tokio::test]
    async fn a_file_with_two_names_after_a_failed_unlink_is_finished_not_a_conflict() {
        let d = tempfile::tempdir().unwrap();
        let (run, place, dst, info, out, tname) = scene(d.path(), ConflictPolicy::Rename).await;
        let tpath = d.path().join(&tname);
        std::fs::write(&tpath, vec![7u8; 5000]).unwrap();
        std::fs::hard_link(&tpath, &out).unwrap();
        let st = Stamp::of(&Info::from_meta(&std::fs::metadata(&out).unwrap()));
        run.temps.begin_temp(
            &dst,
            &identity(
                &dst.name_bytes(),
                &place.key_bytes(),
                info.size,
                info.mtime,
                &place.server(),
                b"",
            ),
            dst.sibling(tname.as_bytes()),
            dst.clone(),
            None,
        );
        run.temps.set_publishing(&dst, Some(st));
        let r = transfer_file(&run, &place, &dst, &info, None, false)
            .await
            .unwrap();
        assert!(matches!(r, FileOutcome::Completed { .. }), "{r:?}");
        assert!(!tpath.exists(), "the second name was not removed");
        assert!(!d.path().join("out (1)").exists(), "a conflict with itself");
        assert_eq!(std::fs::read(&out).unwrap(), vec![7u8; 5000]);
    }

    /// Review 6: a pipelined remote write may fail while later ones succeed, so the size of a partial file is the
    /// highest offset written, not the end of what was acknowledged. The ledger records that end; a resume
    /// starts at the smaller of it and the size. (Here the local copy of the situation: the file is longer
    /// than the acknowledged end and holds zeros in between, with the right bytes at the very end, where the
    /// tail check looks.)
    #[tokio::test]
    async fn a_resume_starts_at_the_acknowledged_end_not_at_the_size_of_the_file() {
        let d = tempfile::tempdir().unwrap();
        let (run, place, dst, info, out, tname) = scene(d.path(), ConflictPolicy::Rename).await;
        let tpath = d.path().join(&tname);
        let mut part = vec![7u8; 5000];
        part[1000..4000].fill(0);
        std::fs::write(&tpath, &part).unwrap();
        let ident = identity(
            &dst.name_bytes(),
            &place.key_bytes(),
            info.size,
            info.mtime,
            &place.server(),
            b"",
        );
        run.temps.begin_temp(
            &dst,
            &ident,
            dst.sibling(tname.as_bytes()),
            dst.clone(),
            None,
        );
        run.temps.set_id(
            &dst,
            Info::from_meta(&std::fs::metadata(&tpath).unwrap()).id,
        );
        run.temps.set_acked(&dst, 1000);
        let r = transfer_file(&run, &place, &dst, &info, None, false)
            .await
            .unwrap();
        assert!(matches!(r, FileOutcome::Completed { .. }), "{r:?}");
        assert_eq!(
            std::fs::read(&out).unwrap(),
            vec![7u8; 5000],
            "a hole was published"
        );
    }

    /// Review 6: a file at a temporary name that the ledger does not record (a new ledger after a restart, a
    /// re-enqueue, a file somebody put there) is never removed or written through: the next name is used.
    #[tokio::test]
    async fn a_file_at_our_temporary_name_that_the_ledger_does_not_record_is_never_removed() {
        let d = tempfile::tempdir().unwrap();
        let (run, place, dst, info, out, tname) = scene(d.path(), ConflictPolicy::Rename).await;
        let tpath = d.path().join(&tname);
        std::fs::write(&tpath, b"THE USER'S FILE").unwrap();
        let r = transfer_file(&run, &place, &dst, &info, None, false)
            .await
            .unwrap();
        assert!(matches!(r, FileOutcome::Completed { .. }), "{r:?}");
        assert_eq!(std::fs::read(&out).unwrap(), vec![7u8; 5000]);
        assert_eq!(std::fs::read(&tpath).unwrap(), b"THE USER'S FILE");
    }

    /// Review 6: the exchange of a decided replace displaced a file of the user's that is not the one the answer was
    /// about, and giving it back failed. It is kept under `<final>.displaced-<hex>` (a name no start of ours deletes
    /// and `find_orphans` does not list), our file is at the final name, and the ledger says where the user's file is.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_user_file_that_a_failed_give_back_displaced_is_kept_and_reported() {
        use super::super::engine::{TransferHooks, TransferResult, run_transfer_with};
        let d = tempfile::tempdir().unwrap();
        let name = "hookdisplaced".to_string();
        let (src, dst) = (d.path().join("src"), d.path().join(&name));
        std::fs::write(&src, vec![9u8; 20_000]).unwrap();
        std::fs::write(&dst, b"THE USER'S FIRST FILE").unwrap();
        let dst2 = dst.clone();
        FAIL_GIVE_BACK_FOR.lock().unwrap().push((
            name.clone(),
            Arc::new(move || {
                std::fs::remove_file(&dst2).unwrap();
                std::fs::write(&dst2, b"THE USER'S NEWER FILE, LONGER").unwrap();
            }),
        ));
        let temps = TempFiles::new();
        let r = run_transfer_with(
            &Place::Local(src),
            &Place::Local(dst.clone()),
            TransferOptions {
                conflict: ConflictPolicy::Overwrite,
                name_rules: LocalNameRules::UNIX,
                ..TransferOptions::default()
            },
            ControlToken::new(),
            TransferHooks {
                temps: temps.clone(),
                ..TransferHooks::default()
            },
        )
        .await;
        FAIL_GIVE_BACK_FOR
            .lock()
            .unwrap()
            .retain(|(n, _)| *n != name);
        assert!(
            matches!(r, Ok(TransferResult::File(FileOutcome::Completed { .. }))),
            "{r:?}"
        );
        assert_eq!(std::fs::read(&dst).unwrap(), vec![9u8; 20_000]);
        let kept: Vec<String> = std::fs::read_dir(d.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("hookdisplaced.displaced-"))
            .collect();
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(
            std::fs::read(d.path().join(&kept[0])).unwrap(),
            b"THE USER'S NEWER FILE, LONGER"
        );
        assert!(!is_partial_name(kept[0].as_bytes()));
        let shown = temps.displaced_files();
        assert_eq!(shown.len(), 1, "the user was not told");
        assert!(shown[0].1.as_str().ends_with(kept[0].as_str()), "{shown:?}");
        let leftovers = std::fs::read_dir(d.path())
            .unwrap()
            .flatten()
            .filter(|e| is_partial_name(e.file_name().to_string_lossy().as_bytes()))
            .count();
        assert_eq!(leftovers, 0);
    }

    /// Review 7: a local file without an identity recorded by the ledger is never taken for ours. The entry is made
    /// before the file is opened (and again for every attempt); when the open fails, or has not happened yet, the
    /// entry must not match whatever appears at the name. (It used to forget the identity at that point, and a
    /// local file with no identity matched anything: the next start removed the file.)
    #[tokio::test]
    async fn a_local_file_with_no_recorded_identity_is_never_taken_for_ours() {
        for earlier_attempt in [false, true] {
            let d = tempfile::tempdir().unwrap();
            let (run, place, dst, info, out, tname) = scene(d.path(), ConflictPolicy::Rename).await;
            let tpath = d.path().join(&tname);
            let ident = identity(
                &dst.name_bytes(),
                &place.key_bytes(),
                info.size,
                info.mtime,
                &place.server(),
                b"",
            );
            let temp = dst.sibling(tname.as_bytes());
            if earlier_attempt {
                // An attempt made the file and the ledger knows its identity ...
                std::fs::write(&tpath, b"partial").unwrap();
                run.temps
                    .begin_temp(&dst, &ident, temp.clone(), dst.clone(), None);
                run.temps.set_id(
                    &dst,
                    Info::from_meta(&std::fs::metadata(&tpath).unwrap()).id,
                );
                // ... the next attempt registers the file again and its open fails; meanwhile somebody
                // else's file takes the name.
                run.temps
                    .begin_temp(&dst, &ident, temp.clone(), dst.clone(), None);
                let other = d.path().join("somebody");
                std::fs::write(&other, b"THE USER'S FILE").unwrap();
                std::fs::rename(&other, &tpath).unwrap();
            } else {
                // Registered, never opened: a file is there that the ledger did not make.
                run.temps
                    .begin_temp(&dst, &ident, temp.clone(), dst.clone(), None);
                std::fs::write(&tpath, b"THE USER'S FILE").unwrap();
            }
            let r = transfer_file(&run, &place, &dst, &info, None, false)
                .await
                .unwrap();
            assert!(matches!(r, FileOutcome::Completed { .. }), "{r:?}");
            assert_eq!(std::fs::read(&out).unwrap(), vec![7u8; 5000]);
            assert_eq!(
                std::fs::read(&tpath).unwrap(),
                b"THE USER'S FILE",
                "earlier_attempt={earlier_attempt}: the file was removed"
            );
        }
    }

    /// Review 5: after a failed exchange-back somebody else's file sits at our temporary name. The
    /// ledger has marked the name; the next attempt takes another one, never deletes that file, and the
    /// clean-up report counts it.
    #[tokio::test]
    async fn a_name_that_holds_somebody_elses_file_is_never_reused_or_removed() {
        let d = tempfile::tempdir().unwrap();
        let (run, place, dst, info, out, tname) = scene(d.path(), ConflictPolicy::Overwrite).await;
        let tpath = d.path().join(&tname);
        std::fs::write(&tpath, b"SOMEBODY ELSE'S FILE").unwrap();
        run.temps.mark_not_ours(&dst.sibling(tname.as_bytes()));
        let r = transfer_file(&run, &place, &dst, &info, None, false)
            .await
            .unwrap();
        assert!(matches!(r, FileOutcome::Completed { .. }), "{r:?}");
        assert_eq!(std::fs::read(&out).unwrap(), vec![7u8; 5000]);
        assert_eq!(std::fs::read(&tpath).unwrap(), b"SOMEBODY ELSE'S FILE");
        let rep = run.temps.remove_all(Duration::from_secs(5)).await;
        assert_eq!(rep.foreign, 1, "{rep:?}");
        assert_eq!(std::fs::read(&tpath).unwrap(), b"SOMEBODY ELSE'S FILE");
    }

    /// The local reader's own check that the file is as long as announced (the handle check at the open
    /// makes the announced size right, so only a direct call of the pump can see this one).
    #[tokio::test]
    async fn the_local_reader_notices_a_source_shorter_than_announced() {
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("src");
        std::fs::write(&src, vec![1u8; 1000]).unwrap();
        let run = run_for_tests();
        let reader = Reader::Local(tokio::fs::File::open(&src).await.unwrap());
        let shown = d.path().join("out");
        let writer = Writer::Local {
            file: tokio::fs::File::create(&shown).await.unwrap(),
            shown,
        };
        let (r, _) = pump(
            &run,
            &reader,
            &writer,
            PumpConfig {
                start: 0,
                size: Some(5000),
                prefetched: None,
                pipeline_end_fstat: false,
                live_acked: None,
            },
        )
        .await;
        assert!(
            matches!(r, Err(SftpError::SizeMismatch { .. })),
            "{:?}",
            r.err()
        );
    }

    /// Review 5: a link put at our temporary name just before the publishing rename (a) before the look at
    /// the name, or (b) between the look and the rename. The rename publishes the *name*, so before the fix the
    /// link became the finished file. (a) is refused by the look and the file is started again; (b) is taken away
    /// again after the rename (the link only, never what it points at) and the file is started again. Both end
    /// with a regular file with the right content, the victim untouched, and nothing left over.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_link_swapped_in_at_the_temporary_name_is_never_published() {
        use super::super::engine::{TransferHooks, TransferResult, run_transfer_with};
        for stage in ["before_check", "after_check"] {
            let d = tempfile::tempdir().unwrap();
            let name = format!("hookme-{stage}");
            let (src, dst) = (d.path().join("src"), d.path().join(&name));
            std::fs::write(&src, vec![9u8; 20_000]).unwrap();
            let victim = d.path().join("victim");
            std::fs::write(&victim, b"VICTIM").unwrap();
            let once = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (dir, v2, n2) = (d.path().to_path_buf(), victim.clone(), name.clone());
            *LOCAL_PUBLISH_STAGE.lock().unwrap() = Some(Arc::new(move |f, st| {
                if f == n2.as_str()
                    && st == stage
                    && !once.swap(true, std::sync::atomic::Ordering::SeqCst)
                {
                    for e in std::fs::read_dir(&dir).unwrap().flatten() {
                        let n = e.file_name().to_string_lossy().into_owned();
                        if n.starts_with(&format!(".{n2}.")) && n.ends_with(".nekopart") {
                            std::fs::remove_file(e.path()).unwrap();
                            std::os::unix::fs::symlink(&v2, e.path()).unwrap();
                        }
                    }
                }
            }));
            let r = run_transfer_with(
                &Place::Local(src),
                &Place::Local(dst.clone()),
                TransferOptions {
                    name_rules: LocalNameRules::UNIX,
                    ..TransferOptions::default()
                },
                ControlToken::new(),
                TransferHooks::default(),
            )
            .await;
            *LOCAL_PUBLISH_STAGE.lock().unwrap() = None;
            assert!(
                matches!(r, Ok(TransferResult::File(FileOutcome::Completed { .. }))),
                "{stage}: {r:?}"
            );
            let meta = std::fs::symlink_metadata(&dst).unwrap();
            assert!(meta.is_file(), "{stage}: the link was published");
            assert_eq!(std::fs::read(&dst).unwrap(), vec![9u8; 20_000], "{stage}");
            assert_eq!(std::fs::read(&victim).unwrap(), b"VICTIM", "{stage}");
            let mut names: Vec<String> = std::fs::read_dir(d.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            // (The link is not ours: it is left where it is, never followed or removed, and the file is
            // written under the next name.)
            names.retain(|n| {
                !(n.starts_with(&format!(".{name}.")) && n.ends_with(".nekopart") && {
                    std::fs::symlink_metadata(d.path().join(n))
                        .is_ok_and(|m| m.file_type().is_symlink())
                })
            });
            names.sort();
            assert_eq!(names, [name.as_str(), "src", "victim"], "{stage}");
        }
    }

    /// A link appears at our partial file's name between the look (a regular file, ours) and the open that
    /// continues it (which never follows a link: `ELOOP`): the link is not ours, so it is left alone and the
    /// file is started again under the next name (review 6), instead of failing. Found by the randomised test.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_link_that_replaces_the_partial_file_before_the_resume_opens_it_is_left_alone() {
        use super::super::engine::{TransferHooks, TransferResult, run_transfer_with};
        let d = tempfile::tempdir().unwrap();
        let (src, dst) = (d.path().join("src"), d.path().join("hookresume"));
        std::fs::write(&src, vec![3u8; 3_000_000]).unwrap();
        let victim = d.path().join("victim");
        std::fs::write(&victim, b"VICTIM").unwrap();
        let temps = TempFiles::new();
        let opts = |rate: Option<u64>| TransferOptions {
            name_rules: LocalNameRules::UNIX,
            rate_limit: rate,
            progress_interval: Duration::from_millis(10),
            ..TransferOptions::default()
        };
        // First attempt: paused when a part of the file is written.
        let ctl = ControlToken::new();
        let first = tokio::spawn({
            let (s, t, c, h) = (
                src.clone(),
                dst.clone(),
                ctl.clone(),
                TransferHooks {
                    temps: temps.clone(),
                    ..TransferHooks::default()
                },
            );
            let o = opts(Some(1_000_000));
            async move { run_transfer_with(&Place::Local(s), &Place::Local(t), o, c, h).await }
        });
        let partial = |d: &Path| {
            std::fs::read_dir(d)
                .unwrap()
                .flatten()
                .find(|e| {
                    let n = e.file_name().to_string_lossy().into_owned();
                    n.starts_with(".hookresume.") && n.ends_with(".nekopart")
                })
                .and_then(|e| e.metadata().ok())
                .map_or(0, |m| m.len())
        };
        let end = std::time::Instant::now() + Duration::from_secs(20);
        while partial(d.path()) < 300_000 {
            assert!(std::time::Instant::now() < end, "no partial file");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        ctl.pause();
        let r1 = first.await.unwrap().unwrap();
        assert!(
            matches!(r1, TransferResult::File(FileOutcome::Paused)),
            "{r1:?}"
        );
        // The link appears right before the second attempt opens the partial file.
        let once = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (dir, v2) = (d.path().to_path_buf(), victim.clone());
        *OPEN_TEMP.lock().unwrap() = Some(Arc::new(move |n, _| {
            let n = n.to_string_lossy().into_owned();
            if n.starts_with(".hookresume.")
                && !once.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                std::fs::remove_file(dir.join(&n)).unwrap();
                std::os::unix::fs::symlink(&v2, dir.join(&n)).unwrap();
            }
        }));
        let r = run_transfer_with(
            &Place::Local(src),
            &Place::Local(dst.clone()),
            opts(None),
            ControlToken::new(),
            TransferHooks {
                temps,
                ..TransferHooks::default()
            },
        )
        .await;
        *OPEN_TEMP.lock().unwrap() = None;
        assert!(
            matches!(r, Ok(TransferResult::File(FileOutcome::Completed { .. }))),
            "{r:?}"
        );
        assert_eq!(std::fs::read(&dst).unwrap(), vec![3u8; 3_000_000]);
        assert_eq!(std::fs::read(&victim).unwrap(), b"VICTIM");
        let links = std::fs::read_dir(d.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_symlink()))
            .count();
        assert_eq!(links, 1, "the link that is not ours was removed");
    }

    #[test]
    fn remote_file_mode_uses_explicit_remote_mode_including_special_bits() {
        let mut o = TransferOptions {
            preserve_permissions: false,
            ..TransferOptions::default()
        };
        assert_eq!(remote_file_mode(&o, Some(0o600)), 0o644);
        o.remote_mode = Some(0o600);
        assert_eq!(remote_file_mode(&o, Some(0o644)), 0o600);
        o.remote_mode = Some(0o102_644);
        assert_eq!(remote_file_mode(&o, None), 0o2644);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn remote_mode_applies_before_publish_and_preserves_0600_and_special_bits() {
        use super::super::client::SftpOptions;
        use super::super::engine::run_transfer;
        use std::os::unix::fs::PermissionsExt;

        let found = [
            "/usr/lib/openssh/sftp-server",
            "/usr/libexec/openssh/sftp-server",
            "/usr/lib/ssh/sftp-server",
            "/usr/libexec/sftp-server",
        ]
        .into_iter()
        .find(|p| Path::new(p).exists());
        let Some(bin) = found else {
            assert!(
                std::env::var("NEKOTERM_SSH_TESTS").is_ok_and(|v| v == "skip"),
                "sftp-server not found (set NEKOTERM_SSH_TESTS=skip to run without it)"
            );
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
        let dst_dir = d.path().join("remote");
        std::fs::create_dir_all(&dst_dir).unwrap();
        let saw_open_part = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_bad_part_mode = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_part_flag = saw_open_part.clone();
        let bad_mode_flag = saw_bad_part_mode.clone();
        let watch_dir = dst_dir.clone();

        // Proxy SFTP frames to inspect the .nekopart file's mode right before FXP_EXTENDED
        // (posix-rename) is forwarded to sftp-server.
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
                    // SSH_FXP_EXTENDED = 200
                    if body.first() == Some(&200) {
                        for ent in std::fs::read_dir(&watch_dir).unwrap().flatten() {
                            let name = ent.file_name().to_string_lossy().into_owned();
                            if name.ends_with(".nekopart") {
                                saw_part_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                                let mode = ent.metadata().unwrap().permissions().mode() & 0o7777;
                                if name.starts_with(".secret.txt.") && (mode & 0o077) != 0 {
                                    bad_mode_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                                }
                            }
                        }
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

        let client = SftpClient::from_stream(cli_stream, SftpOptions::default())
            .await
            .unwrap();

        // 1. 0o600 remote file: neither .nekopart before posix-rename nor published target exposes 0o077.
        let secret_remote = dst_dir.join("secret.txt");
        std::fs::write(&secret_remote, b"old-secret").unwrap();
        std::fs::set_permissions(&secret_remote, std::fs::Permissions::from_mode(0o600)).unwrap();
        let local_src = d.path().join("local-secret.txt");
        std::fs::write(&local_src, b"new-secret").unwrap();
        std::fs::set_permissions(&local_src, std::fs::Permissions::from_mode(0o644)).unwrap();

        let opts = TransferOptions {
            conflict: ConflictPolicy::Overwrite,
            preserve_permissions: false,
            remote_mode: Some(0o600),
            keep_partial_on_failure: false,
            ..TransferOptions::default()
        };
        run_transfer(
            &Place::Local(local_src.clone()),
            &Place::Remote(
                client.clone(),
                RemotePath::from(secret_remote.to_str().unwrap()),
            ),
            opts,
            ControlToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        assert!(
            saw_open_part.load(std::sync::atomic::Ordering::SeqCst),
            "expected to inspect .nekopart before posix-rename"
        );
        assert!(
            !saw_bad_part_mode.load(std::sync::atomic::Ordering::SeqCst),
            ".nekopart exposed group/other bits before posix-rename"
        );
        let target_mode = std::fs::metadata(&secret_remote)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(target_mode, 0o600, "secret target mode: {target_mode:o}");

        // 2. 0o2644 remote file preserves setgid (0o2000) when filesystem allows it.
        let sgid_remote = dst_dir.join("sgid.txt");
        std::fs::write(&sgid_remote, b"old").unwrap();
        std::fs::set_permissions(&sgid_remote, std::fs::Permissions::from_mode(0o2644)).unwrap();
        let fs_kept_sgid = (std::fs::metadata(&sgid_remote)
            .unwrap()
            .permissions()
            .mode()
            & 0o2000)
            != 0;
        let opts_sgid = TransferOptions {
            conflict: ConflictPolicy::Overwrite,
            preserve_permissions: false,
            remote_mode: Some(0o2644),
            keep_partial_on_failure: false,
            ..TransferOptions::default()
        };
        run_transfer(
            &Place::Local(local_src),
            &Place::Remote(
                client.clone(),
                RemotePath::from(sgid_remote.to_str().unwrap()),
            ),
            opts_sgid,
            ControlToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        if fs_kept_sgid {
            let got = std::fs::metadata(&sgid_remote)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777;
            assert_eq!(got, 0o2644, "setgid bit must be preserved: {got:o}");
        }

        drop(client);
        proxy_task.abort();
    }
}

/// Not unix-only like `tests`: the resume check reads plain local files.
#[cfg(test)]
mod resume_head_tests {
    use super::*;

    /// A source rewritten in place (same size, same mtime) differs from the partial early on while
    /// the last bytes are the same: the tail alone says "ours", the head says it is not.
    #[tokio::test]
    async fn resume_check_also_compares_the_head_of_the_partial() {
        let d = tempfile::tempdir().unwrap();
        let (srcp, dstp) = (d.path().join("src"), d.path().join("part"));
        let old: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let mut new = old.clone();
        new[10] ^= 0xff;
        std::fs::write(&srcp, &new).unwrap();
        std::fs::write(&dstp, &old[..200_000]).unwrap();
        let src = Place::Local(srcp);
        let dst = Dest::for_place(&Place::Local(dstp.clone()), true, &Arc::default())
            .await
            .unwrap();
        for n in [64 * 1024, 0] {
            assert!(
                !tail_matches(&src, &dst, 200_000, n).await.unwrap(),
                "a partial whose head differs was trusted (check bytes {n})"
            );
        }
        // The same bytes: trusted, with and without a tail check; a short partial (head and tail overlap) too.
        std::fs::write(&dstp, &new[..200_000]).unwrap();
        for n in [64 * 1024, 0, 1_000_000] {
            assert!(tail_matches(&src, &dst, 200_000, n).await.unwrap(), "{n}");
        }
        std::fs::write(&dstp, &new[..1000]).unwrap();
        assert!(tail_matches(&src, &dst, 1000, 64 * 1024).await.unwrap());
        std::fs::write(&dstp, &old[..1000]).unwrap();
        assert!(!tail_matches(&src, &dst, 1000, 64 * 1024).await.unwrap());
        // Nothing there yet: nothing to compare, the copy starts from the beginning anyway.
        assert!(tail_matches(&src, &dst, 0, 0).await.unwrap());
    }

    #[tokio::test]
    async fn pass_again_on_fin_exists_does_not_double_count_into_max_total_bytes() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let d = tempfile::tempdir().unwrap();
            let src_path = d.path().join("src.bin");
            let dst_dir = d.path().join("dst");
            std::fs::create_dir(&dst_dir).unwrap();
            let payload = vec![b'a'; 100];
            std::fs::write(&src_path, &payload).unwrap();
            let dst_file = dst_dir.join("out.bin");

            let meta = std::fs::metadata(&src_path).unwrap();
            let info = Info::from_meta(&meta);
            let asks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let dst_race = dst_file.clone();
            let raced = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let raced_cb = raced.clone();
            let tracker = Arc::new(Tracker::new(
                Duration::from_millis(10),
                Box::new(move |_| {
                    if !raced_cb.swap(true, std::sync::atomic::Ordering::SeqCst) {
                        let _ = std::fs::write(&dst_race, b"appeared-mid-copy");
                    }
                }),
            ));
            let dst = Dest::for_place(&Place::Local(dst_file.clone()), true, &Arc::default())
                .await
                .unwrap();
            struct RenameResolver(Arc<std::sync::atomic::AtomicUsize>);
            impl ConflictResolver for RenameResolver {
                fn resolve<'a>(
                    &'a self,
                    _c: &'a Conflict,
                ) -> std::pin::Pin<
                    Box<dyn std::future::Future<Output = ConflictDecision> + Send + 'a>,
                > {
                    Box::pin(async move {
                        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        ConflictDecision {
                            action: ConflictAction::Rename,
                            apply_to_all: false,
                        }
                    })
                }
            }
            let opts = Arc::new(TransferOptions {
                conflict: ConflictPolicy::Ask,
                resolver: Some(Arc::new(RenameResolver(asks.clone()))),
                max_total_bytes: Some(150),
                keep_partial_on_failure: false,
                ..TransferOptions::default()
            });
            let run = Run {
                opts,
                ctl: ControlToken::new(),
                tracker: tracker.clone(),
                ask: Arc::new(tokio::sync::Mutex::new(())),
                temps: TempFiles::new(),
                umask: 0o022,
                files: None,
                fctl: FileControl::new(),
                label: None,
            };
            let (res, counted) =
                transfer_file_counted(&run, &Place::Local(src_path), &dst, &info, None, false)
                    .await;
            assert!(matches!(res, Ok(FileOutcome::Completed { .. })), "{res:?}");
            assert_eq!(asks.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(counted, 100);
            let done = tracker
                .counters
                .bytes_done
                .load(std::sync::atomic::Ordering::Relaxed);
            assert_eq!(done, 100, "bytes_done must stay 100 even after Pass::Again");
        })
        .await
        .expect("pass_again_on_fin_exists_does_not_double_count_into_max_total_bytes timed out");
    }

    #[tokio::test]
    async fn pass_replan_does_not_double_count_into_max_total_bytes() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let d = tempfile::tempdir().unwrap();
            let src_path = d.path().join("src.bin");
            let dst_dir = d.path().join("dst");
            std::fs::create_dir(&dst_dir).unwrap();
            std::fs::write(&src_path, vec![b'a'; 100]).unwrap();
            let meta = std::fs::metadata(&src_path).unwrap();
            let info = Info::from_meta(&meta);

            let src_race = src_path.clone();
            let raced = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let raced_cb = raced.clone();
            let tracker = Arc::new(Tracker::new(
                Duration::from_millis(10),
                Box::new(move |_| {
                    if !raced_cb.swap(true, std::sync::atomic::Ordering::SeqCst) {
                        // Change size slightly so source_changed triggers Pass::Replan.
                        let _ = std::fs::write(&src_race, vec![b'b'; 105]);
                    }
                }),
            ));
            let dst = Dest::for_place(
                &Place::Local(dst_dir.join("out.bin")),
                true,
                &Arc::default(),
            )
            .await
            .unwrap();
            let opts = Arc::new(TransferOptions {
                conflict: ConflictPolicy::Overwrite,
                max_total_bytes: Some(150),
                keep_partial_on_failure: false,
                ..TransferOptions::default()
            });
            let run = Run {
                opts,
                ctl: ControlToken::new(),
                tracker: tracker.clone(),
                ask: Arc::new(tokio::sync::Mutex::new(())),
                temps: TempFiles::new(),
                umask: 0o022,
                files: None,
                fctl: FileControl::new(),
                label: None,
            };
            let (res, counted) =
                transfer_file_counted(&run, &Place::Local(src_path), &dst, &info, None, false)
                    .await;
            assert!(matches!(res, Ok(FileOutcome::Completed { .. })), "{res:?}");
            assert!(raced.load(std::sync::atomic::Ordering::SeqCst));
            assert_eq!(counted, 105);
            let done = tracker
                .counters
                .bytes_done
                .load(std::sync::atomic::Ordering::Relaxed);
            assert_eq!(done, 105, "bytes_done must stay 105 after Pass::Replan");
        })
        .await
        .expect("pass_replan_does_not_double_count_into_max_total_bytes timed out");
    }
}

#[cfg(test)]
mod fsync_on_replace_tests {
    use super::*;

    /// A rename that replaces an existing file must be preceded by an fsync of the new data, also
    /// with the default options (`fsync: false`): a crash right after "Completed" must not leave an
    /// empty file where the old one was. A new file needs none.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn replacing_a_local_file_fsyncs_before_the_rename_but_a_new_file_does_not() {
        use super::super::engine::{TransferHooks, run_transfer_with};
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("src");
        std::fs::write(&src, vec![3u8; 4000]).unwrap();
        let (replaced, fresh) = (
            d.path().join("fsync-replaced"),
            d.path().join("fsync-fresh"),
        );
        std::fs::write(&replaced, b"OLD").unwrap();
        for dst in [&replaced, &fresh] {
            let o = TransferOptions {
                conflict: ConflictPolicy::Overwrite,
                name_rules: LocalNameRules::native(),
                ..TransferOptions::default()
            };
            let r = run_transfer_with(
                &Place::Local(src.clone()),
                &Place::Local(dst.clone()),
                o,
                ControlToken::new(),
                TransferHooks::default(),
            )
            .await
            .unwrap();
            assert!(format!("{r:?}").contains("Completed"), "{r:?}");
        }
        assert_eq!(std::fs::read(&replaced).unwrap().len(), 4000);
        let seen = FSYNCED_LOCAL.lock().unwrap().clone();
        assert!(
            seen.iter().any(|n| n == "fsync-replaced"),
            "a replacing publish must fsync first, saw {seen:?}"
        );
        assert!(
            !seen.iter().any(|n| n == "fsync-fresh"),
            "a new file needs no fsync, saw {seen:?}"
        );
    }
}

/// Not unix-only like `tests`: plain local files on both sides.
#[cfg(test)]
mod sync_copy_stamp_tests {
    use super::super::engine::{TransferHooks, TransferResult, run_transfer_with};
    use super::*;
    use std::path::{Path, PathBuf};

    /// Run one local file copy with the given scan expectation about the destination.
    async fn copy_expecting(d: &Path, expect: Option<DestExpect>) -> (TransferResult, PathBuf) {
        let (src, dst) = (d.join("src"), d.join("out"));
        let r = run_transfer_with(
            &Place::Local(src),
            &Place::Local(dst.clone()),
            TransferOptions {
                conflict: ConflictPolicy::Overwrite,
                name_rules: LocalNameRules::UNIX,
                expect_destination: expect,
                ..TransferOptions::default()
            },
            ControlToken::new(),
            TransferHooks::default(),
        )
        .await
        .unwrap();
        (r, dst)
    }

    fn set_mtime(p: &Path, secs: u64) {
        std::fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(secs))
            .unwrap();
    }

    /// Audit 5 (E1): a sync copy is planned from a scan. A destination that is no longer what the
    /// scan saw (another size or time, appeared, or gone) is not replaced; the copy is skipped
    /// as "changed since the scan" and what is there is left as it is.
    #[tokio::test]
    async fn sync_copy_skips_a_destination_changed_since_the_scan() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("src"), vec![7u8; 5000]).unwrap();
        let out = d.path().join("out");
        // The scan saw 4 bytes at time 1000; somebody wrote 9 bytes since.
        std::fs::write(&out, b"NEWER!!!!").unwrap();
        set_mtime(&out, 2000);
        let scanned = DestExpect::File {
            size: Some(4),
            mtime_secs: Some(1000),
        };
        let (r, dst) = copy_expecting(d.path(), Some(scanned)).await;
        assert!(
            matches!(
                r,
                TransferResult::File(FileOutcome::Skipped(SkipReason::ChangedSinceScan))
            ),
            "{r:?}"
        );
        assert_eq!(std::fs::read(&dst).unwrap(), b"NEWER!!!!");

        // Same size, another time: also changed.
        std::fs::write(&out, b"abcd").unwrap();
        set_mtime(&out, 2000);
        let (r, dst) = copy_expecting(d.path(), Some(scanned)).await;
        assert!(
            matches!(
                r,
                TransferResult::File(FileOutcome::Skipped(SkipReason::ChangedSinceScan))
            ),
            "{r:?}"
        );
        assert_eq!(std::fs::read(&dst).unwrap(), b"abcd");

        // The scan saw nothing there; a file appeared since.
        let (r, dst) = copy_expecting(d.path(), Some(DestExpect::Absent)).await;
        assert!(
            matches!(
                r,
                TransferResult::File(FileOutcome::Skipped(SkipReason::ChangedSinceScan))
            ),
            "{r:?}"
        );
        assert_eq!(std::fs::read(&dst).unwrap(), b"abcd");

        // The scan saw a file; it was removed since: not recreated behind the scan's back.
        std::fs::remove_file(&out).unwrap();
        let (r, dst) = copy_expecting(d.path(), Some(scanned)).await;
        assert!(
            matches!(
                r,
                TransferResult::File(FileOutcome::Skipped(SkipReason::ChangedSinceScan))
            ),
            "{r:?}"
        );
        assert!(!dst.exists());
    }

    /// The expectation is not a block: a destination that is still what the scan saw is replaced,
    /// an absent one is created, and without an expectation nothing is checked.
    #[tokio::test]
    async fn sync_copy_replaces_a_destination_that_is_still_what_the_scan_saw() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("src"), vec![7u8; 5000]).unwrap();
        let out = d.path().join("out");
        let (r, dst) = copy_expecting(d.path(), Some(DestExpect::Absent)).await;
        assert!(
            matches!(r, TransferResult::File(FileOutcome::Completed { .. })),
            "{r:?}"
        );
        assert_eq!(std::fs::read(&dst).unwrap().len(), 5000);

        std::fs::write(&out, b"old!").unwrap();
        set_mtime(&out, 1000);
        let scanned = DestExpect::File {
            size: Some(4),
            mtime_secs: Some(1000),
        };
        let (r, dst) = copy_expecting(d.path(), Some(scanned)).await;
        assert!(
            matches!(r, TransferResult::File(FileOutcome::Completed { .. })),
            "{r:?}"
        );
        assert_eq!(std::fs::read(&dst).unwrap().len(), 5000);

        std::fs::write(&out, b"anything").unwrap();
        let (r, _) = copy_expecting(d.path(), None).await;
        assert!(
            matches!(r, TransferResult::File(FileOutcome::Completed { .. })),
            "{r:?}"
        );
    }

    /// A server that leaves the size or the time out of a listing gives the scan nothing to compare
    /// there: that field is not compared (the rest still is), so its files are not all "changed".
    #[test]
    fn dest_expect_ignores_a_field_the_scan_did_not_have() {
        let info = Info {
            kind: FileType::File,
            size: Some(4),
            mtime: Some(1000),
            mode: None,
            id: None,
            nanos: None,
        };
        let no_size = DestExpect::File {
            size: None,
            mtime_secs: Some(1000),
        };
        assert!(no_size.matches(Some(&info)));
        assert!(!no_size.matches(Some(&Info {
            mtime: Some(1001),
            ..info.clone()
        })));
        let nothing = DestExpect::File {
            size: None,
            mtime_secs: None,
        };
        assert!(nothing.matches(Some(&info)));
        assert!(!nothing.matches(None));
    }

    /// A folder where the scan saw a file (or nothing) is "changed since the scan", not an error
    /// that says the name exists.
    #[tokio::test]
    async fn a_folder_at_the_destination_is_reported_as_changed_since_the_scan() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("src"), vec![7u8; 100]).unwrap();
        std::fs::create_dir(d.path().join("out")).unwrap();
        let (r, dst) = copy_expecting(d.path(), Some(DestExpect::Absent)).await;
        assert!(
            matches!(
                r,
                TransferResult::File(FileOutcome::Skipped(SkipReason::ChangedSinceScan))
            ),
            "{r:?}"
        );
        assert!(dst.is_dir());
    }

    /// One file's stamp cannot stand for the children of a folder: such a copy is refused, nothing is written.
    #[tokio::test]
    async fn a_stamped_copy_of_a_folder_source_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let (src, dst) = (d.path().join("srcdir"), d.path().join("out"));
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("a"), b"a").unwrap();
        let r = run_transfer_with(
            &Place::Local(src),
            &Place::Local(dst.clone()),
            TransferOptions {
                name_rules: LocalNameRules::UNIX,
                expect_destination: Some(DestExpect::Absent),
                ..TransferOptions::default()
            },
            ControlToken::new(),
            TransferHooks::default(),
        )
        .await;
        assert!(r.is_err(), "{r:?}");
        assert!(!dst.exists());
    }
    #[test]
    fn dest_expect_compares_kind_size_and_whole_seconds() {
        let info = |kind, size, mtime| Info {
            kind,
            size: Some(size),
            mtime: Some(mtime),
            mode: None,
            id: None,
            nanos: Some(5),
        };
        let file = DestExpect::File {
            size: Some(4),
            mtime_secs: Some(1000),
        };
        assert!(file.matches(Some(&info(FileType::File, 4, 1000))));
        assert!(!file.matches(Some(&info(FileType::File, 5, 1000))));
        assert!(!file.matches(Some(&info(FileType::File, 4, 1001))));
        assert!(!file.matches(Some(&info(FileType::Symlink, 4, 1000))));
        assert!(!file.matches(None));
        assert!(DestExpect::Absent.matches(None));
        assert!(!DestExpect::Absent.matches(Some(&info(FileType::File, 4, 1000))));
    }
}
