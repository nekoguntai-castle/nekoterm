//! Unix backend: every operation under a destination directory goes through a directory file
//! descriptor (`openat`, `mkdirat`, `renameat`, `unlinkat`, `fstatat`, `symlinkat`), so no
//! component below the directory can be a symbolic link that somebody swapped in after we
//! looked: names are single components, opened with `O_NOFOLLOW`, relative to a descriptor
//! we hold.

use super::{Kind, Meta, Publish};
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

pub(super) struct DirInner {
    fd: OwnedFd,
}

fn cstr(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "name contains NUL"))
}

/// A name must be one plain component; the seam refuses anything else rather than resolving it.
fn component(name: &OsStr) -> io::Result<CString> {
    let b = name.as_bytes();
    if b.is_empty() || b == b"." || b == b".." || b.contains(&b'/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a plain file name",
        ));
    }
    cstr(name)
}

fn cvt_retry(mut f: impl FnMut() -> libc::c_int) -> io::Result<libc::c_int> {
    loop {
        let r = f();
        if r >= 0 {
            return Ok(r);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

// Test hook: runs between the look at the file to replace and the swap (what a user does in that
// window cannot be timed otherwise).
#[cfg(test)]
thread_local! {
    pub(super) static BEFORE_SWAP: std::cell::RefCell<Option<Box<dyn Fn()>>> = const { std::cell::RefCell::new(None) };
    /// Runs right after the exchange succeeded, before what was displaced is looked at.
    pub(super) static AFTER_EXCHANGE: std::cell::RefCell<Option<Box<dyn Fn()>>> = const { std::cell::RefCell::new(None) };
    /// Makes the exchange that gives a displaced file back fail (the renames that follow still work).
    pub(super) static GIVE_BACK_FAILS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl DirInner {
    /// Open the directory at `path`. Symlinks in `path` are followed (the user named it).
    pub(super) fn open_root(path: &Path) -> io::Result<DirInner> {
        let c = cstr(path.as_os_str())?;
        // SAFETY: `c` is a valid NUL-terminated string; the fd returned is owned by us.
        let fd = cvt_retry(|| unsafe {
            libc::open(
                c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        })?;
        Ok(DirInner {
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
        })
    }

    pub(super) fn open_child(&self, name: &OsStr) -> io::Result<DirInner> {
        let c = component(name)?;
        let fd = cvt_retry(|| unsafe {
            libc::openat(
                self.fd.as_raw_fd(),
                c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        })?;
        Ok(DirInner {
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
        })
    }

    pub(super) fn mkdir(&self, name: &OsStr) -> io::Result<()> {
        let c = component(name)?;
        cvt_retry(|| unsafe { libc::mkdirat(self.fd.as_raw_fd(), c.as_ptr(), 0o700) }).map(drop)
    }

    pub(super) fn lstat(&self, name: &OsStr) -> io::Result<Option<Meta>> {
        let c = component(name)?;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        match cvt_retry(|| unsafe {
            libc::fstatat(
                self.fd.as_raw_fd(),
                c.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        }) {
            Ok(_) => Ok(Some(meta_of(&st))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn open_at(&self, name: &OsStr, flags: libc::c_int, mode: libc::mode_t) -> io::Result<File> {
        let c = component(name)?;
        let fd = cvt_retry(|| unsafe {
            libc::openat(
                self.fd.as_raw_fd(),
                c.as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                libc::c_uint::from(mode),
            )
        })?;
        Ok(File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    pub(super) fn create_new(&self, name: &OsStr) -> io::Result<File> {
        self.open_at(name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, 0o600)
    }
    pub(super) fn open_write(&self, name: &OsStr) -> io::Result<File> {
        self.open_at(name, libc::O_WRONLY, 0)
    }
    pub(super) fn open_read(&self, name: &OsStr) -> io::Result<File> {
        self.open_at(name, libc::O_RDONLY, 0)
    }

    pub(super) fn remove_file(&self, name: &OsStr) -> io::Result<()> {
        let c = component(name)?;
        cvt_retry(|| unsafe { libc::unlinkat(self.fd.as_raw_fd(), c.as_ptr(), 0) }).map(drop)
    }

    pub(super) fn remove_dir(&self, name: &OsStr) -> io::Result<()> {
        let c = component(name)?;
        cvt_retry(|| unsafe { libc::unlinkat(self.fd.as_raw_fd(), c.as_ptr(), libc::AT_REMOVEDIR) })
            .map(drop)
    }

    /// Rename that never replaces: `Ok(true)` done, `Ok(false)` something is at `to`.
    fn rename_noreplace(&self, a: &CString, b: &CString) -> io::Result<bool> {
        let fd = self.fd.as_raw_fd();
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            // SAFETY: valid descriptor and NUL-terminated names; renameat2 has no other effects.
            let r = cvt_retry(|| unsafe {
                libc::syscall(
                    libc::SYS_renameat2,
                    fd,
                    a.as_ptr(),
                    fd,
                    b.as_ptr(),
                    libc::RENAME_NOREPLACE,
                ) as libc::c_int
            });
            match r {
                Ok(_) => return Ok(true),
                Err(e) if e.raw_os_error() == Some(libc::EEXIST) => return Ok(false),
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        Some(libc::EINVAL | libc::ENOSYS | libc::ENOTSUP)
                    ) => {}
                Err(e) => return Err(e),
            }
        }
        #[cfg(target_os = "macos")]
        {
            // SAFETY: as above.
            match cvt_retry(|| unsafe {
                libc::renameatx_np(fd, a.as_ptr(), fd, b.as_ptr(), libc::RENAME_EXCL)
            }) {
                Ok(_) => return Ok(true),
                Err(e) if e.raw_os_error() == Some(libc::EEXIST) => return Ok(false),
                Err(e) if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOTSUP)) => {}
                Err(e) => return Err(e),
            }
        }
        // A file system without the flag: link then unlink never replaces.
        // SAFETY: valid descriptor and names.
        match cvt_retry(|| unsafe { libc::linkat(fd, a.as_ptr(), fd, b.as_ptr(), 0) }) {
            Ok(_) => {
                cvt_retry(|| unsafe { libc::unlinkat(fd, a.as_ptr(), 0) })?;
                Ok(true)
            }
            Err(e) if e.raw_os_error() == Some(libc::EEXIST) => Ok(false),
            Err(_) => {
                // No hard links either (FAT): look, then rename. Not atomic; the best there is.
                let mut st: libc::stat = unsafe { std::mem::zeroed() };
                if cvt_retry(|| unsafe {
                    libc::fstatat(fd, b.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW)
                })
                .is_ok()
                {
                    return Ok(false);
                }
                cvt_retry(|| unsafe { libc::renameat(fd, a.as_ptr(), fd, b.as_ptr()) })?;
                Ok(true)
            }
        }
    }

    /// Swap two names atomically: `renameat2(RENAME_EXCHANGE)` on Linux, `renameatx_np(RENAME_SWAP)` on
    /// macOS (not compiled or run here: no macOS machine). `ENOTSUP` where there is none.
    fn exchange(&self, a: &CStr, b: &CStr) -> io::Result<()> {
        let fd = self.fd.as_raw_fd();
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            // SAFETY: valid descriptor and NUL-terminated names; the call only swaps two directory entries.
            return cvt_retry(|| unsafe {
                libc::syscall(
                    libc::SYS_renameat2,
                    fd,
                    a.as_ptr(),
                    fd,
                    b.as_ptr(),
                    libc::RENAME_EXCHANGE,
                ) as libc::c_int
            })
            .map(drop);
        }
        #[cfg(target_os = "macos")]
        {
            // SAFETY: as above.
            return cvt_retry(|| unsafe {
                libc::renameatx_np(fd, a.as_ptr(), fd, b.as_ptr(), libc::RENAME_SWAP)
            })
            .map(drop);
        }
        #[allow(unreachable_code)]
        {
            let _ = (fd, a, b);
            Err(io::Error::from_raw_os_error(libc::ENOTSUP))
        }
    }

    pub(super) fn publish(
        &self,
        from: &OsStr,
        to: &OsStr,
        replace: Option<&Meta>,
    ) -> io::Result<Publish> {
        let (a, b) = (component(from)?, component(to)?);
        let fd = self.fd.as_raw_fd();
        let Some(expect) = replace else {
            return Ok(if self.rename_noreplace(&a, &b)? {
                Publish::Done
            } else {
                Publish::Exists(self.lstat(to)?)
            });
        };
        match self.lstat(to)? {
            None => {
                return Ok(if self.rename_noreplace(&a, &b)? {
                    Publish::Done
                } else {
                    Publish::Exists(self.lstat(to)?)
                });
            }
            Some(m) if !m.same_file(expect) => return Ok(Publish::Exists(Some(m))),
            Some(_) => {}
        }
        #[cfg(test)]
        BEFORE_SWAP.with(|h| {
            if let Some(f) = &*h.borrow() {
                f();
            }
        });
        // Swap, then look at what was displaced: the check is made on the file that really left.
        match self.exchange(&a, &b) {
            Ok(()) => {
                #[cfg(test)]
                AFTER_EXCHANGE.with(|h| {
                    if let Some(f) = &*h.borrow() {
                        f();
                    }
                });
                let displaced = self.lstat(from)?;
                if displaced.is_some_and(|d| d.same_file(expect)) {
                    cvt_retry(|| unsafe { libc::unlinkat(fd, a.as_ptr(), 0) })?;
                    return Ok(Publish::Done);
                }
                // Somebody else's file: put it back. If that fails it stays at the temporary name, which
                // is not ours any more: said to the caller, never deleted.
                #[cfg(test)]
                let back = if GIVE_BACK_FAILS.with(std::cell::Cell::get) {
                    Err(io::Error::from_raw_os_error(libc::EIO))
                } else {
                    self.exchange(&a, &b)
                };
                #[cfg(not(test))]
                let back = self.exchange(&a, &b);
                return Ok(match back {
                    Ok(()) => Publish::Exists(displaced),
                    Err(_) => {
                        // Not left at a name that looks like ours (a later start would delete it): given a
                        // name that says what it is. If even that fails it stays, and the caller says so.
                        let kept = displaced_name(to);
                        let moved = component(&kept)
                            .and_then(|k| self.rename_noreplace(&a, &k))
                            .unwrap_or(false);
                        Publish::NotRestored(moved.then_some(kept))
                    }
                });
            }
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {
                return Ok(if self.rename_noreplace(&a, &b)? {
                    Publish::Done
                } else {
                    Publish::Exists(self.lstat(to)?)
                });
            }
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(libc::EINVAL | libc::ENOSYS | libc::ENOTSUP)
                ) => {}
            Err(e) => return Err(e),
        }
        // Looked at it a moment ago; replace.
        cvt_retry(|| unsafe { libc::renameat(fd, a.as_ptr(), fd, b.as_ptr()) })?;
        Ok(Publish::Done)
    }

    pub(super) fn symlink(&self, target: &[u8], name: &OsStr) -> io::Result<()> {
        let c = component(name)?;
        let t = CString::new(target)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "link target contains NUL"))?;
        cvt_retry(|| unsafe { libc::symlinkat(t.as_ptr(), self.fd.as_raw_fd(), c.as_ptr()) })
            .map(drop)
    }

    pub(super) fn sync(&self) -> io::Result<()> {
        cvt_retry(|| unsafe { libc::fsync(self.fd.as_raw_fd()) }).map(drop)
    }

    pub(super) fn set_mode(&self, mode: u32) -> io::Result<()> {
        cvt_retry(|| unsafe { libc::fchmod(self.fd.as_raw_fd(), (mode & 0o7777) as libc::mode_t) })
            .map(drop)
    }
}

fn meta_of(st: &libc::stat) -> Meta {
    let fmt = st.st_mode & libc::S_IFMT;
    let kind = if fmt == libc::S_IFLNK {
        Kind::Symlink
    } else if fmt == libc::S_IFDIR {
        Kind::Dir
    } else if fmt == libc::S_IFREG {
        Kind::File
    } else {
        Kind::Other
    };
    #[allow(clippy::unnecessary_cast)]
    let mtime = u32::try_from(st.st_mtime as i64).ok();
    #[allow(clippy::unnecessary_cast)]
    #[allow(clippy::unnecessary_cast)]
    let id = Some((st.st_dev as u64, st.st_ino as u64));
    #[allow(clippy::unnecessary_cast)]
    let nanos = u32::try_from(st.st_mtime_nsec as i64).ok();
    #[allow(clippy::unnecessary_cast)]
    let (size, mode) = (
        (st.st_size as i64).max(0) as u64,
        st.st_mode as u32 & 0o7777,
    );
    Meta {
        kind,
        size,
        mtime,
        mode: Some(mode),
        id,
        nanos,
    }
}

pub(super) fn open_read(path: &Path, nofollow: bool) -> io::Result<File> {
    let mut o = OpenOptions::new();
    o.read(true);
    if nofollow {
        o.custom_flags(libc::O_NOFOLLOW);
    }
    o.open(path)
}

pub(super) fn mode_of(meta: &std::fs::Metadata) -> Option<u32> {
    Some(meta.permissions().mode() & 0o7777)
}

/// `fchmod` on an open file (never by path, so a swapped name cannot redirect it).
pub(super) fn set_file_mode(file: &File, mode: u32) -> io::Result<()> {
    file.set_permissions(std::fs::Permissions::from_mode(mode & 0o7777))
}

/// The process umask: read without a race where the OS tells us (Linux), otherwise by the
/// classic set-and-restore under a lock.
pub(super) fn umask() -> u32 {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if let Ok(s) = std::fs::read_to_string("/proc/self/status")
        && let Some(v) = s.lines().find_map(|l| l.strip_prefix("Umask:"))
        && let Ok(m) = u32::from_str_radix(v.trim(), 8)
    {
        return m & 0o777;
    }
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _g = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // SAFETY: umask(2) cannot fail; the previous value is restored at once.
    let old = unsafe { libc::umask(0o077) };
    unsafe { libc::umask(old) };
    #[allow(clippy::useless_conversion)] // `mode_t` is 16 bits on macOS
    let old = u32::from(old);
    old & 0o777
}

pub(super) fn name_bytes(name: &OsStr) -> Vec<u8> {
    name.as_bytes().to_vec()
}

pub(super) fn os_name(bytes: &[u8]) -> std::ffi::OsString {
    <OsStr as OsStrExt>::from_bytes(bytes).to_os_string()
}

pub(super) fn make_symlink(target: &str, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

/// A directory being listed through its descriptor (`fdopendir` on a duplicate).
pub(super) struct DirIterInner {
    dirp: *mut libc::DIR,
}

// SAFETY: the stream is used by one thread at a time (moved into the blocking call and back).
unsafe impl Send for DirIterInner {}

impl Drop for DirIterInner {
    fn drop(&mut self) {
        // SAFETY: `dirp` came from fdopendir and is closed exactly once, here.
        unsafe { libc::closedir(self.dirp) };
    }
}

impl DirIterInner {
    pub(super) fn next_batch(
        &mut self,
        parent: &DirInner,
        n: usize,
    ) -> io::Result<Vec<(std::ffi::OsString, Meta)>> {
        let mut out = Vec::new();
        while out.len() < n {
            // SAFETY: `dirp` is a live DIR*; readdir returns null at the end (or on error).
            let ent = unsafe { libc::readdir(self.dirp) };
            if ent.is_null() {
                break;
            }
            // SAFETY: d_name is a NUL-terminated name inside the entry just returned.
            let name = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) }.to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            let os = OsStr::from_bytes(name).to_os_string();
            if let Ok(Some(m)) = parent.lstat(&os) {
                out.push((os, m));
            }
        }
        Ok(out)
    }
}

impl DirInner {
    pub(super) fn list(&self) -> io::Result<DirIterInner> {
        // A duplicate: closedir closes its descriptor, and ours must stay open.
        let fd =
            cvt_retry(|| unsafe { libc::fcntl(self.fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) })?;
        // SAFETY: fd is a fresh descriptor of a directory that we own.
        let dirp = unsafe { libc::fdopendir(fd) };
        if dirp.is_null() {
            let e = io::Error::last_os_error();
            // SAFETY: fdopendir failed, so the descriptor is still ours to close.
            unsafe { libc::close(fd) };
            return Err(e);
        }
        // The duplicate shares its offset with the original: start at the beginning.
        // SAFETY: dirp is live.
        unsafe { libc::rewinddir(dirp) };
        Ok(DirIterInner { dirp })
    }
}

pub(super) fn refused_a_link(e: &io::Error) -> bool {
    e.raw_os_error() == Some(libc::ELOOP)
}

pub(super) fn is_plain_own_file(f: &File) -> bool {
    use std::os::unix::fs::MetadataExt;
    match f.metadata() {
        // SAFETY: geteuid never fails.
        Ok(m) => m.is_file() && m.nlink() == 1 && m.uid() == unsafe { libc::geteuid() },
        Err(_) => false,
    }
}

/// `<final name>.displaced-<8 random hex digits>`, cut so that it fits in a name. Never a name of ours
/// (`is_partial_name` does not match it).
pub(super) fn displaced_name(to: &OsStr) -> OsString {
    use std::hash::{BuildHasher, Hasher};
    use std::os::unix::ffi::OsStringExt;
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
    let suffix = format!(".displaced-{:08x}", h.finish() as u32);
    let name = to.as_bytes();
    let mut keep = name.len().min(255 - suffix.len());
    // (Never in the middle of a character: a name cut there is not text any more.)
    while keep > 0 && keep < name.len() && (name[keep] & 0xC0) == 0x80 {
        keep -= 1;
    }
    let mut v = name[..keep].to_vec();
    v.extend_from_slice(suffix.as_bytes());
    OsString::from_vec(v)
}
