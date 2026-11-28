//! Windows: the setup exe. **Compiled for both Windows targets, not run on Windows.**

use std::fs::OpenOptions;
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;

const FILE_SHARE_READ: u32 = 0x1;
const FILE_SHARE_DELETE: u32 = 0x4;

/// Others may read the file and it may be renamed while open, but nobody else may write it.
pub(super) fn configure_download_file(opts: &mut OpenOptions) {
    opts.share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE);
}

pub(super) fn configure_sealed(opts: &mut OpenOptions) {
    opts.share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE);
}

/// Nothing to do: the owner-only access list was set when the file was created, and a read-only
/// attribute would only make the clean-up fail.
pub(super) fn seal_file(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// The setup puts `uninstall.exe` and `install-manifest.txt` next to the exe it installs
/// (`crates/nekoterm-setup/src/install.rs`). The portable exe has neither.
pub(super) fn installer_supported() -> bool {
    let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(Path::to_path_buf))
    else {
        return false;
    };
    dir.join("uninstall.exe").is_file() && dir.join("install-manifest.txt").is_file()
}

/// Start the setup exe with no arguments (its normal, visible wizard) and let go of it.
pub(super) fn start_installer(path: &Path) -> io::Result<()> {
    std::process::Command::new(path).spawn().map(|_child| ())
}
