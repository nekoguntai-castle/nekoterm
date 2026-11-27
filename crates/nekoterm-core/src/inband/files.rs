//! Where transfers read files from and write them to. The GUI decides, through two small
//! traits; both are used a chunk at a time, so no file is ever held in memory.
//!
//! The calls are synchronous and are made from the driver task, in chunks of at most 64 KiB:
//! implementations should be fast local-file code (a slow or blocking sink slows the transfer,
//! never the session reader).
//!
//! [`DirSink`] and [`DirSource`] are the filesystem implementations. [`DirSink`] is written for a
//! hostile peer: names were sanitised before they reach it, files are created with an exclusive
//! open under a temporary `<name>.part` name inside the chosen directory, symlinks are never
//! followed, and the final name is only taken without replacing anything unless the caller chose
//! [`Collision::Overwrite`]. [`MemSink`] and [`MemSource`] keep everything in memory, for tests.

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
    /// Sending: ask the receiver to continue a partial copy of this file where it ends (ZMODEM
    /// `ZCRECOV`). Off by default: a receiver that resumes appends to whatever it has.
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SinkOpen {
    /// Start from the beginning.
    Fresh,
    /// The sink already holds this many bytes of the file (a partial from an earlier attempt);
    /// continue there. Protocols that cannot resume start over (the sink is told: `open` is
    /// only called with `can_resume` when the protocol can seek, see [`FileSink::open`]).
    Resume(u64),
    /// Do not transfer this file.
    Skip,
}

/// Destination of a download. One file is open at a time: `open`, `write`*, `finish`.
pub trait FileSink: Send {
    /// A file is about to arrive. `can_resume`: the protocol can start at an offset (ZMODEM,
    /// trzsz binary); if false, answer `Fresh` or `Skip`. An `Err` fails this file (the protocol
    /// skips it where it can) and its text is shown to the user.
    fn open(&mut self, meta: &FileMeta, can_resume: bool) -> io::Result<SinkOpen>;
    fn write(&mut self, data: &[u8]) -> io::Result<()>;
    /// The file is over. `complete`: all of it arrived; otherwise the transfer failed or was cut
    /// and the sink decides whether to keep the partial (so a later attempt can resume) or
    /// discard it. Returns the name the file ended up under (for the GUI).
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
    /// Do not transfer the file.
    Skip,
    /// Store as `name (1).ext`, `name (2).ext`, ...
    Rename,
    /// Replace it (only when the caller chose this explicitly).
    Overwrite,
}

/// Writes into one directory.
pub struct DirSink {
    root: PathBuf,
    collision: Collision,
    keep_partial: bool,
    resume: bool,
    cur: Option<Cur>,
}

struct Cur {
    file: File,
    tmp: PathBuf,
    final_dir: PathBuf,
    name: String,
    mtime: Option<i64>,
}

impl DirSink {
    /// `root` must exist. The caller states what to do on a name collision; there is no default.
    pub fn new(root: impl Into<PathBuf>, collision: Collision) -> DirSink {
        DirSink {
            root: root.into(),
            collision,
            keep_partial: true,
            resume: true,
            cur: None,
        }
    }
    /// Keep `<name>.part` when a transfer is cut (default true) so the next attempt can resume.
    pub fn keep_partial(mut self, keep: bool) -> DirSink {
        self.keep_partial = keep;
        self
    }
    /// Continue from an existing `<name>.part` when the protocol can (default true).
    pub fn resume(mut self, resume: bool) -> DirSink {
        self.resume = resume;
        self
    }

    /// Walk (creating missing ones) the directory components below the root, refusing symlinks.
    fn dir_for(&self, comps: &[String], create: bool) -> io::Result<PathBuf> {
        let mut p = self.root.clone();
        for c in comps {
            p.push(c);
            match fs::symlink_metadata(&p) {
                Ok(m) if m.is_dir() => {}
                Ok(_) => {
                    return Err(io::Error::other(format!(
                        "{} exists and is not a plain directory",
                        c
                    )));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound && create => fs::create_dir(&p)?,
                Err(e) => return Err(e),
            }
        }
        Ok(p)
    }
}

fn part_name(name: &str) -> String {
    format!("{name}.part")
}

#[cfg(unix)]
fn nofollow(o: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;
    o.custom_flags(libc::O_NOFOLLOW);
}
#[cfg(not(unix))]
fn nofollow(_o: &mut OpenOptions) {}

fn is_plain_file(p: &Path) -> io::Result<Option<u64>> {
    match fs::symlink_metadata(p) {
        Ok(m) if m.file_type().is_file() => Ok(Some(m.len())),
        Ok(_) => Err(io::Error::other("exists and is not a regular file")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn counted(name: &str, n: u32) -> String {
    match name.rfind('.') {
        Some(i) if i > 0 => format!("{} ({n}){}", &name[..i], &name[i..]),
        _ => format!("{name} ({n})"),
    }
}

impl FileSink for DirSink {
    fn open(&mut self, meta: &FileMeta, can_resume: bool) -> io::Result<SinkOpen> {
        if self.cur.is_some() {
            return Err(io::Error::other("a file is still open"));
        }
        let dir = self.dir_for(&meta.dir, true)?;
        // The final name must be free (or replaceable by choice) before any byte is accepted.
        let mut name = meta.name.clone();
        let exists = is_plain_file(&dir.join(&name))?.is_some();
        if exists {
            match self.collision {
                Collision::Skip => return Ok(SinkOpen::Skip),
                Collision::Overwrite => {}
                Collision::Rename => {
                    let mut n = 1;
                    loop {
                        name = counted(&meta.name, n);
                        if is_plain_file(&dir.join(&name))?.is_none() {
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
        let tmp = dir.join(part_name(&name));
        let mut o = OpenOptions::new();
        o.write(true);
        nofollow(&mut o);
        let (file, start) = match is_plain_file(&tmp)? {
            Some(len)
                if self.resume && can_resume && len > 0 && meta.size.is_none_or(|s| len < s) =>
            {
                let mut f = o.open(&tmp)?;
                f.seek(SeekFrom::Start(len))?;
                (f, len)
            }
            Some(_) => {
                // A stale partial we will not continue: start it over (it is a regular file we
                // checked; truncate, never follow a link).
                let mut f = o.truncate(true).open(&tmp)?;
                f.seek(SeekFrom::Start(0))?;
                (f, 0)
            }
            None => (o.create_new(true).open(&tmp)?, 0),
        };
        self.cur = Some(Cur {
            file,
            tmp,
            final_dir: dir,
            name,
            mtime: meta.mtime,
        });
        Ok(if start > 0 {
            SinkOpen::Resume(start)
        } else {
            SinkOpen::Fresh
        })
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
            name,
            mtime,
        } = c;
        file.flush()?;
        if !complete {
            drop(file);
            if !self.keep_partial {
                let _ = fs::remove_file(&tmp);
            }
            return Ok(None);
        }
        if let Some(t) = mtime
            .and_then(|t| u64::try_from(t).ok())
            .filter(|&t| t < (1 << 40))
        {
            let _ = file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(t));
        }
        drop(file);
        let dest = final_dir.join(&name);
        match self.collision {
            Collision::Overwrite => {
                if is_plain_file(&dest)?.is_none() {
                    // Absent: still never replace by accident (a file may have appeared meanwhile).
                    fs::hard_link(&tmp, &dest).or_else(|_| fs::rename(&tmp, &dest))?;
                    let _ = fs::remove_file(&tmp);
                } else {
                    fs::rename(&tmp, &dest)?;
                }
            }
            _ => {
                // hard_link fails when the name exists: an atomic "create only if absent".
                match fs::hard_link(&tmp, &dest) {
                    Ok(()) => {
                        let _ = fs::remove_file(&tmp);
                    }
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                        return Err(io::Error::other(
                            "the destination appeared while receiving; kept as .part",
                        ));
                    }
                    Err(_) => {
                        // A filesystem without hard links: check, then rename (small race window).
                        if is_plain_file(&dest)?.is_some() {
                            return Err(io::Error::other(
                                "the destination appeared while receiving; kept as .part",
                            ));
                        }
                        fs::rename(&tmp, &dest)?;
                    }
                }
            }
        }
        Ok(Some(name))
    }

    fn make_dir(&mut self, dir: &[String]) -> io::Result<()> {
        self.dir_for(dir, true).map(|_| ())
    }
}

impl Drop for DirSink {
    fn drop(&mut self) {
        if let Some(c) = self.cur.take() {
            drop(c.file);
            if !self.keep_partial {
                let _ = fs::remove_file(&c.tmp);
            }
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
    /// Partials left by an earlier attempt, by file name, offered for resume.
    pub partials: Arc<Mutex<HashMap<String, Vec<u8>>>>,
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
    pub fn with_partial(self, name: &str, data: Vec<u8>) -> MemSink {
        self.partials.lock().unwrap().insert(name.to_string(), data);
        self
    }
    pub fn taken(&self) -> Vec<MemFile> {
        self.files.lock().unwrap().clone()
    }
}

impl FileSink for MemSink {
    fn open(&mut self, meta: &FileMeta, can_resume: bool) -> io::Result<SinkOpen> {
        if self.skip.lock().unwrap().contains(&meta.name) {
            return Ok(SinkOpen::Skip);
        }
        let mut data = Vec::new();
        let mut open = SinkOpen::Fresh;
        if can_resume
            && let Some(p) = self.partials.lock().unwrap().remove(&meta.name)
            && !p.is_empty()
        {
            open = SinkOpen::Resume(p.len() as u64);
            data = p;
        }
        self.cur = Some(MemFile {
            meta: meta.clone(),
            data,
            complete: false,
        });
        Ok(open)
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
            if !complete {
                self.partials
                    .lock()
                    .unwrap()
                    .insert(name.clone(), c.data.clone());
            }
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
