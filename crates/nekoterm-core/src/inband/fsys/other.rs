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
pub(in crate::inband) fn file_id(_md: &std::fs::Metadata) -> super::FileId {
    super::FileId(0, 0)
}
