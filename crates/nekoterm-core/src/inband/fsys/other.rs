use std::io;
use std::path::Path;

/// No atomic no-replace rename is known here: the file fails rather than replacing.
pub(in crate::inband) fn rename_noreplace(_from: &Path, _to: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "this platform has no rename that refuses to replace; the file was not published",
    ))
}

/// Not available: every file counts as ours.
#[cfg(not(any(unix, windows)))]
pub(in crate::inband) fn id_of_file(_f: &std::fs::File) -> io::Result<Option<super::FileId>> {
    Ok(Some(super::FileId(0, 0)))
}

/// Not available: every regular file counts as ours.
#[cfg(not(any(unix, windows)))]
pub(in crate::inband) fn id_of_path(path: &Path) -> io::Result<Option<super::FileId>> {
    if std::fs::symlink_metadata(path)?.file_type().is_file() {
        Ok(Some(super::FileId(0, 0)))
    } else {
        Err(io::Error::other("not a regular file"))
    }
}
