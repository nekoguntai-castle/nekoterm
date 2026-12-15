//! Where transfers read files from and write them to. The GUI decides, through two small
//! traits; both are used a chunk at a time, so no file is ever held in memory.
//!
//! The calls are synchronous and are made from the driver task, in chunks of at most 64 KiB:
//! implementations should be fast local-file code (a slow or blocking sink slows the transfer,
//! never the session reader).
//!
//! [`DirSink`] and [`DirSource`] are the filesystem implementations. [`DirSink`] is written for a
//! hostile peer: names were sanitised before they reach it, files are received into a temporary
//! file only it creates (random name, exclusive open), symlinks are never followed, and the final
//! name is only taken without replacing anything unless the caller chose [`Collision::Overwrite`]
//! (or answers "overwrite" to a [`Collision::Ask`] question). [`MemSink`] and [`MemSource`] keep everything in memory, for tests.

use super::fsys::{self, FileId};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// What a protocol tells about a file. `name` and `dir` are sanitised; `size`, `mtime` and `mode`
/// are the remote's claims.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FileMeta {
    /// The leaf name (one safe path component).
    pub name: String,
    /// Directory components below the destination (trzsz directory transfers), each safe.
    pub dir: Vec<String>,
    pub size: Option<u64>,
    /// Seconds since the Unix epoch.
    pub mtime: Option<i64>,
    /// Unix permission bits as announced. [`DirSink`] ignores them (files are created `0644`/umask).
    pub mode: Option<u32>,
    /// This entry is a directory (trzsz); it has no data.
    pub is_dir: bool,
    /// Receiving: the name differs from what the remote announced (sanitising changed it: path
    /// parts cut off, forbidden characters replaced, a reserved name prefixed). A sink that
    /// replaces files must not do it for such a name: the remote did not choose it.
    pub name_changed: bool,
    /// Sending: ask the remote receiver to continue a partial copy of this file where it ends
    /// (ZMODEM `ZCRECOV`); the remote decides, and the sender starts where it asks. Off by default.
    /// (This side never resumes a received file.)
    pub resume: bool,
}

impl FileMeta {
    pub fn file(name: impl Into<String>, size: Option<u64>) -> FileMeta {
        FileMeta {
            name: name.into(),
            size,
            ..FileMeta::default()
        }
    }
    /// `dir/sub/name` for display.
    pub fn display_path(&self) -> String {
        let mut s = String::new();
        for d in &self.dir {
            s.push_str(d);
            s.push('/');
        }
        s.push_str(&self.name);
        s
    }
}

/// The sink's answer to [`FileSink::open`].
///
/// There is no resume on the receiving side: every received file starts from zero, and a sink
/// never reports the length of a file that already exists to the remote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SinkOpen {
    /// Start from the beginning.
    Fresh,
    /// Do not transfer this file.
    Skip,
}

/// Destination of a download. One file is open at a time: `open`, `write`*, `finish`.
pub trait FileSink: Send {
    /// A file is about to arrive. An `Err` fails this file (the protocol skips it where it can)
    /// and its text is shown to the user.
    fn open(&mut self, meta: &FileMeta) -> io::Result<SinkOpen>;
    fn write(&mut self, data: &[u8]) -> io::Result<()>;
    /// The file is over. `complete`: all of it arrived; otherwise the transfer failed or was cut
    /// and the sink discards what it holds. Returns the name the file ended up under (for the GUI).
    fn finish(&mut self, complete: bool) -> io::Result<Option<String>>;
    /// A directory entry (trzsz). Default: nothing to do.
    fn make_dir(&mut self, _dir: &[String]) -> io::Result<()> {
        Ok(())
    }
    /// The transfer is over (called once by the receiving machine): `complete` is true when it
    /// finished, false when it was cancelled or failed. Default: nothing to do.
    fn transfer_over(&mut self, _complete: bool) {}
}

/// A file to send, read in chunks.
pub trait FileSource: Send {
    /// Read up to `buf.len()` bytes; 0 means end of file.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize>;
    /// Move to `pos` (resume, or a retransmit after the remote asked for an earlier position).
    fn seek(&mut self, pos: u64) -> io::Result<()>;
}

/// A file to send: what to announce and where its bytes come from.
pub struct OutFile {
    pub meta: FileMeta,
    pub source: Box<dyn FileSource>,
}

// ----- filesystem sink -------------------------------------------------------------------------

/// What [`DirSink`] does when the final name already exists.
///
/// Remember who chooses the names: for a download the *remote* picks every file name, and the
/// user has not seen them when the transfer starts. `Overwrite` therefore means "the remote
/// decides which of my files are replaced"; [`Collision::Ask`] shows each colliding name first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Collision {
    /// Do not transfer the file. A directory that already exists is refused (never merged into).
    Skip,
    /// Store as `name (1).ext`, `name (2).ext`, ... A colliding top-level directory of a received
    /// tree is renamed the same way (`dir (1)`), so a tree never merges into an existing one.
    Rename,
    /// Replace the file (only when the caller chose this explicitly), with these limits: a file
    /// this same batch already wrote is never replaced (two remote names that end up as one local
    /// name, also after sanitising and on a case-insensitive filesystem: names are compared
    /// case-folded), and a name that was changed by sanitising or by [`HiddenNames::Prefix`] is
    /// never replaced either: both cases behave as `Rename`, and the name the file got is
    /// reported (`FileDone`'s `stored_as`). A directory that already exists is still refused,
    /// never merged into.
    Overwrite,
    /// Ask before the first byte of a file whose final name exists: the question (the sanitised
    /// name and size, to be shown as untrusted text) goes to the handler set with
    /// [`DirSink::on_ask`], and the answer ([`AskAnswer`]) decides, per file. No answer within
    /// the timeout, or no handler: the file is skipped. The same limits as `Overwrite` apply to
    /// an "overwrite" answer: a file of this batch is never replaced (it is renamed instead).
    Ask,
}

/// The user's answer to a [`Collision::Ask`] question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskAnswer {
    /// Replace the existing file (unless this batch wrote it: then it is renamed).
    Overwrite,
    /// Keep both: store under `name (1).ext`.
    Rename,
    /// Do not transfer this file.
    Skip,
}

/// The question [`Collision::Ask`] puts to the user. Answer it with [`AskRequest::answer`], from
/// any thread; it can be cloned and answered once (later answers are ignored).
#[derive(Debug, Clone)]
pub struct AskRequest {
    /// The local name the remote's file would get. Untrusted: it came from the remote (sanitised,
    /// capped), show it as plain text and nothing else.
    pub name: String,
    /// Directory components below the destination (trzsz trees), also untrusted.
    pub dir: Vec<String>,
    /// The size the remote announced (a claim, not a fact).
    pub size: Option<u64>,
    reply: std::sync::mpsc::Sender<AskAnswer>,
}

impl AskRequest {
    /// Answer the question. False when it was already answered or timed out.
    pub fn answer(&self, a: AskAnswer) -> bool {
        self.reply.send(a).is_ok()
    }
}

/// How long [`Collision::Ask`] waits when the caller gives no time: the remote tool is waiting
/// for the receiver's answer meanwhile, and its patience is limited.
pub const DEFAULT_ASK_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest wait [`DirSink::on_ask`] accepts: the transfer's stall timeout (30 s by default)
/// must not run out while the question is open.
pub const MAX_ASK_TIMEOUT: Duration = Duration::from_secs(20);

type AskHandler = Box<dyn Fn(AskRequest) + Send>;

/// What [`DirSink`] does with a remote name that starts with a dot (`.bashrc`, `.ssh`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HiddenNames {
    /// The file fails with a message; nothing is created. The default: a remote must not be able
    /// to drop a dotfile into a directory a shell or a tool reads at start-up.
    #[default]
    Refuse,
    /// Store it under a visible name (`_` is put in front: `.bashrc` becomes `_.bashrc`).
    Prefix,
}

/// Writes into one directory.
///
/// Written for a hostile peer. Names were sanitised before they reach it, and on top of that:
///
/// * a file is received into a temporary file that only this sink creates (`create_new`, a random
///   name with the marker `.nekoterm-recv-`, symlinks never followed); an existing file is never
///   opened, truncated, appended to or removed, whatever its name (`name.part` included);
/// * the temporary file is published under its final name by a no-replace link (or, where links
///   do not work, a no-replace rename of the platform; where there is none the file fails),
///   unless the caller chose [`Collision::Overwrite`] or answered "overwrite" to an
///   [`Collision::Ask`] question; on a cut or failed transfer it is removed, but only if it is
///   still the file this sink created;
/// * every file starts from zero (no receive-side resume);
/// * names with a leading dot follow [`HiddenNames`] (default: refused);
/// * directories are refused unless [`DirSink::allow_directories`] was called; when allowed, a
///   received tree is never merged into an existing directory, and the directories a cut or
///   failed transfer created are removed again when they are empty.
pub struct DirSink {
    root: PathBuf,
    collision: Collision,
    hidden: HiddenNames,
    allow_dirs: bool,
    /// Top-level directory name announced by the remote -> the directory we created for it.
    tops: HashMap<String, String>,
    /// Directories this sink created, in order.
    made: Vec<PathBuf>,
    /// Case-folded paths of the files this sink published (the batch).
    written: HashSet<String>,
    ask: Option<(AskHandler, Duration)>,
    /// A question went unanswered: the rest of the batch is not asked (each question holds the
    /// driver for the whole timeout) and is skipped.
    ask_unanswered: bool,
    /// Test seam: behave as if hard links did not work on this filesystem.
    no_link: bool,
    cur: Option<Cur>,
}

struct Cur {
    file: File,
    tmp: PathBuf,
    /// `None` when the filesystem gives no usable identity: the temporary file is then never
    /// removed by name, because it is not provably still ours.
    id: Option<FileId>,
    final_dir: PathBuf,
    /// The name the file was announced under (after the hidden-name rule).
    wanted: String,
    /// The name chosen at open (differs from `wanted` after a rename).
    name: String,
    /// What finish does when the name is taken: `Skip` (fail), `Rename` or `Overwrite`.
    collision: Collision,
    mtime: Option<i64>,
    /// Marks the temporary file as in use by this process while the transfer lives.
    live: LiveTemp,
}

impl DirSink {
    /// `root` must exist. The caller states what to do on a name collision; there is no default.
    /// Defaults: dotfiles refused, directories refused.
    pub fn new(root: impl Into<PathBuf>, collision: Collision) -> DirSink {
        DirSink {
            root: root.into(),
            collision,
            hidden: HiddenNames::Refuse,
            allow_dirs: false,
            tops: HashMap::new(),
            made: Vec::new(),
            written: HashSet::new(),
            ask: None,
            ask_unanswered: false,
            no_link: false,
            cur: None,
        }
    }
    /// What to do with names that start with a dot (default [`HiddenNames::Refuse`]).
    pub fn hidden_names(mut self, h: HiddenNames) -> DirSink {
        self.hidden = h;
        self
    }
    /// Accept received directory trees (trzsz). Off by default: a file that comes with directory
    /// components, and every directory entry, fails with a message.
    pub fn allow_directories(mut self, allow: bool) -> DirSink {
        self.allow_dirs = allow;
        self
    }
    /// Where [`Collision::Ask`] puts its questions, and how long it waits for an answer (at most
    /// [`MAX_ASK_TIMEOUT`]). The handler is called from the driver's task and must return at once
    /// (pass the request to the UI); the answer may come from any thread. **The sink waits for
    /// the answer in `open`, which blocks the transfer (and its driver task) until it comes or
    /// the time is up**: the remote tool waits for us meanwhile and gives up after a while that
    /// this code does not know (the container tests do not cover `Ask`), so keep the time short
    /// ([`DEFAULT_ASK_TIMEOUT`]) and run the driver on a multi-threaded runtime. A question that
    /// times out skips the file, and so does every later question of this sink (the batch):
    /// asking again would hold the driver for the whole time once more per file.
    pub fn on_ask(
        mut self,
        handler: impl Fn(AskRequest) + Send + 'static,
        timeout: Duration,
    ) -> DirSink {
        self.ask = Some((Box::new(handler), timeout.min(MAX_ASK_TIMEOUT)));
        self
    }
    /// For tests: make `hard_link` fail as it does on filesystems without hard links, so the
    /// no-replace rename path is used.
    #[doc(hidden)]
    pub fn force_no_hard_links(mut self, on: bool) -> DirSink {
        self.no_link = on;
        self
    }

    fn local_name(&self, remote: &str) -> io::Result<String> {
        if remote.starts_with('.') {
            return match self.hidden {
                HiddenNames::Refuse => Err(io::Error::other(
                    "names that start with a dot are refused (hidden file)",
                )),
                HiddenNames::Prefix => Ok(format!("_{remote}")),
            };
        }
        Ok(remote.to_string())
    }

    /// Walk (creating missing ones) the directory components below the root, refusing symlinks.
    /// The first component is created by us and exclusively: an existing directory of that name
    /// is never entered (renamed under [`Collision::Rename`], refused otherwise).
    fn dir_for(&mut self, comps: &[String]) -> io::Result<PathBuf> {
        if comps.is_empty() {
            return Ok(self.root.clone());
        }
        if !self.allow_dirs {
            return Err(io::Error::other(
                "directories are not accepted by this destination",
            ));
        }
        let mut p = self.root.clone();
        let top = match self.tops.get(&comps[0]) {
            Some(t) => t.clone(),
            None => {
                let base = self.local_name(&comps[0])?;
                let mut n = 0u32;
                let made = loop {
                    let cand = if n == 0 {
                        base.clone()
                    } else {
                        counted(&base, n)
                    };
                    match fs::create_dir(self.root.join(&cand)) {
                        Ok(()) => {
                            self.made.push(self.root.join(&cand));
                            break cand;
                        }
                        Err(e)
                            if e.kind() == io::ErrorKind::AlreadyExists
                                && self.collision == Collision::Rename
                                && n < 9999 =>
                        {
                            n += 1;
                        }
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                            return Err(io::Error::other(format!(
                                "{base} already exists; merging into an existing directory is refused"
                            )));
                        }
                        Err(e) => return Err(e),
                    }
                };
                self.tops.insert(comps[0].clone(), made.clone());
                made
            }
        };
        p.push(&top);
        for c in &comps[1..] {
            p.push(self.local_name(c)?);
            match fs::symlink_metadata(&p) {
                Ok(m) if m.is_dir() => {}
                Ok(_) => {
                    return Err(io::Error::other(format!(
                        "{c} exists and is not a plain directory"
                    )));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir(&p)?;
                    self.made.push(p.clone());
                }
                Err(e) => return Err(e),
            }
        }
        Ok(p)
    }

    /// The key a published path is remembered under: case-folded, so two names that differ only
    /// in case count as one (on a case-insensitive filesystem they are).
    fn batch_key(dir: &Path, name: &str) -> String {
        dir.join(name).to_string_lossy().to_lowercase()
    }

    /// Put the question to the user and wait for the answer; no handler or no answer: skip.
    fn ask_user(&mut self, meta: &FileMeta, name: &str) -> AskAnswer {
        if self.ask_unanswered {
            return AskAnswer::Skip;
        }
        let Some((handler, timeout)) = &self.ask else {
            return AskAnswer::Skip;
        };
        let (reply, answers) = std::sync::mpsc::channel();
        handler(AskRequest {
            name: super::names::display_text(name, super::names::MAX_TEXT_CHARS),
            dir: meta
                .dir
                .iter()
                .map(|d| super::names::display_text(d, super::names::MAX_TEXT_CHARS))
                .collect(),
            size: meta.size,
            reply,
        });
        match answers.recv_timeout(*timeout) {
            Ok(a) => a,
            Err(_) => {
                self.ask_unanswered = true;
                AskAnswer::Skip
            }
        }
    }
}

#[cfg(unix)]
fn nofollow(o: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;
    o.custom_flags(libc::O_NOFOLLOW);
}
#[cfg(not(unix))]
fn nofollow(_o: &mut OpenOptions) {}

fn exists_plain(p: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(p) {
        Ok(m) if m.file_type().is_file() => Ok(true),
        Ok(_) => Err(io::Error::other("exists and is not a regular file")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn counted(name: &str, n: u32) -> String {
    match name.rfind('.') {
        Some(i) if i > 0 => format!("{} ({n}){}", &name[..i], &name[i..]),
        _ => format!("{name} ({n})"),
    }
}

/// A name nobody else uses: the marker plus 128 bits from the operating system's random source.
fn temp_name() -> io::Result<String> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|e| io::Error::other(format!("no random source: {e}")))?;
    let mut s = String::from(".nekoterm-recv-");
    for x in b {
        s.push_str(&format!("{x:02x}"));
    }
    s.push_str(".part");
    Ok(s)
}

/// True for a file name made by this sink for its temporary files.
pub fn is_temp_name(n: &str) -> bool {
    n.starts_with(".nekoterm-recv-") && n.ends_with(".part")
}

/// The temporary files left in `dir` by transfers that were cut off without cleaning up (a crash,
/// a power cut), and also the file a transfer that is still running is writing: see
/// [`list_removable_leftovers`] for what may be offered. Only lists them, never deletes. Regular
/// files only.
pub fn list_leftover_temp_files(dir: impl AsRef<Path>) -> io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir.as_ref())? {
        let e = e?;
        let name = e.file_name();
        if is_temp_name(&name.to_string_lossy())
            && fs::symlink_metadata(e.path()).is_ok_and(|m| m.file_type().is_file())
        {
            out.push(e.path());
        }
    }
    out.sort();
    Ok(out)
}

/// What [`remove_leftover_temp_files`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LeftoverRemoval {
    /// Files removed.
    pub removed: usize,
    /// Files that were already gone (not an error: the folder is as wanted).
    pub gone: usize,
    /// Files left alone: not ours to remove, still in use, too recent, or an error.
    pub kept: usize,
}

/// A temporary file younger than this is not offered or removed: another process (another
/// NekoTerm, a window of another profile) may still be receiving into it.
pub const LEFTOVER_MIN_AGE: Duration = Duration::from_secs(10 * 60);

/// The names of the temporary files of the transfers running in this process now. A name is
/// random (128 bits), so the name alone says which file; two folders never share one.
static LIVE_TEMPS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// A temporary file that a running transfer of this process is writing; registered while it
/// lives, whatever ends the transfer (commit, failure or drop).
struct LiveTemp(String);

impl LiveTemp {
    fn new(path: &Path) -> LiveTemp {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        LIVE_TEMPS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(name.clone());
        LiveTemp(name)
    }
}

impl Drop for LiveTemp {
    fn drop(&mut self) {
        let mut v = LIVE_TEMPS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = v.iter().position(|n| *n == self.0) {
            v.swap_remove(i);
        }
    }
}

/// True while a transfer of this process is writing the temporary file named `name`.
pub fn is_live_temp_name(name: &str) -> bool {
    LIVE_TEMPS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|n| n == name)
}

/// Whether a file last written at `modified` is old enough to be a leftover at `now`. A time
/// in the future, or one the filesystem does not give, is not old enough.
pub fn old_enough_for_leftover(
    modified: Option<std::time::SystemTime>,
    now: std::time::SystemTime,
) -> bool {
    modified
        .and_then(|m| now.duration_since(m).ok())
        .is_some_and(|age| age >= LEFTOVER_MIN_AGE)
}

/// Whether `path` is a leftover that may be offered and removed now: directly in `dir`, a
/// temporary name, not written by a transfer of this process, a regular file (no link), and not
/// written to in the last [`LEFTOVER_MIN_AGE`].
fn is_removable_leftover(dir: &Path, path: &Path, now: std::time::SystemTime) -> bool {
    let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
        return false;
    };
    path.parent() == Some(dir)
        && is_temp_name(&name)
        && !is_live_temp_name(&name)
        && fs::symlink_metadata(path).is_ok_and(|m| {
            m.file_type().is_file() && old_enough_for_leftover(m.modified().ok(), now)
        })
}

/// The leftovers in `dir` that [`remove_leftover_temp_files`] would remove now: the files
/// [`list_leftover_temp_files`] finds, less those a transfer of this process is writing and those
/// written in the last [`LEFTOVER_MIN_AGE`] (another process may be receiving into them).
pub fn list_removable_leftovers(dir: impl AsRef<Path>) -> io::Result<Vec<PathBuf>> {
    let dir = dir.as_ref();
    let now = std::time::SystemTime::now();
    Ok(list_leftover_temp_files(dir)?
        .into_iter()
        .filter(|p| is_removable_leftover(dir, p, now))
        .collect())
}

/// Remove the leftover temporary files `files` that sit directly in `dir`, each only if it is
/// still a removable leftover now (the same checks as [`list_removable_leftovers`], made again:
/// a transfer may have started since the list was read). Anything else in the list is kept, so a
/// stale or hand-made list cannot reach another file. Never follows links.
pub fn remove_leftover_temp_files(dir: &Path, files: &[PathBuf]) -> LeftoverRemoval {
    let mut r = LeftoverRemoval::default();
    let now = std::time::SystemTime::now();
    for p in files {
        if is_removable_leftover(dir, p, now) {
            match fs::remove_file(p) {
                Ok(()) => r.removed += 1,
                Err(e) if e.kind() == io::ErrorKind::NotFound => r.gone += 1,
                Err(_) => r.kept += 1,
            }
        } else if p.parent() == Some(dir)
            && p.file_name()
                .is_some_and(|n| is_temp_name(&n.to_string_lossy()))
            && fs::symlink_metadata(p).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        {
            r.gone += 1;
        } else {
            r.kept += 1;
        }
    }
    r
}

/// Remove `path` only if it is still the file with identity `id` (a temporary file we created):
/// something else that took the name since is left alone. Best effort (there is a short window
/// between the check and the removal; the name is random, so nothing else is likely to use it).
/// With no known identity (`None`: the filesystem reports none) nothing is removed, since the
/// file is not provably ours.
fn remove_if_ours(path: &Path, id: Option<FileId>) {
    let Some(id) = id else { return };
    if fsys::id_of_path(path).is_ok_and(|now| now == Some(id)) {
        let _ = fs::remove_file(path);
    }
}

/// The newest modification time a received file may get: the remote's claim is clamped into
/// `[0, now]` (a file from the future would sort first forever and confuse build tools).
fn clamp_mtime(t: i64) -> std::time::SystemTime {
    let now = std::time::SystemTime::now();
    let secs = u64::try_from(t).unwrap_or(0);
    // A value past the range of `SystemTime` (narrower on Windows) counts as "now".
    std::time::UNIX_EPOCH
        .checked_add(std::time::Duration::from_secs(secs))
        .map_or(now, |t| t.min(now))
}

impl FileSink for DirSink {
    fn open(&mut self, meta: &FileMeta) -> io::Result<SinkOpen> {
        if self.cur.is_some() {
            return Err(io::Error::other("a file is still open"));
        }
        let wanted = self.local_name(&meta.name)?;
        let dir = self.dir_for(&meta.dir)?;
        // The final name must be free (or replaceable by choice) before any byte is accepted.
        let mut name = wanted.clone();
        // What `finish` does if the name is taken after all: never replace unless it was decided
        // below, with the file seen to exist.
        let mut collision = match self.collision {
            Collision::Ask | Collision::Overwrite => Collision::Rename,
            c => c,
        };
        if exists_plain(&dir.join(&name))? {
            // The remote picked this name: replace nothing it could have chosen by trickery (a
            // name we changed on the way, a file of this batch).
            let changed = meta.name_changed || wanted != meta.name;
            let in_batch = self.written.contains(&Self::batch_key(&dir, &wanted));
            let mut decided = match self.collision {
                Collision::Ask => match self.ask_user(meta, &wanted) {
                    AskAnswer::Skip => return Ok(SinkOpen::Skip),
                    AskAnswer::Rename => Collision::Rename,
                    AskAnswer::Overwrite => Collision::Overwrite,
                },
                c => c,
            };
            // Under `Ask` the user saw the name that would be replaced, so a changed name is
            // theirs to decide; under `Overwrite` nobody saw it.
            if decided == Collision::Overwrite
                && (in_batch || (changed && self.collision != Collision::Ask))
            {
                decided = Collision::Rename;
            }
            match decided {
                Collision::Skip | Collision::Ask => return Ok(SinkOpen::Skip),
                Collision::Overwrite => collision = Collision::Overwrite,
                Collision::Rename => {
                    let mut n = 1;
                    loop {
                        name = counted(&wanted, n);
                        if !exists_plain(&dir.join(&name))?
                            && !self.written.contains(&Self::batch_key(&dir, &name))
                        {
                            break;
                        }
                        n += 1;
                        if n > 9999 {
                            return Err(io::Error::other("no free name"));
                        }
                    }
                    collision = Collision::Rename;
                }
            }
        }
        let mut o = OpenOptions::new();
        o.write(true).create_new(true);
        nofollow(&mut o);
        let mut tries = 0;
        let (file, tmp) = loop {
            let tmp = dir.join(temp_name()?);
            match o.open(&tmp) {
                Ok(f) => break (f, tmp),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && tries < 16 => tries += 1,
                Err(e) => return Err(e),
            }
        };
        let id = match fsys::id_of_file(&file) {
            Ok(id) => id,
            Err(e) => {
                drop(file);
                let _ = fs::remove_file(&tmp);
                return Err(e);
            }
        };
        let live = LiveTemp::new(&tmp);
        self.cur = Some(Cur {
            file,
            tmp,
            id,
            final_dir: dir,
            wanted,
            name,
            collision,
            mtime: meta.mtime,
            live,
        });
        Ok(SinkOpen::Fresh)
    }

    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        match &mut self.cur {
            Some(c) => c.file.write_all(data),
            None => Err(io::Error::other("no file is open")),
        }
    }

    fn finish(&mut self, complete: bool) -> io::Result<Option<String>> {
        let Some(c) = self.cur.take() else {
            return Ok(None);
        };
        let Cur {
            mut file,
            tmp,
            id,
            final_dir,
            wanted,
            mut name,
            collision,
            mtime,
            live: _live,
        } = c;
        if !complete {
            drop(file);
            remove_if_ours(&tmp, id);
            return Ok(None);
        }
        let no_link = self.no_link;
        let result = (|| -> io::Result<()> {
            file.flush()?;
            if let Some(t) = mtime {
                let _ = file.set_modified(clamp_mtime(t));
            }
            drop(file);
            let mut n = 0u32;
            loop {
                let dest = final_dir.join(&name);
                if collision == Collision::Overwrite {
                    exists_plain(&dest)?;
                    return fs::rename(&tmp, &dest);
                }
                match publish(&tmp, &dest, no_link) {
                    Ok(()) => return Ok(()),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                        if collision == Collision::Rename && n < 9999 {
                            n += 1;
                            name = counted(&wanted, n);
                            continue;
                        }
                        return Err(io::Error::other(
                            "the destination appeared while receiving; the file was discarded",
                        ));
                    }
                    Err(e) => return Err(e),
                }
            }
        })();
        // After a link the temporary name is still ours to remove; after a rename it is gone (and
        // whatever uses the name now is not ours); after a failure it is ours.
        remove_if_ours(&tmp, id);
        result.map(|()| {
            self.written.insert(Self::batch_key(&final_dir, &name));
            Some(name)
        })
    }

    fn make_dir(&mut self, dir: &[String]) -> io::Result<()> {
        self.dir_for(dir).map(|_| ())
    }

    fn transfer_over(&mut self, complete: bool) {
        if !complete {
            // Deepest first; `remove_dir` takes only empty directories, so nothing that holds a
            // file is touched.
            for d in self.made.iter().rev() {
                let _ = fs::remove_dir(d);
            }
        }
        self.made.clear();
        self.tops.clear();
    }
}

/// Take the final name without replacing anything: a hard link (atomic "create only if absent"),
/// or on filesystems where links fail (FAT, exFAT, some network mounts) the platform's no-replace
/// rename. Where neither exists the error says so and nothing is replaced.
fn publish(tmp: &Path, dest: &Path, no_link: bool) -> io::Result<()> {
    if !no_link {
        match fs::hard_link(tmp, dest) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(e),
            Err(_) => {}
        }
    }
    fsys::rename_noreplace(tmp, dest)
}

impl Drop for DirSink {
    fn drop(&mut self) {
        if let Some(c) = self.cur.take() {
            drop(c.file);
            remove_if_ours(&c.tmp, c.id);
        }
    }
}

// ----- filesystem source -----------------------------------------------------------------------

/// Reads files from disk; opened on first use so a large batch does not hold file handles.
pub struct DirSource {
    path: PathBuf,
    file: Option<File>,
}

impl DirSource {
    /// One file the user chose. Its name is the leaf of the path, sanitised.
    pub fn file(path: impl AsRef<Path>) -> io::Result<OutFile> {
        let path = path.as_ref().to_path_buf();
        let md = fs::metadata(&path)?;
        if !md.is_file() {
            return Err(io::Error::other("not a regular file"));
        }
        let leaf = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let name =
            super::sanitize_name(leaf.as_bytes()).map_err(|e| io::Error::other(e.to_string()))?;
        let mtime = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64);
        let meta = FileMeta {
            name,
            size: Some(md.len()),
            mtime,
            ..FileMeta::default()
        };
        Ok(OutFile {
            meta,
            source: Box::new(DirSource { path, file: None }),
        })
    }

    /// A directory tree for trzsz: directory entries first, then files, depth-first; symlinks are
    /// skipped, at most `max_entries` entries.
    pub fn tree(root: impl AsRef<Path>, max_entries: usize) -> io::Result<Vec<OutFile>> {
        let root = root.as_ref();
        let top = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let top =
            super::sanitize_name(top.as_bytes()).map_err(|e| io::Error::other(e.to_string()))?;
        let mut out = Vec::new();
        fn walk(
            dir: &Path,
            comps: &mut Vec<String>,
            out: &mut Vec<OutFile>,
            max: usize,
        ) -> io::Result<()> {
            out.push(OutFile {
                meta: FileMeta {
                    name: comps.last().cloned().unwrap_or_default(),
                    dir: comps[..comps.len() - 1].to_vec(),
                    is_dir: true,
                    ..FileMeta::default()
                },
                source: Box::new(NoData),
            });
            let mut ents: Vec<_> = fs::read_dir(dir)?.filter_map(Result::ok).collect();
            ents.sort_by_key(|e| e.file_name());
            for e in ents {
                if out.len() >= max {
                    return Err(io::Error::other("too many entries"));
                }
                let Ok(ft) = e.file_type() else { continue };
                let Ok(name) = super::sanitize_name(e.file_name().to_string_lossy().as_bytes())
                else {
                    continue;
                };
                if ft.is_symlink() {
                    continue;
                }
                if ft.is_dir() {
                    comps.push(name);
                    walk(&e.path(), comps, out, max)?;
                    comps.pop();
                } else if ft.is_file() {
                    let md = e.metadata()?;
                    let mtime = md
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs() as i64);
                    out.push(OutFile {
                        meta: FileMeta {
                            name,
                            dir: comps.clone(),
                            size: Some(md.len()),
                            mtime,
                            ..FileMeta::default()
                        },
                        source: Box::new(DirSource {
                            path: e.path(),
                            file: None,
                        }),
                    });
                }
            }
            Ok(())
        }
        walk(root, &mut vec![top], &mut out, max_entries)?;
        Ok(out)
    }

    fn open(&mut self) -> io::Result<&mut File> {
        if self.file.is_none() {
            self.file = Some(File::open(&self.path)?);
        }
        self.file
            .as_mut()
            .ok_or_else(|| io::Error::other("unreachable"))
    }
}

struct NoData;
impl FileSource for NoData {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Ok(0)
    }
    fn seek(&mut self, _: u64) -> io::Result<()> {
        Ok(())
    }
}

impl FileSource for DirSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.open()?.read(buf)
    }
    fn seek(&mut self, pos: u64) -> io::Result<()> {
        self.open()?.seek(SeekFrom::Start(pos)).map(|_| ())
    }
}

// ----- memory (tests) ----------------------------------------------------------------------------

/// What a [`MemSink`] collected.
#[derive(Debug, Clone, Default)]
pub struct MemFile {
    pub meta: FileMeta,
    pub data: Vec<u8>,
    pub complete: bool,
}

/// An in-memory sink for tests; clones share the same storage.
#[derive(Clone, Default)]
pub struct MemSink {
    pub files: Arc<Mutex<Vec<MemFile>>>,
    /// Names to skip.
    pub skip: Arc<Mutex<Vec<String>>>,
    /// Fail every write after this many bytes in total (disk full).
    pub fail_after: Option<u64>,
    written: u64,
    cur: Option<MemFile>,
}

impl MemSink {
    pub fn new() -> MemSink {
        MemSink::default()
    }
    pub fn taken(&self) -> Vec<MemFile> {
        self.files.lock().unwrap().clone()
    }
}

impl FileSink for MemSink {
    fn open(&mut self, meta: &FileMeta) -> io::Result<SinkOpen> {
        if self.skip.lock().unwrap().contains(&meta.name) {
            return Ok(SinkOpen::Skip);
        }
        self.cur = Some(MemFile {
            meta: meta.clone(),
            data: Vec::new(),
            complete: false,
        });
        Ok(SinkOpen::Fresh)
    }
    fn write(&mut self, d: &[u8]) -> io::Result<()> {
        self.written += d.len() as u64;
        if self.fail_after.is_some_and(|n| self.written > n) {
            return Err(io::Error::other("disk full (simulated)"));
        }
        match &mut self.cur {
            Some(c) => {
                c.data.extend_from_slice(d);
                Ok(())
            }
            None => Err(io::Error::other("no file open")),
        }
    }
    fn finish(&mut self, complete: bool) -> io::Result<Option<String>> {
        if let Some(mut c) = self.cur.take() {
            c.complete = complete;
            let name = c.meta.name.clone();
            self.files.lock().unwrap().push(c);
            return Ok(Some(name));
        }
        Ok(None)
    }
}

/// An in-memory source for tests.
pub struct MemSource {
    data: Vec<u8>,
    pos: usize,
}

impl MemSource {
    pub fn file(name: &str, data: Vec<u8>) -> OutFile {
        let meta = FileMeta {
            name: name.to_string(),
            size: Some(data.len() as u64),
            mtime: Some(1_700_000_000),
            ..FileMeta::default()
        };
        OutFile {
            meta,
            source: Box::new(MemSource { data, pos: 0 }),
        }
    }
}

impl FileSource for MemSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = buf.len().min(self.data.len() - self.pos);
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
    fn seek(&mut self, pos: u64) -> io::Result<()> {
        self.pos = (pos as usize).min(self.data.len());
        Ok(())
    }
}
