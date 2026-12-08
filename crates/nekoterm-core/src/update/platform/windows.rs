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
/// the size is asked first, so a long path is read whole instead of being taken for "no entry",
/// and a value that grows in between is read again (see [`super::read_sized_utf16`]).
fn install_location_at(key: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
    let (key, value) = (wide(key), wide("InstallLocation"));
    let buf = super::read_sized_utf16(|buf, size| {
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
    })?;
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..n])).filter(|s| !s.is_empty())
}

/// The `InstallLocation` as stored, if this is an installed build (the rule is
/// [`super::installed_rule`]); anything else is a portable exe.
fn installed_location() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    super::installed_rule(install_location_at(UNINSTALL_KEY), &exe)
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
    crate::platform::child_command(path)
        .args(args)
        .spawn()
        .map(|_child| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicU32, Ordering};
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_DWORD, REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE,
        REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteKeyW, RegSetValueExW,
    };

    /// Closes the registry handle on every path (a failed assert included).
    struct OpenKey(HKEY);

    impl Drop for OpenKey {
        fn drop(&mut self) {
            // SAFETY: the handle came from `RegCreateKeyExW` and is closed once.
            unsafe { RegCloseKey(self.0) };
        }
    }

    /// A throwaway key (never the real `NekoTerm` entry), deleted when dropped.
    struct TempKey(String);

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    impl TempKey {
        fn new(location: &str) -> TempKey {
            let data: Vec<u8> = wide(location)
                .iter()
                .flat_map(|c| c.to_le_bytes())
                .collect();
            TempKey::with_value(REG_SZ, &data)
        }

        /// A key whose `InstallLocation` has this registry type and these raw bytes.
        fn with_value(kind: u32, data: &[u8]) -> TempKey {
            let name = format!(
                r"Software\NekoTermTest-update-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            );
            let (k, v) = (wide(&name), wide("InstallLocation"));
            let mut h: HKEY = std::ptr::null_mut();
            // SAFETY: NUL-terminated names and a valid out pointer.
            let r = unsafe {
                RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    k.as_ptr(),
                    0,
                    std::ptr::null(),
                    REG_OPTION_NON_VOLATILE,
                    KEY_WRITE,
                    std::ptr::null(),
                    &mut h,
                    std::ptr::null_mut(),
                )
            };
            assert_eq!(r, 0, "could not create the test key");
            // Both guards exist before anything can fail: the handle is closed, then the key deleted.
            let guard = TempKey(name);
            let key = OpenKey(h);
            // SAFETY: a valid handle, a NUL-terminated name, and a byte count that matches `data`.
            let r = unsafe {
                RegSetValueExW(key.0, v.as_ptr(), 0, kind, data.as_ptr(), data.len() as u32)
            };
            assert_eq!(r, 0, "could not set the test value");
            guard
        }
    }

    impl Drop for TempKey {
        fn drop(&mut self) {
            let k = wide(&self.0);
            // SAFETY: NUL-terminated name.
            unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, k.as_ptr()) };
        }
    }

    fn utf16_bytes(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(|c| c.to_le_bytes()).collect()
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
    fn the_install_location_is_read_whatever_its_stored_shape() {
        // No terminating NUL stored: the OS adds one, the text is whole.
        let key = TempKey::with_value(REG_SZ, &utf16_bytes(r"C:\no\nul"));
        assert_eq!(install_location_at(&key.0), Some(r"C:\no\nul".to_string()));
        // Empty: with a NUL, and with no data at all.
        let key = TempKey::with_value(REG_SZ, &utf16_bytes("\0"));
        assert_eq!(install_location_at(&key.0), None);
        let key = TempKey::with_value(REG_SZ, &[]);
        assert_eq!(install_location_at(&key.0), None);
        // A number is not a folder.
        let key = TempKey::with_value(REG_DWORD, &1u32.to_le_bytes());
        assert_eq!(install_location_at(&key.0), None);
        // An expandable string comes back expanded (the flag asks for plain strings and the OS expands
        // them), so the rule below then sees a real folder, not "%...%".
        let key = TempKey::with_value(REG_EXPAND_SZ, &utf16_bytes("%SystemDrive%\\Programs\0"));
        let got = install_location_at(&key.0);
        let drive = std::env::var("SystemDrive").unwrap();
        assert_eq!(got, Some(format!(r"{drive}\Programs")));
    }

    #[test]
    fn an_entry_spelled_in_another_letter_case_is_found() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("NekoTerm");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("install-manifest.txt"), b"x").unwrap();
        let shouted = dir.to_string_lossy().to_uppercase();
        let key = TempKey::new(&shouted);
        let found =
            super::super::installed_rule(install_location_at(&key.0), &dir.join("nekoterm.exe"));
        assert_eq!(found, Some(shouted));
    }

    /// The sealed handle must let the installer start (it is run from that file) while nobody can
    /// write, rename or delete the file, which is what the verification relied on.
    #[test]
    fn a_held_file_can_be_started_but_not_replaced() {
        const SHARING_VIOLATION: i32 = 32;
        let t = tempfile::tempdir().unwrap();
        let exe = t.path().join("held.exe");
        std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
        let mut o = OpenOptions::new();
        super::super::configure_sealed(&mut o);
        let held = o.open(&exe).unwrap();
        let code = |e: io::Error| e.raw_os_error();
        let write = std::fs::OpenOptions::new().write(true).open(&exe);
        assert_eq!(
            write.map(|_| ()).map_err(code),
            Err(Some(SHARING_VIOLATION))
        );
        let del = std::fs::remove_file(&exe);
        assert_eq!(del.map_err(code), Err(Some(SHARING_VIOLATION)));
        let mv = std::fs::rename(&exe, t.path().join("moved.exe"));
        assert_eq!(mv.map_err(code), Err(Some(SHARING_VIOLATION)));
        let status = std::process::Command::new(&exe)
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .status()
            .expect("the held file could not be started");
        assert!(status.success());
        drop(held);
        // A scanner may hold a fresh exe for a moment after the handle is gone: retry for up to 2 s.
        let start = std::time::Instant::now();
        let mut f = loop {
            match std::fs::OpenOptions::new().write(true).open(&exe) {
                Ok(f) => break f,
                Err(e)
                    if e.raw_os_error() == Some(SHARING_VIOLATION)
                        && start.elapsed().as_secs() < 2 =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(e) => panic!("the file stayed locked after the handle was dropped: {e}"),
            }
        };
        f.write_all(b"x").unwrap();
    }
}
