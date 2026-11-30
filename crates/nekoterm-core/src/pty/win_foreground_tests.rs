//! Windows-only tests of `platform::foreground` on real ConPTY sessions: which process is in
//! the foreground of a shell and what its current directory is (docs/windows-arm64.md,
//! "Working directory"). Every test opens a session, so they take the same lock as the close
//! tests. Nothing opens a window.

use super::Session;
use super::close_tests::{Cleanup, child_named, lock, spawn_cmd, terminate, wait_for};
use crate::platform::{Foreground, directory_of_pid, foreground_group, foreground_now, group_now};
use std::path::{Path, PathBuf};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(20);

/// A temp directory with its final spelling (no 8.3 names, no `\\?\`), so it can be compared
/// with what a process reports.
fn temp_dir() -> (tempfile::TempDir, PathBuf) {
    let t = tempfile::tempdir().expect("temp dir");
    let p = std::fs::canonicalize(t.path()).expect("canonical");
    let s = p.to_string_lossy();
    let p = PathBuf::from(s.strip_prefix(r"\\?\").unwrap_or(&s).to_string());
    (t, p)
}

fn same(a: &Path, b: &Path) -> bool {
    a.to_string_lossy()
        .eq_ignore_ascii_case(&b.to_string_lossy())
}

fn type_line(s: &Session, line: &str) {
    assert!(s.write_blocking(bytes::Bytes::from(format!("{line}\r\n"))));
}

/// Wait until the foreground of `shell` satisfies `f`.
fn wait_fg(what: &str, shell: u32, f: impl Fn(&Foreground) -> bool) -> Foreground {
    wait_for(what, WAIT, || foreground_now(shell).filter(|x| f(x)))
}

#[test]
fn platform_foreground_follows_cd_in_cmd() {
    let _g = lock();
    let (_t, dir) = temp_dir();
    let (s, _rx) = spawn_cmd();
    let shell = s.pid();
    let _c = Cleanup(vec![shell]);
    let first = wait_fg("the shell", shell, |_| true);
    assert!(first.shell_is_foreground);
    assert_eq!(first.group, shell);
    type_line(&s, &format!("cd /d \"{}\"", dir.display()));
    let f = wait_fg("cd", shell, |f| same(f.cwd.as_path(), &dir));
    assert!(f.shell_is_foreground);
    assert_eq!(foreground_group(shell), Some(shell));
    // The cached answer used by the app agrees (within its time to live).
    let cached = crate::platform::foreground(shell).expect("cached");
    assert_eq!(cached.group, shell);
}

#[test]
fn platform_foreground_is_a_running_child_and_the_shell_after_it() {
    let _g = lock();
    let (_t, dir) = temp_dir();
    let (s, _rx) = spawn_cmd();
    let shell = s.pid();
    let _c = Cleanup(vec![shell]);
    type_line(&s, &format!("cd /d \"{}\"", dir.display()));
    wait_fg("cd", shell, |f| same(f.cwd.as_path(), &dir));
    type_line(&s, "ping -t 127.0.0.1 > nul");
    let ping = wait_for("ping", WAIT, || child_named(shell, "ping.exe"));
    let f = wait_fg("ping in the foreground", shell, |f| f.group == ping);
    assert!(!f.shell_is_foreground);
    assert!(same(f.cwd.as_path(), &dir), "{:?}", f.cwd);
    assert_eq!(foreground_group(shell), Some(ping));
    terminate(ping);
    let f = wait_fg("the shell again", shell, |f| f.shell_is_foreground);
    assert_eq!(f.group, shell);
    assert!(same(f.cwd.as_path(), &dir));
}

fn powershell() -> Option<String> {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let p = PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    p.is_file().then(|| p.display().to_string()).or_else(|| {
        println!("SKIPPED: powershell.exe is not installed");
        None
    })
}

#[test]
fn platform_foreground_reads_a_powershell_child() {
    let Some(ps) = powershell() else { return };
    let _g = lock();
    let (_t, dir) = temp_dir();
    let (_t2, dir2) = temp_dir();
    let (s, _rx) = spawn_cmd();
    let shell = s.pid();
    let _c = Cleanup(vec![shell]);
    // The process directory is set where PowerShell sets it, so the reader could read it.
    type_line(
        &s,
        &format!(
            "\"{ps}\" -NoLogo -NoProfile -NoExit -Command \"[Environment]::CurrentDirectory='{}'\"",
            dir.display()
        ),
    );
    let pid = wait_for("powershell in the foreground", WAIT, || {
        group_now(shell).filter(|g| *g != shell)
    });
    // Its process directory is readable, but not trusted: the OS gives no directory for a
    // PowerShell, so the app keeps showing what the shell reports.
    wait_for("its process directory", WAIT, || {
        directory_of_pid(pid).filter(|d| same(d, &dir))
    });
    assert!(
        foreground_now(shell).is_none(),
        "PowerShell must give no OS directory"
    );
    assert!(crate::platform::foreground(shell).is_none());
    // `Set-Location` moves PowerShell's own location, not the process directory: the reason.
    type_line(&s, &format!("Set-Location '{}'", dir2.display()));
    std::thread::sleep(Duration::from_secs(2));
    println!(
        "after Set-Location: process directory {:?}, target {:?}",
        directory_of_pid(pid),
        dir2
    );
    // Leaving PowerShell gives the shell back, with its directory.
    type_line(&s, "exit");
    wait_fg("the shell again", shell, |f| f.shell_is_foreground);
    assert_eq!(group_now(shell), Some(shell));
}

#[test]
fn platform_foreground_reads_a_32_bit_process() {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let cmd32 = PathBuf::from(root).join(r"SysWOW64\cmd.exe");
    if !cmd32.is_file() {
        println!("SKIPPED: no SysWOW64\\cmd.exe");
        return;
    }
    let _g = lock();
    let (_t, dir) = temp_dir();
    let (s, _rx) = spawn_cmd();
    let shell = s.pid();
    let _c = Cleanup(vec![shell]);
    type_line(
        &s,
        &format!("\"{}\" /Q /K cd /d \"{}\"", cmd32.display(), dir.display()),
    );
    let f = wait_fg("the 32-bit cmd", shell, |f| {
        !f.shell_is_foreground && same(f.cwd.as_path(), &dir)
    });
    assert!(same(
        &directory_of_pid(f.group).expect("read through the 32-bit PEB"),
        &dir
    ));
    type_line(&s, "exit");
    wait_fg("the shell again", shell, |f| f.shell_is_foreground);
}

#[test]
fn platform_foreground_in_git_bash_if_installed() {
    let bash = PathBuf::from(r"C:\Program Files\Git\bin\bash.exe");
    if !bash.is_file() {
        println!("SKIPPED: Git Bash is not installed");
        return;
    }
    let _g = lock();
    let (_t, dir) = temp_dir();
    let (s, _rx) = spawn_cmd();
    let shell = s.pid();
    let _c = Cleanup(vec![shell]);
    // bash runs `sleep` in a directory it changed to with its own `cd` (a POSIX path).
    let posix = format!(
        "/{}{}",
        dir.to_string_lossy()
            .chars()
            .next()
            .unwrap_or('c')
            .to_ascii_lowercase(),
        dir.to_string_lossy()[2..].replace('\\', "/")
    );
    type_line(
        &s,
        &format!(
            "\"{}\" -c \"cd '{posix}' && exec sleep 60\"",
            bash.display()
        ),
    );
    let f = wait_fg("bash or sleep in the foreground", shell, |f| {
        !f.shell_is_foreground
    });
    let name = child_named(shell, "bash.exe").map(|_| "bash.exe");
    println!(
        "git bash: foreground pid {} (bash child of the shell: {name:?}), cwd {:?}, wanted {:?}",
        f.group, f.cwd, dir
    );
    // An MSYS process keeps an ordinary Windows directory, so it is read like any other.
    let f = wait_fg("the MSYS directory", shell, |f| same(f.cwd.as_path(), &dir));
    assert!(!f.shell_is_foreground);
    terminate(f.group);
}

#[test]
fn platform_foreground_a_gui_program_is_not_the_foreground() {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let wscript = PathBuf::from(root).join(r"System32\wscript.exe");
    if !wscript.is_file() {
        println!("SKIPPED: wscript.exe is not installed");
        return;
    }
    let _g = lock();
    let tmp = tempfile::tempdir().unwrap();
    let js = tmp.path().join("sleep.js");
    std::fs::write(&js, "WScript.Sleep(600000);\r\n").unwrap();
    let (s, _rx) = spawn_cmd();
    let shell = s.pid();
    let _c = Cleanup(vec![shell]);
    // Without `start` the shell waits for it, but it has no console: the shell stays foreground.
    type_line(
        &s,
        &format!(
            "\"{}\" //B //Nologo \"{}\"",
            wscript.display(),
            js.display()
        ),
    );
    let gui = wait_for("wscript", WAIT, || child_named(shell, "wscript.exe"));
    std::thread::sleep(Duration::from_millis(500));
    let f = foreground_now(shell).expect("foreground");
    println!(
        "gui program {gui}: foreground is {} (shell {shell})",
        f.group
    );
    assert!(f.shell_is_foreground, "a GUI program is not on the console");
}

#[test]
fn platform_foreground_of_a_dead_pid_is_none() {
    assert!(foreground_now(u32::MAX - 1).is_none());
}

/// rc.4 on-screen item 8: closing an idle local PowerShell tab still asked "still has a running
/// session". The close question needs the OS to say the shell itself is in the foreground, and it
/// asked `platform::foreground`, which gives nothing at all for a PowerShell (its process directory
/// is not trusted). Whether the shell is in the foreground does not depend on a directory.
#[test]
fn an_idle_powershell_shell_is_in_its_own_foreground() {
    let Some(ps) = powershell() else { return };
    let _g = lock();
    let spec = crate::spec::SpawnSpec {
        exec: ps,
        args: vec!["-NoLogo".into(), "-NoProfile".into()],
        cwd: None,
        env: std::env::vars_os().collect(),
        cols: 100,
        rows: 30,
    };
    let (s, _rx) = Session::spawn("t-ps-idle", spec).expect("spawn powershell.exe");
    let shell = s.pid();
    let _c = Cleanup(vec![shell]);
    wait_for("powershell's console", WAIT, || {
        group_now(shell).filter(|g| *g == shell)
    });
    // No OS directory for a PowerShell, by design: not what the close question may depend on.
    assert!(crate::platform::foreground(shell).is_none());
    assert_eq!(
        crate::platform::shell_in_foreground(shell),
        Some(true),
        "an idle PowerShell must count as the shell in the foreground"
    );
    // A program it runs is the foreground, and the shell is not.
    type_line(&s, "ping -t 127.0.0.1");
    let ping = wait_for("ping", WAIT, || child_named(shell, "ping.exe"));
    wait_for("ping in the foreground", WAIT, || {
        (crate::platform::shell_in_foreground(shell) == Some(false)).then_some(())
    });
    terminate(ping);
    wait_for("the shell again", WAIT, || {
        (crate::platform::shell_in_foreground(shell) == Some(true)).then_some(())
    });
}

/// Review of the rc.4 polish: Windows answered "nothing else runs" for every shell, so a program
/// the shell started on no console or another console (a GUI program, `Start-Job`'s worker,
/// `start`) never made closing the pane ask. Every live descendant of the shell counts now.
#[test]
fn a_program_the_shell_started_off_its_console_counts_as_running() {
    use crate::platform::{SessionProcs, session_procs};
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let wscript = PathBuf::from(root).join(r"System32\wscript.exe");
    if !wscript.is_file() {
        println!("SKIPPED: wscript.exe is not installed");
        return;
    }
    let _g = lock();
    let tmp = tempfile::tempdir().unwrap();
    let js = tmp.path().join("sleep.js");
    std::fs::write(&js, "WScript.Sleep(600000);\r\n").unwrap();
    let (s, _rx) = spawn_cmd();
    let shell = s.pid();
    let _c = Cleanup(vec![shell]);
    wait_fg("the shell", shell, |f| f.shell_is_foreground);
    assert_eq!(session_procs(shell), SessionProcs::None, "an idle shell");
    type_line(
        &s,
        &format!(
            "start \"\" \"{}\" //B //Nologo \"{}\"",
            wscript.display(),
            js.display()
        ),
    );
    let gui = wait_for("wscript", WAIT, || child_named(shell, "wscript.exe"));
    wait_fg("the shell, back at its prompt", shell, |f| {
        f.shell_is_foreground
    });
    assert_eq!(
        session_procs(shell),
        SessionProcs::Some,
        "wscript {gui} runs"
    );
    terminate(gui);
    wait_for("wscript gone", WAIT, || {
        (session_procs(shell) == SessionProcs::None).then_some(())
    });
}
