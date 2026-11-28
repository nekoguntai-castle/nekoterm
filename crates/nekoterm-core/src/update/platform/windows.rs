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

/// `InstallLocation` of the uninstall entry at `key` (under HKCU), if the entry exists. Any length:
/// the size is asked first, so a long path is read whole instead of being taken for "no entry".
fn install_location_at(key: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
    let (key, value) = (wide(key), wide("InstallLocation"));
    let get = |buf: *mut u16, size: &mut u32| -> u32 {
        // SAFETY: both names are NUL-terminated, and the buffer (or null with size 0) agrees with `size`.
        unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buf.cast(),
                size,
            )
        }
    };
    let mut size = 0u32;
    if get(std::ptr::null_mut(), &mut size) != 0 || size == 0 || size > 64 * 1024 {
        return None;
    }
    let mut buf = vec![0u16; (size as usize).div_ceil(2)];
    if get(buf.as_mut_ptr(), &mut size) != 0 {
        return None;
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..n])).filter(|s| !s.is_empty())
}

/// The `InstallLocation` as stored, if this is an installed build (the rule is
/// [`super::installed_rule`]); anything else is a portable exe.
fn installed_location() -> Option<String> {
    let exe_dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    super::installed_rule(install_location_at(UNINSTALL_KEY), &exe_dir)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
        RegCreateKeyExW, RegDeleteKeyW, RegSetValueExW,
    };

    /// A throwaway key (never the real `NekoTerm` entry), deleted when dropped.
    struct TempKey(String);

    impl TempKey {
        fn new(location: &str) -> TempKey {
            let name = format!(
                r"Software\NekoTermTest-update-{}-{:p}",
                std::process::id(),
                &location
            );
            let (k, v) = (wide(&name), wide("InstallLocation"));
            let data = wide(location);
            let mut h: HKEY = std::ptr::null_mut();
            // SAFETY: NUL-terminated names, a valid out pointer, and a byte count that matches `data`.
            unsafe {
                let r = RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    k.as_ptr(),
                    0,
                    std::ptr::null(),
                    REG_OPTION_NON_VOLATILE,
                    KEY_WRITE,
                    std::ptr::null(),
                    &mut h,
                    std::ptr::null_mut(),
                );
                assert_eq!(r, 0, "could not create the test key");
                let r = RegSetValueExW(
                    h,
                    v.as_ptr(),
                    0,
                    REG_SZ,
                    data.as_ptr().cast(),
                    (data.len() * 2) as u32,
                );
                assert_eq!(r, 0, "could not set the test value");
                RegCloseKey(h);
            }
            TempKey(name)
        }
    }

    impl Drop for TempKey {
        fn drop(&mut self) {
            let k = wide(&self.0);
            // SAFETY: NUL-terminated name.
            unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, k.as_ptr()) };
        }
    }

    #[test]
    fn the_install_location_is_read_whole_whatever_its_length() {
        assert_eq!(
            install_location_at(r"Software\NekoTermTest-no-such-key"),
            None
        );
        for loc in [
            r"C:\Users\a b\AppData\Local\Programs\NekoTerm".to_string(),
            // Longer than the 1024 characters a fixed buffer used to hold.
            format!(r"C:\{}", "x".repeat(1500)),
        ] {
            let key = TempKey::new(&loc);
            assert_eq!(install_location_at(&key.0), Some(loc));
        }
    }

    #[test]
    fn an_installed_copy_is_found_by_the_entry_case_insensitively() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("NekoTerm");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("install-manifest.txt"), b"x").unwrap();
        let shouted = dir.to_string_lossy().to_uppercase();
        let key = TempKey::new(&shouted);
        let found = super::super::installed_rule(install_location_at(&key.0), &dir);
        assert_eq!(found, Some(shouted));
    }

    /// The sealed handle must let the installer start (it is run from that file) while nobody can
    /// write, rename or delete the file, which is what the verification relied on.
    #[test]
    fn a_held_file_can_be_started_but_not_replaced() {
        let t = tempfile::tempdir().unwrap();
        let exe = t.path().join("held.exe");
        std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
        let mut o = OpenOptions::new();
        super::super::configure_sealed(&mut o);
        let held = o.open(&exe).unwrap();
        assert!(std::fs::OpenOptions::new().write(true).open(&exe).is_err());
        assert!(std::fs::remove_file(&exe).is_err());
        assert!(std::fs::rename(&exe, t.path().join("moved.exe")).is_err());
        let status = std::process::Command::new(&exe)
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .status()
            .expect("the held file could not be started");
        assert!(status.success());
        drop(held);
        let mut f = std::fs::OpenOptions::new().write(true).open(&exe).unwrap();
        f.write_all(b"x").unwrap();
    }
}
