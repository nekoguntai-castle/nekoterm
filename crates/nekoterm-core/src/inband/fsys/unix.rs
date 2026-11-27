use super::FileId;
use std::fs::Metadata;
use std::os::unix::fs::MetadataExt;

/// Device and inode.
pub(in crate::inband) fn file_id(md: &Metadata) -> FileId {
    FileId(md.dev(), md.ino())
}
