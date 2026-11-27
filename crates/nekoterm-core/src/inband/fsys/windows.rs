use super::FileId;
use std::io;
use std::os::windows::ffi::OsStrExt;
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

/// The identity of an open file: the volume serial number and the 128-bit file id (`FileIdInfo`,
/// which also covers ReFS and Dev Drive volumes), or, where that is not supported, the 64-bit
/// file index. The creation time is no identity: Windows restores it for a file that reuses the
/// name of one deleted moments before ("file system tunneling"); an NTFS id carries a sequence
/// number, so a recreated file gets a different one.
///
/// `None` when the volume gives no usable id (an all-zero one, as some network and FAT-family
/// volumes do): the caller must then treat the file as not provably ours and leave it alone.
pub(in crate::inband) fn id_of_file(f: &std::fs::File) -> io::Result<Option<FileId>> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ID_INFO, FileIdInfo, GetFileInformationByHandle,
        GetFileInformationByHandleEx,
    };
    let handle = f.as_raw_handle() as _;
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
    if ok != 0 {
        let id = u128::from_le_bytes(ex.FileId.Identifier);
        return Ok((id != 0).then_some(FileId(ex.VolumeSerialNumber, id)));
    }
    // SAFETY: an all-zero struct of plain integers and a file time is valid.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `handle` is open for the call, and `info` is a valid out-pointer.
    if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    Ok((index != 0).then_some(FileId(
        u64::from(info.dwVolumeSerialNumber),
        u128::from(index),
    )))
}

/// The identity of the regular file at `path`, without following a link at the final component
/// (`None` as for `id_of_file`).
pub(in crate::inband) fn id_of_path(path: &Path) -> io::Result<Option<FileId>> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    if !std::fs::symlink_metadata(path)?.file_type().is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let f = std::fs::OpenOptions::new()
        .access_mode(0)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    id_of_file(&f)
}
