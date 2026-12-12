//! Session logging, for any session kind (PTY, SSH, telnet, serial): the caller passes the
//! bytes it already has. Nothing here knows about sessions.
//!
//! ```ignore
//! let log = SessionLog::open(LogConfig::new("/path/session.log").text().timestamps())?;
//! // for every output event:      log.output(&bytes);
//! // for every keystroke chunk:   log.input(&bytes);   // ignored unless input logging was enabled
//! let stats = log.finish();                              // flushes and closes
//! ```
//!
//! * **Never blocks the session.** `output` and `input` push onto a bounded queue
//!   ([`LogConfig::queue_bytes`]) and return. A separate thread does the formatting and the
//!   disk I/O. When the queue is full (slow disk) the chunk is dropped, counted in
//!   [`LogStats`], and a marker line is written where the loss happened.
//! * **Typed input is never logged by default.** `input()` is a no-op unless the config
//!   was built with [`LogConfig::log_input`]. (Anything the *remote side echoes* of a typed
//!   password arrives as output and is logged like any output; servers normally suppress it.)
//! * **Modes.** `Raw`: the bytes exactly as received. `Text`: escape sequences removed
//!   ([`strip`]), CRLF as LF, backspace applied to the current line, other control bytes dropped,
//!   optional UTC timestamp at the start of each line.
//!   Control characters, raw 8-bit C1 bytes and invalid UTF-8 never reach the file: the result is
//!   valid UTF-8 without ESC and without control characters other than LF and TAB. An escape
//!   string that never ends is abandoned after 64 KiB (and a marker line says so); wherever input
//!   was dropped the escape parser starts afresh, so one lost chunk cannot hide the rest of the
//!   session.
//! * **Timestamps** are taken when the chunk is queued (arrival), not when the writer thread
//!   gets to it, so a slow disk does not smear them. A line continued in a new file after
//!   rotation starts with the timestamp of the line again.
//! * **Rotation.** When the file would exceed [`LogConfig::max_bytes`] it becomes `name.log.1`
//!   (older ones shift up, `keep` files at most) and a new file starts. The shift is
//!   all-or-nothing: if a step fails, the earlier ones are undone, so there is never a gap in
//!   the numbering. A rename that fails because another program holds a file open (Windows
//!   sharing errors) is retried, 300 ms in total at most. If the files still cannot be shifted, logging
//!   goes on in the current file, which then grows past the limit; the error is in
//!   [`LogStats::rotation_error`] and rotation is tried again after another 64 KiB or one second,
//!   whichever comes first. Writes between attempts are not slowed.
//! * **One planned name, several sessions.** Rotation leaves the planned name free for a moment
//!   (the file is moved aside, then the new one is created), and a session that opens in that gap
//!   would take the name and make the rotation fail. Within one process the claim of a name in
//!   a folder and the rotation of a file in it exclude each other (one lock per folder), so that
//!   cannot happen between two sessions of the app. Two *processes* logging to one planned
//!   name can still race.
//! * **Files** (Unix): opened with mode 0600, never through a symbolic link (`O_NOFOLLOW`), never
//!   blocking on a FIFO. After opening, the file must be a regular file owned by the current user
//!   with a single hard link, otherwise the open fails; its mode is set to 0600 (an old 0644 log
//!   becomes private). Rotation only touches `name.N` files that pass the same checks and
//!   refuses (the logger stops with an error) when one does not, so a planted link
//!   cannot make the logger delete or overwrite somebody else's file. On Windows only the
//!   "regular file" check exists: the file inherits the directory's ACL, there is no no-follow
//!   open and no link count check. The same stop follows if the log path no longer names the
//!   file being written. Only a failure of the renames themselves keeps the logger going.
//! * **Dropping** a [`SessionLog`] never waits for the disk: the writer thread is detached and
//!   finishes on its own. [`SessionLog::finish`] waits (for a hung disk that can be a long time);
//!   [`SessionLog::finish_timeout`] gives up after a limit.
//! * **Errors** (disk full, path gone) stop the logging and are reported in the stats; they
//!   never reach the session. A failed rotation does not stop the logging (see above).
//! * **Echo of a typed password.** If the *server* echoes what you type (a telnet server that
//!   did not turn echo off, a device with remote echo), the echo is session output and is
//!   logged like any other output. Local echo ([`crate::stream::SessionEvent::Echo`]) is not
//!   output: [`SessionLog::event`] ignores it, and typed input is logged only when
//!   [`LogConfig::log_input`] was set.

mod rotate;
pub mod strip;

use crate::stream::SessionEvent;
use bytes::Bytes;
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use strip::{Stripper, Utf8Clean};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogMode {
    Raw,
    Text,
}

#[derive(Debug, Clone)]
pub struct LogConfig {
    pub path: PathBuf,
    pub mode: LogMode,
    /// Text mode only: prefix each line with `[YYYY-MM-DD HH:MM:SS.mmmZ] `.
    pub timestamps: bool,
    /// Rotate when the file would grow beyond this many bytes. 0 = never.
    pub max_bytes: u64,
    /// Rotated files to keep (`name.log.1` .. `name.log.N`).
    pub keep: usize,
    /// Bytes that may wait for the writer thread before chunks are dropped.
    pub queue_bytes: usize,
    /// Create the file with create-new semantics: when `path` is taken, a short unique part is
    /// added before the extension (`name-3fa09c.log`) until a free name is found. A session never
    /// appends to a file another session (or an earlier run) wrote.
    pub unique: bool,
    /// Create the folder when it is missing. Only a folder created here is restricted to the
    /// owner; a folder that already exists is never touched (its permissions stay as they are).
    pub create_dir: bool,
    log_input: bool,
    stall: Option<Duration>,
    open_stall: Option<Duration>,
}

impl LogConfig {
    pub fn new(path: impl Into<PathBuf>) -> LogConfig {
        LogConfig {
            path: path.into(),
            mode: LogMode::Raw,
            timestamps: false,
            max_bytes: 0,
            keep: 3,
            queue_bytes: 8 * 1024 * 1024,
            unique: false,
            create_dir: false,
            log_input: false,
            stall: None,
            open_stall: None,
        }
    }
    /// See [`LogConfig::unique`].
    pub fn unique(mut self) -> LogConfig {
        self.unique = true;
        self
    }
    /// See [`LogConfig::create_dir`].
    pub fn create_dir(mut self) -> LogConfig {
        self.create_dir = true;
        self
    }
    /// Test hook: make the opening of the file (on the writer thread) take this long, like a hung
    /// network share.
    #[doc(hidden)]
    pub fn debug_open_stall(mut self, d: Duration) -> LogConfig {
        self.open_stall = Some(d);
        self
    }
    pub fn text(mut self) -> LogConfig {
        self.mode = LogMode::Text;
        self
    }
    pub fn timestamps(mut self) -> LogConfig {
        self.timestamps = true;
        self
    }
    pub fn rotate(mut self, max_bytes: u64, keep: usize) -> LogConfig {
        self.max_bytes = max_bytes;
        self.keep = keep;
        self
    }
    /// Also log what the user types. Off unless asked for, because it captures passwords
    /// typed at prompts that do not echo.
    pub fn log_input(mut self) -> LogConfig {
        self.log_input = true;
        self
    }
    /// Test hook: make the writer thread sleep this long before each item, like a hung disk.
    #[doc(hidden)]
    pub fn debug_stall(mut self, per_item: Duration) -> LogConfig {
        self.stall = Some(per_item);
        self
    }
}

/// Counters, readable while logging runs and returned by [`SessionLog::finish`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LogStats {
    /// Bytes accepted onto the queue.
    pub bytes_in: u64,
    /// Bytes written to the file (after formatting; includes timestamps and markers).
    pub bytes_written: u64,
    /// Chunks and bytes dropped because the queue was full (or logging had stopped on an error).
    pub dropped_chunks: u64,
    pub dropped_bytes: u64,
    pub rotations: u64,
    /// Escape sequences abandoned for being too long (text mode).
    pub overlong_sequences: u64,
    /// The I/O error that stopped logging (the log is dead; later output is dropped).
    pub error: Option<String>,
    /// The last failed rotation. Logging goes on in the current file, past the size limit; cleared
    /// when a later rotation succeeds.
    pub rotation_error: Option<String>,
}

/// Where a log is: still being opened (the writer thread is creating the folder and the file; output
/// is queued meanwhile), writing, or stopped by an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogState {
    Opening,
    Running,
    /// Logging stopped for this reason (disk full, permission, rotation refused, could not open).
    Failed(String),
}

#[derive(Default)]
struct Counters {
    bytes_in: AtomicU64,
    bytes_written: AtomicU64,
    dropped_chunks: AtomicU64,
    dropped_bytes: AtomicU64,
    /// Dropped bytes not yet reported by a marker.
    unreported: AtomicU64,
    rotations: AtomicU64,
    overlong: AtomicU64,
    /// The one record of how healthy the log is; see [`Phase`].
    phase: AtomicPhase,
}

/// How healthy a log is. The single source for every "is it dead / in trouble" question: logging
/// is stopped exactly when the phase is `Failed` (output is dropped, notes ignored, the state is
/// [`LogState::Failed`] and [`LogStats::error`] is set), and [`SessionLog::has_trouble`] is true
/// from `Degraded` on. The phase only moves forward: a drop, a failed rotation or an error is
/// never forgotten.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Phase {
    /// Nothing has gone wrong.
    Healthy = 0,
    /// Output was dropped (queue full) or a rotation failed; logging goes on.
    Degraded = 1,
    /// An I/O error stopped logging for good.
    Failed = 2,
}

struct AtomicPhase(AtomicU8);

impl Default for AtomicPhase {
    fn default() -> Self {
        AtomicPhase(AtomicU8::new(Phase::Healthy as u8))
    }
}

impl AtomicPhase {
    fn get(&self) -> Phase {
        match self.0.load(Ordering::Acquire) {
            0 => Phase::Healthy,
            1 => Phase::Degraded,
            _ => Phase::Failed,
        }
    }
    /// Move to `to` unless the phase is already at or past it.
    fn advance(&self, to: Phase) {
        self.0.fetch_max(to as u8, Ordering::AcqRel);
    }
}

enum Item {
    /// Bytes and the time they were queued.
    Data(Bytes, SystemTime),
    /// A line written by the caller (a marker such as "input not logged"), on a line of its own.
    Note(String),
    /// Where the first drop of an episode happened; the writer reads `unreported` when it gets here.
    Marker,
}

struct Queue {
    items: VecDeque<Item>,
    bytes: usize,
    closed: bool,
    /// A marker is already queued for the current drop episode.
    marker_queued: bool,
}

struct LogStatus {
    /// The file is open and being written (or was, before a failure).
    opened: bool,
    /// Why logging failed; set just before the phase turns `Failed`.
    reason: Option<String>,
    /// A change from `Opening` has been announced (the listener is called, or was not set yet and
    /// will find this when it is set). Taken together with fetching the listener, under one lock,
    /// so the listener is never called twice for the same change.
    announced: bool,
    on_change: Option<Arc<dyn Fn() + Send + Sync>>,
}

struct Inner {
    q: Mutex<Queue>,
    cv: Condvar,
    c: Counters,
    /// Whether the file is open, why logging failed, and the change listener, kept under one
    /// mutex so `on_change` can never race with `adopt`/`fail` and fire twice. Whether the log is
    /// failed is not kept here: that is `c.phase`; [`Inner::state`] derives the public state.
    status: Mutex<LogStatus>,
    /// The last failed rotation (logging goes on); see [`LogStats::rotation_error`].
    rotation_error: Mutex<Option<String>>,
    cap: usize,
    /// The file being written (the planned path until the writer has opened it).
    path: Mutex<PathBuf>,
    /// Set by the writer thread when it has flushed and closed the file.
    done: Mutex<bool>,
    done_cv: Condvar,
}

/// The lock that keeps the claiming of a file name in `dir` and the rotation of a file in `dir`
/// from interleaving (see "One planned name, several sessions" above). One per folder, so a hung
/// share stalls only the logs on it. Entries nobody holds any more are dropped on the way.
fn folder_lock(dir: &Path) -> Arc<Mutex<()>> {
    static LOCKS: Mutex<Vec<(PathBuf, Arc<Mutex<()>>)>> = Mutex::new(Vec::new());
    let mut all = lock(&LOCKS);
    all.retain(|(_, l)| Arc::strong_count(l) > 1);
    if let Some((_, l)) = all.iter().find(|(d, _)| d == dir) {
        return l.clone();
    }
    let l = Arc::new(Mutex::new(()));
    all.push((dir.to_path_buf(), l.clone()));
    l
}

/// The folder a log file is in, as the key of [`folder_lock`]: absolute where the folder exists
/// (so `logs/a.log` and the same file by its full path share a lock), and on Windows without
/// regard to case. A bare file name is in the current folder.
fn folder_of(path: &Path) -> PathBuf {
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if cfg!(windows) {
        PathBuf::from(dir.to_string_lossy().to_lowercase())
    } else {
        dir
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub struct SessionLog {
    inner: Arc<Inner>,
    log_input: bool,
}

impl SessionLog {
    /// Create (or append to) the log file on the calling thread, then start the writer thread. An
    /// error opening the file is returned.
    pub fn open(cfg: LogConfig) -> io::Result<SessionLog> {
        let (file, path) = open_session_file(&cfg)?;
        Ok(Self::start(cfg, Some((file, path))))
    }

    /// Start logging at once and open the file on the writer thread: neither the folder creation nor
    /// the open can block the caller (a network share that hangs stalls the writer only). Output
    /// is queued meanwhile (bounded by [`LogConfig::queue_bytes`], like any queue); when the open
    /// fails, [`state`](Self::state) reports it, what was queued is dropped and later output is
    /// counted as dropped.
    pub fn open_background(cfg: LogConfig) -> SessionLog {
        Self::start(cfg, None)
    }

    fn start(cfg: LogConfig, opened: Option<(File, PathBuf)>) -> SessionLog {
        let inner = Arc::new(Inner {
            q: Mutex::new(Queue {
                items: VecDeque::new(),
                bytes: 0,
                closed: false,
                marker_queued: false,
            }),
            cv: Condvar::new(),
            c: Counters::default(),
            status: Mutex::new(LogStatus {
                opened: false,
                reason: None,
                announced: false,
                on_change: None,
            }),
            rotation_error: Mutex::new(None),
            cap: cfg.queue_bytes.max(1),
            path: Mutex::new(cfg.path.clone()),
            done: Mutex::new(false),
            done_cv: Condvar::new(),
        });
        let log_input = cfg.log_input;
        let mut w = Writer {
            cfg,
            file: None,
            size: 0,
            line: Line::default(),
            stripper: Stripper::new(),
            utf8: Utf8Clean::new(),
            utf8_out: Utf8Clean::new(),
            stamp: SystemTime::now(),
            rotation_failed: None,
            utf8_buf: Vec::new(),
            stripped: Vec::new(),
            clean: Vec::new(),
            line_out: Vec::new(),
            ts_cache: None,
            dirty: false,
            dirty_since: None,
        };
        let pending = match opened {
            Some((f, p)) => {
                w.adopt(f, p, &inner);
                false
            }
            None => true,
        };
        let i2 = inner.clone();
        // Detached on purpose: the handle is dropped, the thread ends by itself after it has
        // flushed (see `Drop`).
        let spawned = std::thread::Builder::new()
            .name("session-log".into())
            .stack_size(crate::IO_THREAD_STACK)
            .spawn(move || {
                if pending {
                    w.open_now(&i2);
                }
                w.run(&i2);
                *lock(&i2.done) = true;
                i2.done_cv.notify_all();
            });
        if let Err(e) = spawned {
            inner.set_failed(format!("could not start the log writer: {e}"));
            // No listener can have been set yet; one set later finds the failure at once.
            lock(&inner.status).announced = true;
            *lock(&inner.done) = true;
        }
        SessionLog { inner, log_input }
    }

    /// The file this log writes (the planned name until the writer thread has opened it; a name
    /// with a unique part when the planned one was taken).
    pub fn path(&self) -> PathBuf {
        lock(&self.inner.path).clone()
    }

    /// Call `f` (from the writer thread, so keep it short) whenever [`state`](Self::state) changes
    /// from `Opening`. If it already has, `f` is invoked immediately (once).
    pub fn on_change(&self, f: Arc<dyn Fn() + Send + Sync>) {
        let already_changed = {
            let mut st = lock(&self.inner.status);
            st.on_change = Some(f.clone());
            st.announced
        };
        if already_changed {
            f();
        }
    }

    /// Does this log record what the user types?
    pub fn logs_input(&self) -> bool {
        self.log_input
    }

    pub fn state(&self) -> LogState {
        self.inner.state()
    }

    /// Write `text` on a line of its own (control characters removed), in order with the data
    /// before and after it. Used for markers; not counted as data.
    pub fn note(&self, text: &str) {
        let clean: String = text.chars().filter(|c| !c.is_control()).take(200).collect();
        let mut q = lock(&self.inner.q);
        if q.closed || self.inner.c.phase.get() == Phase::Failed {
            return;
        }
        q.items.push_back(Item::Note(clean));
        drop(q);
        self.inner.cv.notify_one();
    }

    fn push_bytes(&self, bytes: Bytes) {
        if bytes.is_empty() {
            return;
        }
        let stamp = SystemTime::now();
        let c = &self.inner.c;
        let mut q = lock(&self.inner.q);
        if q.closed {
            return;
        }
        if c.phase.get() == Phase::Failed || q.bytes + bytes.len() > self.inner.cap {
            c.dropped_chunks.fetch_add(1, Ordering::Relaxed);
            c.dropped_bytes
                .fetch_add(bytes.len() as u64, Ordering::Relaxed);
            c.unreported
                .fetch_add(bytes.len() as u64, Ordering::Relaxed);
            c.phase.advance(Phase::Degraded);
            if !q.marker_queued && c.phase.get() != Phase::Failed {
                q.marker_queued = true;
                q.items.push_back(Item::Marker);
                drop(q);
                self.inner.cv.notify_one();
            }
            return;
        }
        c.bytes_in.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        q.bytes += bytes.len();
        q.items.push_back(Item::Data(bytes, stamp));
        drop(q);
        self.inner.cv.notify_one();
    }

    /// Lock-free check for whether any drop, write error, or rotation error has been recorded.
    pub fn has_trouble(&self) -> bool {
        self.inner.c.phase.get() >= Phase::Degraded
    }

    /// Session output (what the terminal shows). Never blocks.
    pub fn output(&self, bytes: &[u8]) {
        self.output_bytes(Bytes::copy_from_slice(bytes));
    }

    /// Session output from an existing [`Bytes`] buffer (zero-copy onto the queue). Never blocks.
    pub fn output_bytes(&self, bytes: Bytes) {
        self.push_bytes(bytes);
    }

    /// What the user typed. Ignored unless the config enabled [`LogConfig::log_input`].
    pub fn input(&self, bytes: &[u8]) {
        if self.log_input {
            self.push_bytes(Bytes::copy_from_slice(bytes));
        }
    }

    /// Log one session event, whatever the session kind: `Data` is output. `Echo` (local echo
    /// of typed text), notices and state changes are not output and are not logged here; typed
    /// input is logged through [`input`](Self::input) when input logging is on.
    pub fn event(&self, ev: &SessionEvent) {
        if let SessionEvent::Data(b) = ev {
            self.output_bytes(b.clone());
        }
    }

    pub fn stats(&self) -> LogStats {
        let c = &self.inner.c;
        LogStats {
            bytes_in: c.bytes_in.load(Ordering::Relaxed),
            bytes_written: c.bytes_written.load(Ordering::Relaxed),
            dropped_chunks: c.dropped_chunks.load(Ordering::Relaxed),
            dropped_bytes: c.dropped_bytes.load(Ordering::Relaxed),
            rotations: c.rotations.load(Ordering::Relaxed),
            overlong_sequences: c.overlong.load(Ordering::Relaxed),
            error: match self.inner.state() {
                LogState::Failed(e) => Some(e),
                _ => None,
            },
            rotation_error: lock(&self.inner.rotation_error).clone(),
        }
    }

    /// Flush everything queued, write the unfinished last line and close the file. Waits for
    /// the writer thread (disk I/O only; the session itself is never involved), however long
    /// the disk takes: use [`finish_timeout`](Self::finish_timeout) where that matters.
    pub fn finish(self) -> LogStats {
        self.close();
        let mut done = lock(&self.inner.done);
        while !*done {
            done = self
                .inner
                .done_cv
                .wait(done)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        drop(done);
        self.stats()
    }

    /// Like [`finish`](Self::finish) but gives up after `limit`. The flag is false when the
    /// writer had not finished (it carries on in the background); the stats are then a snapshot.
    pub fn finish_timeout(self, limit: Duration) -> (LogStats, bool) {
        self.close();
        let deadline = Instant::now() + limit;
        let mut done = lock(&self.inner.done);
        while !*done {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            done = self
                .inner
                .done_cv
                .wait_timeout(done, left)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
        let finished = *done;
        drop(done);
        (self.stats(), finished)
    }

    fn close(&self) {
        lock(&self.inner.q).closed = true;
        self.inner.cv.notify_all();
    }
}

impl Drop for SessionLog {
    /// Asks the writer to flush and stop, and returns at once: a hung disk must not hang the
    /// caller (the GUI thread). Use [`SessionLog::finish`] to wait for the data to be on disk.
    fn drop(&mut self) {
        self.close();
    }
}

// ---------------------------------------------------------------------------
// Files
// ---------------------------------------------------------------------------

impl Inner {
    /// The state as seen from outside, derived from the phase (the one record of failure) and
    /// whether the file has been opened. The reason is stored before the phase turns `Failed`.
    fn state(&self) -> LogState {
        let st = lock(&self.status);
        if self.c.phase.get() == Phase::Failed {
            LogState::Failed(st.reason.clone().unwrap_or_default())
        } else if st.opened {
            LogState::Running
        } else {
            LogState::Opening
        }
    }

    /// Stop logging for `reason`. The reason goes in first so that nobody who sees the `Failed`
    /// phase finds it missing.
    fn set_failed(&self, reason: String) {
        lock(&self.status).reason = Some(reason);
        self.c.phase.advance(Phase::Failed);
    }

    /// Record that the state moved on from `Opening` (`opened`: the file is now open) and tell
    /// the listener, once.
    fn announce(&self, opened: bool) {
        let f = {
            let mut st = lock(&self.status);
            st.opened |= opened;
            st.announced = true;
            st.on_change.clone()
        };
        if let Some(f) = f {
            f();
        }
    }
}

/// Make sure the folder exists. A folder that is already there is left exactly as it is; one made
/// here is restricted to the owner (its missing parents are created with the default permissions).
fn ensure_dir(dir: &Path) -> io::Result<()> {
    match std::fs::metadata(dir) {
        Ok(m) if m.is_dir() => return Ok(()),
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the log folder is not a folder",
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    if let Some(parent) = dir.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::create_dir(dir) {
        Ok(()) => {
            crate::platform::restrict_dir(dir);
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

/// `dir/name.ext` -> `dir/name-<token>.ext`.
fn with_unique_part(path: &Path, token: &str) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let new = match name.rfind('.') {
        Some(i) if i > 0 => format!("{}-{token}{}", &name[..i], &name[i..]),
        _ => format!("{name}-{token}"),
    };
    path.with_file_name(new)
}

fn unique_token() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u32(std::process::id());
    h.write_u128(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    );
    format!("{:06x}", h.finish() & 0xff_ffff)
}

/// Create the folder if asked to and open the file the config names: with `unique`, a file that
/// does not exist yet (create-new), under a name with a unique part when the planned one is taken.
fn open_session_file(cfg: &LogConfig) -> io::Result<(File, PathBuf)> {
    if cfg.create_dir
        && let Some(dir) = cfg.path.parent()
        && !dir.as_os_str().is_empty()
    {
        ensure_dir(dir)?;
    }
    // A rotation in the folder may have the planned name free for a moment: look and create under
    // the folder's lock, or the new file takes the name the rotation is about to create. A session
    // that appends to the planned name (not `unique`) takes the lock too: its open would take the
    // name just the same.
    let folder = folder_lock(&folder_of(&cfg.path));
    let _claiming = lock(&folder);
    if !cfg.unique {
        return open_private(&cfg.path, false).map(|f| (f, cfg.path.clone()));
    }
    let mut path = cfg.path.clone();
    for _ in 0..32 {
        // A name is taken by the file itself and by an earlier session's rotated files
        // (`name.log.1`, ...): rotation shifts and deletes those, so it must only ever find its own.
        if !rotated_siblings_exist(&path) {
            match open_private(&path, true) {
                Ok(f) => return Ok((f, path)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        path = with_unique_part(&cfg.path, &unique_token());
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "no free log file name",
    ))
}

/// Does the folder hold a rotated file of this name (`name.log.<anything>`)? An unreadable folder
/// answers no: opening the file then reports the real problem.
fn rotated_siblings_exist(path: &Path) -> bool {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return false;
    };
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let mut prefix = name.to_os_string();
    prefix.push(".");
    let prefix = prefix.to_string_lossy().into_owned();
    std::fs::read_dir(dir).is_ok_and(|rd| {
        rd.flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with(&prefix))
    })
}

/// Protect a log file for its owner only (the per-OS seam `platform::restrict_file`; a no-op on
/// Unix, where the mode does the job). A file made just now must be protected, or opening fails.
/// A file that was already there may belong to a shared folder where we can append but not change
/// the ACL: that is a warning (no path in it) and logging goes on.
fn restrict_log_file(
    path: &Path,
    existed: bool,
    restrict: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    match restrict(path) {
        Err(e) if existed => {
            eprintln!(
                "nekoterm: could not restrict access to an existing session log ({:?}); logging continues",
                e.kind()
            );
            Ok(())
        }
        r => r,
    }
}

/// Open for append, creating with mode 0600. `exclusive`: the file must not exist yet.
///
/// Unix: never through a symbolic link (`O_NOFOLLOW`), never blocking on a FIFO (`O_NONBLOCK`),
/// and the result must be a regular file owned by us with one hard link; its mode is forced to
/// 0600. Windows: the protected owner-only DACL (`platform::restrict_file`) and the regular-file
/// check. Other systems: only the regular-file check.
fn open_private(path: &Path, exclusive: bool) -> io::Result<File> {
    let existed = !exclusive && path.exists();
    let mut o = OpenOptions::new();
    o.append(true);
    if exclusive {
        o.create_new(true);
    } else {
        o.create(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let f = o.open(path)?;
    let meta = f.metadata()?;
    check_log_file(&meta)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if meta.mode() & 0o777 != 0o600 {
            f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
    }
    // Windows: the protected owner/SYSTEM/Administrators DACL (the per-OS seam; a no-op on Unix,
    // where the mode above does the job). A volume without ACL support is accepted as is.
    restrict_log_file(path, existed, crate::platform::restrict_file)?;
    Ok(f)
}

/// The checks for a file the logger is about to append to or rotate.
fn check_log_file(m: &std::fs::Metadata) -> io::Result<()> {
    if !m.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the log path is not a regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions.
        if m.uid() != unsafe { libc::geteuid() } {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the log file is owned by another user",
            ));
        }
        if m.nlink() > 1 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the log file has more than one hard link",
            ));
        }
    }
    Ok(())
}

/// A rotation target (`name.N`) may be replaced or deleted only if it is absent or passes the
/// same checks as the log itself (a symbolic link is not a regular file, so it fails them).
fn rotation_target_ok(p: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(p) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
        Ok(m) => check_log_file(&m).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("refusing to rotate over {}: {e}", p.display()),
            )
        }),
    }
}

/// Is `path` still the file we hold open (not swapped for another since the open)?
fn path_is_file(path: &Path, f: &File) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (std::fs::symlink_metadata(path), f.metadata()) {
            (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (path, f);
        true
    }
}

// ---------------------------------------------------------------------------
// Writer thread
// ---------------------------------------------------------------------------

/// Text-mode line state.
#[derive(Default)]
struct Line {
    buf: Vec<u8>,
    /// Time the first byte of the current line arrived (when it was queued).
    started: Option<SystemTime>,
    /// A previous idle flush already wrote the start of this line (with its timestamp).
    continued: bool,
    after_cr: bool,
}

/// Longest line held before it is written without a newline.
const MAX_LINE: usize = 64 * 1024;
const IDLE_FLUSH: Duration = Duration::from_secs(1);
/// After a failed rotation: try again once this much more was written, or this much time passed.
const RETRY_BYTES: u64 = 64 * 1024;
const RETRY_AFTER: Duration = Duration::from_secs(1);
const LOG_BUF_CAP: usize = 64 * 1024;
const MAX_SCRATCH_CAP: usize = 512 * 1024;

fn clear_bounded(buf: &mut Vec<u8>) {
    buf.clear();
    if buf.capacity() > MAX_SCRATCH_CAP {
        buf.shrink_to(LOG_BUF_CAP);
    }
}

enum TsBytes {
    Stack([u8; 27]),
    Heap(Vec<u8>),
}

impl TsBytes {
    fn as_slice(&self) -> &[u8] {
        match self {
            TsBytes::Stack(b) => b,
            TsBytes::Heap(v) => v,
        }
    }
}

struct Writer {
    cfg: LogConfig,
    file: Option<BufWriter<File>>,
    size: u64,
    line: Line,
    stripper: Stripper,
    utf8: Utf8Clean,
    utf8_out: Utf8Clean,
    /// Arrival time of the item being processed.
    stamp: SystemTime,
    /// The last rotation failed: file size and time then. Rotation is not tried again until the
    /// file has grown by [`RETRY_BYTES`] or [`RETRY_AFTER`] has passed.
    rotation_failed: Option<(u64, Instant)>,
    utf8_buf: Vec<u8>,
    stripped: Vec<u8>,
    clean: Vec<u8>,
    line_out: Vec<u8>,
    ts_cache: Option<(u64, u32, [u8; 27])>,
    /// True when `file` (`BufWriter`) or `line.buf` has data not yet flushed to the OS.
    dirty: bool,
    /// When `dirty` first became true since the last flush.
    dirty_since: Option<Instant>,
}

impl Writer {
    fn mark_dirty(&mut self) {
        self.dirty = true;
        if self.dirty_since.is_none() {
            self.dirty_since = Some(Instant::now());
        }
    }

    fn clear_dirty(&mut self) {
        self.dirty = false;
        self.dirty_since = None;
    }

    fn flush_buf(&mut self, inner: &Inner) {
        if let Some(f) = self.file.as_mut()
            && let Err(e) = f.flush()
        {
            self.fail(e, inner);
            return;
        }
        if self.line.buf.is_empty() {
            self.clear_dirty();
        } else {
            self.dirty = true;
            self.dirty_since = Some(Instant::now());
        }
    }

    fn run(mut self, inner: &Inner) {
        loop {
            let item = {
                let mut q = lock(&inner.q);
                loop {
                    if let Some(it) = q.items.pop_front() {
                        match &it {
                            Item::Data(d, _) => q.bytes -= d.len(),
                            Item::Marker => q.marker_queued = false,
                            Item::Note(_) => {}
                        }
                        break Some(it);
                    }
                    if q.closed {
                        break None;
                    }
                    if !self.dirty && self.line.buf.is_empty() {
                        q = inner
                            .cv
                            .wait(q)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                    } else {
                        let wait = self
                            .dirty_since
                            .map_or(IDLE_FLUSH, |t| IDLE_FLUSH.saturating_sub(t.elapsed()));
                        let (g, t) = inner
                            .cv
                            .wait_timeout(q, wait)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        q = g;
                        if t.timed_out() && q.items.is_empty() {
                            drop(q);
                            self.idle(inner);
                            q = lock(&inner.q);
                        }
                    }
                }
            };
            if let Some(d) = self.cfg.stall {
                std::thread::sleep(d);
            }
            match item {
                Some(Item::Data(d, stamp)) => {
                    self.stamp = stamp;
                    self.data(&d, inner);
                }
                Some(Item::Note(t)) => self.note_line(&t, inner),
                Some(Item::Marker) => {
                    let n = inner.c.unreported.swap(0, Ordering::Relaxed);
                    if n > 0 {
                        self.marker(n, inner);
                    }
                }
                None => break,
            }
            if self.dirty_since.is_some_and(|t| t.elapsed() >= IDLE_FLUSH) {
                self.flush_buf(inner);
            }
        }
        // Flush at the end: the partial last line, then the OS buffers.
        if self.cfg.mode == LogMode::Text {
            let mut tail = Vec::new();
            self.utf8.finish(&mut tail);
            let mut stripped = Vec::new();
            self.stripper.feed(&tail, &mut stripped);
            self.stripper.finish(&mut stripped);
            let mut clean = Vec::new();
            self.utf8_out.feed(&stripped, &mut clean);
            self.utf8_out.finish(&mut clean);
            self.text_bytes(&clean, inner);
            self.finish_open_line(inner);
        }
        if let Some(mut f) = self.file.take() {
            if let Err(e) = f.flush() {
                self.fail(e, inner);
            } else {
                let _ = f.get_ref().sync_data();
            }
        }
    }

    fn fail(&mut self, e: io::Error, inner: &Inner) {
        // Before anything else: from here on output is dropped and counted, not queued.
        inner.set_failed(e.to_string());
        self.file = None;
        self.clear_dirty();
        self.line.buf.clear();
        // Nothing more will be written: what waits in the queue goes (and is counted), so a log
        // that never opened does not hold megabytes.
        let mut q = lock(&inner.q);
        let mut lost = 0u64;
        for it in q.items.drain(..) {
            if let Item::Data(d, _) = it {
                lost += d.len() as u64;
                inner.c.dropped_chunks.fetch_add(1, Ordering::Relaxed);
            }
        }
        q.bytes = 0;
        q.marker_queued = false;
        inner.c.dropped_bytes.fetch_add(lost, Ordering::Relaxed);
        drop(q);
        inner.announce(false);
    }

    /// Take over a file that is open.
    fn adopt(&mut self, f: File, path: PathBuf, inner: &Inner) {
        self.size = f.metadata().map(|m| m.len()).unwrap_or(0);
        self.file = Some(BufWriter::with_capacity(LOG_BUF_CAP, f));
        self.clear_dirty();
        *lock(&inner.path) = path.clone();
        self.cfg.path = path;
        inner.announce(true);
    }

    /// Create the folder and open the file (on the writer thread).
    fn open_now(&mut self, inner: &Inner) {
        if let Some(d) = self.cfg.open_stall {
            std::thread::sleep(d);
        }
        match open_session_file(&self.cfg) {
            Ok((f, p)) => self.adopt(f, p, inner),
            Err(e) => self.fail(e, inner),
        }
    }

    fn data(&mut self, d: &[u8], inner: &Inner) {
        if self.file.is_none() {
            return;
        }
        match self.cfg.mode {
            LogMode::Raw => self.write(d, None, inner),
            LogMode::Text => {
                // Valid UTF-8 first (so the stripper never sees a raw 8-bit C1 byte), then the
                // escape stripper, then valid UTF-8 again: the stripper works on bytes and can
                // drop the lead byte of a character that starts inside a malformed sequence.
                let mut utf8_buf = std::mem::take(&mut self.utf8_buf);
                let mut stripped = std::mem::take(&mut self.stripped);
                let mut clean = std::mem::take(&mut self.clean);

                clear_bounded(&mut stripped);
                if !self.utf8.has_held() && std::str::from_utf8(d).is_ok() {
                    self.stripper.feed(d, &mut stripped);
                } else {
                    clear_bounded(&mut utf8_buf);
                    self.utf8.feed(d, &mut utf8_buf);
                    self.stripper.feed(&utf8_buf, &mut stripped);
                }

                let over = self.stripper.take_overlong();
                if !self.utf8_out.has_held() && std::str::from_utf8(&stripped).is_ok() {
                    self.text_bytes(&stripped, inner);
                } else {
                    clear_bounded(&mut clean);
                    self.utf8_out.feed(&stripped, &mut clean);
                    self.text_bytes(&clean, inner);
                }
                if over > 0 {
                    // Text before the abandoned sequence goes first, then the note.
                    self.note_overlong(over, inner);
                }

                clear_bounded(&mut utf8_buf);
                clear_bounded(&mut stripped);
                clear_bounded(&mut clean);
                self.utf8_buf = utf8_buf;
                self.stripped = stripped;
                self.clean = clean;
            }
        }
    }

    fn note_overlong(&mut self, n: u64, inner: &Inner) {
        inner.c.overlong.fetch_add(n, Ordering::Relaxed);
        self.finish_open_line(inner);
        let m = format!(
            "[nekoterm-log: {n} escape sequence(s) longer than the limit were abandoned]\n"
        );
        self.write(m.as_bytes(), None, inner);
    }

    fn note_line(&mut self, text: &str, inner: &Inner) {
        if self.file.is_none() {
            return;
        }
        if self.cfg.mode == LogMode::Text {
            self.finish_open_line(inner);
        }
        let m = format!("{text}\n");
        self.write(m.as_bytes(), None, inner);
    }

    fn marker(&mut self, n: u64, inner: &Inner) {
        if self.file.is_none() {
            return;
        }
        if self.cfg.mode == LogMode::Text {
            self.finish_open_line(inner);
            // The chunk that held the end of a sequence may be the one that was dropped: the
            // parser must not stay inside it and swallow what follows.
            self.stripper.reset();
            self.utf8.reset();
            self.utf8_out.reset();
        }
        let m = format!("\n[nekoterm-log: {n} bytes dropped, the log writer could not keep up]\n");
        self.write(m.as_bytes(), None, inner);
    }

    fn idle(&mut self, inner: &Inner) {
        if self.cfg.mode == LogMode::Text && self.file.is_some() {
            self.flush_line(false, inner);
        }
        if let Some(f) = self.file.as_mut()
            && let Err(e) = f.flush()
        {
            self.fail(e, inner);
            return;
        }
        self.clear_dirty();
    }

    /// Feed stripped text through the line filter.
    fn text_bytes(&mut self, s: &[u8], inner: &Inner) {
        let mut i = 0;
        while i < s.len() {
            if self.file.is_none() {
                return;
            }
            if !self.line.after_cr {
                let cap = MAX_LINE.saturating_sub(self.line.buf.len());
                let rest = &s[i..];
                let limit = rest.len().min(cap);
                let run = rest[..limit]
                    .iter()
                    .position(|&b| !((0x20..=0x7e).contains(&b) || b == b'\t'))
                    .unwrap_or(limit);
                if run > 0 {
                    let stamp = self.stamp;
                    let l = &mut self.line;
                    if l.buf.is_empty() && l.started.is_none() {
                        l.started = Some(stamp);
                    }
                    l.buf.extend_from_slice(&rest[..run]);
                    self.mark_dirty();
                    i += run;
                    if self.line.buf.len() >= MAX_LINE {
                        self.flush_line(false, inner);
                    }
                    continue;
                }
            }
            let b = s[i];
            i += 1;
            let l = &mut self.line;
            if l.after_cr {
                l.after_cr = false;
                if b == b'\n' {
                    self.end_line(inner);
                    continue;
                }
                // A lone CR (progress bars, prompts redrawn): dropped, the text that follows continues the line.
            }
            match b {
                b'\n' => self.end_line(inner),
                b'\r' => self.line.after_cr = true,
                b'\t' => self.push_line_byte(b, inner),
                0x08 => {
                    // Backspace: remove the last character of the current line.
                    let l = &mut self.line;
                    while let Some(last) = l.buf.pop() {
                        if last & 0xc0 != 0x80 {
                            break;
                        }
                    }
                }
                0x00..=0x1f | 0x7f => {}
                _ => self.push_line_byte(b, inner),
            }
        }
    }

    fn push_line_byte(&mut self, b: u8, inner: &Inner) {
        let stamp = self.stamp;
        let l = &mut self.line;
        if l.buf.is_empty() && l.started.is_none() {
            l.started = Some(stamp);
        }
        l.buf.push(b);
        self.mark_dirty();
        if self.line.buf.len() >= MAX_LINE {
            self.flush_line(false, inner);
        }
    }

    /// Terminate a line that is half written or half buffered; nothing if there is none.
    fn finish_open_line(&mut self, inner: &Inner) {
        if !self.line.buf.is_empty() || self.line.continued {
            self.flush_line(true, inner);
        }
    }

    fn end_line(&mut self, inner: &Inner) {
        self.flush_line(true, inner);
    }

    fn format_timestamp(&mut self, t: SystemTime) -> TsBytes {
        let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
        let secs = d.as_secs();
        let millis = d.subsec_millis();
        if let Some((c_secs, c_ms, mut buf)) = self.ts_cache
            && c_secs == secs
        {
            if c_ms != millis {
                write_3digits(&mut buf[21..24], millis);
                self.ts_cache = Some((secs, millis, buf));
            }
            return TsBytes::Stack(buf);
        }
        if let Some(buf) = format_timestamp_stack(secs, millis) {
            self.ts_cache = Some((secs, millis, buf));
            TsBytes::Stack(buf)
        } else {
            TsBytes::Heap(timestamp(t).into_bytes())
        }
    }

    /// Write the current line. `newline`: terminate it; otherwise it stays open (idle flush).
    fn flush_line(&mut self, newline: bool, inner: &Inner) {
        let stamp = self.stamp;
        if self.line.buf.is_empty() && !newline {
            return;
        }
        if self.line.buf.is_empty()
            && newline
            && self.line.started.is_none()
            && !self.line.continued
        {
            // An empty line: still a line (timestamp too, so the timeline stays readable).
            self.line.started = Some(stamp);
        }
        let ts = if self.cfg.timestamps {
            self.line.started.map(|t| self.format_timestamp(t))
        } else {
            None
        };
        let mut out = std::mem::take(&mut self.line_out);
        clear_bounded(&mut out);
        let l = &mut self.line;
        if !l.continued
            && let Some(t) = &ts
        {
            out.extend_from_slice(t.as_slice());
        }
        out.extend_from_slice(&l.buf);
        // A line that continues an earlier fragment starts the new file, if this write rotates,
        // with the line's timestamp again.
        let rotated_prefix = if l.continued { ts } else { None };
        l.buf.clear();
        if newline {
            out.push(b'\n');
            l.started = None;
            l.continued = false;
        } else {
            l.continued = true;
        }
        self.write(&out, rotated_prefix.as_ref().map(TsBytes::as_slice), inner);
        clear_bounded(&mut out);
        self.line_out = out;
    }

    /// Append `data`. If this rotates the file, `after_rotation` is written first in the new file.
    fn write(&mut self, data: &[u8], after_rotation: Option<&[u8]>, inner: &Inner) {
        if self.file.is_none() {
            return;
        }
        let joined;
        let mut data = data;
        if self.cfg.max_bytes > 0
            && self.size > 0
            && self.size + data.len() as u64 > self.cfg.max_bytes
            && self.rotation_due()
        {
            let mut rotated = false;
            match self.rotate(inner) {
                Ok(Rotation::Done) => {
                    rotated = true;
                    self.rotation_failed = None;
                    *lock(&inner.rotation_error) = None;
                }
                Ok(Rotation::Failed(e)) => {
                    // The files could not be shifted: keep appending to the current file and
                    // try again later.
                    *lock(&inner.rotation_error) = Some(e.to_string());
                    inner.c.phase.advance(Phase::Degraded);
                    self.rotation_failed = Some((self.size, Instant::now()));
                }
                Err(e) => {
                    self.fail(e, inner);
                    return;
                }
            }
            if rotated && let Some(p) = after_rotation {
                let mut v = Vec::with_capacity(p.len() + data.len());
                v.extend_from_slice(p);
                v.extend_from_slice(data);
                joined = v;
                data = &joined;
            }
        }
        let Some(f) = self.file.as_mut() else { return };
        match f.write_all(data) {
            Ok(()) => {
                self.size += data.len() as u64;
                if !data.is_empty() {
                    self.mark_dirty();
                }
                inner
                    .c
                    .bytes_written
                    .fetch_add(data.len() as u64, Ordering::Relaxed);
            }
            Err(e) => self.fail(e, inner),
        }
    }

    fn rotation_due(&self) -> bool {
        match self.rotation_failed {
            None => true,
            Some((size, at)) => self.size >= size + RETRY_BYTES || at.elapsed() >= RETRY_AFTER,
        }
    }

    /// `Err`: the logger must stop (the file cannot be trusted or reopened, or the disk failed).
    /// `Ok(Failed)`: the shift of the files did not work and the current file is open again,
    /// unchanged.
    fn rotate(&mut self, inner: &Inner) -> io::Result<Rotation> {
        if let Some(f) = self.file.as_mut() {
            f.flush()?;
        }
        // Check everything before touching anything. A failure here is fatal: the path was
        // swapped, or a rotated name is somebody else's file.
        if let Some(f) = self.file.as_ref()
            && !path_is_file(&self.cfg.path, f.get_ref())
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the log path no longer names the file being written; not rotating",
            ));
        }
        for n in 1..=self.cfg.keep {
            rotation_target_ok(&rotate::numbered(&self.cfg.path, n))?;
        }
        rotation_target_ok(&rotate::parked(&self.cfg.path))?;
        self.file = None;
        self.clear_dirty();
        // The planned name is free between the shift and the new file: nobody may claim it then.
        let folder = folder_lock(&folder_of(&self.cfg.path));
        let _rotating = lock(&folder);
        if let Err(e) = rotate::shift(&self.cfg.path, self.cfg.keep, &mut rotate::RealOps) {
            // The files are as they were: carry on with the log we had.
            return match open_private(&self.cfg.path, false) {
                Ok(f) => {
                    self.file = Some(BufWriter::with_capacity(LOG_BUF_CAP, f));
                    Ok(Rotation::Failed(e))
                }
                Err(e2) => Err(io::Error::new(
                    e2.kind(),
                    format!("{e2} (reopening the log after a failed rotation: {e})"),
                )),
            };
        }
        self.file = Some(BufWriter::with_capacity(
            LOG_BUF_CAP,
            open_private(&self.cfg.path, true)?,
        ));
        self.size = 0;
        inner.c.rotations.fetch_add(1, Ordering::Relaxed);
        Ok(Rotation::Done)
    }
}

enum Rotation {
    Done,
    /// Shifting the files failed (usually: another program holds one open); nothing changed.
    Failed(io::Error),
}

fn write_2digits(dst: &mut [u8], v: u64) {
    dst[0] = b'0' + (v / 10) as u8;
    dst[1] = b'0' + (v % 10) as u8;
}

fn write_3digits(dst: &mut [u8], v: u32) {
    dst[0] = b'0' + (v / 100) as u8;
    dst[1] = b'0' + ((v / 10) % 10) as u8;
    dst[2] = b'0' + (v % 10) as u8;
}

fn format_timestamp_parts(secs: u64) -> (i64, u64, u64, u64, u64, u64) {
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (
        year,
        month as u64,
        day as u64,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60,
    )
}

fn format_timestamp_stack(secs: u64, millis: u32) -> Option<[u8; 27]> {
    let (year, month, day, hour, min, sec) = format_timestamp_parts(secs);
    if !(0..=9999).contains(&year) {
        return None;
    }
    let y = year as u64;
    let mut b = *b"[0000-00-00 00:00:00.000Z] ";
    write_2digits(&mut b[1..3], y / 100);
    write_2digits(&mut b[3..5], y % 100);
    write_2digits(&mut b[6..8], month);
    write_2digits(&mut b[9..11], day);
    write_2digits(&mut b[12..14], hour);
    write_2digits(&mut b[15..17], min);
    write_2digits(&mut b[18..20], sec);
    write_3digits(&mut b[21..24], millis);
    Some(b)
}

/// `[YYYY-MM-DD HH:MM:SS.mmmZ] ` in UTC, without a date library.
pub(crate) fn timestamp(t: SystemTime) -> String {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs();
    let millis = d.subsec_millis();
    if let Some(b) = format_timestamp_stack(secs, millis) {
        return String::from_utf8(b.to_vec()).unwrap_or_default();
    }
    let (year, month, day, hour, min, sec) = format_timestamp_parts(secs);
    format!("[{year:04}-{month:02}-{day:02} {hour:02}:{min:02}:{sec:02}.{millis:03}Z] ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A log that already exists and can be appended to but whose ACL cannot be changed (a shared
    /// folder) keeps logging; a log made now whose protection fails is an error.
    #[test]
    fn a_failed_restrict_stops_a_new_log_but_not_an_existing_one() {
        let denied = |_: &Path| -> io::Result<()> {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied"))
        };
        let p = Path::new("any.log");
        assert!(restrict_log_file(p, true, denied).is_ok());
        let e = restrict_log_file(p, false, denied).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        assert!(restrict_log_file(p, false, |_| Ok(())).is_ok());
    }

    /// Windows has no mode bits: a new log file gets the protected owner/SYSTEM/Administrators DACL.
    #[cfg(windows)]
    #[test]
    fn a_new_log_file_carries_the_protected_owner_only_dacl() {
        use crate::platform::test_support::{dacl_of, expected_sids, sorted_sids};
        let t = tempfile::tempdir().unwrap();
        for (name, exclusive) in [("excl.log", true), ("append.log", false)] {
            let path = t.path().join(name);
            let _f = open_private(&path, exclusive).unwrap();
            let d = dacl_of(&path);
            assert!(d.protected, "{name}: {d:?}");
            assert_eq!(sorted_sids(&d), expected_sids(), "{name}");
        }
    }

    /// One folder spelled two ways is one lock: a bare name and `./name` are both in the current
    /// folder, a relative and an absolute path to one folder agree, and on Windows case does not
    /// matter. Otherwise a rotation and a claim of the same name would not exclude each other.
    #[test]
    fn one_folder_spelled_differently_is_one_folder_lock_key() {
        assert_eq!(
            folder_of(Path::new("a.log")),
            folder_of(Path::new("./a.log"))
        );
        let cwd = std::env::current_dir().unwrap_or_default();
        assert_eq!(folder_of(Path::new("a.log")), folder_of(&cwd.join("a.log")));
        if cfg!(windows) {
            let dir = std::env::temp_dir();
            let upper = PathBuf::from(dir.to_string_lossy().to_uppercase()).join("a.log");
            assert_eq!(folder_of(&dir.join("a.log")), folder_of(&upper));
        }
        assert!(Arc::ptr_eq(
            &folder_lock(&folder_of(Path::new("a.log"))),
            &folder_lock(&folder_of(Path::new("./a.log")))
        ));
    }

    #[test]
    fn timestamp_formats_known_instants() {
        assert_eq!(timestamp(UNIX_EPOCH), "[1970-01-01 00:00:00.000Z] ");
        assert_eq!(
            timestamp(UNIX_EPOCH + Duration::from_millis(951_782_400_123)),
            "[2000-02-29 00:00:00.123Z] "
        );
        assert_eq!(
            timestamp(UNIX_EPOCH + Duration::from_secs(1_798_243_199)),
            "[2026-12-25 23:59:59.000Z] "
        );
        assert_eq!(
            timestamp(UNIX_EPOCH + Duration::from_secs(4_102_444_800)),
            "[2100-01-01 00:00:00.000Z] "
        );
    }

    #[cfg(unix)]
    #[test]
    fn rotation_target_ok_rejects_symlink_at_parked_rotating_path() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("victim.txt");
        std::fs::write(&target, b"keep").unwrap();
        let log_path = dir.path().join("session.log");
        let parked = rotate::parked(&log_path);
        std::os::unix::fs::symlink(&target, &parked).unwrap();
        assert!(
            rotation_target_ok(&parked).is_err(),
            "symlink at <log>.rotating must be refused before rotation"
        );
    }

    #[test]
    fn on_change_fires_exactly_once_for_open() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..20 {
            let path = dir.path().join(format!("l{i}.log"));
            let log = SessionLog::open_background(LogConfig::new(path));
            let calls = Arc::new(AtomicU64::new(0));
            let c2 = calls.clone();
            log.on_change(Arc::new(move || {
                c2.fetch_add(1, Ordering::SeqCst);
            }));
            let deadline = Instant::now() + Duration::from_secs(2);
            while log.state() == LogState::Opening && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = log.finish();
            assert_eq!(
                calls.load(Ordering::SeqCst),
                1,
                "on_change must fire exactly once on open"
            );
        }
    }

    #[test]
    fn cached_timestamp_matches_timestamp_byte_for_byte() {
        let mut w = Writer {
            cfg: LogConfig::new("unused"),
            file: None,
            size: 0,
            line: Line::default(),
            stripper: Stripper::new(),
            utf8: Utf8Clean::new(),
            utf8_out: Utf8Clean::new(),
            stamp: UNIX_EPOCH,
            rotation_failed: None,
            utf8_buf: Vec::new(),
            stripped: Vec::new(),
            clean: Vec::new(),
            line_out: Vec::new(),
            ts_cache: None,
            dirty: false,
            dirty_since: None,
        };
        let instants = [
            UNIX_EPOCH,
            UNIX_EPOCH + Duration::from_millis(951_782_400_123),
            UNIX_EPOCH + Duration::from_millis(951_782_400_123), // same ms cache hit
            UNIX_EPOCH + Duration::from_millis(951_782_400_987), // same second, different ms
            UNIX_EPOCH + Duration::from_secs(1_798_243_199),
            UNIX_EPOCH + Duration::from_millis(4_102_444_800_045),
        ];
        for t in instants {
            let expected = timestamp(t);
            let cached = w.format_timestamp(t);
            assert_eq!(cached.as_slice(), expected.as_bytes());
        }
    }

    #[test]
    fn bufwriter_flushes_on_idle_rotate_and_close() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.log");
        // Max bytes 100 triggers rotation once flushed bytes exceed 100.
        let log = SessionLog::open(LogConfig::new(&path).rotate(100, 2)).unwrap();
        log.output(b"first-chunk\n");
        // Wait past IDLE_FLUSH (1s) so idle() flushes the BufWriter to disk while still open.
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if std::fs::read(&path).unwrap_or_default() == b"first-chunk\n" {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"first-chunk\n");
        assert!(!log.has_trouble());

        // Now write enough to trigger rotation; rotate() must flush prior buffered bytes first.
        log.output(&[b'a'; 80]);
        log.output(&[b'b'; 40]);
        let st = log.finish();
        assert_eq!(st.rotations, 1);
        assert!(st.error.is_none());
        let rotated = std::fs::read(dir.path().join("session.log.1")).unwrap();
        assert_eq!(rotated.len(), b"first-chunk\n".len() + 80);
        let current = std::fs::read(&path).unwrap();
        assert_eq!(current, vec![b'b'; 40]);
    }

    #[test]
    fn output_bytes_and_event_zero_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ev.log");
        let log = SessionLog::open(LogConfig::new(&path)).unwrap();
        log.output_bytes(Bytes::from_static(b"hello "));
        log.event(&SessionEvent::Data(Bytes::from_static(b"world\n")));
        log.event(&SessionEvent::Echo(Bytes::from_static(b"ignored")));
        let st = log.finish();
        assert_eq!(st.bytes_written, 12);
        assert_eq!(std::fs::read(&path).unwrap(), b"hello world\n");
        assert_eq!(st.dropped_bytes, 0);
    }

    fn wait_state_change(log: &SessionLog) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while log.state() == LogState::Opening && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Every query about "is the log dead" says the same thing after a failed open: the state,
    /// the trouble flag, the error in the stats, and what happens to later output and notes.
    #[test]
    fn a_failed_log_answers_every_query_the_same_way() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("a-file");
        std::fs::write(&blocker, b"x").unwrap();
        let cfg =
            LogConfig::new(blocker.join("x.log")).debug_open_stall(Duration::from_millis(100));
        let log = SessionLog::open_background(cfg);
        assert_eq!(log.state(), LogState::Opening);
        assert!(!log.has_trouble());
        assert_eq!(log.stats().error, None);
        log.output(b"queued while opening");
        wait_state_change(&log);
        let LogState::Failed(why) = log.state() else {
            panic!("expected a failure, got {:?}", log.state());
        };
        assert!(!why.is_empty());
        assert!(log.has_trouble());
        assert_eq!(log.stats().error, Some(why));
        let before = log.stats();
        assert!(before.dropped_bytes >= 20, "{before:?}");
        // Later output is dropped and counted, notes are ignored, nothing is queued.
        log.output(b"later");
        log.note("ignored");
        let after = log.stats();
        assert_eq!(after.dropped_bytes, before.dropped_bytes + 5);
        assert_eq!(after.dropped_chunks, before.dropped_chunks + 1);
        assert_eq!(after.bytes_in, before.bytes_in);
        assert!(lock(&log.inner.q).items.is_empty());
        let fin = log.finish();
        assert!(fin.error.is_some());
    }

    /// Dropping output because the queue is full is trouble that stays flagged, but the log is
    /// not dead: its state is still `Running`, there is no error, and it keeps writing.
    #[test]
    fn a_degraded_log_is_not_a_failed_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deg.log");
        let mut cfg = LogConfig::new(&path).debug_stall(Duration::from_millis(80));
        cfg.queue_bytes = 16;
        let log = SessionLog::open(cfg).unwrap();
        assert_eq!(log.state(), LogState::Running);
        log.output(b"12345678");
        log.output(&[b'x'; 32]);
        assert!(log.has_trouble());
        assert_eq!(log.state(), LogState::Running);
        assert_eq!(log.stats().error, None);
        std::thread::sleep(Duration::from_millis(300));
        log.output(b"more");
        assert!(log.has_trouble(), "the flag is sticky");
        let st = log.finish();
        assert_eq!(st.error, None);
        assert_eq!(st.dropped_bytes, 32);
        let got = std::fs::read(&path).unwrap();
        assert!(got.starts_with(b"12345678") && got.ends_with(b"more"));
    }

    #[test]
    fn trouble_flag_tracks_queue_drops() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("drop.log");
        let mut cfg = LogConfig::new(&path).debug_stall(Duration::from_millis(80));
        cfg.queue_bytes = 16;
        let log = SessionLog::open(cfg).unwrap();
        assert!(!log.has_trouble());
        log.output(b"12345678");
        log.output(&[b'x'; 32]); // exceeds queue_bytes -> dropped
        assert!(log.has_trouble());
        let st = log.finish();
        assert_eq!(st.dropped_bytes, 32);
    }

    #[test]
    fn text_bytes_ascii_fast_path_preserves_line_and_control_semantics() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("text.log");
        let log = SessionLog::open(LogConfig::new(&path).text()).unwrap();
        // Printable ASCII, tab, control byte (0x01, 0x7f) dropped, backspace over ASCII and UTF-8,
        // lone CR, and CRLF.
        log.output(b"ab\x01c\x7fd\te\x08f\r\n");
        log.output(b"\xc3\xa9\x08x\r");
        log.output(b"y\n");
        // Line longer than MAX_LINE splits at MAX_LINE cleanly.
        let mut long = vec![b'z'; MAX_LINE + 10];
        long.push(b'\n');
        log.output(&long);
        let st = log.finish();
        assert!(st.error.is_none());
        let got = std::fs::read_to_string(&path).unwrap();
        let mut expected = String::from("abcd\tf\nxy\n");
        expected.push_str(&"z".repeat(MAX_LINE + 10));
        expected.push('\n');
        assert_eq!(got, expected);
    }

    #[test]
    fn bufwriter_flushes_steady_trickle_within_idle_flush() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trickle.log");
        let log = SessionLog::open(LogConfig::new(&path).text()).unwrap();
        // Send small completed lines every 150 ms (~1.35 s total, well below 64 KiB BufWriter cap).
        for i in 0..9 {
            log.output(format!("ping {i}\n").as_bytes());
            std::thread::sleep(Duration::from_millis(150));
        }
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(
            !on_disk.is_empty(),
            "steady trickle must be flushed to disk within IDLE_FLUSH before close"
        );
        let st = log.finish();
        assert!(st.error.is_none());
        let final_content = std::fs::read_to_string(&path).unwrap();
        for i in 0..9 {
            assert!(final_content.contains(&format!("ping {i}\n")));
        }
    }
}

/// Kani proofs (`cargo kani -p nekoterm-core`, nightly CI job `kani`; see specs/README.md).
#[cfg(kani)]
mod proofs {
    use super::*;

    /// Any `u64` second count gives a valid civil time (month 1-12, day 1-31, hour/minute/second in
    /// range) with no arithmetic overflow in the date algorithm.
    #[kani::proof]
    fn format_timestamp_parts_fields_in_range() {
        let secs: u64 = kani::any();
        let (_year, month, day, hour, min, sec) = format_timestamp_parts(secs);
        assert!((1..=12).contains(&month));
        assert!((1..=31).contains(&day));
        assert!(hour < 24 && min < 60 && sec < 60);
    }

    /// The stack formatter yields a string exactly for years 0000-9999 (up to 253402300799 seconds
    /// since the epoch), never panics for `subsec_millis` values (< 1000), and writes digits only
    /// into the digit positions.
    #[kani::proof]
    #[kani::unwind(20)]
    fn format_timestamp_stack_total_and_digits() {
        let secs: u64 = kani::any();
        let millis: u32 = kani::any();
        kani::assume(millis < 1000);
        let r = format_timestamp_stack(secs, millis);
        assert_eq!(r.is_some(), secs <= 253_402_300_799);
        if let Some(b) = r {
            for i in [1, 2, 3, 4, 6, 7, 9, 10, 12, 13, 15, 16, 18, 19, 21, 22, 23] {
                assert!(b[i].is_ascii_digit());
            }
        }
    }
}
