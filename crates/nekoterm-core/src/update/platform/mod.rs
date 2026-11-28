//! What differs per operating system in the update code, behind one seam: one backend per OS
//! (`unix.rs`, `windows.rs`), no `cfg` anywhere else in `update/`.
//!
//! * how the downloaded file is opened and sealed (owner-only; on Windows no other process may
//!   write it while it is open, and it stays renameable);
//! * whether this build can run an installer at all, and how it is started.
//!
//! Linux and macOS have no package to install yet: [`installer_supported`] is false there. On
//! Windows it is true only for an *installed* build (the setup's `uninstall.exe` and
//! `install-manifest.txt` sit next to the running exe); the portable exe has neither, and is
//! treated like Linux (a notice with the releases page, no Install button).

use std::fs::OpenOptions;
use std::io;
use std::path::Path;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as os;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as os;

/// Make `opts` create the download file new (never an existing file), readable and writable by
/// the owner only, and (Windows) closed to other writers while it is open.
pub fn configure_download_file(opts: &mut OpenOptions) {
    opts.read(true).write(true).create_new(true);
    crate::platform::private_file(opts);
    os::configure_download_file(opts);
}

/// Make `opts` open the finished file read-only, closed to other writers while it is open (Windows).
pub fn configure_sealed(opts: &mut OpenOptions) {
    opts.read(true);
    os::configure_sealed(opts);
}

/// The file is verified: take away write permission before it gets its final name.
pub fn seal_file(path: &Path) -> io::Result<()> {
    os::seal_file(path)
}

/// Test builds only (`update-test-hooks`): where `start_installer` writes the path instead of running
/// anything (`NEKOTERM_UPDATE_TEST_INSTALLER_LOG`). Setting it also makes `installer_supported` true,
/// so the end-to-end script can drive the Install path on Linux.
#[cfg(feature = "update-test-hooks")]
fn test_installer_log() -> Option<std::path::PathBuf> {
    std::env::var_os("NEKOTERM_UPDATE_TEST_INSTALLER_LOG")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
}

/// Can this build run a downloaded installer?
pub fn installer_supported() -> bool {
    #[cfg(feature = "update-test-hooks")]
    if test_installer_log().is_some() {
        return true;
    }
    os::installer_supported()
}

/// Where the installer writes its log, for the "the update was not installed" notice (Windows only).
pub fn installer_log_hint() -> Option<&'static str> {
    os::installer_log_hint()
}

/// Start the verified installer. The caller then quits the app through its normal quit path.
///
/// **Not run on Windows** (see the crate README): compiled for both Windows targets only.
pub fn start_installer(path: &Path) -> io::Result<()> {
    #[cfg(feature = "update-test-hooks")]
    if let Some(log) = test_installer_log() {
        use std::io::Write;
        let mut f = OpenOptions::new().create(true).append(true).open(log)?;
        return writeln!(f, "{}", path.display());
    }
    os::start_installer(path)
}
