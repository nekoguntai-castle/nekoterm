//! Unix half of the platform seam.

use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

pub(super) fn user_name() -> Option<String> {
    for var in ["USER", "LOGNAME"] {
        if let Ok(u) = std::env::var(var)
            && !u.is_empty()
        {
            return Some(u);
        }
    }
    // SAFETY: getuid never fails.
    let uid = unsafe { libc::getuid() };
    // SAFETY: getpwuid returns null or a pointer to static storage that we copy out of immediately.
    unsafe {
        let pw = libc::getpwuid(uid);
        if !pw.is_null() && !(*pw).pw_name.is_null() {
            return Some(
                std::ffi::CStr::from_ptr((*pw).pw_name)
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
    None
}

/// Linux: `/proc/<pid>/stat` names the terminal's foreground process group (field 8, `tpgid`),
/// and `/proc/<that>/cwd` is its directory. A group whose leader has gone is looked up as the
/// shell. Other Unix systems have no `/proc` to ask.
#[cfg(target_os = "linux")]
pub(super) fn foreground(shell_pid: u32) -> Option<super::Foreground> {
    let stat = std::fs::read_to_string(format!("/proc/{shell_pid}/stat")).ok()?;
    // No terminal (tpgid -1) or none known: the shell is all there is.
    let group = foreground_group_of(&stat)
        .filter(|p| *p > 0)
        .unwrap_or(shell_pid);
    let cwd = std::fs::read_link(format!("/proc/{group}/cwd"))
        .ok()
        .or_else(|| std::fs::read_link(format!("/proc/{shell_pid}/cwd")).ok())
        .filter(|p| p.is_absolute())?;
    Some(super::Foreground {
        group,
        shell_is_foreground: group == shell_pid,
        cwd: super::OsDir::from_os(cwd),
    })
}

#[cfg(target_os = "linux")]
pub(super) fn foreground_group(shell_pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{shell_pid}/stat")).ok()?;
    foreground_group_of(&stat).filter(|p| *p > 0)
}

#[cfg(not(target_os = "linux"))]
pub(super) fn foreground(_shell_pid: u32) -> Option<super::Foreground> {
    None
}

#[cfg(not(target_os = "linux"))]
pub(super) fn foreground_group(_shell_pid: u32) -> Option<u32> {
    None
}

/// `tpgid` out of the text of `/proc/<pid>/stat`: the fields after the command name (which is in
/// parentheses and can hold spaces and parentheses itself, so the last `)` is the end of it) are
/// state, ppid, pgrp, session, tty_nr, tpgid.
#[cfg(target_os = "linux")]
fn foreground_group_of(stat: &str) -> Option<u32> {
    let after = stat.get(stat.rfind(')')? + 1..)?;
    let tpgid: i64 = after.split_whitespace().nth(5)?.parse().ok()?;
    u32::try_from(tpgid).ok()
}

#[cfg(all(test, target_os = "linux"))]
mod proc_tests {
    use super::*;

    #[test]
    fn the_foreground_group_is_read_past_a_command_name_with_spaces_and_parentheses() {
        let stat = "123 (a) b (c) S 1 123 123 34816 4242 4194560 1 0";
        assert_eq!(foreground_group_of(stat), Some(4242));
        assert_eq!(foreground_group_of("123 (x) S 1 123 123 0 -1 0"), None);
        assert_eq!(foreground_group_of("garbage"), None);
    }

    #[test]
    fn a_process_without_a_terminal_answers_with_its_own_directory() {
        let f = foreground(std::process::id()).expect("own process");
        assert!(f.shell_is_foreground || f.group != std::process::id());
        assert!(f.cwd.as_path().is_absolute());
    }

    #[test]
    fn a_pid_that_does_not_exist_has_no_directory() {
        assert_eq!(foreground(u32::MAX - 1), None);
        assert_eq!(foreground_group(u32::MAX - 1), None);
    }
}

/// Unix has no fallback: the environment decides (see `platform::home_dir`).
pub(super) fn home_fallback() -> Option<std::path::PathBuf> {
    None
}

pub(super) fn private_file(opts: &mut std::fs::OpenOptions) -> &mut std::fs::OpenOptions {
    opts.mode(0o600)
}

pub(super) fn restrict_dir(path: &Path) {
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
}

/// Can other accounts list or read this directory (group or world access bits set)?
pub(super) fn dir_is_shared(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.mode() & 0o077 != 0)
}

/// Show a folder in the system file manager (`open` on macOS, `xdg-open` elsewhere).
pub(super) fn open_in_file_manager(dir: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    let prog = "open";
    #[cfg(not(target_os = "macos"))]
    let prog = "xdg-open";
    std::process::Command::new(prog)
        .arg(dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
}

pub(super) fn copy_permissions(
    reference: &std::fs::Metadata,
    file: &std::fs::File,
) -> std::io::Result<()> {
    file.set_permissions(std::fs::Permissions::from_mode(reference.mode() & 0o7777))
}

/// Windows needs a job object to make a ProxyCommand's whole process tree die with the
/// connection; on Unix `kill_on_drop` is the existing behaviour.
#[cfg(feature = "ssh")]
pub(crate) struct ChildGuard;

#[cfg(feature = "ssh")]
pub(super) fn guard_child(_child: &tokio::process::Child) -> Result<ChildGuard, String> {
    Ok(ChildGuard)
}

#[cfg(feature = "ssh")]
pub(super) fn shell_command(line: &str) -> Result<tokio::process::Command, String> {
    let mut c = tokio::process::Command::new("sh");
    c.arg("-c").arg(line);
    Ok(c)
}

/// Local X server by display number: the abstract socket first (Linux, as libX11 does), then the
/// filesystem socket.
#[cfg(feature = "ssh")]
pub(super) async fn connect_local_x11(number: u32) -> std::io::Result<Box<dyn super::LocalIo>> {
    let path = format!("/tmp/.X11-unix/X{number}");
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::linux::net::SocketAddrExt;
        if let Ok(addr) = std::os::unix::net::SocketAddr::from_abstract_name(path.as_bytes())
            && let Ok(s) = std::os::unix::net::UnixStream::connect_addr(&addr)
        {
            s.set_nonblocking(true)?;
            return Ok(Box::new(tokio::net::UnixStream::from_std(s)?));
        }
    }
    connect_x11_socket(Path::new(&path)).await
}

#[cfg(feature = "ssh")]
pub(super) async fn connect_x11_socket(path: &Path) -> std::io::Result<Box<dyn super::LocalIo>> {
    Ok(Box::new(tokio::net::UnixStream::connect(path).await?))
}

/// Open for reading without waiting: a FIFO (or a device) at the path must not block the caller
/// in `open`.
#[cfg(feature = "ssh")]
pub(super) fn open_nonblocking(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
}

pub(super) fn hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is valid for its length; the last byte is never written, so the name is
    // NUL-terminated even when truncated.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len() - 1) };
    if rc != 0 {
        return None;
    }
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len() - 1);
    Some(String::from_utf8_lossy(&buf[..end]).into_owned())
}
