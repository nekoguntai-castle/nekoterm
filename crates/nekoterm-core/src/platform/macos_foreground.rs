//! macOS foreground process group, working-directory, and session-process source via `libproc`.
//!
//! Uses `proc_pidinfo` (`PROC_PIDTBSDINFO` for `e_tdev`/`e_tpgid`/`pbi_status` and
//! `PROC_PIDVNODEPATHINFO` for `pvi_cdir.vip_path`) and `proc_listpids` (`PROC_PGRP_ONLY`,
//! `PROC_TTY_ONLY`, `PROC_PPID_ONLY`). Never spawns `lsof`/`ps` and never touches the returned
//! directory on disk.

use super::super::{Foreground, OsDir, SessionProcs};
use std::ffi::OsStr;
use std::mem::{MaybeUninit, size_of};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

/// `PROC_PGRP_ONLY` from `<sys/proc_info.h>`: list processes in the given process group.
const PROC_PGRP_ONLY: u32 = 2;
/// `PROC_TTY_ONLY` from `<sys/proc_info.h>`: list processes with the given controlling tty `dev_t`.
const PROC_TTY_ONLY: u32 = 3;
/// `PROC_PPID_ONLY` from `<sys/proc_info.h>`: list direct children of the given parent pid.
const PROC_PPID_ONLY: u32 = 6;
/// Hard cap on returned PID lists so a transient kernel count cannot allocate unbounded memory.
const MAX_PIDS: usize = 4096;

/// `NODEV` (`(dev_t)-1`) on Darwin: a process without a controlling terminal.
const NO_DEV: u32 = u32::MAX;

/// Extract a valid foreground process group id from Darwin `proc_bsdinfo` fields.
fn valid_tpgid(e_tdev: u32, e_tpgid: u32) -> Option<u32> {
    if e_tdev == 0 || e_tdev == NO_DEV || e_tpgid == 0 || e_tpgid == NO_DEV {
        None
    } else {
        Some(e_tpgid)
    }
}

/// Extract an absolute, NUL-terminated path from `vnode_info_path::vip_path` (`[[c_char; 32]; 32]`).
fn parse_vnode_path_chunks(chunks: &[[libc::c_char; 32]; 32]) -> Option<PathBuf> {
    let mut bytes = Vec::with_capacity(chunks.len() * 32);
    let mut found_nul = false;
    'outer: for chunk in chunks {
        for &b in chunk {
            if b == 0 {
                found_nul = true;
                break 'outer;
            }
            bytes.push(b as u8);
        }
    }
    if !found_nul || bytes.is_empty() {
        return None;
    }
    let path = PathBuf::from(OsStr::from_bytes(&bytes));
    path.is_absolute().then_some(path)
}

fn bsd_info(pid: u32) -> Option<libc::proc_bsdinfo> {
    if pid == 0 {
        return None;
    }
    let pid_i = libc::c_int::try_from(pid).ok()?;
    let mut info = MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: `info` is valid for `size` bytes; `proc_pidinfo` returns the bytes written.
    let ret = unsafe {
        libc::proc_pidinfo(
            pid_i,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if ret != size {
        return None;
    }
    // SAFETY: `proc_pidinfo` populated the full `proc_bsdinfo` struct.
    let info = unsafe { info.assume_init() };
    if info.pbi_status == libc::SZOMB {
        return None;
    }
    Some(info)
}

fn cwd_of_pid(pid: u32) -> Option<PathBuf> {
    if pid == 0 {
        return None;
    }
    let pid_i = libc::c_int::try_from(pid).ok()?;
    let mut info = MaybeUninit::<libc::proc_vnodepathinfo>::zeroed();
    let size = size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    // SAFETY: `info` is valid for `size` bytes; `proc_pidinfo` returns the bytes written.
    let ret = unsafe {
        libc::proc_pidinfo(
            pid_i,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if ret != size {
        return None;
    }
    // SAFETY: `proc_pidinfo` populated the full `proc_vnodepathinfo` struct.
    let info = unsafe { info.assume_init() };
    parse_vnode_path_chunks(&info.pvi_cdir.vip_path)
}

fn list_pids_with(
    probe: impl Fn(*mut libc::c_void, libc::c_int) -> libc::c_int,
) -> Option<Vec<u32>> {
    let needed = probe(std::ptr::null_mut(), 0);
    if needed < 0 {
        return None;
    }
    if needed == 0 {
        return Some(Vec::new());
    }
    let elem = size_of::<libc::pid_t>();
    let est = (needed as usize) / elem;
    let cap = est.saturating_add(32).clamp(32, MAX_PIDS);
    let mut buf = vec![0 as libc::pid_t; cap];
    let byte_cap =
        libc::c_int::try_from(buf.len().saturating_mul(elem)).unwrap_or(libc::c_int::MAX);
    let got = probe(buf.as_mut_ptr().cast(), byte_cap);
    if got < 0 {
        return None;
    }
    let count = ((got as usize) / elem).min(buf.len());
    Some(
        buf[..count]
            .iter()
            .filter_map(|&p| u32::try_from(p).ok().filter(|&p| p > 0))
            .collect(),
    )
}

fn list_pgrp_pids(pgid: u32) -> Option<Vec<u32>> {
    if pgid == 0 {
        return None;
    }
    // SAFETY: valid buffer and size passed to `proc_listpids` (`PROC_PGRP_ONLY` returns bytes).
    list_pids_with(|buf, sz| unsafe { libc::proc_listpids(PROC_PGRP_ONLY, pgid, buf, sz) })
}

fn list_child_pids(ppid: u32) -> Option<Vec<u32>> {
    if ppid == 0 {
        return None;
    }
    // SAFETY: valid buffer and size passed to `proc_listpids` (`PROC_PPID_ONLY` returns bytes).
    list_pids_with(|buf, sz| unsafe { libc::proc_listpids(PROC_PPID_ONLY, ppid, buf, sz) })
}

fn cwd_of_pgrp(pgid: u32) -> Option<PathBuf> {
    let pids = list_pgrp_pids(pgid)?;
    for pid in pids {
        if bsd_info(pid).is_some()
            && let Some(cwd) = cwd_of_pid(pid)
        {
            return Some(cwd);
        }
    }
    None
}

pub(super) fn foreground(shell_pid: u32) -> Option<Foreground> {
    let shell = bsd_info(shell_pid)?;
    let group = valid_tpgid(shell.e_tdev, shell.e_tpgid).unwrap_or(shell_pid);
    let cwd = if group == shell_pid {
        cwd_of_pid(shell_pid)?
    } else {
        cwd_of_pid(group)
            .or_else(|| cwd_of_pgrp(group))
            .or_else(|| cwd_of_pid(shell_pid))?
    };
    Some(Foreground {
        group,
        shell_is_foreground: group == shell_pid,
        cwd: OsDir::from_os(cwd),
    })
}

pub(super) fn foreground_group(shell_pid: u32) -> Option<u32> {
    let shell = bsd_info(shell_pid)?;
    valid_tpgid(shell.e_tdev, shell.e_tpgid)
}

pub(super) fn shell_in_foreground(shell_pid: u32) -> Option<bool> {
    let shell = bsd_info(shell_pid)?;
    let group = valid_tpgid(shell.e_tdev, shell.e_tpgid).unwrap_or(shell_pid);
    Some(group == shell_pid)
}

pub(super) fn session_procs(shell_pid: u32) -> SessionProcs {
    let Some(shell) = bsd_info(shell_pid) else {
        return SessionProcs::Unknown;
    };
    let Ok(shell_pid_i) = libc::pid_t::try_from(shell_pid) else {
        return SessionProcs::Unknown;
    };
    // SAFETY: `getsid` on a live process pid we just verified.
    let shell_sid = unsafe { libc::getsid(shell_pid_i) };
    if shell_sid < 0 {
        return SessionProcs::Unknown;
    }

    if shell.e_tdev != 0 && shell.e_tdev != NO_DEV {
        let Some(tty_pids) = list_pids_with(|buf, sz| unsafe {
            // SAFETY: valid buffer and size passed to `proc_listpids`.
            libc::proc_listpids(PROC_TTY_ONLY, shell.e_tdev, buf, sz)
        }) else {
            return SessionProcs::Unknown;
        };
        for pid in tty_pids {
            if pid == shell_pid {
                continue;
            }
            if let Ok(pid_i) = libc::pid_t::try_from(pid)
                // SAFETY: `getsid` is safe on any integer pid.
                && unsafe { libc::getsid(pid_i) } == shell_sid
                && bsd_info(pid).is_some()
            {
                return SessionProcs::Some;
            }
        }
    }

    let Some(child_pids) = list_child_pids(shell_pid) else {
        return SessionProcs::Unknown;
    };
    for pid in child_pids {
        if pid != shell_pid
            && let Ok(pid_i) = libc::pid_t::try_from(pid)
            // SAFETY: `getsid` is safe on any integer pid.
            && unsafe { libc::getsid(pid_i) } == shell_sid
            && bsd_info(pid).is_some()
        {
            return SessionProcs::Some;
        }
    }
    SessionProcs::None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn make_chunks(bytes: &[u8]) -> [[libc::c_char; 32]; 32] {
        let mut chunks = [[0 as libc::c_char; 32]; 32];
        for (i, &b) in bytes.iter().take(1024).enumerate() {
            chunks[i / 32][i % 32] = b as libc::c_char;
        }
        chunks
    }

    #[test]
    fn vnode_path_parser_validates_nul_empty_and_relative_paths() {
        assert_eq!(parse_vnode_path_chunks(&make_chunks(b"")), None);
        assert_eq!(parse_vnode_path_chunks(&make_chunks(b"relative/dir")), None);
        assert_eq!(
            parse_vnode_path_chunks(&make_chunks(b"/Users/owner/work")),
            Some(PathBuf::from("/Users/owner/work"))
        );
        // Unterminated 1024-byte buffer without NUL is rejected rather than returning a truncated path.
        let full = [[b'a' as libc::c_char; 32]; 32];
        assert_eq!(parse_vnode_path_chunks(&full), None);
    }

    #[test]
    fn valid_tpgid_rejects_nodev_and_zero() {
        assert_eq!(valid_tpgid(0, 100), None);
        assert_eq!(valid_tpgid(NO_DEV, 100), None);
        assert_eq!(valid_tpgid(123, 0), None);
        assert_eq!(valid_tpgid(123, NO_DEV), None);
        assert_eq!(valid_tpgid(123, 456), Some(456));
    }

    #[test]
    fn own_process_cwd_matches_canonical_current_dir() {
        let cwd = cwd_of_pid(std::process::id()).expect("own cwd");
        let expected = std::fs::canonicalize(std::env::current_dir().expect("curdir"))
            .expect("canonical curdir");
        assert_eq!(cwd, expected);
        let f = foreground(std::process::id()).expect("own foreground");
        assert!(f.cwd.as_path().is_absolute());
    }

    #[test]
    fn spawned_child_in_temp_dir_reports_exact_canonical_cwd() {
        let dir = tempfile::tempdir().expect("tempdir");
        let expected = std::fs::canonicalize(dir.path()).expect("canonical");
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .current_dir(&expected)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn sleep");

        let deadline = Instant::now() + Duration::from_secs(3);
        let got = loop {
            if let Some(p) = cwd_of_pid(child.id())
                && p == expected
            {
                break Some(p);
            }
            if Instant::now() >= deadline {
                break cwd_of_pid(child.id());
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(got, Some(expected));
    }

    #[test]
    fn nonexistent_pid_returns_none_and_unknown() {
        assert_eq!(foreground(u32::MAX - 1), None);
        assert_eq!(foreground(0), None);
        assert_eq!(foreground_group(u32::MAX - 1), None);
        assert_eq!(shell_in_foreground(u32::MAX - 1), None);
        assert_eq!(session_procs(u32::MAX - 1), SessionProcs::Unknown);
    }

    #[tokio::test]
    async fn pty_shell_tracks_foreground_group_cwd_and_session_procs() {
        let home = tempfile::tempdir().expect("home");
        let work = tempfile::tempdir().expect("work");
        let sub = work.path().join("sub");
        let fg_dir = work.path().join("fg_dir");
        std::fs::create_dir(&sub).expect("create sub");
        std::fs::create_dir(&fg_dir).expect("create fg_dir");
        let work_real = std::fs::canonicalize(work.path()).expect("canon work");
        let sub_real = std::fs::canonicalize(&sub).expect("canon sub");
        let fg_real = std::fs::canonicalize(&fg_dir).expect("canon fg_dir");

        let spec = crate::spec::SpawnSpec {
            exec: "/bin/sh".into(),
            args: vec!["-i".into()],
            cwd: Some(work_real.clone()),
            env: vec![
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("HOME".into(), home.path().as_os_str().to_owned()),
                ("PS1".into(), "$ ".into()),
            ],
            cols: 80,
            rows: 24,
        };
        let (sess, _rx) = crate::pty::Session::spawn("macos-fg-test", spec).expect("spawn pty");
        let shell_pid = sess.pid();

        // Wait until the shell is settled at its prompt in `work_real`.
        let deadline = Instant::now() + Duration::from_secs(5);
        let fg = loop {
            if let Some(f) = foreground(shell_pid)
                && f.shell_is_foreground
                && f.cwd.as_path() == work_real
            {
                break f;
            }
            assert!(
                Instant::now() < deadline,
                "shell never reported foreground cwd {work_real:?}: {:?}",
                foreground(shell_pid)
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(fg.group, shell_pid);
        assert_eq!(foreground_group(shell_pid), Some(shell_pid));
        assert_eq!(shell_in_foreground(shell_pid), Some(true));
        assert_eq!(session_procs(shell_pid), SessionProcs::None);

        // Start a foreground child in a separate directory: `tpgid` moves to the child's group
        // and `foreground` reports `shell_is_foreground == false` with the child's CWD.
        let fg_cmd = format!(
            "sh -c 'cd \"{}\" && exec /bin/sleep 30'\n",
            fg_real.display()
        );
        assert!(sess.try_write(bytes::Bytes::from(fg_cmd)));

        let deadline = Instant::now() + Duration::from_secs(5);
        let child_fg = loop {
            if let Some(f) = foreground(shell_pid)
                && !f.shell_is_foreground
                && f.cwd.as_path() == fg_real
            {
                break f;
            }
            assert!(
                Instant::now() < deadline,
                "foreground child cwd not observed ({fg_real:?}): {:?}",
                foreground(shell_pid)
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_ne!(child_fg.group, shell_pid);
        assert_eq!(foreground_group(shell_pid), Some(child_fg.group));
        assert_eq!(shell_in_foreground(shell_pid), Some(false));
        assert_eq!(session_procs(shell_pid), SessionProcs::Some);

        // Interrupt the foreground child with Ctrl-C, then verify background job detection.
        assert!(sess.try_write(bytes::Bytes::from_static(b"\x03")));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(f) = foreground(shell_pid)
                && f.shell_is_foreground
                && session_procs(shell_pid) == SessionProcs::None
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "shell did not return to foreground: fg={:?} procs={:?}",
                foreground(shell_pid),
                session_procs(shell_pid)
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let cmd = format!("cd '{}'; /bin/sleep 10 & BG=$!\n", sub_real.display());
        assert!(sess.try_write(bytes::Bytes::from(cmd)));

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(f) = foreground(shell_pid)
                && f.cwd.as_path() == sub_real
                && session_procs(shell_pid) == SessionProcs::Some
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "shell did not update cwd/session_procs: fg={:?} procs={:?}",
                foreground(shell_pid),
                session_procs(shell_pid)
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(shell_in_foreground(shell_pid), Some(true));

        let _ = sess.try_write(bytes::Bytes::from_static(
            b"kill $BG 2>/dev/null; wait $BG 2>/dev/null\n",
        ));
        sess.kill();
    }

    #[test]
    fn pgrp_pids_and_cwd_find_non_leader_members() {
        use std::ffi::CString;

        let dir = tempfile::tempdir().expect("tempdir");
        let expected = std::fs::canonicalize(dir.path()).expect("canonical");
        let expected_c = CString::new(expected.as_os_str().as_encoded_bytes()).expect("cstr");

        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: valid 2-element fd array.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);

        // SAFETY: children only call async-signal-safe POSIX functions before `execl`/`_exit`.
        let leader_i = unsafe { libc::fork() };
        assert!(leader_i >= 0, "fork leader failed");
        if leader_i == 0 {
            unsafe {
                libc::close(fds[0]);
                if libc::setpgid(0, 0) != 0 {
                    libc::_exit(120);
                }
                if libc::chdir(expected_c.as_ptr()) != 0 {
                    libc::_exit(121);
                }
                let mut pids = [0 as libc::pid_t; 2];
                for slot in &mut pids {
                    let child = libc::fork();
                    if child < 0 {
                        libc::_exit(122);
                    }
                    if child == 0 {
                        libc::close(fds[1]);
                        libc::execl(
                            c"/bin/sleep".as_ptr(),
                            c"sleep".as_ptr(),
                            c"30".as_ptr(),
                            std::ptr::null::<libc::c_char>(),
                        );
                        libc::_exit(127);
                    }
                    *slot = child;
                }
                let bytes = std::slice::from_raw_parts(
                    pids.as_ptr().cast::<u8>(),
                    std::mem::size_of_val(&pids),
                );
                let _ = libc::write(fds[1], bytes.as_ptr().cast(), bytes.len());
                libc::close(fds[1]);
                libc::_exit(0);
            }
        }

        // SAFETY: reading 2 `pid_t` values and reaping the exited group leader.
        let child_pids_i = unsafe {
            libc::close(fds[1]);
            let mut pids = [0 as libc::pid_t; 2];
            let bytes = std::slice::from_raw_parts_mut(
                pids.as_mut_ptr().cast::<u8>(),
                std::mem::size_of_val(&pids),
            );
            let mut off = 0;
            while off < bytes.len() {
                let n = libc::read(fds[0], bytes[off..].as_mut_ptr().cast(), bytes.len() - off);
                assert!(n > 0, "short read from leader pipe");
                off += n as usize;
            }
            libc::close(fds[0]);
            let mut status = 0;
            libc::waitpid(leader_i, &mut status, 0);
            assert!(
                libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
                "leader failed: status={status}"
            );
            pids
        };

        let pgid = u32::try_from(leader_i).expect("pgid");
        let child_pids: Vec<u32> = child_pids_i
            .iter()
            .map(|&p| u32::try_from(p).expect("child pid"))
            .collect();

        // Confirm the group leader PID itself is gone, so `cwd_of_pgrp` must use non-leader members.
        assert!(bsd_info(pgid).is_none());

        let deadline = Instant::now() + Duration::from_secs(3);
        let (pids, cwd) = loop {
            let pids = list_pgrp_pids(pgid).unwrap_or_default();
            let cwd = cwd_of_pgrp(pgid);
            if child_pids.iter().all(|p| pids.contains(p)) && cwd.as_ref() == Some(&expected) {
                break (pids, cwd);
            }
            if Instant::now() >= deadline {
                break (pids, cwd);
            }
            std::thread::sleep(Duration::from_millis(10));
        };

        for &p in &child_pids_i {
            // SAFETY: killing test-owned child processes.
            unsafe {
                libc::kill(p, libc::SIGKILL);
            }
        }

        assert!(
            child_pids.iter().all(|p| pids.contains(p)),
            "list_pgrp_pids({pgid}) missed children {child_pids:?}: {pids:?}"
        );
        assert_eq!(cwd, Some(expected));
    }

    #[test]
    fn child_pids_and_session_procs_without_tty_respect_session_boundary() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::process::CommandExt;

        // Part 1: parent with no controlling tty and 2 same-session direct children.
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.arg("-c")
            .arg("/bin/sleep 30 >/dev/null 2>&1 </dev/null & echo $!; /bin/sleep 30 >/dev/null 2>&1 </dev/null & echo $!; wait")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        // SAFETY: `setsid()` is async-signal-safe and detaches from any controlling tty.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut parent = cmd.spawn().expect("spawn session parent");
        let parent_pid = parent.id();
        let mut reader = BufReader::new(parent.stdout.take().expect("stdout"));
        let mut child_pids = Vec::new();
        for _ in 0..2 {
            let mut line = String::new();
            reader.read_line(&mut line).expect("read child pid");
            child_pids.push(line.trim().parse::<u32>().expect("parse child pid"));
        }

        let deadline = Instant::now() + Duration::from_secs(3);
        let (listed, procs) = loop {
            let listed = list_child_pids(parent_pid).unwrap_or_default();
            let procs = session_procs(parent_pid);
            if child_pids.iter().all(|p| listed.contains(p)) && procs == SessionProcs::Some {
                break (listed, procs);
            }
            if Instant::now() >= deadline {
                break (listed, procs);
            }
            std::thread::sleep(Duration::from_millis(10));
        };

        for &p in &child_pids {
            // SAFETY: killing test-owned child processes.
            unsafe {
                libc::kill(p as libc::pid_t, libc::SIGKILL);
            }
        }
        let _ = parent.kill();
        let _ = parent.wait();

        assert!(
            child_pids.iter().all(|p| listed.contains(p)),
            "list_child_pids({parent_pid}) missed children {child_pids:?}: {listed:?}"
        );
        assert_eq!(procs, SessionProcs::Some);

        // Part 2: direct child that detaches via `setsid()` must be ignored by `session_procs`.
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: valid 2-element fd array.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: child only uses async-signal-safe POSIX functions before `execl`/`_exit`.
        let child1_i = unsafe { libc::fork() };
        assert!(child1_i >= 0, "fork child1 failed");
        if child1_i == 0 {
            unsafe {
                libc::close(fds[0]);
                if libc::setsid() < 0 {
                    libc::_exit(125);
                }
                let grand_i = libc::fork();
                if grand_i < 0 {
                    libc::_exit(126);
                }
                if grand_i == 0 {
                    libc::close(fds[1]);
                    if libc::setsid() < 0 {
                        libc::_exit(124);
                    }
                    libc::execl(
                        c"/bin/sleep".as_ptr(),
                        c"sleep".as_ptr(),
                        c"30".as_ptr(),
                        std::ptr::null::<libc::c_char>(),
                    );
                    libc::_exit(127);
                }
                let pid_bytes = grand_i.to_ne_bytes();
                let _ = libc::write(fds[1], pid_bytes.as_ptr().cast(), pid_bytes.len());
                libc::close(fds[1]);
                libc::execl(
                    c"/bin/sleep".as_ptr(),
                    c"sleep".as_ptr(),
                    c"30".as_ptr(),
                    std::ptr::null::<libc::c_char>(),
                );
                libc::_exit(127);
            }
        }
        // SAFETY: closing unused write end and reading 4 bytes of `pid_t`.
        let grand_i = unsafe {
            libc::close(fds[1]);
            let mut buf = [0u8; std::mem::size_of::<libc::pid_t>()];
            let mut off = 0;
            while off < buf.len() {
                let n = libc::read(fds[0], buf[off..].as_mut_ptr().cast(), buf.len() - off);
                assert!(n > 0, "short read from child1 pipe");
                off += n as usize;
            }
            libc::close(fds[0]);
            libc::pid_t::from_ne_bytes(buf)
        };
        let child1_u = u32::try_from(child1_i).expect("child1 pid");
        let grand_u = u32::try_from(grand_i).expect("grandchild pid");

        let deadline = Instant::now() + Duration::from_secs(3);
        let (listed_detached, procs_detached) = loop {
            let listed = list_child_pids(child1_u).unwrap_or_default();
            // Wait until grandchild has completed `setsid()` into a distinct session.
            // SAFETY: `getsid` is safe on any integer pid.
            let sid_c = unsafe { libc::getsid(child1_i) };
            // SAFETY: `getsid` is safe on any integer pid.
            let sid_g = unsafe { libc::getsid(grand_i) };
            let procs = session_procs(child1_u);
            if listed.contains(&grand_u) && sid_c >= 0 && sid_g >= 0 && sid_g != sid_c {
                break (listed, procs);
            }
            if Instant::now() >= deadline {
                break (listed, procs);
            }
            std::thread::sleep(Duration::from_millis(10));
        };

        // SAFETY: cleaning up test-owned processes and reaping direct child.
        unsafe {
            libc::kill(grand_i, libc::SIGKILL);
            libc::kill(child1_i, libc::SIGKILL);
            let mut status = 0;
            libc::waitpid(child1_i, &mut status, 0);
        }

        assert!(
            listed_detached.contains(&grand_u),
            "list_child_pids({child1_u}) should list direct child {grand_u}: {listed_detached:?}"
        );
        assert_eq!(
            procs_detached,
            SessionProcs::None,
            "detached child in another session must not report SessionProcs::Some"
        );
    }
}
