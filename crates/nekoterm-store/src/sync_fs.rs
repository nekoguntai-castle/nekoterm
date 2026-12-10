//! Platform file-system seam for encrypted sync I/O (`sync.rs`).
//!
//! All OS-specific file opening, atomic private writes, Windows sharing-retry backoff, and
//! path/file-identity comparisons live here so `sync.rs` has no scattered `#[cfg]` blocks.

use std::fs::{File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::store::restrict_file;

/// Reasons reading a regular sync or state file can fail.
#[derive(Debug)]
pub(crate) enum BoundedReadError {
    NotFound,
    NotRegular(String),
    TooLarge,
    Io(std::io::Error),
}

/// File stamp returned alongside bounded reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileMetaStamp {
    pub(crate) len: u64,
    pub(crate) modified_ms: Option<i128>,
}

/// Open an existing regular file without following symlinks (or blocking on FIFOs on Unix).
pub(crate) fn open_regular_nofollow(path: &Path) -> std::result::Result<File, BoundedReadError> {
    let link_md = match std::fs::symlink_metadata(path) {
        Ok(md) => md,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(BoundedReadError::NotFound);
        }
        Err(e) => return Err(BoundedReadError::Io(e)),
    };
    if link_md.file_type().is_symlink() || !link_md.file_type().is_file() {
        return Err(BoundedReadError::NotRegular(
            "path must be a regular file, not a symlink or folder".into(),
        ));
    }

    let file = open_nofollow_impl(path)?;
    let file_md = file.metadata().map_err(BoundedReadError::Io)?;
    if !file_md.is_file() {
        return Err(BoundedReadError::NotRegular(
            "path must be a regular file".into(),
        ));
    }
    Ok(file)
}

#[cfg(unix)]
fn open_nofollow_impl(path: &Path) -> std::result::Result<File, BoundedReadError> {
    use std::os::unix::fs::OpenOptionsExt;
    match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(f) => Ok(f),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(BoundedReadError::NotFound),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => Err(BoundedReadError::NotRegular(
            "path must be a regular file, not a symlink or folder".into(),
        )),
        Err(e) => Err(BoundedReadError::Io(e)),
    }
}

#[cfg(not(unix))]
fn open_nofollow_impl(path: &Path) -> std::result::Result<File, BoundedReadError> {
    match OpenOptions::new().read(true).open(path) {
        Ok(f) => Ok(f),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(BoundedReadError::NotFound),
        Err(e) => Err(BoundedReadError::Io(e)),
    }
}

/// Read up to `max_bytes` from an existing regular file without following symlinks.
pub(crate) fn read_regular_bounded(
    path: &Path,
    max_bytes: u64,
) -> std::result::Result<(Vec<u8>, FileMetaStamp), BoundedReadError> {
    let link_md = match std::fs::symlink_metadata(path) {
        Ok(md) => md,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(BoundedReadError::NotFound);
        }
        Err(e) => return Err(BoundedReadError::Io(e)),
    };
    if link_md.file_type().is_symlink() || !link_md.file_type().is_file() {
        return Err(BoundedReadError::NotRegular(
            "path must be a regular file, not a symlink or folder".into(),
        ));
    }
    if link_md.len() > max_bytes {
        return Err(BoundedReadError::TooLarge);
    }

    let file = open_nofollow_impl(path)?;
    let file_md = file.metadata().map_err(BoundedReadError::Io)?;
    if !file_md.is_file() {
        return Err(BoundedReadError::NotRegular(
            "path must be a regular file".into(),
        ));
    }
    if file_md.len() > max_bytes {
        return Err(BoundedReadError::TooLarge);
    }

    let mut buf = Vec::with_capacity((file_md.len() as usize).min(256 * 1024));
    file.take(max_bytes + 1)
        .read_to_end(&mut buf)
        .map_err(BoundedReadError::Io)?;
    if buf.len() as u64 > max_bytes {
        return Err(BoundedReadError::TooLarge);
    }

    let modified_ms = file_md.modified().ok().and_then(|t| {
        t.duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|d| d.as_millis() as i128)
    });
    Ok((
        buf,
        FileMetaStamp {
            len: file_md.len(),
            modified_ms,
        },
    ))
}

#[cfg(unix)]
fn create_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    create_private_with(path, bytes, |f| f.sync_all())
}

/// `create_private` with the last step (the flush to disk) given, so a test can make it fail.
#[cfg(unix)]
fn create_private_with(
    path: &Path,
    bytes: &[u8],
    finish: impl FnOnce(&std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    let res = f.write_all(bytes).and_then(|()| finish(&f));
    drop(f);
    if res.is_err() {
        let _ = std::fs::remove_file(path);
    }
    res
}

#[cfg(not(unix))]
fn create_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = OpenOptions::new().write(true).create_new(true).open(path)?;
    restrict_file(path);
    let res = f.write_all(bytes).and_then(|()| f.sync_all());
    drop(f);
    if res.is_err() {
        let _ = std::fs::remove_file(path);
    }
    res
}

/// Bounded backoff for transient Windows rename locks (`ERROR_ACCESS_DENIED` 5,
/// `ERROR_SHARING_VIOLATION` 32, `ERROR_LOCK_VIOLATION` 33) caused by cloud-sync agents or AV.
#[cfg(windows)]
const RENAME_BACKOFF_MS: [u64; 7] = [10, 20, 40, 80, 120, 160, 200];

#[cfg(windows)]
fn is_transient_rename_error(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::PermissionDenied
        || matches!(e.raw_os_error(), Some(5 | 32 | 33))
}

#[cfg(windows)]
fn rename_retrying(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut delays = RENAME_BACKOFF_MS.iter();
    loop {
        match std::fs::rename(from, to) {
            Err(e) if is_transient_rename_error(&e) => match delays.next() {
                Some(ms) => std::thread::sleep(std::time::Duration::from_millis(*ms)),
                None => return Err(e),
            },
            r => return r,
        }
    }
}

#[cfg(not(windows))]
fn rename_retrying(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::rename(from, to)
}

/// Atomically write `bytes` to `path` with owner-only permissions via a unique temp file.
pub(crate) fn write_atomic_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(parent) = parent {
        std::fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
    }
    let dir = parent.unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "sync".into());
    let nonce: u64 = crate::util::random_bytes::<8>()
        .map(u64::from_le_bytes)
        .unwrap_or_else(|_| u64::from(std::process::id()));
    let tmp = dir.join(format!(".{name}.{}.{nonce:016x}.tmp", std::process::id()));
    create_private(&tmp, bytes).map_err(|e| Error::io(&tmp, e))?;
    if let Err(e) = rename_retrying(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(Error::io(path, e));
    }
    restrict_file(path);
    Ok(())
}

pub(crate) fn resolved_path(p: &Path) -> PathBuf {
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    if let Ok(c) = abs.canonicalize() {
        return c;
    }
    match (abs.parent(), abs.file_name()) {
        (Some(dir), Some(name)) => dir.canonicalize().map(|d| d.join(name)).unwrap_or(abs),
        _ => abs,
    }
}

#[cfg(unix)]
pub(crate) fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
pub(crate) fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(ca), Ok(cb)) => path_matches(&ca, &cb),
        _ => false,
    }
}

pub(crate) fn path_matches_for_os(a: &Path, b: &Path, case_insensitive: bool) -> bool {
    if case_insensitive {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    } else {
        a == b
    }
}

pub(crate) fn path_matches(a: &Path, b: &Path) -> bool {
    path_matches_for_os(a, b, cfg!(windows))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn create_private_removes_its_file_when_the_flush_fails() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("part.tmp");
        let r = create_private_with(&p, b"data", |_| {
            Err(std::io::Error::other("injected fsync failure"))
        });
        assert!(r.is_err());
        assert!(!p.exists(), "a partial temporary file was left behind");
    }

    #[test]
    fn create_private_keeps_the_file_and_mode_on_success() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("ok.tmp");
        create_private(&p, b"data").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"data");
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
