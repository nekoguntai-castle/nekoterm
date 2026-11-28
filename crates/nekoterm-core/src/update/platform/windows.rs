//! Windows: the setup exe. **Compiled for both Windows targets, not run on Windows.**

use std::fs::OpenOptions;
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;

const FILE_SHARE_READ: u32 = 0x1;
const FILE_SHARE_DELETE: u32 = 0x4;

/// The part file while it is written: others may read it and it may be renamed, nobody else may write it.
pub(super) fn configure_download_file(opts: &mut OpenOptions) {
    opts.share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE);
}

/// The verified handle: others may read the file, nobody may write, rename or delete it while the
/// handle is held (no `FILE_SHARE_WRITE`, no `FILE_SHARE_DELETE`).
pub(super) fn configure_sealed(opts: &mut OpenOptions) {
    opts.share_mode(FILE_SHARE_READ);
}

/// Nothing to do: the owner-only access list was set when the file was created, and a read-only
/// attribute would only make the clean-up fail.
pub(super) fn seal_file(_path: &Path) -> io::Result<()> {
    Ok(())
}

const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\NekoTerm";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// `InstallLocation` of the per-user uninstall entry the setup writes, if the entry exists.
fn install_location() -> Option<String> {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
    let mut buf = [0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    let (key, value) = (wide(UNINSTALL_KEY), wide("InstallLocation"));
    // SAFETY: both names are NUL-terminated, and the buffer and its size agree.
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if r != 0 {
        return None;
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..n])).filter(|s| !s.is_empty())
}

/// The `InstallLocation` as stored, if this is an installed build: the uninstall entry exists, its
/// `InstallLocation` is the folder of the running exe (canonical paths, case-insensitive) and
/// `install-manifest.txt` is in that folder. Anything else is a portable exe.
fn installed_location() -> Option<String> {
    let loc = install_location()?;
    let exe_dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let exe_dir = std::fs::canonicalize(exe_dir).ok()?;
    let loc_canon = std::fs::canonicalize(&loc).ok()?;
    if !super::same_folder_text(&exe_dir.to_string_lossy(), &loc_canon.to_string_lossy()) {
        return None;
    }
    exe_dir
        .join("install-manifest.txt")
        .is_file()
        .then_some(loc)
}

pub(super) fn installer_supported() -> bool {
    installed_location().is_some()
}

pub(super) fn installer_log_hint() -> Option<&'static str> {
    Some(r"%TEMP%\NekoTerm-Setup.log")
}

/// Start the setup exe silently into the folder NekoTerm is installed in, waiting for this process
/// to exit and relaunching the app afterwards: `/S /dir=<InstallLocation> /waitpid=<this pid>
/// /relaunch`, passed as an argument list (never one string). The setup gives up after 60 s of
/// waiting, so the caller starts it only once the app is certain to quit (after every question).
/// Setup exit codes (the app has quit by then and cannot read them): 0 done, 1 update failed (the old
/// version is relaunched), 2 bad command line, 3 NekoTerm still running, 4 timed out waiting for the pid.
pub(super) fn start_installer(path: &Path) -> io::Result<()> {
    let invalid = |why: String| io::Error::new(io::ErrorKind::InvalidInput, why);
    let loc = installed_location()
        .ok_or_else(|| invalid("this NekoTerm is not an installed one".to_string()))?;
    let args = super::installer_args(&loc, std::process::id()).map_err(invalid)?;
    std::process::Command::new(path)
        .args(args)
        .spawn()
        .map(|_child| ())
}
