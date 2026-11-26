//! Windows shell discovery: the real environment, file system and `wsl.exe`
//! plugged into the pure rules in `super::discover_windows_with`.
//!
//! UNTESTED on Windows: verify that PowerShell 7 from the MSI and from the Store
//! are found, that `wsl.exe -l -q` is decoded (UTF-16LE) and does not hang or flash a
//! console window, and that WSL-less machines still get `cmd`.

use super::{ShellKind, ShellProfile, discover_windows_with};
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::time::Duration;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const WSL_TIMEOUT: Duration = Duration::from_secs(3);

pub(super) fn fallback_profile() -> ShellProfile {
    ShellProfile {
        id: "cmd".into(),
        name: "Command Prompt".into(),
        exec: "cmd.exe".into(),
        args: Vec::new(),
        kind: ShellKind::Cmd,
    }
}

/// `wsl.exe -l -q` with a timeout (a stopped WSL service can make it hang); None on any failure.
fn wsl_list(wsl_exe: &str) -> Option<Vec<u8>> {
    if !std::path::Path::new(wsl_exe).is_file() {
        return None;
    }
    let mut cmd = Command::new(wsl_exe);
    cmd.args(["-l", "-q"]).creation_flags(CREATE_NO_WINDOW);
    super::run_capture(cmd, WSL_TIMEOUT)
}

// std::env::var_os on Windows is already case-insensitive.
fn env(n: &str) -> Option<String> {
    std::env::var_os(n).and_then(|v| v.into_string().ok())
}

fn is_file(p: &str) -> bool {
    std::path::Path::new(p).is_file()
}

/// PowerShell 7, else Windows PowerShell, else cmd; no WSL probing.
pub(super) fn default_profile() -> ShellProfile {
    discover_windows_with(&env, &is_file, None)
        .into_iter()
        .next()
        .unwrap_or_else(fallback_profile)
}

pub(super) fn discover() -> Vec<ShellProfile> {
    let sysroot = env("SystemRoot")
        .or_else(|| env("windir"))
        .unwrap_or_else(|| r"C:\Windows".into());
    let wsl = wsl_list(&format!(
        r"{}\System32\wsl.exe",
        sysroot.trim_end_matches('\\')
    ));
    discover_windows_with(&env, &is_file, wsl.as_deref())
}
