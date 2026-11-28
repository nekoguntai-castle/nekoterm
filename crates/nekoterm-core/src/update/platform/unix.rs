//! Linux and macOS: no installer yet.

use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

pub(super) fn configure_download_file(_opts: &mut OpenOptions) {}

pub(super) fn configure_sealed(_opts: &mut OpenOptions) {}

pub(super) fn seal_file(path: &Path) -> io::Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o400))
}

pub(super) fn installer_supported() -> bool {
    false
}

pub(super) fn installer_log_hint() -> Option<&'static str> {
    None
}

pub(super) fn start_installer(_path: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "there is no installer for this system yet",
    ))
}
