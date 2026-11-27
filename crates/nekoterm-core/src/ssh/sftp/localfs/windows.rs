//! Windows backend. UNTESTED on a real Windows machine (it compiles in the cross check);
//! see `docs/windows-arm64.md`. There is no `openat` here: [`DirInner`] joins names to a path
//! and checks for links beforehand, which is racy; the document lists the handle-based
//! replacement (`NtCreateFile` with a root directory handle).

use super::{Kind, Meta, Publish};
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(super) struct DirInner {
    path: PathBuf,
}

fn plain(name: &OsStr) -> io::Result<()> {
    let s = name.to_string_lossy();
    if s.is_empty() || s == "." || s == ".." || s.contains(['/', '\\', ':', '\0']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a plain file name",
        ));
    }
    Ok(())
}

fn refuse_symlink(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to follow a symbolic link",
        )),
        _ => Ok(()),
    }
}

/// Retry a few times with backoff: a scanner or indexer that has the fresh file open makes
/// the operation fail with "access denied" for a moment.
fn retrying<T>(mut f: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let mut delay = Duration::from_millis(15);
    for _ in 0..6 {
        match f() {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                std::thread::sleep(delay);
                delay *= 2;
            }
            other => return other,
        }
    }
    f()
}

impl DirInner {
    pub(super) fn open_root(path: &Path) -> io::Result<DirInner> {
        if !std::fs::metadata(path)?.is_dir() {
            return Err(io::Error::other("not a directory"));
        }
        Ok(DirInner {
            path: path.to_path_buf(),
        })
    }
    fn at(&self, name: &OsStr) -> io::Result<PathBuf> {
        plain(name)?;
        Ok(self.path.join(name))
    }
    pub(super) fn open_child(&self, name: &OsStr) -> io::Result<DirInner> {
        let p = self.at(name)?;
        let m = std::fs::symlink_metadata(&p)?;
        if !m.is_dir() || m.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a plain directory",
            ));
        }
        Ok(DirInner { path: p })
    }
    pub(super) fn mkdir(&self, name: &OsStr) -> io::Result<()> {
        std::fs::create_dir(self.at(name)?)
    }
    pub(super) fn lstat(&self, name: &OsStr) -> io::Result<Option<Meta>> {
        match std::fs::symlink_metadata(self.at(name)?) {
            Ok(m) => {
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
                Ok(Some(Meta {
                    kind,
                    size: m.len(),
                    mtime: super::mtime_secs(&m),
                    mode: None,
                    id: None,
                    nanos: super::nanos_of(&m),
                }))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
    pub(super) fn create_new(&self, name: &OsStr) -> io::Result<File> {
        // New files inherit the ACL of the directory; no mode bits exist here.
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.at(name)?)
    }
    pub(super) fn open_write(&self, name: &OsStr) -> io::Result<File> {
        let p = self.at(name)?;
        refuse_symlink(&p)?;
        OpenOptions::new().write(true).open(p)
    }
    pub(super) fn open_read(&self, name: &OsStr) -> io::Result<File> {
        let p = self.at(name)?;
        refuse_symlink(&p)?;
        OpenOptions::new().read(true).open(p)
    }
    pub(super) fn remove_file(&self, name: &OsStr) -> io::Result<()> {
        let p = self.at(name)?;
        retrying(|| match std::fs::remove_file(&p) {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                // A read-only file cannot be removed until the attribute is cleared.
                if let Ok(m) = std::fs::metadata(&p) {
                    let mut perm = m.permissions();
                    #[allow(clippy::permissions_set_readonly_false)]
                    perm.set_readonly(false);
                    let _ = std::fs::set_permissions(&p, perm);
                }
                std::fs::remove_file(&p)
            }
            other => other,
        })
    }
    pub(super) fn rename(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
        let (a, b) = (self.at(from)?, self.at(to)?);
        retrying(|| std::fs::rename(&a, &b))
    }
    /// Publish `from` as `to`.
    ///
    /// * Nothing decided (`replace == None`): `MoveFileExW(from, to, 0)`, which fails if the target exists
    ///   (`ERROR_ALREADY_EXISTS` / `ERROR_FILE_EXISTS`), so a file nobody decided about is never replaced
    ///   and there is no window between a look and the rename. (`std::fs::rename` replaces: not used.)
    /// * A decided replace: the target is looked at (`lstat`, must still be the file decided about), then
    ///   `ReplaceFileW` swaps the new file in. The gap that remains: between the look and the call another
    ///   process can change the target, and `ReplaceFileW` has no way to be told which file it may replace.
    ///   (Linux closes that gap with an exchange and a look at what was displaced; Windows has no such call.)
    ///
    /// Compiled for `aarch64-pc-windows-msvc` in the cross check; it has never run on Windows.
    pub(super) fn publish(
        &self,
        from: &OsStr,
        to: &OsStr,
        replace: Option<&Meta>,
    ) -> io::Result<Publish> {
        let (a, b) = (self.at(from)?, self.at(to)?);
        let no_replace = |this: &Self| -> io::Result<Publish> {
            match retrying(|| move_no_replace(&a, &b)) {
                Ok(()) => Ok(Publish::Done),
                Err(e) if is_exists(&e) => Ok(Publish::Exists(this.lstat(to)?)),
                Err(e) => Err(e),
            }
        };
        let Some(expect) = replace else {
            return no_replace(self);
        };
        match self.lstat(to)? {
            None => no_replace(self),
            Some(m) if !m.same_file(expect) => Ok(Publish::Exists(Some(m))),
            Some(_) => {
                retrying(|| replace_file(&b, &a))?;
                Ok(Publish::Done)
            }
        }
    }
    pub(super) fn symlink(&self, target: &[u8], name: &OsStr) -> io::Result<()> {
        let p = self.at(name)?;
        std::os::windows::fs::symlink_file(String::from_utf8_lossy(target).as_ref(), p)
    }
    pub(super) fn sync(&self) -> io::Result<()> {
        Ok(())
    }
    pub(super) fn set_mode(&self, _mode: u32) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn open_read(path: &Path, nofollow: bool) -> io::Result<File> {
    if nofollow {
        refuse_symlink(path)?;
    }
    OpenOptions::new().read(true).open(path)
}

pub(super) fn mode_of(_meta: &std::fs::Metadata) -> Option<u32> {
    None
}

pub(super) fn set_file_mode(_file: &File, _mode: u32) -> io::Result<()> {
    Ok(())
}

pub(super) fn umask() -> u32 {
    0
}

pub(super) fn name_bytes(name: &OsStr) -> Vec<u8> {
    name.to_string_lossy().as_bytes().to_vec()
}

pub(super) fn os_name(bytes: &[u8]) -> std::ffi::OsString {
    String::from_utf8_lossy(bytes).into_owned().into()
}

pub(super) fn make_symlink(target: &str, link: &Path) -> io::Result<()> {
    std::os::windows::fs::symlink_file(target, link)
}

/// A directory being listed (path based here, like every Windows operation of this module).
pub(super) struct DirIterInner {
    rd: std::fs::ReadDir,
}

impl DirIterInner {
    pub(super) fn next_batch(
        &mut self,
        parent: &DirInner,
        n: usize,
    ) -> io::Result<Vec<(std::ffi::OsString, Meta)>> {
        let mut out = Vec::new();
        while out.len() < n {
            let Some(e) = self.rd.next() else { break };
            let Ok(e) = e else { continue };
            let os = e.file_name();
            if let Ok(Some(m)) = parent.lstat(&os) {
                out.push((os, m));
            }
        }
        Ok(out)
    }
}

impl DirInner {
    pub(super) fn list(&self) -> io::Result<DirIterInner> {
        Ok(DirIterInner {
            rd: std::fs::read_dir(&self.path)?,
        })
    }
}

/// Windows has no link count or owner to check cheaply here: a regular file is what is asked.
pub(super) fn is_plain_own_file(f: &File) -> bool {
    f.metadata().is_ok_and(|m| m.is_file())
}

fn wide(p: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    p.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// `ERROR_FILE_EXISTS` (80) or `ERROR_ALREADY_EXISTS` (183).
fn is_exists(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(80 | 183))
}

/// `MoveFileExW` with no flags: fails when `to` exists.
fn move_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    let (f, t) = (wide(from), wide(to));
    // SAFETY: both buffers are NUL-terminated and live for the call.
    if unsafe { MoveFileExW(f.as_ptr(), t.as_ptr(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// `ReplaceFileW(replaced = to, replacement = from)`: `to` must exist; no backup file is made.
fn replace_file(to: &Path, from: &Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;
    let (t, f) = (wide(to), wide(from));
    // SAFETY: both buffers are NUL-terminated and live for the call; the optional arguments are null.
    let ok = unsafe {
        ReplaceFileW(
            t.as_ptr(),
            f.as_ptr(),
            std::ptr::null(),
            0,
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
