//! Unix shell discovery: `$SHELL` and `/etc/shells`, else `/bin/bash`.

use super::{ShellKind, ShellProfile, discover_unix_with};
use std::ffi::CString;
use std::path::Path;

pub(super) fn fallback_profile() -> ShellProfile {
    profile("/bin/bash".into())
}

fn profile(exec: String) -> ShellProfile {
    let name = exec
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("shell")
        .to_string();
    ShellProfile {
        id: "shell".into(),
        name,
        exec,
        args: Vec::new(),
        kind: ShellKind::Posix,
    }
}

fn is_executable(path: &str) -> bool {
    let p = Path::new(path);
    if !p.is_file() {
        return false;
    }
    let Ok(c) = CString::new(path) else {
        return false;
    };
    // SAFETY: valid NUL-terminated path string.
    unsafe { libc::access(c.as_ptr(), libc::X_OK) == 0 }
}

const MAX_ETC_SHELLS_BYTES: u64 = 64 * 1024;

pub(super) fn read_etc_shells(path: &Path) -> Option<String> {
    use std::io::Read;
    let f = std::fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    f.take(MAX_ETC_SHELLS_BYTES).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

pub(super) fn discover() -> Vec<ShellProfile> {
    let shell_env = std::env::var("SHELL").ok();
    let etc_shells = read_etc_shells(Path::new("/etc/shells"));
    discover_unix_with(
        shell_env.as_deref(),
        etc_shells.as_deref(),
        &is_executable,
        &|p| std::fs::canonicalize(p).ok(),
    )
}

pub(super) fn default_profile() -> ShellProfile {
    match std::env::var("SHELL") {
        Ok(s) if !s.trim().is_empty() && !s.chars().any(char::is_control) => {
            profile(s.trim().to_string())
        }
        _ => fallback_profile(),
    }
}
