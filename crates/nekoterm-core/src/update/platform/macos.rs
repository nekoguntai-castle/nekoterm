//! macOS: in-place `.app` bundle replacement from a verified `.dmg`.

use super::unix_plan::{MACOS_LOG_HINT, macos_app_bundle_for_exe, macos_updater_args};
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

fn installed_app_bundle() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let candidate = macos_app_bundle_for_exe(&exe, true, true)?;
    let meta = std::fs::symlink_metadata(&candidate).ok()?;
    if !meta.file_type().is_dir() {
        return None;
    }
    let parent = candidate.parent()?;
    let bundle_writable = super::unix_path_writable(&candidate);
    let parent_writable = super::unix_path_writable(parent);
    macos_app_bundle_for_exe(&exe, bundle_writable, parent_writable)
}

pub(super) fn installer_supported() -> bool {
    installed_app_bundle().is_some()
}

pub(super) fn installer_log_hint() -> Option<&'static str> {
    Some(MACOS_LOG_HINT)
}

fn log_path() -> PathBuf {
    crate::platform::home_dir()
        .map(|h| h.join("Library").join("Logs").join("NekoTerm-Update.log"))
        .unwrap_or_else(|| std::env::temp_dir().join("NekoTerm-Update.log"))
}

pub(super) fn start_installer(dmg_path: &Path) -> io::Result<()> {
    let invalid = |why: String| io::Error::new(io::ErrorKind::InvalidInput, why);
    if !dmg_path.is_absolute() || dmg_path.as_os_str().as_bytes().contains(&0) {
        return Err(invalid("the dmg path must be a clean absolute path".into()));
    }
    let meta = std::fs::symlink_metadata(dmg_path)?;
    if !meta.file_type().is_file() {
        return Err(invalid("the dmg path is not a regular file".into()));
    }
    let app_bundle = installed_app_bundle().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "this NekoTerm app bundle cannot be updated in place",
        )
    })?;
    let args = macos_updater_args(dmg_path, &app_bundle, std::process::id(), &log_path())
        .map_err(invalid)?;
    let mut cmd = Command::new("/bin/sh");
    cmd.args(args);
    super::spawn_detached_updater(&mut cmd)
}
