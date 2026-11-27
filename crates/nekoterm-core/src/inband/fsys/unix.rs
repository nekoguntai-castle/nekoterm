use super::FileId;
use std::fs::Metadata;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// Device and inode.
fn file_id(md: &Metadata) -> FileId {
    FileId(md.dev(), u128::from(md.ino()))
}

/// The identity of an open file.
pub(in crate::inband) fn id_of_file(f: &std::fs::File) -> io::Result<Option<FileId>> {
    f.metadata().map(|md| Some(file_id(&md)))
}

/// The identity of the regular file at `path`, without following a link at the final component.
pub(in crate::inband) fn id_of_path(path: &Path) -> io::Result<Option<FileId>> {
    let md = std::fs::symlink_metadata(path)?;
    if !md.file_type().is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    Ok(Some(file_id(&md)))
}
