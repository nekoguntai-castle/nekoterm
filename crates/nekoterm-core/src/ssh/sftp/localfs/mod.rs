//! The local side of transfers: the one seam between the SFTP code and the operating system's
//! file API. Everything that differs per OS lives in `unix.rs` / `windows.rs`.
//!
//! Destination files are reached through a [`Dir`]: an open directory plus plain single-component
//! names, so on Unix no component below the destination root is ever resolved through a
//! symbolic link (`openat` style). All calls here block; the async wrappers run them on the
//! blocking pool so file system latency never stalls the runtime threads.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as os;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as os;

/// What a directory entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    File,
    Dir,
    Symlink,
    Other,
}

/// `lstat` result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Meta {
    pub kind: Kind,
    pub size: u64,
    pub mtime: Option<u32>,
    pub mode: Option<u32>,
    /// Device and inode, where the OS has them: *which* file this is, not what it looks like.
    pub id: Option<(u64, u64)>,
    /// The part of the modification time below one second (an edit in the same second as our
    /// copy is still another state of the file).
    pub nanos: Option<u32>,
}

impl Meta {
    /// The same file in the same state: kind, size, modification time and (where known) identity.
    pub(crate) fn same_file(&self, o: &Meta) -> bool {
        self.kind == o.kind
            && self.size == o.size
            && self.mtime == o.mtime
            && self.nanos == o.nanos
            && (self.id.is_none() || o.id.is_none() || self.id == o.id)
    }
}

/// Test only: arm, on the calling thread (the blocking-pool thread of a publish), a swap of the file at the final
/// name between the publish's look and its exchange, and a give-back that fails.
#[cfg(all(test, unix))]
pub(crate) fn arm_failed_give_back(before_swap: Box<dyn Fn()>) {
    unix::BEFORE_SWAP.with(|h| *h.borrow_mut() = Some(before_swap));
    unix::GIVE_BACK_FAILS.with(|c| c.set(true));
}

/// Test only: undo [`arm_failed_give_back`] on the calling thread.
#[cfg(all(test, unix))]
pub(crate) fn disarm_failed_give_back() {
    unix::BEFORE_SWAP.with(|h| *h.borrow_mut() = None);
    unix::GIVE_BACK_FAILS.with(|c| c.set(false));
}

/// What publishing a finished temporary file under its final name did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Publish {
    Done,
    /// Something is at the final name that the caller did not expect (or was not allowed to
    /// replace); nothing was changed. `None`: it vanished meanwhile.
    Exists(Option<Meta>),
    /// Our file is at the final name, but the file it displaced (somebody else's) could not be given
    /// back. It was renamed (no-replace) to the name inside: a name that is not one of our temporary
    /// names and says what it is. `None`: even that failed and the file sits at our temporary name,
    /// which is not ours and must never be deleted. Only the Unix exchange publish produces it.
    #[cfg_attr(not(unix), allow(dead_code))]
    NotRestored(Option<std::ffi::OsString>),
}

/// Blocking file system work of one transfer that is still running on the blocking pool. A
/// transfer that is dropped (a prompt cancel) leaves such work behind; its clean-up waits for
/// this to drain ([`Inflight::drained`]) instead of sleeping and hoping.
#[derive(Default)]
pub(crate) struct Inflight {
    n: AtomicUsize,
    idle: tokio::sync::Notify,
}

/// Held by a blocking closure while it runs (or waits to run).
pub(crate) struct InflightGuard(Arc<Inflight>);

impl Drop for InflightGuard {
    fn drop(&mut self) {
        if self.0.n.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.idle.notify_waiters();
        }
    }
}

impl Inflight {
    pub(crate) fn enter(self: &Arc<Self>) -> InflightGuard {
        self.n.fetch_add(1, Ordering::SeqCst);
        InflightGuard(self.clone())
    }
    pub(crate) fn count(&self) -> usize {
        self.n.load(Ordering::SeqCst)
    }
    /// Wait until nothing is in flight; `false` when `bound` ran out first.
    pub(crate) async fn drained(&self, bound: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + bound;
        loop {
            let notified = self.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.count() == 0 {
                return true;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return self.count() == 0;
            }
        }
    }
}

/// An open directory. Cheap to share (`Arc`); see the module notes.
pub(crate) struct Dir {
    inner: os::DirInner,
    path: PathBuf,
    inflight: Arc<Inflight>,
}

impl Dir {
    /// Open `path` (created by the caller). Links in `path` itself are followed: the user named it.
    pub(crate) fn open_root(path: &Path) -> io::Result<Dir> {
        Ok(Dir {
            inner: os::DirInner::open_root(path)?,
            path: path.to_path_buf(),
            inflight: Arc::default(),
        })
    }
    /// [`open_root`](Dir::open_root); the blocking work done through this directory (and its
    /// children) is counted in `inflight`.
    pub(crate) fn open_root_tracked(path: &Path, inflight: &Arc<Inflight>) -> io::Result<Dir> {
        Ok(Dir {
            inner: os::DirInner::open_root(path)?,
            path: path.to_path_buf(),
            inflight: inflight.clone(),
        })
    }
    /// The child directory `name`, never through a link.
    pub(crate) fn open_child(&self, name: &OsStr) -> io::Result<Dir> {
        Ok(Dir {
            inner: self.inner.open_child(name)?,
            path: self.path.join(name),
            inflight: self.inflight.clone(),
        })
    }
    /// For display and messages only; never used to open anything.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
    /// Start listing this directory (by the open descriptor, never by path). Entries are
    /// fetched in batches with [`DirIter::next_batch`] so a huge directory is not held in memory.
    pub(crate) fn list(&self) -> io::Result<DirIter> {
        Ok(DirIter {
            inner: self.inner.list()?,
        })
    }
    pub(crate) fn mkdir(&self, name: &OsStr) -> io::Result<()> {
        self.inner.mkdir(name)
    }
    pub(crate) fn lstat(&self, name: &OsStr) -> io::Result<Option<Meta>> {
        self.inner.lstat(name)
    }
    /// A new file, mode 0600 on Unix, that must not exist; a link at the name is never followed.
    pub(crate) fn create_new(&self, name: &OsStr) -> io::Result<File> {
        self.inner.create_new(name)
    }
    pub(crate) fn open_write(&self, name: &OsStr) -> io::Result<File> {
        self.inner.open_write(name)
    }
    pub(crate) fn open_read(&self, name: &OsStr) -> io::Result<File> {
        self.inner.open_read(name)
    }
    pub(crate) fn remove_file(&self, name: &OsStr) -> io::Result<()> {
        self.inner.remove_file(name)
    }
    pub(crate) fn remove_dir(&self, name: &OsStr) -> io::Result<()> {
        self.inner.remove_dir(name)
    }
    /// Publish `from` as `to`. Without `replace` nothing at `to` is ever replaced (the OS's
    /// no-replace rename where there is one); with `replace` only a file that still looks exactly
    /// like that one is (on Linux the check is made on the very file that was displaced).
    pub(crate) fn publish(
        &self,
        from: &OsStr,
        to: &OsStr,
        replace: Option<&Meta>,
    ) -> io::Result<Publish> {
        self.inner.publish(from, to, replace)
    }
    pub(crate) fn symlink(&self, target: &[u8], name: &OsStr) -> io::Result<()> {
        self.inner.symlink(target, name)
    }
    /// Flush the directory entries (so a rename survives a crash). A no-op where impossible.
    pub(crate) fn sync(&self) -> io::Result<()> {
        self.inner.sync()
    }
    pub(crate) fn set_mode(&self, mode: u32) -> io::Result<()> {
        self.inner.set_mode(mode)
    }
}

impl Dir {
    /// Does this directory treat names that differ only in case as the same file (a FAT, exFAT or
    /// SMB mount on Linux, a case-insensitive volume on macOS)? Found out by creating a file with
    /// a lower-case name and asking for it in upper case; `None` when that cannot be tried
    /// (read-only directory): the caller keeps the rules it was given.
    pub(crate) fn probe_case_insensitive(&self) -> Option<bool> {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let lower = format!(".nekoprobe-{:x}-{nanos:x}", std::process::id());
        let upper = lower.to_uppercase();
        let file = self.create_new(OsStr::new(&lower)).ok()?;
        drop(file);
        let same = matches!(self.lstat(OsStr::new(&upper)), Ok(Some(_)));
        let _ = self.remove_file(OsStr::new(&lower));
        Some(same)
    }
}

/// Device and inode of a file, where the OS has them.
#[cfg(unix)]
pub(crate) fn id_of(m: &std::fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((m.dev(), m.ino()))
}
#[cfg(not(unix))]
pub(crate) fn id_of(_m: &std::fs::Metadata) -> Option<(u64, u64)> {
    None
}

/// The sub-second part of the modification time (local files).
#[cfg(unix)]
pub(crate) fn nanos_of(m: &std::fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    u32::try_from(m.mtime_nsec()).ok()
}
#[cfg(not(unix))]
pub(crate) fn nanos_of(m: &std::fs::Metadata) -> Option<u32> {
    let d = m
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    Some(d.subsec_nanos())
}

/// Identity of an open file.
#[cfg(not(windows))]
pub(crate) fn file_id(f: &File) -> Option<(u64, u64)> {
    f.metadata().ok().and_then(|m| id_of(&m))
}

/// Identity of an open file (see `windows::handle_id`). The handle needs read-attributes access;
/// the writers are opened with it. Std has no stable file index, so `id_of` of a `Metadata` stays
/// `None`: only a handle (or a path, see `Dir::lstat`) has one.
#[cfg(windows)]
pub(crate) fn file_id(f: &File) -> Option<(u64, u64)> {
    os::handle_id(f)
}

/// What `fstat` of an open file says, in our terms.
pub(crate) fn meta_from_std(m: &std::fs::Metadata) -> Meta {
    let ft = m.file_type();
    let kind = if ft.is_symlink() {
        Kind::Symlink
    } else if ft.is_dir() {
        Kind::Dir
    } else if ft.is_file() {
        Kind::File
    } else {
        Kind::Other
    };
    Meta {
        kind,
        size: m.len(),
        mtime: mtime_secs(m),
        mode: mode_of(m),
        id: id_of(m),
        nanos: nanos_of(m),
    }
}

/// Run blocking file system work on the blocking pool.
pub(crate) async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    match tokio::task::spawn_blocking(f).await {
        Ok(r) => r,
        Err(e) => Err(io::Error::other(format!("file system task failed: {e}"))),
    }
}

/// [`blocking`], counted in `inflight` until the closure has run (also when the caller's future
/// is dropped meanwhile: the guard lives in the closure).
pub(crate) async fn blocking_in<T: Send + 'static>(
    inflight: &Arc<Inflight>,
    f: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let guard = inflight.enter();
    blocking(move || {
        let _g = guard;
        f()
    })
    .await
}

/// `blocking` for a call on a shared directory (counted in the directory's tracker).
pub(crate) async fn on_dir<T: Send + 'static>(
    dir: &Arc<Dir>,
    f: impl FnOnce(&Dir) -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let d = dir.clone();
    let guard = dir.inflight.enter();
    blocking(move || {
        let _g = guard;
        f(&d)
    })
    .await
}

/// A directory being listed (see [`Dir::list`]).
pub(crate) struct DirIter {
    inner: os::DirIterInner,
}

impl DirIter {
    /// Up to `n` more entries (`.` and `..` excluded) with their `lstat` data; empty at the end.
    /// Entries that vanish meanwhile are left out.
    pub(crate) fn next_batch(&mut self, dir: &Dir, n: usize) -> io::Result<Vec<(OsString, Meta)>> {
        self.inner.next_batch(&dir.inner, n)
    }
}

/// Is this open file a regular file with a single link that belongs to the current user? A
/// temporary file we resume must be: a hard link planted at its predictable name is not ours
/// to write through. Where the OS cannot tell, only "regular file" is checked.
pub(crate) fn is_plain_own_file(f: &File) -> bool {
    os::is_plain_own_file(f)
}

/// Did the open refuse because a symbolic link stands at the name (`O_NOFOLLOW`: `ELOOP`)? A link that
/// appeared between the look and the create of a temporary name: the name is ours, so it is looked at again.
pub(crate) fn refused_a_link(e: &io::Error) -> bool {
    os::refused_a_link(e)
}

/// Open a file for reading by path. With `nofollow` a symlink at `path` is an error.
pub(crate) fn open_read(path: &Path, nofollow: bool) -> io::Result<File> {
    os::open_read(path, nofollow)
}

/// The permission bits (`0o7777`) of a file, where the OS has them.
pub(crate) fn mode_of(meta: &std::fs::Metadata) -> Option<u32> {
    os::mode_of(meta)
}

/// Set permission bits on an open file (`fchmod`); a no-op where the OS has none.
pub(crate) fn set_file_mode(file: &File, mode: u32) -> io::Result<()> {
    os::set_file_mode(file, mode)
}

/// The process umask (permission bits a new file will not get); 0 where there is none.
pub(crate) fn umask() -> u32 {
    crate::platform::umask()
}

/// The bytes a local file name is sent as: raw on Unix, UTF-8 (lossy) on Windows.
pub(crate) fn name_bytes(name: &OsStr) -> Vec<u8> {
    os::name_bytes(name)
}

/// A local name from bytes (raw on Unix, lossy UTF-8 on Windows).
pub(crate) fn os_name(bytes: &[u8]) -> OsString {
    os::os_name(bytes)
}

/// Create a symlink at `link` (a path whose parent we trust) pointing at `target`.
#[allow(dead_code)]
pub(crate) fn make_symlink(target: &str, link: &Path) -> io::Result<()> {
    os::make_symlink(target, link)
}

/// The text of a local symlink.
pub(crate) fn link_text(path: &Path) -> io::Result<Vec<u8>> {
    let t = std::fs::read_link(path)?;
    Ok(name_bytes(t.as_os_str()))
}

/// Modification time as seconds since the epoch (`None` outside the 32 bit SFTP v3 range).
pub(crate) fn mtime_secs(meta: &std::fs::Metadata) -> Option<u32> {
    let t = meta.modified().ok()?;
    let d = t.duration_since(std::time::UNIX_EPOCH).ok()?;
    u32::try_from(d.as_secs()).ok()
}

/// An absolute path with `.` and `..` resolved lexically (links are not looked at).
pub(crate) fn lexical(p: &Path) -> PathBuf {
    use std::path::Component;
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|d| d.join(p))
            .unwrap_or_else(|_| p.to_path_buf())
    };
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolve the longest existing prefix of `p` through links; the rest is appended as is.
pub(crate) fn resolve_existing(p: &Path) -> PathBuf {
    let lex = lexical(p);
    let mut existing = lex.clone();
    let mut rest: Vec<OsString> = Vec::new();
    loop {
        match std::fs::canonicalize(&existing) {
            Ok(c) => return rest.iter().rev().fold(c, |a, n| a.join(n)),
            Err(_) => match (
                existing.parent().map(Path::to_path_buf),
                existing.file_name().map(OsStr::to_os_string),
            ) {
                (Some(par), Some(n)) => {
                    rest.push(n);
                    existing = par;
                }
                _ => return lex,
            },
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn put(d: &Path, name: &str, data: &[u8]) {
        std::fs::write(d.join(name), data).unwrap();
    }

    /// A rename that publishes a file never replaces one that is there (invariant 5).
    #[test]
    fn publishing_without_a_decision_never_replaces() {
        let t = tempfile::tempdir().unwrap();
        let dir = Dir::open_root(t.path()).unwrap();
        put(t.path(), "tmp", b"NEW");
        put(t.path(), "final", b"THE USER'S");
        let r = dir
            .publish(OsStr::new("tmp"), OsStr::new("final"), None)
            .unwrap();
        assert!(
            matches!(r, Publish::Exists(Some(m)) if m.size == 10),
            "{r:?}"
        );
        assert_eq!(
            std::fs::read(t.path().join("final")).unwrap(),
            b"THE USER'S"
        );
        assert_eq!(
            std::fs::read(t.path().join("tmp")).unwrap(),
            b"NEW",
            "nothing moved"
        );
        // Nothing there: published.
        assert_eq!(
            dir.publish(OsStr::new("tmp"), OsStr::new("free"), None)
                .unwrap(),
            Publish::Done
        );
        assert_eq!(std::fs::read(t.path().join("free")).unwrap(), b"NEW");
        assert!(!t.path().join("tmp").exists());
    }

    /// The file the answer was about is swapped for another in the window between the look and the
    /// swap: what the swap displaced is not that file, so it is put back and the publish reports a
    /// conflict (the user's newer file is never replaced).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_file_swapped_in_between_the_look_and_the_swap_is_put_back() {
        let t = tempfile::tempdir().unwrap();
        let dir = Dir::open_root(t.path()).unwrap();
        put(t.path(), "final", b"ABC");
        let about = dir.lstat(OsStr::new("final")).unwrap().unwrap();
        put(t.path(), "tmp", b"NEW");
        let root = t.path().to_path_buf();
        unix::BEFORE_SWAP.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                std::fs::remove_file(root.join("final")).unwrap();
                std::fs::write(root.join("final"), b"THE USER'S NEWER FILE").unwrap();
            }));
        });
        let r = dir.publish(OsStr::new("tmp"), OsStr::new("final"), Some(&about));
        unix::BEFORE_SWAP.with(|h| *h.borrow_mut() = None);
        let r = r.unwrap();
        assert!(matches!(r, Publish::Exists(Some(_))), "{r:?}");
        assert_eq!(
            std::fs::read(t.path().join("final")).unwrap(),
            b"THE USER'S NEWER FILE"
        );
        assert_eq!(std::fs::read(t.path().join("tmp")).unwrap(), b"NEW");
    }

    /// Review 5: the exchange that displaced somebody else's file cannot be undone (here: the directory
    /// became read-only in between). Our file is at the final name, the other file is at the temporary
    /// name, untouched, and the caller is told so (`NotRestored`): that name is not ours any more.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_failed_exchange_back_leaves_the_other_file_at_the_temporary_name_and_says_so() {
        use std::os::unix::fs::PermissionsExt;
        // The failure is forced with a directory that is not writable, which does not stop root (CI's
        // containers run as root). The same outcome with a forced error is covered by the two tests below.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("not run as root: a read-only directory does not stop root");
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let dir = Dir::open_root(t.path()).unwrap();
        put(t.path(), "final", b"ABC");
        let about = dir.lstat(OsStr::new("final")).unwrap().unwrap();
        put(t.path(), "tmp", b"NEW");
        let root = t.path().to_path_buf();
        unix::BEFORE_SWAP.with(|h| {
            *h.borrow_mut() = Some(Box::new({
                let root = root.clone();
                move || {
                    std::fs::remove_file(root.join("final")).unwrap();
                    std::fs::write(root.join("final"), b"THE USER'S NEWER FILE").unwrap();
                }
            }));
        });
        unix::AFTER_EXCHANGE.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                // Nothing can be renamed in a directory that is not writable.
                std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o500)).unwrap();
            }));
        });
        let r = dir.publish(OsStr::new("tmp"), OsStr::new("final"), Some(&about));
        unix::BEFORE_SWAP.with(|h| *h.borrow_mut() = None);
        unix::AFTER_EXCHANGE.with(|h| *h.borrow_mut() = None);
        std::fs::set_permissions(t.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(r.unwrap(), Publish::NotRestored(None)));
        assert_eq!(std::fs::read(t.path().join("final")).unwrap(), b"NEW");
        assert_eq!(
            std::fs::read(t.path().join("tmp")).unwrap(),
            b"THE USER'S NEWER FILE",
            "the other file must be where the failed exchange left it, untouched"
        );
    }

    /// Review 6: when the displaced file cannot be given back it is moved (no-replace) to
    /// `<final>.displaced-<hex>`, a name that is not one of our temporary names, so no later start of ours
    /// removes it and `find_orphans` does not offer it for deletion. Our temporary name is free again.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_displaced_file_that_cannot_be_given_back_is_kept_under_a_name_that_says_so() {
        let t = tempfile::tempdir().unwrap();
        let dir = Dir::open_root(t.path()).unwrap();
        put(t.path(), "final", b"ABC");
        let about = dir.lstat(OsStr::new("final")).unwrap().unwrap();
        let tmp = ".final.0123456789abcdef.nekopart";
        put(t.path(), tmp, b"NEW");
        let root = t.path().to_path_buf();
        unix::BEFORE_SWAP.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                std::fs::remove_file(root.join("final")).unwrap();
                std::fs::write(root.join("final"), b"THE USER'S NEWER FILE").unwrap();
            }));
        });
        unix::GIVE_BACK_FAILS.with(|c| c.set(true));
        let r = dir.publish(OsStr::new(tmp), OsStr::new("final"), Some(&about));
        unix::BEFORE_SWAP.with(|h| *h.borrow_mut() = None);
        unix::GIVE_BACK_FAILS.with(|c| c.set(false));
        let Publish::NotRestored(Some(kept)) = r.unwrap() else {
            panic!("expected the displaced file to be kept under a name of its own");
        };
        let kept_s = kept.to_string_lossy().into_owned();
        assert!(kept_s.starts_with("final.displaced-"), "{kept_s}");
        assert!(!crate::ssh::sftp::is_partial_name(kept_s.as_bytes()));
        assert_eq!(std::fs::read(t.path().join("final")).unwrap(), b"NEW");
        assert_eq!(
            std::fs::read(t.path().join(&kept_s)).unwrap(),
            b"THE USER'S NEWER FILE"
        );
        assert!(
            !t.path().join(tmp).exists(),
            "our temporary name is free again"
        );
    }

    /// Review 7: the name a displaced file is given is cut at a character boundary (it is shown to the user and
    /// must be text if the name was), and stays within the limit of a name.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn the_displaced_name_of_a_long_multi_byte_name_is_still_text_and_fits() {
        use std::os::unix::ffi::OsStrExt;
        // 80 characters of 3 bytes: 240 bytes, so the cut falls inside a character.
        let long: String = "\u{65e5}".repeat(80);
        let n = unix::displaced_name(OsStr::new(&long));
        let s = n.to_str().expect("the displaced name is not text");
        assert!(n.as_bytes().len() <= 255, "{} bytes", n.as_bytes().len());
        let (stem, suffix) = s.split_once(".displaced-").expect("suffix");
        assert!(long.starts_with(stem) && !stem.is_empty(), "{stem}");
        assert_eq!(suffix.len(), 8);
        // And through a real publish: the user's file is there under that name.
        let t = tempfile::tempdir().unwrap();
        let dir = Dir::open_root(t.path()).unwrap();
        put(t.path(), &long, b"ABC");
        let about = dir.lstat(OsStr::new(&long)).unwrap().unwrap();
        let tmp = ".x.0123456789abcdef.nekopart";
        put(t.path(), tmp, b"NEW");
        let (root, l2) = (t.path().to_path_buf(), long.clone());
        unix::BEFORE_SWAP.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                std::fs::remove_file(root.join(&l2)).unwrap();
                std::fs::write(root.join(&l2), b"THE USER'S NEWER FILE").unwrap();
            }));
        });
        unix::GIVE_BACK_FAILS.with(|c| c.set(true));
        let r = dir.publish(OsStr::new(tmp), OsStr::new(&long), Some(&about));
        unix::BEFORE_SWAP.with(|h| *h.borrow_mut() = None);
        unix::GIVE_BACK_FAILS.with(|c| c.set(false));
        let Publish::NotRestored(Some(kept)) = r.unwrap() else {
            panic!("expected the displaced file to be kept under a name of its own");
        };
        assert!(kept.to_str().is_some(), "not text: {kept:?}");
        assert_eq!(
            std::fs::read(t.path().join(&kept)).unwrap(),
            b"THE USER'S NEWER FILE"
        );
    }

    /// Replacing is allowed only for the file the answer was about (invariants 4 and 5).
    #[test]
    fn publishing_replaces_only_the_file_that_was_decided_about() {
        let t = tempfile::tempdir().unwrap();
        let dir = Dir::open_root(t.path()).unwrap();
        put(t.path(), "final", b"ABC");
        let about = dir.lstat(OsStr::new("final")).unwrap().unwrap();
        // Another file at the name now (same size): not the one decided about.
        std::fs::remove_file(t.path().join("final")).unwrap();
        put(t.path(), "final", b"XYZ");
        std::thread::sleep(std::time::Duration::from_millis(5));
        put(t.path(), "final", b"XYZ");
        put(t.path(), "tmp", b"NEW");
        let r = dir
            .publish(OsStr::new("tmp"), OsStr::new("final"), Some(&about))
            .unwrap();
        assert!(matches!(r, Publish::Exists(Some(_))), "{r:?}");
        assert_eq!(std::fs::read(t.path().join("final")).unwrap(), b"XYZ");
        assert_eq!(std::fs::read(t.path().join("tmp")).unwrap(), b"NEW");
        // The file it was about: replaced, and the old one is gone (not left under the temporary name).
        let about = dir.lstat(OsStr::new("final")).unwrap().unwrap();
        assert_eq!(
            dir.publish(OsStr::new("tmp"), OsStr::new("final"), Some(&about))
                .unwrap(),
            Publish::Done
        );
        assert_eq!(std::fs::read(t.path().join("final")).unwrap(), b"NEW");
        assert!(!t.path().join("tmp").exists());
        // It vanished meanwhile: published as a new file.
        put(t.path(), "tmp", b"AGAIN");
        std::fs::remove_file(t.path().join("final")).unwrap();
        assert_eq!(
            dir.publish(OsStr::new("tmp"), OsStr::new("final"), Some(&about))
                .unwrap(),
            Publish::Done
        );
        assert_eq!(std::fs::read(t.path().join("final")).unwrap(), b"AGAIN");
    }

    /// The blocking-work counter: drained when the closures are done, also when their caller was dropped.
    #[tokio::test]
    async fn inflight_work_is_counted_until_the_closure_has_run() {
        let inflight = Arc::new(Inflight::default());
        let t = tempfile::tempdir().unwrap();
        let dir = Arc::new(Dir::open_root_tracked(t.path(), &inflight).unwrap());
        assert!(inflight.drained(Duration::from_millis(10)).await);
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let d2 = dir.clone();
        let fut = tokio::spawn(async move {
            on_dir(&d2, move |_| {
                rx.recv().ok();
                Ok(())
            })
            .await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        fut.abort();
        let _ = fut.await;
        // The caller is gone, the closure is still running.
        assert_eq!(inflight.count(), 1);
        assert!(!inflight.drained(Duration::from_millis(50)).await);
        tx.send(()).unwrap();
        assert!(inflight.drained(Duration::from_secs(5)).await);
        assert_eq!(inflight.count(), 0);
        // The case-sensitivity probe answers cleanly (false on Linux ext4/tmpfs; true on default
        // macOS APFS) and leaves no probe file behind.
        #[cfg(target_os = "linux")]
        assert_eq!(dir.probe_case_insensitive(), Some(false));
        #[cfg(not(target_os = "linux"))]
        assert!(dir.probe_case_insensitive().is_some());
        assert_eq!(std::fs::read_dir(t.path()).unwrap().count(), 0);
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::io::Write;

    fn dir() -> (tempfile::TempDir, Dir) {
        let t = tempfile::tempdir().unwrap();
        let d = Dir::open_root(t.path()).unwrap();
        (t, d)
    }

    /// A local file has an identity on Windows too (a resume continues only a file whose identity
    /// was recorded): the same for two handles of one file, different for another file.
    #[test]
    fn open_file_has_a_stable_identity() {
        let t = tempfile::tempdir().unwrap();
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        std::fs::write(&a, b"x").unwrap();
        std::fs::write(&b, b"x").unwrap();
        let ia = file_id(&File::open(&a).unwrap());
        assert!(ia.is_some());
        assert_eq!(ia, file_id(&File::open(&a).unwrap()));
        assert_ne!(ia, file_id(&File::open(&b).unwrap()));
    }

    /// The id of the writer handle (write access only, as the engine opens it) is the id `lstat`
    /// reports, so that a listing and the ledger agree.
    #[test]
    fn writer_id_equals_lstat_id() {
        let (_t, d) = dir();
        let name = OsStr::new("w");
        let mut f = d.create_new(name).unwrap();
        f.write_all(b"abc").unwrap();
        let from_create = file_id(&f);
        assert!(from_create.is_some(), "no id from the creating handle");
        let g = d.open_write(name).unwrap();
        assert_eq!(file_id(&g), from_create);
        assert_eq!(d.lstat(name).unwrap().unwrap().id, from_create);
    }

    /// Delete and create again at the same name: another file, another id (NTFS).
    #[test]
    fn recreated_file_has_another_id() {
        let (t, d) = dir();
        let name = OsStr::new("r");
        drop(d.create_new(name).unwrap());
        let first = d.lstat(name).unwrap().unwrap().id;
        std::fs::remove_file(t.path().join("r")).unwrap();
        drop(d.create_new(name).unwrap());
        let second = d.lstat(name).unwrap().unwrap().id;
        assert!(first.is_some() && second.is_some());
        assert_ne!(first, second);
    }

    /// A planted hard link is not a plain file of ours.
    #[test]
    fn a_hard_link_is_refused() {
        let (t, d) = dir();
        let name = OsStr::new("h");
        let f = d.create_new(name).unwrap();
        assert!(is_plain_own_file(&f));
        std::fs::hard_link(t.path().join("h"), t.path().join("h2")).unwrap();
        assert!(!is_plain_own_file(&f));
        assert!(!is_plain_own_file(&d.open_write(name).unwrap()));
    }

    /// A symbolic link at the name is neither followed nor given the identity of its target.
    /// (Skipped where the process may not create symbolic links.)
    #[test]
    fn a_symlink_is_not_followed() {
        let (t, d) = dir();
        let target = t.path().join("target");
        std::fs::write(&target, b"x").unwrap();
        if std::os::windows::fs::symlink_file(&target, t.path().join("l")).is_err() {
            eprintln!("skipped: symbolic links need a privilege this process lacks");
            return;
        }
        let m = d.lstat(OsStr::new("l")).unwrap().unwrap();
        assert_eq!(m.kind, Kind::Symlink);
        assert_eq!(m.id, None);
        assert!(d.open_write(OsStr::new("l")).is_err());
    }
}
