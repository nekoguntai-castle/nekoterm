//! Linux: staged `.tar.gz` extraction and atomic replacement for user-writable installs.

use super::unix_plan::{
    LINUX_LOG_HINT, extract_linux_update_tarball, linux_install_target, linux_updater_args,
};
use std::fs::OpenOptions;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub(super) fn configure_download_file(_opts: &mut OpenOptions) {}

pub(super) fn configure_sealed(_opts: &mut OpenOptions) {}

pub(super) fn seal_file(path: &Path) -> io::Result<()> {
    super::unix_seal_file(path)
}

fn installed_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe_meta = std::fs::symlink_metadata(&exe).ok()?;
    if !exe_meta.file_type().is_file() {
        return None;
    }
    let dir = exe.parent()?;
    let manifest_exists = std::fs::symlink_metadata(dir.join("install-manifest.txt"))
        .is_ok_and(|m| m.file_type().is_file());
    let is_flatpak = Path::new("/.flatpak-info").exists();
    let dir_writable = super::unix_path_writable(dir) && super::unix_path_writable(&exe);
    linux_install_target(&exe, manifest_exists, dir_writable, is_flatpak)
}

pub(super) fn installer_supported() -> bool {
    installed_dir().is_some()
}

pub(super) fn installer_log_hint() -> Option<&'static str> {
    Some(LINUX_LOG_HINT)
}

fn log_path() -> PathBuf {
    if let Some(state) = std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(state);
        if p.is_absolute() {
            return p.join("nekoterm").join("update.log");
        }
    }
    crate::platform::home_dir()
        .map(|h| {
            h.join(".local")
                .join("state")
                .join("nekoterm")
                .join("update.log")
        })
        .unwrap_or_else(|| std::env::temp_dir().join("nekoterm-update.log"))
}

pub(super) fn start_installer(tarball_path: &Path) -> io::Result<()> {
    let invalid = |why: String| io::Error::new(io::ErrorKind::InvalidInput, why);
    if !tarball_path.is_absolute() || tarball_path.as_os_str().as_bytes().contains(&0) {
        return Err(invalid(
            "the archive path must be a clean absolute path".into(),
        ));
    }
    let meta = std::fs::symlink_metadata(tarball_path)?;
    if !meta.file_type().is_file() {
        return Err(invalid("the archive path is not a regular file".into()));
    }
    let install_dir = installed_dir().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "this NekoTerm installation cannot be updated in place",
        )
    })?;
    let pid = std::process::id();
    let staged_dir = install_dir.join(format!(".nekoterm-update-{pid}"));
    extract_linux_update_tarball(tarball_path, &staged_dir)?;

    let args = match linux_updater_args(&staged_dir, &install_dir, pid, tarball_path, &log_path()) {
        Ok(a) => a,
        Err(why) => {
            let _ = std::fs::remove_dir_all(&staged_dir);
            return Err(invalid(why));
        }
    };
    let mut cmd = Command::new("/bin/sh");
    cmd.args(args);
    if let Err(e) = super::spawn_detached_updater(&mut cmd) {
        let _ = std::fs::remove_dir_all(&staged_dir);
        return Err(e);
    }
    Ok(())
}
