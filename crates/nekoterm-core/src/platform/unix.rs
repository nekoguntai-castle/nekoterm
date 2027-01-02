//! Unix half of the platform seam.

use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

pub(super) fn system_locale() -> Option<String> {
    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(v) = std::env::var(var) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

pub(super) fn bell() {}

#[cfg(feature = "resilient")]
pub(super) fn quiet_udp(_socket: &std::net::UdpSocket) -> std::io::Result<()> {
    Ok(())
}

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
    lookup_passwd_name(uid)
}

/// Thread-safe `getpwuid_r` lookup for `uid`, growing the buffer on `ERANGE`.
fn lookup_passwd_name(uid: libc::uid_t) -> Option<String> {
    let mut cap = 1024usize;
    const MAX_CAP: usize = 64 * 1024;
    loop {
        let mut buf = vec![0u8; cap];
        let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: `pwd`, `buf`, and `result` are valid pointers with matching length `buf.len()`.
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                pwd.as_mut_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut result,
            )
        };
        if rc == 0 {
            if result.is_null() {
                return None;
            }
            // SAFETY: `getpwuid_r` populated `pwd` and pointed `pw_name` into `buf`.
            let pw_name = unsafe { (*result).pw_name };
            if pw_name.is_null() {
                return None;
            }
            // SAFETY: `pw_name` is a NUL-terminated C string living in `buf`.
            let s = unsafe { std::ffi::CStr::from_ptr(pw_name) }
                .to_string_lossy()
                .into_owned();
            return (!s.is_empty()).then_some(s);
        }
        if rc == libc::ERANGE && cap < MAX_CAP {
            cap = (cap * 2).min(MAX_CAP);
            continue;
        }
        return None;
    }
}

#[cfg(target_os = "macos")]
#[path = "macos_foreground.rs"]
mod macos_foreground;

/// Linux: `/proc/<pid>/stat` names the terminal's foreground process group (field 8, `tpgid`),
/// and `/proc/<that>/cwd` is its directory. A group whose leader has gone is looked up as the
/// shell. macOS uses `libproc` (`macos_foreground`). Other Unix systems have no source to ask.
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

#[cfg(target_os = "macos")]
pub(super) fn foreground(shell_pid: u32) -> Option<super::Foreground> {
    macos_foreground::foreground(shell_pid)
}

#[cfg(target_os = "macos")]
pub(super) fn foreground_group(shell_pid: u32) -> Option<u32> {
    macos_foreground::foreground_group(shell_pid)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn foreground(_shell_pid: u32) -> Option<super::Foreground> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn foreground_group(_shell_pid: u32) -> Option<u32> {
    None
}

/// See `platform::shell_in_foreground`.
#[cfg(not(target_os = "macos"))]
pub(super) fn shell_in_foreground(shell_pid: u32) -> Option<bool> {
    foreground(shell_pid).map(|f| f.shell_is_foreground)
}

#[cfg(target_os = "macos")]
pub(super) fn shell_in_foreground(shell_pid: u32) -> Option<bool> {
    macos_foreground::shell_in_foreground(shell_pid)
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

/// Linux: every live process whose session id is the shell's, other than the shell. A zombie does
/// not count (it only waits to be reaped).
#[cfg(target_os = "linux")]
pub(super) fn session_procs(shell_pid: u32) -> super::SessionProcs {
    use super::SessionProcs;
    let Ok(shell_stat) = std::fs::read_to_string(format!("/proc/{shell_pid}/stat")) else {
        return SessionProcs::Unknown;
    };
    let Some((_, session)) = stat_state_session(&shell_stat) else {
        return SessionProcs::Unknown;
    };
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return SessionProcs::Unknown;
    };
    let mut procs = Vec::new();
    for e in dir.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        // A process that ended between the listing and the read is simply gone.
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            && let Some((state, s)) = stat_state_session(&stat)
        {
            procs.push((pid, state, s));
        }
    }
    if others_in_session(shell_pid, session, &procs) {
        SessionProcs::Some
    } else {
        SessionProcs::None
    }
}

#[cfg(target_os = "macos")]
pub(super) fn session_procs(shell_pid: u32) -> super::SessionProcs {
    macos_foreground::session_procs(shell_pid)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn session_procs(_shell_pid: u32) -> super::SessionProcs {
    super::SessionProcs::Unknown
}

/// State letter and session id out of the text of `/proc/<pid>/stat` (the fields after the
/// command name are state, ppid, pgrp, session).
#[cfg(target_os = "linux")]
fn stat_state_session(stat: &str) -> Option<(char, u32)> {
    let after = stat.get(stat.rfind(')')? + 1..)?;
    let mut f = after.split_whitespace();
    let state = f.next()?.chars().next()?;
    let session: u32 = f.nth(2)?.parse().ok()?;
    Some((state, session))
}

/// Is there a live process other than `shell_pid` in `session`? `procs`: (pid, state, session).
#[cfg(target_os = "linux")]
fn others_in_session(shell_pid: u32, session: u32, procs: &[(u32, char, u32)]) -> bool {
    procs
        .iter()
        .any(|(pid, state, s)| *pid != shell_pid && *s == session && !matches!(state, 'Z' | 'X'))
}
#[cfg(all(test, target_os = "linux"))]
mod proc_tests {
    use super::*;

    #[test]
    fn the_state_and_session_are_read_past_a_command_name_with_parentheses() {
        let stat = "123 (a) b (c) S 1 123 777 34816 4242 4194560 1 0";
        assert_eq!(stat_state_session(stat), Some(('S', 777)));
        assert_eq!(stat_state_session("garbage"), None);
    }

    #[test]
    fn a_live_process_in_the_session_is_found_and_the_rest_is_not() {
        let shell = (10, 'S', 10);
        let alone = [shell, (99, 'S', 55), (98, 'R', 1)];
        assert!(
            !others_in_session(10, 10, &alone),
            "other sessions do not count"
        );
        let job = [shell, (11, 'S', 10)];
        assert!(others_in_session(10, 10, &job), "a background job counts");
        let zombie = [shell, (11, 'Z', 10)];
        assert!(
            !others_in_session(10, 10, &zombie),
            "a zombie waits to be reaped"
        );
    }

    #[test]
    fn the_session_of_a_real_process_is_looked_at() {
        use super::super::SessionProcs;
        assert_ne!(
            session_procs(u32::MAX - 1),
            SessionProcs::None,
            "no such process"
        );
        assert_ne!(session_procs(std::process::id()), SessionProcs::Unknown);
    }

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

/// The process umask: read without a race where the OS tells us (Linux), otherwise by the
/// classic set-and-restore, done once per process.
///
/// The set-and-restore leaves the umask at 077 for a moment, and a file another thread creates
/// in that moment gets the wrong mode. So it runs once, on first use, and the value is cached:
/// the umask is assumed constant for the life of the process (nothing in NekoTerm changes it,
/// and tests read it instead of setting it; `tests/test_env_scan.rs`).
pub(super) fn umask() -> u32 {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if let Ok(s) = std::fs::read_to_string("/proc/self/status")
        && let Some(v) = s.lines().find_map(|l| l.strip_prefix("Umask:"))
        && let Ok(m) = u32::from_str_radix(v.trim(), 8)
    {
        return m & 0o777;
    }
    static CACHED: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *CACHED.get_or_init(|| {
        // SAFETY: umask(2) cannot fail; the previous value is restored at once.
        let old = unsafe { libc::umask(0o077) };
        unsafe { libc::umask(old) };
        #[allow(clippy::useless_conversion)] // `mode_t` is 16 bits on macOS
        let old = u32::from(old);
        old & 0o777
    })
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

fn spawn_detached_and_reap(mut cmd: std::process::Command) -> std::io::Result<()> {
    let mut child = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    // Reap the launcher process so repeated invocations never accumulate zombies.
    let _ = std::thread::Builder::new()
        .name("open-fm-reap".into())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(())
}

/// The command that shows `dir` in the file manager. The AI API key is not passed on.
fn file_manager_command(dir: &Path) -> std::process::Command {
    #[cfg(target_os = "macos")]
    let prog = "open";
    #[cfg(not(target_os = "macos"))]
    let prog = "xdg-open";
    let arg = super::guard_dash_arg(dir);
    let mut cmd = crate::platform::child_command(prog);
    cmd.arg(&arg);
    cmd
}

/// Show a folder in the system file manager (`open` on macOS, `xdg-open` elsewhere).
pub(super) fn open_in_file_manager(dir: &Path) -> std::io::Result<()> {
    spawn_detached_and_reap(file_manager_command(dir))
}

/// The command that opens `path` in a text editor (`open -t` on macOS; safe GUI `$VISUAL`/`$EDITOR`
/// or `xdg-open` on Linux after extension filtering). The AI API key is not passed on.
#[cfg(target_os = "macos")]
fn editor_command_at(
    path: &Path,
    line: Option<u32>,
    col: Option<u32>,
) -> std::io::Result<std::process::Command> {
    let _ = (line, col);
    let arg = super::guard_dash_arg(path);
    let mut cmd = crate::platform::child_command("open");
    cmd.arg("-t");
    cmd.arg(&arg);
    Ok(cmd)
}

#[cfg(not(target_os = "macos"))]
fn editor_command_at(
    path: &Path,
    line: Option<u32>,
    col: Option<u32>,
) -> std::io::Result<std::process::Command> {
    let visual = std::env::var("VISUAL").ok();
    let editor = std::env::var("EDITOR").ok();
    editor_command_with_at(path, visual.as_deref(), editor.as_deref(), line, col)
}

/// Does the file have any executable permission bit? A desktop may run such a file instead of
/// showing it. A missing file counts as not executable.
#[cfg(not(target_os = "macos"))]
fn has_exec_bit(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(target_os = "macos"))]
fn file_name(p: &Path) -> &str {
    p.file_name().and_then(|n| n.to_str()).unwrap_or("")
}

/// [`editor_command_at`] for given `$VISUAL` and `$EDITOR` values.
#[cfg(not(target_os = "macos"))]
fn editor_command_with_at(
    path: &Path,
    visual: Option<&str>,
    editor: Option<&str>,
    line: Option<u32>,
    col: Option<u32>,
) -> std::io::Result<std::process::Command> {
    if let Some((prog, args)) = super::linux_editor_command(visual, editor) {
        let mut c = crate::platform::child_command(&prog);
        c.args(args);
        c.args(super::editor_location_args(&prog, path, line, col));
        Ok(c)
    } else if super::is_text_edit_name(file_name(path)) && !has_exec_bit(path) {
        let arg = super::guard_dash_arg(path);
        let mut c = crate::platform::child_command("xdg-open");
        c.arg(&arg);
        Ok(c)
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "No graphical editor is set ($VISUAL or $EDITOR), and the desktop might start this \
             kind of file instead of showing it. Set $VISUAL to an editor, or open the file by hand.",
        ))
    }
}

#[cfg(all(test, not(target_os = "macos")))]
fn editor_command_with(
    path: &Path,
    visual: Option<&str>,
    editor: Option<&str>,
) -> std::io::Result<std::process::Command> {
    editor_command_with_at(path, visual, editor, None, None)
}

/// Open a local file strictly in a text editor, optionally jumping to `line` / `col`.
pub(super) fn open_in_editor_at(
    path: &Path,
    line: Option<u32>,
    col: Option<u32>,
) -> std::io::Result<()> {
    let cmd = editor_command_at(path, line, col)?;
    let program = cmd.get_program().to_string_lossy().into_owned();
    spawn_detached_and_reap(cmd).map_err(|e| super::editor_start_error(&program, e))
}

fn cstr_path(p: &Path) -> std::io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(p.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains NUL"))
}

fn cvt_retry(mut f: impl FnMut() -> libc::c_int) -> std::io::Result<libc::c_int> {
    loop {
        let r = f();
        if r >= 0 {
            return Ok(r);
        }
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// True only when `from` and `to` resolve to the very same single-link directory entry (for
/// case-only or NFC/NFD-only renames on case-insensitive filesystems). Distinct hard links have
/// `nlink > 1` and return `false`.
fn allow_same_entry_case_rename(from: &Path, to: &Path) -> bool {
    let (Ok(a), Ok(b)) = (
        std::fs::symlink_metadata(from),
        std::fs::symlink_metadata(to),
    ) else {
        return false;
    };
    if a.dev() != b.dev() || a.ino() != b.ino() || a.is_dir() != b.is_dir() {
        return false;
    }
    if !a.is_dir() && a.nlink() != 1 {
        return false;
    }
    from.file_name() != to.file_name()
}

pub(super) fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    if from.as_os_str() == to.as_os_str() {
        return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists));
    }
    let a = cstr_path(from)?;
    let b = cstr_path(to)?;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let r = cvt_retry(|| unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                a.as_ptr(),
                libc::AT_FDCWD,
                b.as_ptr(),
                libc::RENAME_NOREPLACE,
            ) as libc::c_int
        });
        match r {
            Ok(_) => return Ok(()),
            Err(e) if e.raw_os_error() == Some(libc::EEXIST) => {
                if allow_same_entry_case_rename(from, to) {
                    cvt_retry(|| unsafe {
                        libc::renameat(libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr())
                    })?;
                    return Ok(());
                }
                return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists));
            }
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(libc::EINVAL | libc::ENOSYS | libc::ENOTSUP)
                ) => {}
            Err(e) => return Err(e),
        }
    }
    #[cfg(target_os = "macos")]
    {
        match cvt_retry(|| unsafe {
            libc::renameatx_np(
                libc::AT_FDCWD,
                a.as_ptr(),
                libc::AT_FDCWD,
                b.as_ptr(),
                libc::RENAME_EXCL,
            )
        }) {
            Ok(_) => return Ok(()),
            Err(e) if e.raw_os_error() == Some(libc::EEXIST) => {
                if allow_same_entry_case_rename(from, to) {
                    cvt_retry(|| unsafe {
                        libc::renameat(libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr())
                    })?;
                    return Ok(());
                }
                return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists));
            }
            Err(e) if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOTSUP)) => {}
            Err(e) => return Err(e),
        }
    }
    // Fallback for filesystems without RENAME_NOREPLACE / RENAME_EXCL: link-then-unlink for
    // regular files, or lstat + renameat when hard links are unsupported (e.g. directories, FAT).
    match cvt_retry(|| unsafe {
        libc::linkat(libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr(), 0)
    }) {
        Ok(_) => {
            cvt_retry(|| unsafe { libc::unlinkat(libc::AT_FDCWD, a.as_ptr(), 0) })?;
            Ok(())
        }
        Err(e) if e.raw_os_error() == Some(libc::EEXIST) => {
            if allow_same_entry_case_rename(from, to) {
                cvt_retry(|| unsafe {
                    libc::renameat(libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr())
                })?;
                Ok(())
            } else {
                Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists))
            }
        }
        Err(_) => {
            if std::fs::symlink_metadata(to).is_ok() && !allow_same_entry_case_rename(from, to) {
                return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists));
            }
            cvt_retry(|| unsafe {
                libc::renameat(libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr())
            })?;
            Ok(())
        }
    }
}

pub(super) fn copy_permissions(
    reference: &std::fs::Metadata,
    file: &std::fs::File,
) -> std::io::Result<()> {
    file.set_permissions(std::fs::Permissions::from_mode(reference.mode() & 0o7777))
}

/// A ProxyCommand runs in a process group of its own (`shell_command`), and this guard ends the
/// whole group when the transport is dropped: `sh -c "a; b"` and a `ssh -W` started by a
/// wrapper script are grandchildren that `kill_on_drop` (which only signals the shell) never
/// reached. Windows does the same with a job object. A proxy that calls `setsid` or `setpgid`
/// leaves the group and escapes (as with OpenSSH).
///
/// One owner of the leader's life: a thread started with the guard blocks in
/// `waitid(WEXITED | WNOWAIT)`, which reports the exit without reaping. It then kills what is
/// left of the group, reaps the leader and publishes the exit status (`ChildWaiter`); the
/// child handle is a plain `std` one that is never waited on (see `ProxyChild`), so nothing else can reap the pid.
/// Every signal, and the reaping, happens under one mutex, and nothing is signalled once the
/// leader has been reaped: the pid may be somebody else's by then. Dropping the guard (the
/// stream is gone) waits `term_after` so a command that is exiting by itself can say why it
/// failed, then `SIGTERM`, and after `kill_after` `SIGKILL` for what ignored it; if the leader
/// died in between, the owner thread has already sent `SIGKILL` to the group and reaped it.
#[cfg(feature = "ssh")]
pub(crate) struct ChildGuard {
    shared: std::sync::Arc<Shared>,
    term_after: std::time::Duration,
    kill_after: std::time::Duration,
}

#[cfg(feature = "ssh")]
struct Shared {
    pgid: libc::pid_t,
    /// True once the leader has been reaped; signals are only sent while it is false.
    reaped: std::sync::Mutex<bool>,
    /// Signals sent by the drop path (for tests).
    drop_signals: std::sync::atomic::AtomicUsize,
    /// `Some(Some(raw wait status))` once reaped, `Some(None)` if the status is unknown.
    status: tokio::sync::watch::Sender<Option<Option<i32>>>,
}

#[cfg(feature = "ssh")]
const TERM_AFTER: std::time::Duration = std::time::Duration::from_millis(400);
#[cfg(feature = "ssh")]
const KILL_AFTER: std::time::Duration = std::time::Duration::from_millis(300);

/// Reports how the proxy ended; independent of the guard, which is gone when the stream drops.
#[cfg(feature = "ssh")]
pub(crate) struct ChildWaiter {
    rx: tokio::sync::watch::Receiver<Option<Option<i32>>>,
}

#[cfg(feature = "ssh")]
impl ChildWaiter {
    /// The exit status, once the owner thread has reaped the leader.
    pub(crate) async fn wait(
        &mut self,
        _child: &mut ProxyChild,
    ) -> std::io::Result<std::process::ExitStatus> {
        use std::os::unix::process::ExitStatusExt;
        let v = self
            .rx
            .wait_for(|v| v.is_some())
            .await
            .map_err(|_| std::io::Error::other("the process owner is gone"))?;
        match *v {
            Some(Some(raw)) => Ok(std::process::ExitStatus::from_raw(raw)),
            _ => Err(std::io::Error::other(
                "the exit status of the process is unknown",
            )),
        }
    }

    /// Nothing to do: dropping the guard ends the group (and the owner thread reaps it).
    pub(crate) async fn kill(&mut self, _child: &mut ProxyChild) {}
}

/// The process of a ProxyCommand: a plain `std` child. A tokio `Child` registers a pidfd with the
/// reactor and, dropped, would `waitpid` (through its orphan queue) a pid we already reaped, which may be
/// somebody else's by then; keeping it alive for ever (`mem::forget`) leaked one pidfd and one reactor
/// registration per proxied connection. A std child holds nothing but the pid number: nothing to
/// close and nothing that waits. Only its pipes are wrapped for tokio ([`spawn_proxy`]).
#[cfg(feature = "ssh")]
pub(crate) type ProxyChild = std::process::Child;

/// Spawn a ProxyCommand: the process, and its pipes made ready for tokio.
#[cfg(feature = "ssh")]
pub(super) fn spawn_proxy(mut command: tokio::process::Command) -> std::io::Result<super::Proxy> {
    let child = command.as_std_mut().spawn();
    let mut child = child?;
    let pipes = (|| -> std::io::Result<_> {
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| std::io::Error::other("ProxyCommand has no stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| std::io::Error::other("ProxyCommand has no stdout"))?;
        Ok((
            tokio::process::ChildStdin::from_std(stdin)?,
            tokio::process::ChildStdout::from_std(stdout)?,
            child
                .stderr
                .take()
                .map(tokio::process::ChildStderr::from_std)
                .transpose()?,
        ))
    })();
    match pipes {
        Ok((stdin, stdout, stderr)) => Ok(super::Proxy {
            child,
            stdin,
            stdout,
            stderr,
        }),
        Err(e) => {
            // A std child is not killed when dropped: end the group we just made, and reap.
            // SAFETY: our own just-spawned child, and the group it leads.
            unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
            let _ = child.kill();
            let _ = child.wait();
            Err(e)
        }
    }
}

/// Done with the child after its exit was observed through the `ChildWaiter` (the owner thread has reaped
/// it): dropping a std child does nothing.
#[cfg(feature = "ssh")]
pub(super) fn release_child(child: ProxyChild) {
    drop(child);
}

#[cfg(feature = "ssh")]
pub(super) fn guard_child(child: &ProxyChild) -> Result<(ChildGuard, ChildWaiter), String> {
    guard_child_with(child, TERM_AFTER, KILL_AFTER)
}

#[cfg(feature = "ssh")]
fn guard_child_with(
    child: &ProxyChild,
    term_after: std::time::Duration,
    kill_after: std::time::Duration,
) -> Result<(ChildGuard, ChildWaiter), String> {
    let pid = child.id();
    let pgid = libc::pid_t::try_from(pid).map_err(|_| "process id out of range".to_string())?;
    let (tx, rx) = tokio::sync::watch::channel(None);
    let shared = std::sync::Arc::new(Shared {
        pgid,
        reaped: std::sync::Mutex::new(false),
        drop_signals: std::sync::atomic::AtomicUsize::new(0),
        status: tx,
    });
    let owner = shared.clone();
    std::thread::Builder::new()
        .name("proxy-owner".into())
        .spawn(move || owner.own())
        .map_err(|e| {
            // A std child is not killed when dropped: do not leave the proxy running.
            // SAFETY: the group of our own just-spawned child.
            unsafe { libc::killpg(pgid, libc::SIGKILL) };
            format!("cannot start the process owner: {e}")
        })?;
    Ok((
        ChildGuard {
            shared,
            term_after,
            kill_after,
        },
        ChildWaiter { rx },
    ))
}

#[cfg(feature = "ssh")]
impl Shared {
    /// Wait for the leader to exit without reaping it, end the rest of the group, reap, publish.
    fn own(&self) {
        let pid = self.pgid;
        loop {
            // SAFETY: an all-zero siginfo_t is a valid out-parameter for waitid.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            // SAFETY: blocks until our child `pid` has exited; WNOWAIT leaves it unreaped.
            let r = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if r == 0 {
                break;
            }
            if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                // Not ours any more (ECHILD): nothing may be signalled.
                *self.reaped.lock().unwrap_or_else(|e| e.into_inner()) = true;
                let _ = self.status.send(Some(None));
                return;
            }
        }
        let mut reaped = self.reaped.lock().unwrap_or_else(|e| e.into_inner());
        // The leader is a zombie that we still own, so the group id is still ours: end whatever
        // is left of the group (grandchildren that ignored SIGTERM or outlived the shell).
        // SAFETY: killpg only sends a signal; an empty group gives ESRCH.
        unsafe { libc::killpg(pid, libc::SIGKILL) };
        let mut raw = 0;
        let got = loop {
            // SAFETY: reaping our own, already exited child.
            let r = unsafe { libc::waitpid(pid, &mut raw, 0) };
            if r == pid {
                break Some(raw);
            }
            if r < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break None;
        };
        *reaped = true;
        drop(reaped);
        let _ = self.status.send(Some(got));
    }

    /// Signal the group unless the leader was reaped; the lock makes the check and the signal
    /// atomic with the reaping in `own`.
    fn signal_group(&self, sig: libc::c_int) -> bool {
        let reaped = self.reaped.lock().unwrap_or_else(|e| e.into_inner());
        if *reaped {
            return false;
        }
        self.drop_signals
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // SAFETY: the leader is not reaped, so the pid and its group are still ours.
        unsafe { libc::killpg(self.pgid, sig) };
        true
    }
}

#[cfg(feature = "ssh")]
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let shared = self.shared.clone();
        let (term_after, kill_after) = (self.term_after, self.kill_after);
        let spawned = std::thread::Builder::new()
            .name("proxy-reaper".into())
            .spawn({
                let shared = shared.clone();
                move || {
                    std::thread::sleep(term_after);
                    if shared.signal_group(libc::SIGTERM) {
                        std::thread::sleep(kill_after);
                        shared.signal_group(libc::SIGKILL);
                    }
                }
            });
        if spawned.is_err() {
            // No thread: signal at once rather than leak the tree.
            shared.signal_group(libc::SIGKILL);
        }
    }
}

#[cfg(all(test, feature = "ssh"))]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn helper_programs_do_not_inherit_the_ai_api_key() {
        let p = Path::new("/tmp/x");
        for cmd in [
            file_manager_command(p),
            editor_command_at(p, None, None).unwrap(),
        ] {
            assert!(
                cmd.get_envs()
                    .any(|(k, v)| k == crate::spec::AI_API_KEY_ENV && v.is_none()),
                "{:?} must not inherit the AI API key",
                cmd.get_program()
            );
        }
    }

    fn spawn(line: &str) -> ProxyChild {
        let mut c = shell_command(line).expect("command");
        c.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        c.as_std_mut().spawn().expect("spawn")
    }

    fn guarded(line: &str) -> (ProxyChild, ChildGuard, ChildWaiter) {
        let child = spawn(line);
        let (g, w) = guard_child_with(&child, Duration::from_millis(60), Duration::from_millis(60))
            .expect("guard");
        (child, g, w)
    }

    /// State letter of /proc/<pid>/stat, None when the process is gone.
    fn proc_state(pid: i32) -> Option<char> {
        let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        s.rsplit(')')
            .next()?
            .split_whitespace()
            .next()?
            .chars()
            .next()
    }

    async fn read_pid(path: &std::path::Path) -> i32 {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(s) = std::fs::read_to_string(path)
                && let Ok(p) = s.trim().parse::<i32>()
            {
                return p;
            }
            assert!(Instant::now() < end, "no pid file");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// A proxy that exits by itself is reaped at once; dropping the guard long afterwards
    /// signals nothing (the pid, and its group id, may belong to somebody else by then).
    #[tokio::test]
    async fn a_proxy_that_exited_by_itself_is_never_signalled_on_drop() {
        let (mut child, guard, mut waiter) = guarded("exit 4");
        let st = waiter.wait(&mut child).await.expect("status");
        assert_eq!(st.code(), Some(4));
        let shared = guard.shared.clone();
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(guard);
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(
            shared
                .drop_signals
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        release_child(child);
    }

    /// Dropping while the proxy runs ends the whole group, a grandchild that ignores SIGTERM
    /// included, and leaves no zombie.
    #[tokio::test]
    async fn dropping_the_guard_kills_and_reaps_the_whole_group() {
        let dir = tempfile::tempdir().unwrap();
        let gpid_file = dir.path().join("gpid");
        let line = format!(
            "(trap '' TERM; exec sleep 61231) & echo $! > {}; wait",
            gpid_file.display()
        );
        let (mut child, guard, mut waiter) = guarded(&line);
        let leader = child.id() as i32;
        let gpid = read_pid(&gpid_file).await;
        // Let the subshell install its trap.
        tokio::time::sleep(Duration::from_millis(150)).await;
        let shared = guard.shared.clone();
        drop(guard);
        let st = tokio::time::timeout(Duration::from_secs(5), waiter.wait(&mut child))
            .await
            .expect("timely")
            .expect("status");
        assert!(!st.success());
        release_child(child);
        assert!(
            shared
                .drop_signals
                .load(std::sync::atomic::Ordering::SeqCst)
                >= 1
        );
        let end = Instant::now() + Duration::from_secs(5);
        while proc_state(gpid).is_some_and(|s| s != 'Z') {
            assert!(Instant::now() < end, "grandchild {gpid} survived");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(proc_state(leader), None, "the leader was not reaped");
    }

    /// The owner reaps only its own pid: an unrelated child of ours stays waitable by its own
    /// handle, through an exit by itself and through a kill.
    #[tokio::test]
    async fn the_guard_never_reaps_an_unrelated_child() {
        let mut other = std::process::Command::new("sh")
            .arg("-c")
            .arg("exit 5")
            .spawn()
            .expect("unrelated");
        let (mut c1, g1, mut w1) = guarded("exit 0");
        w1.wait(&mut c1).await.expect("status");
        drop(g1);
        let (mut c2, g2, mut w2) = guarded("exec sleep 61232");
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(g2);
        w2.wait(&mut c2).await.expect("status");
        tokio::time::sleep(Duration::from_millis(300)).await;
        release_child(c1);
        release_child(c2);
        assert_eq!(other.wait().expect("still ours").code(), Some(5));
    }
}

#[cfg(feature = "ssh")]
pub(super) fn shell_command(line: &str) -> Result<tokio::process::Command, String> {
    let mut c = tokio::process::Command::from(crate::platform::child_command("sh"));
    c.arg("-c").arg(line);
    // Its own process group, so the whole tree can be signalled (see `ChildGuard`). There is no
    // controlling terminal to fight over in a GUI program; a proxy that prompts on /dev/tty
    // needs `ssh -W` run with its own pty handling or key/agent authentication.
    c.process_group(0);
    Ok(c)
}

/// X11 forwarding is offered here.
pub(super) fn x11_unavailable_reason() -> Option<&'static str> {
    None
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

/// TCP to an X server; no owner check on Unix (see `platform::connect_x11_tcp`).
#[cfg(feature = "ssh")]
pub(super) async fn connect_x11_tcp(
    ip: std::net::IpAddr,
    port: u16,
) -> std::io::Result<tokio::net::TcpStream> {
    let s = tokio::net::TcpStream::connect((ip, port)).await?;
    let _ = s.set_nodelay(true);
    Ok(s)
}

#[cfg(feature = "ssh")]
pub(super) async fn connect_x11_socket(path: &Path) -> std::io::Result<Box<dyn super::LocalIo>> {
    Ok(Box::new(tokio::net::UnixStream::connect(path).await?))
}

#[cfg(feature = "ssh")]
pub(super) async fn connect_agent_stream(
    endpoint: &super::AgentEndpoint,
) -> std::io::Result<Box<dyn super::LocalIo>> {
    match endpoint {
        super::AgentEndpoint::UnixSocket(path) => {
            Ok(Box::new(tokio::net::UnixStream::connect(path).await?))
        }
        super::AgentEndpoint::NamedPipe(_) | super::AgentEndpoint::Pageant => {
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "this SSH agent endpoint is not supported on Unix",
            ))
        }
    }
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

#[cfg(all(test, not(target_os = "macos")))]
mod editor_tests {
    use super::*;

    /// E-3: with no GUI editor set, the xdg-open fallback refuses a file type that is not text.
    #[test]
    fn xdg_open_fallback_refuses_launcher_files() {
        for bad in ["app.jnlp", "pkg.deb", "setup.run"] {
            let r = editor_command_with(Path::new(bad), None, None);
            assert!(r.is_err(), "xdg-open fallback must refuse {bad}");
        }
        let ok = editor_command_with(Path::new("notes.txt"), None, None).unwrap();
        assert_eq!(ok.get_program(), "xdg-open");
        // A GUI editor from the environment opens any file the deny-list lets through.
        let gui = editor_command_with(Path::new("app.jnlp"), Some("gedit"), None).unwrap();
        assert_eq!(gui.get_program(), "gedit");
    }

    /// E-3 follow-up: a file with an executable bit is not handed to xdg-open, whatever its name.
    #[test]
    fn xdg_open_fallback_refuses_executable_files() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("Makefile");
        std::fs::write(&f, "all:\n").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(editor_command_with(&f, None, None).is_ok());
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(editor_command_with(&f, None, None).is_err());
    }
}

/// Pure check for Unix reduced-motion environment hint (`GTK_ENABLE_ANIMATIONS=0`).
pub(super) fn unix_reduce_motion_from(gtk_enable_animations: Option<&std::ffi::OsStr>) -> bool {
    gtk_enable_animations
        .and_then(|v| v.to_str())
        .is_some_and(|s| matches!(s.trim(), "0" | "false" | "FALSE" | "no" | "NO"))
}

/// Pure check for Unix high-contrast theme hint (`GTK_THEME` containing `HighContrast` or `high-contrast`).
pub(super) fn unix_high_contrast_from(gtk_theme: Option<&std::ffi::OsStr>) -> bool {
    gtk_theme.and_then(|v| v.to_str()).is_some_and(|s| {
        let lower = s.to_ascii_lowercase();
        lower.contains("highcontrast") || lower.contains("high-contrast")
    })
}

/// Whether the desktop says to keep motion down (fast, non-blocking check so headless CI never hangs).
pub(super) fn system_reduce_motion() -> bool {
    unix_reduce_motion_from(std::env::var_os("GTK_ENABLE_ANIMATIONS").as_deref())
}

/// Whether the desktop says to use high contrast (fast, non-blocking check so headless CI never hangs).
pub(super) fn system_high_contrast() -> bool {
    unix_high_contrast_from(std::env::var_os("GTK_THEME").as_deref())
}

#[cfg(target_os = "macos")]
pub(super) fn keychain_names() -> super::KeychainNames {
    super::KeychainNames {
        store: "the macOS Keychain",
        protection: "your Mac login",
        may_ask_unlock: false,
    }
}

#[cfg(not(target_os = "macos"))]
pub(super) fn keychain_names() -> super::KeychainNames {
    super::KeychainNames {
        store: "the system secret service (keyring)",
        protection: "your desktop login",
        may_ask_unlock: true,
    }
}

#[cfg(test)]
mod a11y_unix_tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn unix_reduce_motion_parses_gtk_enable_animations() {
        assert!(!unix_reduce_motion_from(None));
        assert!(!unix_reduce_motion_from(Some(OsStr::new("1"))));
        assert!(!unix_reduce_motion_from(Some(OsStr::new("true"))));
        assert!(unix_reduce_motion_from(Some(OsStr::new("0"))));
        assert!(unix_reduce_motion_from(Some(OsStr::new("false"))));
    }

    #[test]
    fn unix_high_contrast_detects_gtk_theme_variants() {
        assert!(!unix_high_contrast_from(None));
        assert!(!unix_high_contrast_from(Some(OsStr::new("Adwaita:dark"))));
        assert!(unix_high_contrast_from(Some(OsStr::new("HighContrast"))));
        assert!(unix_high_contrast_from(Some(OsStr::new(
            "HighContrastInverse"
        ))));
        assert!(unix_high_contrast_from(Some(OsStr::new(
            "Adwaita-high-contrast"
        ))));
    }
}
