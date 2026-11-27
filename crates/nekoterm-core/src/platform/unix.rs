//! Unix half of the platform seam.

use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

pub(super) fn user_name() -> Option<String> {
    for var in ["USER", "LOGNAME"] {
        if let Ok(u) = std::env::var(var)
            && !u.is_empty()
        {
            return Some(u);
        }
    }
    // SAFETY: getuid never fails.
    let uid = unsafe { libc::getuid() };
    // SAFETY: getpwuid returns null or a pointer to static storage that we copy out of immediately.
    unsafe {
        let pw = libc::getpwuid(uid);
        if !pw.is_null() && !(*pw).pw_name.is_null() {
            return Some(
                std::ffi::CStr::from_ptr((*pw).pw_name)
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
    None
}

/// Unix has no fallback: the environment decides (see `platform::home_dir`).
pub(super) fn home_fallback() -> Option<std::path::PathBuf> {
    None
}

pub(super) fn private_file(opts: &mut std::fs::OpenOptions) -> &mut std::fs::OpenOptions {
    opts.mode(0o600)
}

pub(super) fn restrict_dir(path: &Path) {
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
}

/// Can other accounts list or read this directory (group or world access bits set)?
pub(super) fn dir_is_shared(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.mode() & 0o077 != 0)
}

/// Show a folder in the system file manager (`open` on macOS, `xdg-open` elsewhere).
pub(super) fn open_in_file_manager(dir: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    let prog = "open";
    #[cfg(not(target_os = "macos"))]
    let prog = "xdg-open";
    std::process::Command::new(prog)
        .arg(dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
}

pub(super) fn copy_permissions(
    reference: &std::fs::Metadata,
    file: &std::fs::File,
) -> std::io::Result<()> {
    file.set_permissions(std::fs::Permissions::from_mode(reference.mode() & 0o7777))
}

/// Windows needs a job object to make a ProxyCommand's whole process tree die with the
/// connection; on Unix `kill_on_drop` is the existing behaviour.
#[cfg(feature = "ssh")]
pub(crate) struct ChildGuard;

#[cfg(feature = "ssh")]
pub(super) fn guard_child(_child: &tokio::process::Child) -> Result<ChildGuard, String> {
    Ok(ChildGuard)
}

#[cfg(feature = "ssh")]
pub(super) fn shell_command(line: &str) -> Result<tokio::process::Command, String> {
    let mut c = tokio::process::Command::new("sh");
    c.arg("-c").arg(line);
    Ok(c)
}
