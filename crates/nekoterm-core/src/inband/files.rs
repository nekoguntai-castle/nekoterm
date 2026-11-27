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
//! name is only taken without replacing anything unless the caller chose [`Collision::Overwrite`]. [`MemSink`] and [`MemSource`] keep everything in memory, for tests.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Collision {
    /// Do not transfer the file. A directory that already exists is refused (never merged into).
    Skip,
    /// Store as `name (1).ext`, `name (2).ext`, ... A colliding top-level directory of a received
    /// tree is renamed the same way (`dir (1)`), so a tree never merges into an existing one.
    Rename,
    /// Replace the file (only when the caller chose this explicitly). A directory that already
    /// exists is still refused, never merged into.
    Overwrite,
}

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
/// * the temporary file is published under its final name by a no-replace link, unless the caller
///   chose [`Collision::Overwrite`]; on a cut or failed transfer it is removed;
/// * every file starts from zero (no receive-side resume);
/// * names with a leading dot follow [`HiddenNames`] (default: refused);
/// * directories are refused unless [`DirSink::allow_directories`] was called; when allowed, a
///   received tree is never merged into an existing directory.
pub struct DirSink {
    root: PathBuf,
    collision: Collision,
    hidden: HiddenNames,
    allow_dirs: bool,
    /// Top-level directory name announced by the remote -> the directory we created for it.
    tops: HashMap<String, String>,
    cur: Option<Cur>,
}

struct Cur {
    file: File,
    tmp: PathBuf,
    final_dir: PathBuf,
    /// The name the file was announced under (after the hidden-name rule).
    wanted: String,
    /// The name chosen at open (differs from `wanted` after a rename).
    name: String,
    mtime: Option<i64>,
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
                        Ok(()) => break cand,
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
                Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir(&p)?,
                Err(e) => return Err(e),
            }
        }
        Ok(p)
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

/// A name nobody else uses: the marker plus 128 random bits (the standard library's hasher keys
/// come from the operating system's random source).
fn temp_name() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let part = || {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(std::process::id() as u64);
        h.finish()
    };
    format!(".nekoterm-recv-{:016x}{:016x}.part", part(), part())
}

/// True for a file name made by this sink for its temporary files.
pub fn is_temp_name(n: &str) -> bool {
    n.starts_with(".nekoterm-recv-") && n.ends_with(".part")
}

/// The newest modification time a received file may get: the remote's claim is clamped into
/// `[0, now]` (a file from the future would sort first forever and confuse build tools).
fn clamp_mtime(t: i64) -> std::time::SystemTime {
    let now = std::time::SystemTime::now();
    let secs = u64::try_from(t).unwrap_or(0);
    (std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs.min(1 << 40))).min(now)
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
        if exists_plain(&dir.join(&name))? {
            match self.collision {
                Collision::Skip => return Ok(SinkOpen::Skip),
                Collision::Overwrite => {}
                Collision::Rename => {
                    let mut n = 1;
                    loop {
                        name = counted(&wanted, n);
                        if !exists_plain(&dir.join(&name))? {
                            break;
                        }
                        n += 1;
                        if n > 9999 {
                            return Err(io::Error::other("no free name"));
                        }
                    }
                }
            }
        }
        let mut o = OpenOptions::new();
        o.write(true).create_new(true);
        nofollow(&mut o);
        let mut tries = 0;
        let (file, tmp) = loop {
            let tmp = dir.join(temp_name());
            match o.open(&tmp) {
                Ok(f) => break (f, tmp),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && tries < 16 => tries += 1,
                Err(e) => return Err(e),
            }
        };
        self.cur = Some(Cur {
            file,
            tmp,
            final_dir: dir,
            wanted,
            name,
            mtime: meta.mtime,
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
            final_dir,
            wanted,
            mut name,
            mtime,
        } = c;
        if !complete {
            drop(file);
            let _ = fs::remove_file(&tmp);
            return Ok(None);
        }
        let collision = self.collision;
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
                // hard_link fails when the name exists: an atomic "create only if absent".
                match fs::hard_link(&tmp, &dest) {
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
                    Err(_) => {
                        // A filesystem without hard links: check, then rename (small race window).
                        if exists_plain(&dest)? {
                            return Err(io::Error::other(
                                "the destination appeared while receiving; the file was discarded",
                            ));
                        }
                        return fs::rename(&tmp, &dest);
                    }
                }
            }
        })();
        // After a link the temporary name is still ours to remove; after a rename or a failure
        // too (remove_file on a path that is gone is harmless).
        let _ = fs::remove_file(&tmp);
        result.map(|()| Some(name))
    }

    fn make_dir(&mut self, dir: &[String]) -> io::Result<()> {
        self.dir_for(dir).map(|_| ())
    }
}

impl Drop for DirSink {
    fn drop(&mut self) {
        if let Some(c) = self.cur.take() {
            drop(c.file);
            let _ = fs::remove_file(&c.tmp);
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
