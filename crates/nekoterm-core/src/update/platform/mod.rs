//! What differs per operating system in the update code, behind one seam: one backend per OS
//! (`windows.rs`, `macos.rs`, `linux.rs`, `unix_other.rs`), no `cfg` anywhere else in `update/`.
//!
//! * how the downloaded file is opened and sealed (owner-only; on Windows no other process may
//!   write it while it is open, and it stays renameable);
//! * whether this build can run an installer/updater in place, and how it is started:
//!   * Windows: installed copies (per-user uninstall registry entry matching the exe folder +
//!     `install-manifest.txt`) launch `NekoTerm-Setup-<version>-<arch>.exe`.
//!   * macOS: user-writable `NekoTerm.app` bundles outside `/Volumes/` and `/AppTranslocation/`
//!     mount and swap from the verified `.dmg`.
//!   * Linux: user-writable installs with `install-manifest.txt` next to `nekoterm` (outside
//!     system directories and Flatpak) stage and swap from the verified `.tar.gz`.
//!   * Other Unix / portable builds: notice-only (`installer_supported` is false).

use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io;
use std::path::Path;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as os;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as os;
#[cfg(all(unix, not(target_os = "macos"), not(target_os = "linux")))]
mod unix_other;
#[cfg(all(unix, not(target_os = "macos"), not(target_os = "linux")))]
use unix_other as os;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as os;

mod unix_plan;

#[cfg(unix)]
pub(super) fn unix_seal_file(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o400))
}

#[cfg(all(unix, any(target_os = "macos", target_os = "linux")))]
pub(super) fn unix_path_writable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(cstr) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `cstr` is a NUL-terminated path buffer.
    unsafe { libc::access(cstr.as_ptr(), libc::W_OK) == 0 }
}

#[cfg(all(unix, any(target_os = "macos", target_os = "linux")))]
pub(super) fn spawn_detached_updater(cmd: &mut std::process::Command) -> io::Result<()> {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: `libc::setsid()` is async-signal-safe and detaches the updater into its own session
    // before `/bin/sh` execs so it survives NekoTerm's exit.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    let _ = std::thread::Builder::new()
        .name("nekoterm-update-reap".into())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(())
}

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

/// Where the installer/updater writes its log, for the "the update was not installed" notice.
pub fn installer_log_hint() -> Option<&'static str> {
    os::installer_log_hint()
}

/// Start the verified installer or detached updater. The caller then quits the app through its
/// normal quit path.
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
/// `InstallLocation` of the per-user uninstall entry (None when there is no entry) and `exe` the
/// path of the running exe. Installed means: the entry exists and is an absolute path (a relative
/// one such as `.` would be taken for the current folder), its folder is the exe's folder (both
/// canonical, compared without regard to case), the exe is called `nekoterm.exe` (a portable exe
/// dropped into the install folder is still a portable exe; an update would replace the installed
/// one beside it) and `install-manifest.txt` is in that folder. Returns the location as stored
/// (what `/dir=` gets), else None (a portable exe).
#[cfg_attr(not(windows), allow(dead_code))] // run on Windows; unit-tested everywhere
pub(crate) fn installed_rule(location: Option<String>, exe: &Path) -> Option<String> {
    let loc = location.filter(|l| !l.is_empty())?;
    // The platform's own notion of absolute, and on Windows also the stricter one the setup is given.
    if !Path::new(&loc).is_absolute() || (cfg!(windows) && !is_absolute_windows_path(&loc)) {
        return None;
    }
    let named_right = exe
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("nekoterm.exe"));
    if !named_right {
        return None;
    }
    let exe_dir = std::fs::canonicalize(exe.parent()?).ok()?;
    let loc_canon = std::fs::canonicalize(&loc).ok()?;
    if !same_folder_text(&exe_dir.to_string_lossy(), &loc_canon.to_string_lossy()) {
        return None;
    }
    exe_dir
        .join("install-manifest.txt")
        .is_file()
        .then_some(loc)
}

/// Read a registry string whose length may change between asking for it and reading it.
/// `get(buf, size)` is one call of the OS (`RegGetValueW`): `size` is in bytes (the buffer's on
/// input, what is needed or was written on output) and the result is the OS status (0 done, 234
/// `ERROR_MORE_DATA`). The size is asked first; when the value grew in between, the read is
/// repeated with the new size, three reads at most. The result still holds the terminating NUL.
#[cfg_attr(not(windows), allow(dead_code))] // run on Windows; unit-tested everywhere
pub(crate) fn read_sized_utf16(mut get: impl FnMut(*mut u16, &mut u32) -> u32) -> Option<Vec<u16>> {
    const ERROR_MORE_DATA: u32 = 234;
    let mut size = 0u32;
    if get(std::ptr::null_mut(), &mut size) != 0 {
        return None;
    }
    for _ in 0..3 {
        if size == 0 || size > 64 * 1024 {
            return None;
        }
        let mut buf = vec![0u16; (size as usize).div_ceil(2)];
        let mut got = (buf.len() * 2) as u32;
        match get(buf.as_mut_ptr(), &mut got) {
            0 => return Some(buf),
            ERROR_MORE_DATA => size = got,
            _ => return None,
        }
    }
    None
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
        let exe = dir.join("nekoterm.exe");
        let loc = Some(dir.to_string_lossy().into_owned());
        // No manifest: portable, even with an entry that names this folder.
        assert_eq!(installed_rule(loc.clone(), &exe), None);
        std::fs::write(dir.join("install-manifest.txt"), b"x").unwrap();
        assert_eq!(installed_rule(loc.clone(), &exe), loc);
        // No entry, an empty entry, or an entry for another folder: portable.
        assert_eq!(installed_rule(None, &exe), None);
        assert_eq!(installed_rule(Some(String::new()), &exe), None);
        assert_eq!(
            installed_rule(loc.clone(), &other.join("nekoterm.exe")),
            None
        );
        let gone = t.path().join("gone").to_string_lossy().into_owned();
        assert_eq!(installed_rule(Some(gone), &exe), None);
        // A manifest that is a folder is not a manifest.
        std::fs::remove_file(dir.join("install-manifest.txt")).unwrap();
        std::fs::create_dir(dir.join("install-manifest.txt")).unwrap();
        assert_eq!(installed_rule(loc, &exe), None);
    }

    /// `InstallLocation` is whatever the registry holds. A relative value such as `.` would
    /// canonicalize to the current folder, which can be the exe's folder by chance.
    #[test]
    fn a_relative_install_location_is_not_an_installed_copy() {
        // A folder under the current directory, so that a relative name reaches it.
        let t = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        std::fs::write(t.path().join("install-manifest.txt"), b"x").unwrap();
        let exe = t.path().join("nekoterm.exe");
        let name = t.path().file_name().unwrap().to_string_lossy().into_owned();
        // The same folder under its absolute name is an installed copy ...
        let abs = t.path().to_string_lossy().into_owned();
        assert_eq!(installed_rule(Some(abs.clone()), &exe), Some(abs));
        // ... but named relative to the current directory it is not, whatever it would resolve to.
        for rel in [name.clone(), format!(r".\{name}"), format!("./{name}")] {
            assert_eq!(installed_rule(Some(rel.clone()), &exe), None, "{rel}");
        }
        assert_eq!(installed_rule(Some(".".into()), &exe), None);
        assert_eq!(installed_rule(Some("..".into()), &exe), None);
    }

    /// A portable exe copied into the install folder is not the installed exe: updating it
    /// would run the setup over the real install, which is then left running and replaced.
    #[test]
    fn only_a_file_called_nekoterm_exe_counts_as_the_installed_copy() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("NekoTerm");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("install-manifest.txt"), b"x").unwrap();
        let loc = Some(dir.to_string_lossy().into_owned());
        for name in ["nekoterm.exe", "NekoTerm.EXE", "NEKOTERM.exe"] {
            assert_eq!(installed_rule(loc.clone(), &dir.join(name)), loc, "{name}");
        }
        for name in [
            "NekoTerm-portable-0.1.0-arm64.exe",
            "nekoterm2.exe",
            "nekoterm.exe.bak",
            "nekoterm",
            "xnekoterm.exe",
        ] {
            assert_eq!(installed_rule(loc.clone(), &dir.join(name)), None, "{name}");
        }
        assert_eq!(installed_rule(loc, Path::new("")), None);
    }

    /// An entry spelled in another letter case still names the folder: the rule compares the
    /// canonical forms without regard to case (and returns the entry as stored). It does not
    /// itself prove case-insensitivity of the file system: on Windows `canonicalize` already
    /// returns the on-disk spelling, so this checks that the comparison does not trip on it.
    #[test]
    fn an_entry_spelled_in_another_letter_case_names_the_same_folder() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("NekoTerm");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("install-manifest.txt"), b"x").unwrap();
        if std::fs::canonicalize(dir.to_string_lossy().to_uppercase()).is_err() {
            return; // a case-sensitive file system: the upper-case spelling is another folder
        }
        let shouted = dir.to_string_lossy().to_uppercase();
        let found = installed_rule(Some(shouted.clone()), &dir.join("nekoterm.exe"));
        assert_eq!(found, Some(shouted));
    }

    #[test]
    fn a_registry_value_that_grows_between_the_size_and_the_read_is_read_again() {
        let text: Vec<u16> = "C:\\a long enough value\0".encode_utf16().collect();
        let mut calls = 0;
        // The size query says 4 bytes; the value then has grown to the full text.
        let got = read_sized_utf16(|buf, size| {
            calls += 1;
            if buf.is_null() {
                *size = 4;
                return 0;
            }
            let need = (text.len() * 2) as u32;
            if *size < need {
                *size = need;
                return 234;
            }
            // SAFETY: the buffer holds `*size` bytes (the caller sized it from our answer).
            unsafe { std::ptr::copy_nonoverlapping(text.as_ptr(), buf, text.len()) };
            *size = need;
            0
        });
        assert_eq!(got.as_deref(), Some(&text[..]));
        assert_eq!(calls, 3); // the size, the read that came back short, the read that fit

        // A value that keeps growing is given up after three reads, not followed forever.
        let mut reads = 0;
        let got = read_sized_utf16(|buf, size| {
            if buf.is_null() {
                *size = 2;
                return 0;
            }
            reads += 1;
            *size += 2;
            234
        });
        assert_eq!(got, None);
        assert_eq!(reads, 3);

        // Errors and absurd sizes are None; an exact fit needs no second read.
        assert_eq!(read_sized_utf16(|_, _| 2), None);
        assert_eq!(
            read_sized_utf16(|_, s| {
                *s = 1 << 20;
                0
            }),
            None
        );
        assert_eq!(
            read_sized_utf16(|b, s| {
                if b.is_null() {
                    *s = 2;
                    0
                } else {
                    5
                }
            }),
            None
        );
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
