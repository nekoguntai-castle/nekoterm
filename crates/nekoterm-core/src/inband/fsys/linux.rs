use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

const RENAME_NOREPLACE: libc::c_uint = 1;

/// `renameat2(RENAME_NOREPLACE)`: atomic, fails if `to` exists. A filesystem or kernel that does
/// not know the flag gives `Unsupported`.
pub(in crate::inband) fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    let f = CString::new(from.as_os_str().as_bytes())
        .map_err(|_| io::Error::other("a path contains a NUL byte"))?;
    let t = CString::new(to.as_os_str().as_bytes())
        .map_err(|_| io::Error::other("a path contains a NUL byte"))?;
    // SAFETY: both pointers are valid NUL-terminated strings that outlive the call.
    let r = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            f.as_ptr(),
            libc::AT_FDCWD,
            t.as_ptr(),
            RENAME_NOREPLACE,
        )
    };
    if r == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::EINVAL | libc::ENOSYS | libc::ENOTSUP | libc::EPERM) => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this filesystem cannot publish a file without replacing (no hard links, no no-replace rename)",
        )),
        _ => Err(e),
    }
}
