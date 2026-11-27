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
//!   [`LogStats::error`] and rotation is tried again after another 64 KiB or one second,
//!   whichever comes first. Writes between attempts are not slowed.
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
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
    log_input: bool,
    stall: Option<Duration>,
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
            log_input: false,
            stall: None,
        }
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
    /// The I/O error that stopped logging, or the last failed rotation (logging goes on in the
    /// current file, past the size limit; cleared when a later rotation succeeds).
    pub error: Option<String>,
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
    stopped: AtomicBool,
}

enum Item {
    /// Bytes and the time they were queued.
    Data(Vec<u8>, SystemTime),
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

struct Inner {
    q: Mutex<Queue>,
    cv: Condvar,
    c: Counters,
    error: Mutex<Option<String>>,
    cap: usize,
    /// Set by the writer thread when it has flushed and closed the file.
    done: Mutex<bool>,
    done_cv: Condvar,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub struct SessionLog {
    inner: Arc<Inner>,
    log_input: bool,
}

impl SessionLog {
    /// Create (or append to) the log file and start the writer thread.
    pub fn open(cfg: LogConfig) -> io::Result<SessionLog> {
        let file = open_private(&cfg.path, false)?;
        let size = file.metadata().map(|m| m.len()).unwrap_or(0);
        let inner = Arc::new(Inner {
            q: Mutex::new(Queue {
                items: VecDeque::new(),
                bytes: 0,
                closed: false,
                marker_queued: false,
            }),
            cv: Condvar::new(),
            c: Counters::default(),
            error: Mutex::new(None),
            cap: cfg.queue_bytes.max(1),
            done: Mutex::new(false),
            done_cv: Condvar::new(),
        });
        let log_input = cfg.log_input;
        let w = Writer {
            cfg,
            file: Some(file),
            size,
            line: Line::default(),
            stripper: Stripper::new(),
            utf8: Utf8Clean::new(),
            utf8_out: Utf8Clean::new(),
            stamp: SystemTime::now(),
            rotation_failed: None,
        };
        let i2 = inner.clone();
        // Detached on purpose: the handle is dropped, the thread ends by itself after it has
        // flushed (see `Drop`).
        std::thread::Builder::new()
            .name("session-log".into())
            .spawn(move || {
                w.run(&i2);
                *lock(&i2.done) = true;
                i2.done_cv.notify_all();
            })?;
        Ok(SessionLog { inner, log_input })
    }

    fn push(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let stamp = SystemTime::now();
        let c = &self.inner.c;
        let mut q = lock(&self.inner.q);
        if q.closed {
            return;
        }
        if c.stopped.load(Ordering::Relaxed) || q.bytes + bytes.len() > self.inner.cap {
            c.dropped_chunks.fetch_add(1, Ordering::Relaxed);
            c.dropped_bytes
                .fetch_add(bytes.len() as u64, Ordering::Relaxed);
            c.unreported
                .fetch_add(bytes.len() as u64, Ordering::Relaxed);
            if !q.marker_queued && !c.stopped.load(Ordering::Relaxed) {
                q.marker_queued = true;
                q.items.push_back(Item::Marker);
                drop(q);
                self.inner.cv.notify_one();
            }
            return;
        }
        c.bytes_in.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        q.bytes += bytes.len();
        q.items.push_back(Item::Data(bytes.to_vec(), stamp));
        drop(q);
        self.inner.cv.notify_one();
    }

    /// Session output (what the terminal shows). Never blocks.
    pub fn output(&self, bytes: &[u8]) {
        self.push(bytes);
    }

    /// What the user typed. Ignored unless the config enabled [`LogConfig::log_input`].
    pub fn input(&self, bytes: &[u8]) {
        if self.log_input {
            self.push(bytes);
        }
    }

    /// Log one session event, whatever the session kind: `Data` is output. `Echo` (local echo
    /// of typed text), notices and state changes are not output and are not logged here; typed
    /// input is logged through [`input`](Self::input) when input logging is on.
    pub fn event(&self, ev: &SessionEvent) {
        if let SessionEvent::Data(b) = ev {
            self.push(b);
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
            error: lock(&self.inner.error).clone(),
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

/// Open for append, creating with mode 0600. `exclusive`: the file must not exist yet.
///
/// Unix: never through a symbolic link (`O_NOFOLLOW`), never blocking on a FIFO (`O_NONBLOCK`),
/// and the result must be a regular file owned by us with one hard link; its mode is forced to
/// 0600. Other systems: only the regular-file check.
fn open_private(path: &Path, exclusive: bool) -> io::Result<File> {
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

struct Writer {
    cfg: LogConfig,
    file: Option<File>,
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
}

impl Writer {
    fn run(mut self, inner: &Inner) {
        let mut stripped = Vec::new();
        loop {
            let item = {
                let mut q = lock(&inner.q);
                loop {
                    if let Some(it) = q.items.pop_front() {
                        if let Item::Data(d, _) = &it {
                            q.bytes -= d.len();
                        } else {
                            q.marker_queued = false;
                        }
                        break Some(it);
                    }
                    if q.closed {
                        break None;
                    }
                    let (g, t) = inner
                        .cv
                        .wait_timeout(q, IDLE_FLUSH)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    q = g;
                    if t.timed_out() && q.items.is_empty() {
                        drop(q);
                        self.idle(inner);
                        q = lock(&inner.q);
                    }
                }
            };
            if let Some(d) = self.cfg.stall {
                std::thread::sleep(d);
            }
            match item {
                Some(Item::Data(d, stamp)) => {
                    self.stamp = stamp;
                    self.data(&d, &mut stripped, inner);
                }
                Some(Item::Marker) => {
                    let n = inner.c.unreported.swap(0, Ordering::Relaxed);
                    if n > 0 {
                        self.marker(n, inner);
                    }
                }
                None => break,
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
        if let Some(f) = self.file.as_mut() {
            let _ = f.flush();
            let _ = f.sync_data();
        }
    }

    fn fail(&mut self, e: io::Error, inner: &Inner) {
        *lock(&inner.error) = Some(e.to_string());
        inner.c.stopped.store(true, Ordering::Relaxed);
        self.file = None;
    }

    fn data(&mut self, d: &[u8], scratch: &mut Vec<u8>, inner: &Inner) {
        if self.file.is_none() {
            return;
        }
        match self.cfg.mode {
            LogMode::Raw => self.write(d, None, inner),
            LogMode::Text => {
                // Valid UTF-8 first (so the stripper never sees a raw 8-bit C1 byte), then the
                // escape stripper, then valid UTF-8 again: the stripper works on bytes and can
                // drop the lead byte of a character that starts inside a malformed sequence.
                scratch.clear();
                self.utf8.feed(d, scratch);
                let mut stripped = Vec::with_capacity(scratch.len());
                self.stripper.feed(scratch, &mut stripped);
                let mut clean = Vec::with_capacity(stripped.len() + 4);
                self.utf8_out.feed(&stripped, &mut clean);
                let over = self.stripper.take_overlong();
                if over > 0 {
                    // Text before the abandoned sequence goes first, then the note.
                    self.text_bytes(&clean, inner);
                    clean.clear();
                    self.note_overlong(over, inner);
                }
                self.text_bytes(&clean, inner);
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
        if let Some(f) = self.file.as_mut() {
            let _ = f.flush();
        }
    }

    /// Feed stripped text through the line filter.
    fn text_bytes(&mut self, s: &[u8], inner: &Inner) {
        for &b in s {
            if self.file.is_none() {
                return;
            }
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
        if l.buf.len() >= MAX_LINE {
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

    /// Write the current line. `newline`: terminate it; otherwise it stays open (idle flush).
    fn flush_line(&mut self, newline: bool, inner: &Inner) {
        let stamp = self.stamp;
        let l = &mut self.line;
        if l.buf.is_empty() && !newline {
            return;
        }
        if l.buf.is_empty() && newline && l.started.is_none() && !l.continued {
            // An empty line: still a line (timestamp too, so the timeline stays readable).
            l.started = Some(stamp);
        }
        let ts = if self.cfg.timestamps {
            l.started.map(|t| timestamp(t).into_bytes())
        } else {
            None
        };
        let mut out = Vec::with_capacity(l.buf.len() + 32);
        if !l.continued
            && let Some(t) = &ts
        {
            out.extend_from_slice(t);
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
        self.write(&out, rotated_prefix.as_deref(), inner);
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
                    *lock(&inner.error) = None;
                }
                Ok(Rotation::Failed(e)) => {
                    // The files could not be shifted: keep appending to the current file and
                    // try again later.
                    *lock(&inner.error) = Some(e.to_string());
                    self.rotation_failed = Some((self.size, Instant::now()));
                }
                Err(e) => {
                    self.fail(e, inner);
                    return;
                }
            }
            if rotated && let Some(p) = after_rotation {
                let mut v = p.to_vec();
                v.extend_from_slice(data);
                joined = v;
                data = &joined;
            }
        }
        let Some(f) = self.file.as_mut() else { return };
        match f.write_all(data) {
            Ok(()) => {
                self.size += data.len() as u64;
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
            && !path_is_file(&self.cfg.path, f)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the log path no longer names the file being written; not rotating",
            ));
        }
        for n in 1..=self.cfg.keep {
            rotation_target_ok(&rotate::numbered(&self.cfg.path, n))?;
        }
        self.file = None;
        if let Err(e) = rotate::shift(&self.cfg.path, self.cfg.keep, &mut rotate::RealOps) {
            // The files are as they were: carry on with the log we had.
            return match open_private(&self.cfg.path, false) {
                Ok(f) => {
                    self.file = Some(f);
                    Ok(Rotation::Failed(e))
                }
                Err(e2) => Err(io::Error::new(
                    e2.kind(),
                    format!("{e2} (reopening the log after a failed rotation: {e})"),
                )),
            };
        }
        self.file = Some(open_private(&self.cfg.path, true)?);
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

/// `[YYYY-MM-DD HH:MM:SS.mmmZ] ` in UTC, without a date library.
pub(crate) fn timestamp(t: SystemTime) -> String {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs();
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
    format!(
        "[{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}.{:03}Z] ",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60,
        d.subsec_millis()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
