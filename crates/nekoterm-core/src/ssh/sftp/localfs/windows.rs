//! Windows backend. UNTESTED on a real Windows machine (it compiles in the cross check);
//! see `docs/windows-arm64.md`. There is no `openat` here: [`DirInner`] joins names to a path
//! and checks for links beforehand, which is racy; the document lists the handle-based
//! replacement (`NtCreateFile` with a root directory handle).

use super::{Kind, Meta, Publish};
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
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

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

fn is_reparse_point_attr(file_attributes: u32) -> bool {
    (file_attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

fn is_reparse_or_symlink(m: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    m.file_type().is_symlink() || is_reparse_point_attr(m.file_attributes())
}

fn refuse_symlink(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if is_reparse_or_symlink(&m) => Err(io::Error::new(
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
        if !m.is_dir() || is_reparse_or_symlink(&m) {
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
                let kind = if is_reparse_or_symlink(&m) {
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
                    id: if kind == Kind::File {
                        path_id(&self.at(name)?)
                    } else {
                        None
                    },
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
            .access_mode(WRITER_ACCESS)
            .create_new(true)
            .open(self.at(name)?)
    }
    pub(super) fn open_write(&self, name: &OsStr) -> io::Result<File> {
        let p = self.at(name)?;
        refuse_symlink(&p)?;
        OpenOptions::new()
            .write(true)
            .access_mode(WRITER_ACCESS)
            .open(p)
    }
    pub(super) fn open_read(&self, name: &OsStr) -> io::Result<File> {
        let p = self.at(name)?;
        refuse_symlink(&p)?;
        OpenOptions::new().read(true).open(p)
    }
    pub(super) fn remove_file(&self, name: &OsStr) -> io::Result<()> {
        let p = self.at(name)?;
        refuse_symlink(&p)?;
        retrying(|| match std::fs::remove_file(&p) {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                // A read-only plain file cannot be removed until the attribute is cleared;
                // never follow a symlink or reparse point when clearing attributes.
                if let Ok(m) = std::fs::symlink_metadata(&p)
                    && !is_reparse_or_symlink(&m)
                {
                    let mut perm = m.permissions();
                    #[allow(clippy::permissions_set_readonly_false)]
                    perm.set_readonly(false);
                    let _ = std::fs::set_permissions(&p, perm);
                }
                refuse_symlink(&p)?;
                std::fs::remove_file(&p)
            }
            other => other,
        })
    }
    pub(super) fn remove_dir(&self, name: &OsStr) -> io::Result<()> {
        let p = self.at(name)?;
        refuse_symlink(&p)?;
        retrying(|| std::fs::remove_dir(&p))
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

/// Access of a writer: write, plus read-attributes so that the identity and the link count can be
/// read from the very handle that writes (`GetFileInformationByHandle` needs it).
const WRITER_ACCESS: u32 = windows_sys::Win32::Storage::FileSystem::FILE_GENERIC_WRITE
    | windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;

/// What a handle says about a file: its identity and its number of hard links.
fn handle_info(f: &File) -> Option<((u64, u64), u32)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ID_INFO, FileIdInfo, GetFileInformationByHandle,
        GetFileInformationByHandleEx,
    };
    let handle = f.as_raw_handle() as _;
    // SAFETY: an all-zero struct of plain integers and file times is valid.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `handle` is open for the call, and `info` is a valid out-pointer.
    if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
        return None;
    }
    // SAFETY: an all-zero `FILE_ID_INFO` (integers and a byte array) is valid.
    let mut ex: FILE_ID_INFO = unsafe { std::mem::zeroed() };
    // SAFETY: `handle` is open for the call, and the buffer is a `FILE_ID_INFO` of the size passed.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileIdInfo,
            std::ptr::from_mut(&mut ex).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    };
    let id = if ok != 0 {
        let id = u128::from_le_bytes(ex.FileId.Identifier);
        let folded = (id as u64) ^ ((id >> 64) as u64).rotate_left(17);
        (id != 0).then_some((ex.VolumeSerialNumber, folded))
    } else {
        let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        (index != 0).then_some((u64::from(info.dwVolumeSerialNumber), index))
    }?;
    Some((id, info.nNumberOfLinks))
}

/// Identity of an open file: the volume serial number and the file id (`FileIdInfo`, which also
/// covers ReFS), or the 64-bit file index where that is not supported. The 128-bit id is folded
/// into 64 bits (NTFS ids are 64-bit: the fold is exact there). `None` for an all-zero id (some
/// network volumes): such a file is not provably ours and is not continued.
///
/// On FAT and exFAT the fallback index can repeat after a delete and recreate (it is a position in
/// the directory), so there only the size and the modification time guard against a swapped file.
pub(super) fn handle_id(f: &File) -> Option<(u64, u64)> {
    handle_info(f).map(|(id, _)| id)
}

/// The identity of the file at `path`, without following a link at the final component
/// (opened with no access, so that nothing can refuse the open but a missing file).
fn path_id(path: &Path) -> Option<(u64, u64)> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    let f = OpenOptions::new()
        .access_mode(0)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .ok()?;
    handle_id(&f)
}

/// A regular file with one name: a file with more links is somebody else's file too (a planted
/// hard link), and is not written through.
pub(super) fn is_plain_own_file(f: &File) -> bool {
    f.metadata().is_ok_and(|m| m.is_file()) && handle_info(f).is_some_and(|(_, links)| links <= 1)
}

/// The path as a NUL-terminated UTF-16 string for a Win32 call that has no `\\?\` handling of its
/// own (`MoveFileExW`, `ReplaceFileW`). std switches to the extended-length form by itself when it
/// creates a file, so a path past MAX_PATH that was written through std must be given the same
/// treatment here, or the publish step fails after the whole download.
fn wide(p: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    let units: Vec<u16> = p.as_os_str().encode_wide().collect();
    extended_length(units, |p: &Path| std::path::absolute(p))
        .into_iter()
        .chain(Some(0))
        .collect()
}

/// `units` made absolute and prefixed with `\\?\` (`\\?\UNC\` for a share) when the absolute path
/// is long enough to need it (a short relative path under a long working directory can be). Paths
/// that are short, or already in a `\\?\` or `\\.\` form (also after `absolute` normalised a
/// `//?/` spelling), are left as they are. `absolute` is `std::path::absolute`.
fn extended_length(units: Vec<u16>, absolute: impl Fn(&Path) -> io::Result<PathBuf>) -> Vec<u16> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    // Directories are limited to MAX_PATH - 12, files to MAX_PATH including the NUL.
    const NEEDS_PREFIX_AT: usize = 248;
    let text = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
    let verbatim = |u: &[u16]| u.starts_with(&text(r"\\?\")) || u.starts_with(&text(r"\\.\"));
    if verbatim(&units) {
        return units;
    }
    let abs = match absolute(&PathBuf::from(std::ffi::OsString::from_wide(&units))) {
        Ok(a) => a.as_os_str().encode_wide().collect::<Vec<u16>>(),
        Err(_) => return units,
    };
    if verbatim(&abs) {
        return abs;
    }
    if abs.len() < NEEDS_PREFIX_AT {
        return units;
    }
    if let Some(rest) = abs.strip_prefix(text(r"\\").as_slice()) {
        // A share: \\server\share\x becomes \\?\UNC\server\share\x.
        let mut out = text(r"\\?\UNC\");
        out.extend_from_slice(rest);
        out
    } else {
        let mut out = text(r"\\?\");
        out.extend_from_slice(&abs);
        out
    }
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

pub(super) fn refused_a_link(_e: &io::Error) -> bool {
    false
}

#[cfg(test)]
mod reparse_tests {
    use super::*;

    #[test]
    fn reparse_point_attribute_bit_is_detected() {
        // FILE_ATTRIBUTE_DIRECTORY (0x10) alone is a plain directory.
        assert!(!is_reparse_point_attr(0x0010));
        // FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT (NTFS junction / symlink dir).
        assert!(is_reparse_point_attr(0x0010 | FILE_ATTRIBUTE_REPARSE_POINT));
        // FILE_ATTRIBUTE_ARCHIVE | FILE_ATTRIBUTE_REPARSE_POINT (symlink file / reparse file).
        assert!(is_reparse_point_attr(0x0020 | FILE_ATTRIBUTE_REPARSE_POINT));
    }
}

#[cfg(test)]
mod long_path_tests {
    use super::*;

    /// A directory whose absolute path is well past MAX_PATH (260), made through std, which
    /// switches to the extended-length form by itself.
    fn long_dir(root: &Path) -> PathBuf {
        let mut d = root.to_path_buf();
        while d.as_os_str().len() < 300 {
            d.push("a-fairly-long-directory-name-to-pass-max-path");
        }
        std::fs::create_dir_all(&d).expect("long dir");
        d
    }

    #[test]
    fn publishing_into_a_path_longer_than_max_path_works() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = long_dir(tmp.path());
        let (from, to) = (dir.join("download.part"), dir.join("download.bin"));
        std::fs::write(&from, b"new").expect("part");
        move_no_replace(&from, &to).expect("move_no_replace on a long path");
        assert_eq!(std::fs::read(&to).expect("read"), b"new");

        let again = dir.join("download2.part");
        std::fs::write(&again, b"newer").expect("part 2");
        replace_file(&to, &again).expect("replace_file on a long path");
        assert_eq!(std::fs::read(&to).expect("read"), b"newer");
    }
}

#[cfg(test)]
mod extended_length_tests {
    use super::*;

    fn units(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    fn long(prefix: &str) -> String {
        format!("{prefix}{}", "d\\".repeat(150))
    }

    #[test]
    fn a_forward_slash_verbatim_path_is_not_taken_for_a_share() {
        let p = long("//?/C:/");
        let got = extended_length(units(&p), |p: &Path| std::path::absolute(p));
        let got = String::from_utf16(&got).expect("utf16");
        assert!(got.starts_with(r"\\?\C:\d\"), "{got}");
        assert!(!got.contains("UNC"), "{got}");
    }

    #[test]
    fn a_short_relative_path_is_measured_after_it_is_made_absolute() {
        let abs = long(r"C:\base\");
        let got = extended_length(units("sub\\file"), |_| Ok(PathBuf::from(&abs)));
        assert_eq!(
            String::from_utf16(&got).expect("utf16"),
            format!(r"\\?\{abs}")
        );
    }

    #[test]
    fn short_and_verbatim_paths_are_left_alone() {
        let short = units(r"C:\a\b");
        assert_eq!(
            extended_length(short.clone(), |p: &Path| std::path::absolute(p)),
            short
        );
        let v = units(&long(r"\\?\C:\"));
        assert_eq!(
            extended_length(v.clone(), |p: &Path| std::path::absolute(p)),
            v
        );
    }
}
