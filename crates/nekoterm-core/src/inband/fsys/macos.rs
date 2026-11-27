use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

const RENAME_EXCL: libc::c_uint = 0x0000_0004;

unsafe extern "C" {
    fn renamex_np(
        from: *const libc::c_char,
        to: *const libc::c_char,
        flags: libc::c_uint,
    ) -> libc::c_int;
}

/// `renamex_np(RENAME_EXCL)`: atomic, fails if `to` exists. A filesystem that does not support it
/// gives `Unsupported`.
pub(in crate::inband) fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    let f = CString::new(from.as_os_str().as_bytes())
        .map_err(|_| io::Error::other("a path contains a NUL byte"))?;
    let t = CString::new(to.as_os_str().as_bytes())
        .map_err(|_| io::Error::other("a path contains a NUL byte"))?;
    // SAFETY: both pointers are valid NUL-terminated strings that outlive the call.
    let r = unsafe { renamex_np(f.as_ptr(), t.as_ptr(), RENAME_EXCL) };
    if r == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::ENOTSUP | libc::EINVAL | libc::ENOSYS) => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this filesystem cannot publish a file without replacing (no hard links, no no-replace rename)",
        )),
        _ => Err(e),
    }
}
