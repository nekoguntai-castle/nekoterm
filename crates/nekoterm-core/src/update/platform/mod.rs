//! What differs per operating system in the update code, behind one seam: one backend per OS
//! (`unix.rs`, `windows.rs`), no `cfg` anywhere else in `update/`.
//!
//! * how the downloaded file is opened and sealed (owner-only; on Windows no other process may
//!   write it while it is open, and it stays renameable);
//! * whether this build can run an installer at all, and how it is started.
//!
//! Linux and macOS have no package to install yet: [`installer_supported`] is false there. On
//! Windows it is true only for an *installed* build: the per-user registry key
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\NekoTerm` exists, its `InstallLocation`
//! is the folder of the running `nekoterm.exe` (canonical paths, compared without regard to case)
//! and `install-manifest.txt` is in that folder. Anything else is portable and is treated like
//! Linux (a notice with the releases page, no Install button).

use std::ffi::OsString;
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
    if std::env::var_os("NEKOTERM_UPDATE_TEST_INSTALLER_FAIL").is_some() {
        return Err(io::Error::other("test: the installer was made to fail"));
    }
    #[cfg(feature = "update-test-hooks")]
    if let Some(log) = test_installer_log() {
        use std::io::Write;
        let mut f = OpenOptions::new().create(true).append(true).open(log)?;
        return writeln!(f, "{}", path.display());
    }
    os::start_installer(path)
}

/// The setup's argument list: `/S /dir=<InstallLocation> /waitpid=<pid> /relaunch`. One argument
/// per element (`/dir=<path>` is one argument, with no quotes added by hand: the OS layer quotes
/// what needs it). `install_location` must be an absolute Windows path.
#[cfg_attr(not(windows), allow(dead_code))] // run on Windows; unit-tested everywhere
pub(crate) fn installer_args(install_location: &str, pid: u32) -> Result<Vec<OsString>, String> {
    if !is_absolute_windows_path(install_location) {
        return Err("the install folder is not an absolute path".into());
    }
    if install_location.contains(['\0', '"', '\n', '\r']) {
        return Err("the install folder has a character that cannot be passed".into());
    }
    Ok(vec![
        OsString::from("/S"),
        OsString::from(format!("/dir={install_location}")),
        OsString::from(format!("/waitpid={pid}")),
        OsString::from("/relaunch"),
    ])
}

/// `C:\dir`, `C:/dir`, `\\server\share`, `\\?\C:\dir`: absolute. A drive letter alone (`C:`),
/// `C:dir` and any path without a root are not.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn is_absolute_windows_path(p: &str) -> bool {
    let p = p.strip_prefix(r"\\?\").unwrap_or(p);
    let b = p.as_bytes();
    let drive =
        b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/');
    let unc = p.starts_with(r"\\") && p.len() > 2 && !p[2..].starts_with('\\');
    drive || unc
}

/// Are two folder names (already canonical, as the OS spells them) the same folder? Case does not
/// matter, `/` and `\` are the same, a trailing separator and the `\\?\` prefix do not count.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn same_folder_text(a: &str, b: &str) -> bool {
    fn norm(s: &str) -> String {
        let s = s.strip_prefix(r"\\?\").unwrap_or(s).replace('/', "\\");
        let t = s.trim_end_matches('\\');
        // `C:\` keeps its separator: `C:` alone is a different thing.
        let t = if t.len() == 2 && t.ends_with(':') {
            s.as_str()
        } else {
            t
        };
        t.to_lowercase()
    }
    let (a, b) = (norm(a), norm(b));
    !a.is_empty() && a == b
}

/// The rule for "this is an installed copy", with its inputs given: `location` is the
/// `InstallLocation` of the per-user uninstall entry (None when there is no entry) and `exe_dir`
/// the folder of the running exe. Installed means: the entry exists, its folder is the exe's
/// folder (both canonical, compared without regard to case) and `install-manifest.txt` is in that
/// folder. Returns the location as stored (what `/dir=` gets), else None (a portable exe).
#[cfg_attr(not(windows), allow(dead_code))] // run on Windows; unit-tested everywhere
pub(crate) fn installed_rule(location: Option<String>, exe_dir: &Path) -> Option<String> {
    let loc = location.filter(|l| !l.is_empty())?;
    let exe_dir = std::fs::canonicalize(exe_dir).ok()?;
    let loc_canon = std::fs::canonicalize(&loc).ok()?;
    if !same_folder_text(&exe_dir.to_string_lossy(), &loc_canon.to_string_lossy()) {
        return None;
    }
    exe_dir
        .join("install-manifest.txt")
        .is_file()
        .then_some(loc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_setup_command_is_an_argument_list() {
        let a = installer_args(r"C:\Users\a b\AppData\Local\Programs\NekoTerm", 4242).unwrap();
        let a: Vec<String> = a.iter().map(|x| x.to_string_lossy().into_owned()).collect();
        assert_eq!(
            a,
            [
                "/S",
                r"/dir=C:\Users\a b\AppData\Local\Programs\NekoTerm",
                "/waitpid=4242",
                "/relaunch"
            ]
        );
        // The folder is one argument even with a space in it, and carries no quotes of ours.
        assert!(!a[1].contains('"'));
    }

    #[test]
    fn the_install_folder_must_be_absolute_and_plain() {
        for bad in [
            "",
            "NekoTerm",
            r"Programs\NekoTerm",
            "C:",
            "C:dir",
            r"\rooted",
            "./x",
            "C:\\a\"b",
            "C:\\a\nb",
            "C:\\a\0b",
        ] {
            assert!(installer_args(bad, 1).is_err(), "{bad:?}");
        }
        for ok in [r"C:\x", "d:/x", r"\\server\share\x", r"\\?\C:\x"] {
            assert!(installer_args(ok, 1).is_ok(), "{ok:?}");
        }
    }

    #[test]
    fn installed_means_entry_same_folder_and_manifest() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("NekoTerm");
        let other = t.path().join("Other");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let loc = Some(dir.to_string_lossy().into_owned());
        // No manifest: portable, even with an entry that names this folder.
        assert_eq!(installed_rule(loc.clone(), &dir), None);
        std::fs::write(dir.join("install-manifest.txt"), b"x").unwrap();
        assert_eq!(installed_rule(loc.clone(), &dir), loc);
        // No entry, an empty entry, or an entry for another folder: portable.
        assert_eq!(installed_rule(None, &dir), None);
        assert_eq!(installed_rule(Some(String::new()), &dir), None);
        assert_eq!(installed_rule(loc.clone(), &other), None);
        let gone = t.path().join("gone").to_string_lossy().into_owned();
        assert_eq!(installed_rule(Some(gone), &dir), None);
        // A manifest that is a folder is not a manifest.
        std::fs::remove_file(dir.join("install-manifest.txt")).unwrap();
        std::fs::create_dir(dir.join("install-manifest.txt")).unwrap();
        assert_eq!(installed_rule(loc, &dir), None);
    }

    #[test]
    fn folders_compare_without_case_prefix_or_trailing_separator() {
        assert!(same_folder_text(
            r"C:\Users\Me\NekoTerm",
            r"c:\users\me\nekoterm"
        ));
        assert!(same_folder_text(
            r"\\?\C:\Users\Me\NekoTerm",
            r"C:\Users\Me\NekoTerm\"
        ));
        assert!(same_folder_text(
            "C:/Users/Me/NekoTerm",
            r"C:\Users\Me\NekoTerm"
        ));
        assert!(same_folder_text(r"C:\", r"\\?\c:\"));
        assert!(!same_folder_text(
            r"C:\Users\Me\NekoTerm",
            r"C:\Users\Me\NekoTerm2"
        ));
        assert!(!same_folder_text(r"C:\Users\Me\NekoTerm", r"C:\Users\Me"));
        assert!(!same_folder_text(r"C:\", "C:"));
        assert!(!same_folder_text("", ""));
        assert!(!same_folder_text(r"C:\a", r"D:\a"));
    }
}
