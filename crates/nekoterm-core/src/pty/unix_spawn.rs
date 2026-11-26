//! Spawning a process on a new pty: `openpty` plus `fork`/`exec`.
//!
//! Everything that allocates (argv, envp, PATH resolution, the list of open
//! descriptors) happens in the parent before `fork`. The child only calls
//! async-signal-safe functions (`signal`, `sigprocmask`, `setsid`, `dup2`,
//! `ioctl`, `chdir`, `close_range`/`close`, `execve`, `write`, `_exit`), which
//! is the rule for a forked child of a multi-threaded process.
//!
//! This replaces portable-pty's spawn path, whose `pre_exec` hook walks
//! `/dev/fd` with `read_dir` and collects the numbers in a `Vec` after the fork,
//! i.e. it allocates and takes locks in the child (not async-signal-safe).

use crate::spec::SpawnSpec;
use std::ffi::{CString, OsStr, OsString};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

pub struct Spawned {
    pub master: OwnedFd,
    pub pid: i32,
}

/// Everything the child needs, built before the fork.
struct Prepared {
    path: CString,
    // The CStrings own the bytes the pointer vectors point into.
    _argv: Vec<CString>,
    _envp: Vec<CString>,
    argv_ptrs: Vec<*const libc::c_char>,
    envp_ptrs: Vec<*const libc::c_char>,
    cwd: Option<CString>,
    /// Open descriptors seen by the parent: the fallback when `close_range` is unavailable.
    open_fds: Vec<libc::c_int>,
}

fn cstr(s: &OsStr) -> Result<CString, String> {
    CString::new(s.as_bytes()).map_err(|_| format!("{s:?} contains a NUL byte"))
}

fn is_executable_file(p: &Path) -> bool {
    let Ok(c) = cstr(p.as_os_str()) else {
        return false;
    };
    // SAFETY: valid NUL-terminated path.
    let ok = unsafe { libc::access(c.as_ptr(), libc::X_OK) } == 0;
    ok && p.is_file()
}

/// Resolve the program like `execvp` would, but in the parent, using the
/// child's `PATH`.
fn resolve_exec(exec: &str, env: &[(OsString, OsString)]) -> Result<PathBuf, String> {
    if exec.is_empty() {
        return Err("no program given".into());
    }
    if exec.contains('/') {
        return Ok(PathBuf::from(exec));
    }
    let path = env
        .iter()
        .find(|(k, _)| k == "PATH")
        .map(|(_, v)| v.clone())
        .unwrap_or_else(|| OsString::from("/usr/local/bin:/usr/bin:/bin"));
    for dir in std::env::split_paths(&path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let cand = dir.join(exec);
        if is_executable_file(&cand) {
            return Ok(cand);
        }
    }
    Err(format!("{exec}: not found in PATH"))
}

fn list_open_fds() -> Vec<libc::c_int> {
    let mut v = Vec::new();
    if let Ok(dir) = std::fs::read_dir("/dev/fd") {
        for e in dir.flatten() {
            if let Some(n) = e
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<libc::c_int>().ok())
                && n > 2
            {
                v.push(n);
            }
        }
    }
    v
}

fn prepare(spec: &SpawnSpec) -> Result<Prepared, String> {
    let path = cstr(resolve_exec(&spec.exec, &spec.env)?.as_os_str())?;
    let mut argv = vec![cstr(OsStr::new(&spec.exec))?];
    for a in &spec.args {
        argv.push(cstr(OsStr::new(a))?);
    }
    let mut envp = Vec::with_capacity(spec.env.len());
    for (k, v) in &spec.env {
        let mut kv = k.as_bytes().to_vec();
        kv.push(b'=');
        kv.extend_from_slice(v.as_bytes());
        envp.push(CString::new(kv).map_err(|_| "environment contains a NUL byte".to_string())?);
    }
    let home = crate::platform::home_from_pairs(&spec.env, false);
    let cwd = spec
        .cwd
        .iter()
        .cloned()
        .chain(home)
        .find(|d| d.is_dir())
        .map(|d| cstr(d.as_os_str()))
        .transpose()?;
    let ptrs = |v: &[CString]| -> Vec<*const libc::c_char> {
        v.iter()
            .map(|c| c.as_ptr())
            .chain(std::iter::once(std::ptr::null()))
            .collect()
    };
    Ok(Prepared {
        path,
        argv_ptrs: ptrs(&argv),
        envp_ptrs: ptrs(&envp),
        _argv: argv,
        _envp: envp,
        cwd,
        open_fds: list_open_fds(),
    })
}

fn set_cloexec(fd: RawFd) {
    // SAFETY: plain fcntl on a descriptor we own.
    unsafe {
        let fl = libc::fcntl(fd, libc::F_GETFD);
        if fl >= 0 {
            libc::fcntl(fd, libc::F_SETFD, fl | libc::FD_CLOEXEC);
        }
    }
}

/// Open a pty pair of the given size; both ends are close-on-exec.
fn open_pty(cols: u16, rows: u16) -> io::Result<(OwnedFd, OwnedFd)> {
    let ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let (mut m, mut s): (libc::c_int, libc::c_int) = (-1, -1);
    // SAFETY: out pointers are valid; name/termios are optional (null).
    let r = unsafe { libc::openpty(&mut m, &mut s, std::ptr::null_mut(), std::ptr::null(), &ws) };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    set_cloexec(m);
    set_cloexec(s);
    // SAFETY: openpty returned two fresh descriptors we exclusively own.
    Ok(unsafe { (OwnedFd::from_raw_fd(m), OwnedFd::from_raw_fd(s)) })
}

/// Close everything except stdio and `keep` (the error pipe, which is close-on-exec).
unsafe fn close_others(p: &Prepared, keep: RawFd) {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: close_range is a plain syscall.
        let ok = unsafe {
            let a = if keep > 3 {
                libc::syscall(libc::SYS_close_range, 3u32, (keep - 1) as u32, 0u32)
            } else {
                0
            };
            let b = libc::syscall(libc::SYS_close_range, (keep + 1) as u32, u32::MAX, 0u32);
            a == 0 && b == 0
        };
        if ok {
            return;
        }
    }
    for &fd in &p.open_fds {
        if fd != keep {
            // SAFETY: closing a number from the parent's descriptor list; failures are harmless.
            unsafe { libc::close(fd) };
        }
    }
}

/// Runs in the forked child. Never returns. Async-signal-safe calls only.
unsafe fn child(p: &Prepared, slave: RawFd, errw: RawFd) -> ! {
    // SAFETY (whole body): only async-signal-safe libc calls on data prepared before the fork.
    unsafe {
        for sig in [
            libc::SIGCHLD,
            libc::SIGHUP,
            libc::SIGINT,
            libc::SIGQUIT,
            libc::SIGTERM,
            libc::SIGALRM,
            libc::SIGPIPE,
        ] {
            libc::signal(sig, libc::SIG_DFL);
        }
        let mut set = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
        libc::sigemptyset(set.as_mut_ptr());
        libc::sigprocmask(libc::SIG_SETMASK, set.as_ptr(), std::ptr::null_mut());

        let fail = || -> ! {
            let e = io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO);
            let b = e.to_ne_bytes();
            libc::write(errw, b.as_ptr().cast(), b.len());
            libc::_exit(127)
        };
        if libc::setsid() == -1 {
            fail();
        }
        for fd in 0..3 {
            if libc::dup2(slave, fd) == -1 {
                fail();
            }
        }
        // Close every other descriptor as early as possible: a descriptor the parent opened
        // close-on-exec (a lock file, a socket) is still open here until this call, and a lock that
        // lives on the open file description (`flock`) is held by the child until then. The
        // window cannot be removed (it starts at `fork`), only made short: this runs right after
        // the three dup2 calls, before the ioctl and the chdir (the slave is fd 0..2 by now).
        close_others(p, errw);
        if libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
            fail();
        }
        if let Some(c) = &p.cwd
            && libc::chdir(c.as_ptr()) == -1
        {
            fail();
        }
        libc::execve(p.path.as_ptr(), p.argv_ptrs.as_ptr(), p.envp_ptrs.as_ptr());
        fail()
    }
}

fn dup_high(fd: OwnedFd) -> io::Result<OwnedFd> {
    if fd.as_raw_fd() > 2 {
        return Ok(fd);
    }
    // SAFETY: fcntl on a descriptor we own; the result is wrapped immediately.
    let n = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: n is a fresh descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(n) })
}

/// Start `spec.exec` on a fresh pty of `spec.cols` x `spec.rows`.
pub fn spawn(spec: &SpawnSpec) -> Result<Spawned, String> {
    let prep = prepare(spec).map_err(|e| format!("cannot start {}: {e}", spec.exec))?;
    let (cols, rows) = super::clamp_size(spec.cols, spec.rows);
    let (master, slave) = open_pty(cols, rows).map_err(|e| format!("openpty failed: {e}"))?;
    let slave = dup_high(slave).map_err(|e| format!("dup failed: {e}"))?;
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: pipe fills the two-element array.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(format!("pipe failed: {}", io::Error::last_os_error()));
    }
    // SAFETY: two fresh descriptors we own.
    let (errr, errw) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    let errr = dup_high(errr).map_err(|e| format!("dup failed: {e}"))?;
    let errw = dup_high(errw).map_err(|e| format!("dup failed: {e}"))?;
    set_cloexec(errr.as_raw_fd());
    set_cloexec(errw.as_raw_fd());

    // SAFETY: the child branch only runs async-signal-safe code (see `child`).
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(format!("fork failed: {}", io::Error::last_os_error()));
    }
    if pid == 0 {
        // SAFETY: we are the child; `prep` was fully built before the fork.
        unsafe { child(&prep, slave.as_raw_fd(), errw.as_raw_fd()) }
    }
    drop(slave);
    drop(errw);
    // The error pipe closes on a successful exec; anything readable is an errno.
    let mut buf = [0u8; 4];
    let n = loop {
        // SAFETY: reading into a local buffer.
        let n = unsafe { libc::read(errr.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        break n;
    };
    if n == 4 {
        let e = io::Error::from_raw_os_error(i32::from_ne_bytes(buf));
        let mut st = 0;
        // SAFETY: reaping the child that just failed to exec.
        unsafe { libc::waitpid(pid, &mut st, 0) };
        return Err(format!("failed to execute {}: {e}", spec.exec));
    }
    Ok(Spawned { master, pid })
}
