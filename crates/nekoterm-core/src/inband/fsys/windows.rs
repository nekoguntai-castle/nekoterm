use super::FileId;
use std::fs::Metadata;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::path::Path;
use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

/// `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING`: fails when `to` exists.
pub(in crate::inband) fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    let wide = |p: &Path| -> Vec<u16> { p.as_os_str().encode_wide().chain(Some(0)).collect() };
    let (f, t) = (wide(from), wide(to));
    // SAFETY: both buffers are NUL-terminated UTF-16 that outlive the call.
    let ok = unsafe { MoveFileExW(f.as_ptr(), t.as_ptr(), 0) };
    if ok != 0 {
        return Ok(());
    }
    // ERROR_ALREADY_EXISTS (183) and ERROR_FILE_EXISTS (80) map to `AlreadyExists`.
    Err(io::Error::last_os_error())
}

/// Best effort: the stable standard library has no file index, so the creation time (100 ns
/// resolution) identifies the file we created.
pub(in crate::inband) fn file_id(md: &Metadata) -> FileId {
    FileId(md.creation_time(), 0)
}
