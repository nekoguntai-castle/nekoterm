//! Windows-only tests of what a closed tab leaves running (docs/windows-arm64.md, "Closing a tab").
//!
//! They start a real `cmd.exe` on a real pseudoconsole and look at the machine's process list,
//! so they run one at a time (`SERIAL`). Nothing here opens a window: the GUI-subsystem program
//! is `wscript.exe` in batch mode (`//B`) running a script that only sleeps.

use super::{Event, Session, State};
use crate::spec::SpawnSpec;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
};

static SERIAL: Mutex<()> = Mutex::new(());

#[derive(Clone, Debug)]
struct Proc {
    pid: u32,
    ppid: u32,
    name: String,
}

fn processes() -> Vec<Proc> {
    let mut v = Vec::new();
    // SAFETY: a documented snapshot; every handle is closed, the entry struct is sized before use.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() || snap as isize == -1 {
            return v;
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snap, &mut e);
        while ok != 0 {
            let n = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(0);
            v.push(Proc {
                pid: e.th32ProcessID,
                ppid: e.th32ParentProcessID,
                name: String::from_utf16_lossy(&e.szExeFile[..n]).to_ascii_lowercase(),
            });
            ok = Process32NextW(snap, &mut e);
        }
        CloseHandle(snap);
    }
    v
}

fn alive(pid: u32) -> bool {
    // SAFETY: the handle is closed before returning.
    unsafe {
        let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if h.is_null() {
            return false;
        }
        let r = WaitForSingleObject(h, 0);
        CloseHandle(h);
        r == WAIT_TIMEOUT
    }
}

fn terminate(pid: u32) {
    // SAFETY: the handle is closed before returning.
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if !h.is_null() {
            TerminateProcess(h, 1);
            CloseHandle(h);
        }
    }
}

fn wait_for<T>(what: &str, within: Duration, mut f: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + within;
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn gone(pid: u32, within: Duration) -> bool {
    let end = Instant::now() + within;
    while alive(pid) {
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    true
}

/// Kills what a test started even when an assertion fails.
struct Cleanup(Vec<u32>);
impl Drop for Cleanup {
    fn drop(&mut self) {
        for &p in &self.0 {
            terminate(p);
        }
    }
}

fn child_named(parent: u32, name: &str) -> Option<u32> {
    processes()
        .into_iter()
        .find(|p| p.ppid == parent && p.name == name)
        .map(|p| p.pid)
}

/// Every `conhost.exe` / `OpenConsole.exe` on the machine (pid, parent pid).
fn console_hosts() -> Vec<(u32, u32)> {
    processes()
        .into_iter()
        .filter(|p| p.name == "conhost.exe" || p.name == "openconsole.exe")
        .map(|p| (p.pid, p.ppid))
        .collect()
}

fn script(dir: &Path) -> PathBuf {
    let p = dir.join("sleep.vbs");
    std::fs::write(&p, "WScript.Sleep 600000\r\n").unwrap();
    p
}

fn spawn_cmd() -> (Session, tokio::sync::mpsc::Receiver<Event>) {
    let spec = SpawnSpec {
        exec: "cmd.exe".into(),
        args: vec!["/Q".into(), "/K".into()],
        cwd: None,
        env: std::env::vars_os().collect(),
        cols: 100,
        rows: 30,
    };
    let r = Session::spawn("t-close", spec).expect("spawn cmd.exe");
    println!("conpty: {:?}", r.0.conpty_source());
    r
}

/// Type `line` and wait until a child of the shell called `name` exists.
fn start_and_find(s: &Session, line: &str, name: &str) -> u32 {
    assert!(s.write_blocking(bytes::Bytes::from(format!("{line}\r\n"))));
    wait_for(name, Duration::from_secs(15), || child_named(s.pid(), name))
}

/// Wait for the final event, returning it and the time it took from `t0`.
fn final_event(rx: &mut tokio::sync::mpsc::Receiver<Event>, t0: Instant) -> (State, Duration) {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        match rx.try_recv() {
            Ok(Event::Exit(st)) => return (st, t0.elapsed()),
            Ok(_) => {}
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                assert!(Instant::now() < end, "no final event");
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => panic!("channel ended without a final event"),
        }
    }
}

/// No console host that appeared after `before` is left (hosts other programs own are not ours).
fn no_console_host_left(before: &[(u32, u32)]) {
    wait_for("console hosts to end", Duration::from_secs(10), || {
        let left: Vec<_> = console_hosts()
            .into_iter()
            .filter(|h| !before.contains(h))
            .collect();
        left.is_empty().then_some(())
    });
}

fn gui_program_survives(via_drop: bool) {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::tempdir().unwrap();
    let vbs = script(tmp.path());
    let before = console_hosts();
    let (s, mut rx) = spawn_cmd();
    let shell = s.pid();
    let gui = start_and_find(
        &s,
        &format!(
            "start \"\" \"{}\\System32\\wscript.exe\" //B //Nologo \"{}\"",
            std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into()),
            vbs.display()
        ),
        "wscript.exe",
    );
    let _c = Cleanup(vec![gui]);
    let t0 = Instant::now();
    if via_drop {
        drop(s);
        drop(rx);
    } else {
        s.kill();
        let (st, took) = final_event(&mut rx, t0);
        assert_eq!(st, State::Closed);
        println!("kill() -> Closed in {took:?}");
        drop(s); // the app drops the session after the tab closed: the job handle goes with it
    }
    assert!(
        gone(shell, Duration::from_secs(10)),
        "the shell is still running"
    );
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        alive(gui),
        "the GUI program started with `start` died with the tab"
    );
    no_console_host_left(&before);
    terminate(gui);
}

fn console_job_dies(via_drop: bool) {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let before = console_hosts();
    let (s, mut rx) = spawn_cmd();
    let shell = s.pid();
    let ping = start_and_find(&s, "start /b ping -t 127.0.0.1 >nul", "ping.exe");
    let _c = Cleanup(vec![ping]);
    let t0 = Instant::now();
    if via_drop {
        drop(s);
        drop(rx);
    } else {
        s.kill();
        let (st, took) = final_event(&mut rx, t0);
        assert_eq!(st, State::Closed);
        println!("kill() -> Closed in {took:?}");
        drop(s); // the app drops the session after the tab closed: the job handle goes with it
    }
    assert!(
        gone(shell, Duration::from_secs(10)),
        "the shell is still running"
    );
    assert!(
        gone(ping, Duration::from_secs(10)),
        "the background console job survived the close"
    );
    no_console_host_left(&before);
}

#[test]
fn a_gui_program_started_from_a_tab_survives_kill() {
    gui_program_survives(false);
}

#[test]
fn a_gui_program_started_from_a_tab_survives_drop() {
    gui_program_survives(true);
}

#[test]
fn a_background_console_job_dies_on_kill() {
    console_job_dies(false);
}

#[test]
fn a_background_console_job_dies_on_drop() {
    console_job_dies(true);
}

/// A console grandchild of a console child (`cmd /c ping -t`) dies too, and so does an
/// idle shell with nothing running.
#[test]
fn a_nested_console_tree_and_an_idle_shell_die_on_kill() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (s, mut rx) = spawn_cmd();
    let shell = s.pid();
    let sub = start_and_find(&s, "start /b cmd /c ping -t 127.0.0.1 >nul", "cmd.exe");
    let ping = wait_for("nested ping", Duration::from_secs(15), || {
        child_named(sub, "ping.exe")
    });
    let _c = Cleanup(vec![sub, ping]);
    s.kill();
    let (st, _) = final_event(&mut rx, Instant::now());
    assert_eq!(st, State::Closed);
    assert!(gone(shell, Duration::from_secs(10)));
    assert!(
        gone(sub, Duration::from_secs(10)),
        "the console child survived"
    );
    assert!(
        gone(ping, Duration::from_secs(10)),
        "the console grandchild survived"
    );

    let (s, mut rx) = spawn_cmd();
    let shell = s.pid();
    std::thread::sleep(Duration::from_millis(300));
    s.kill();
    let (st, _) = final_event(&mut rx, Instant::now());
    assert_eq!(st, State::Closed);
    assert!(gone(shell, Duration::from_secs(10)));
}

// ---------------------------------------------------------------------------
// Helpers run as separate processes by the tests below (`--ignored`, never by a plain test run)
// ---------------------------------------------------------------------------

/// A console program that answers every console control event (including "close") with "handled"
/// and keeps running: what a program that does not want to die with its console looks like.
#[test]
#[ignore = "helper process of the tests above"]
fn helper_ignores_console_close() {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    unsafe extern "system" fn handler(_: u32) -> i32 {
        1
    }
    // SAFETY: a valid handler function for the life of the process.
    unsafe { SetConsoleCtrlHandler(Some(handler), 1) };
    std::thread::sleep(Duration::from_secs(120));
}

fn this_exe_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
        })
        .unwrap_or_default()
}

#[test]
fn a_console_program_that_ignores_the_close_event_is_killed_too() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let exe = std::env::current_exe().unwrap();
    let (s, mut rx) = spawn_cmd();
    let shell = s.pid();
    let stubborn = start_and_find(
        &s,
        &format!(
            "start /b \"\" \"{}\" --exact pty::windows::close_tests::helper_ignores_console_close --ignored >nul",
            exe.display()
        ),
        &this_exe_name(),
    );
    let _c = Cleanup(vec![stubborn]);
    std::thread::sleep(Duration::from_millis(500)); // let it install its handler
    assert!(alive(stubborn), "the helper program ended on its own");
    let t0 = Instant::now();
    s.kill();
    let (st, took) = final_event(&mut rx, t0);
    assert_eq!(st, State::Closed);
    drop(s);
    assert!(gone(shell, Duration::from_secs(10)));
    let ok = gone(stubborn, Duration::from_secs(15));
    println!(
        "stubborn console program gone: {ok} after {:?} (Closed after {took:?})",
        t0.elapsed()
    );
    assert!(
        ok,
        "a console program that ignores CTRL_CLOSE_EVENT survived the close"
    );
}

/// The process that "crashes": opens a session, starts a background console job, prints their ids and
/// is gone without running any destructor (what `std::process::abort` does to the app).
#[test]
#[ignore = "helper process of the tests above"]
fn helper_opens_a_session_and_aborts() {
    let (s, _rx) = spawn_cmd();
    let ping = start_and_find(&s, "start /b ping -t 127.0.0.1 >nul", "ping.exe");
    println!("IDS {} {}", s.pid(), ping);
    use std::io::Write;
    let _ = std::io::stdout().flush();
    std::process::abort();
}

/// NekoTerm itself dying (crash, killed from the task manager) must not leave the shell or its
/// console children running: the pseudoconsole's pipes break and the job holding the shell closes.
#[test]
fn a_crash_of_the_app_leaves_no_shell_and_no_console_job() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "pty::windows::close_tests::helper_opens_a_session_and_aborts",
            "--ignored",
            "--nocapture",
        ])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let ids: Vec<u32> = text
        .lines()
        .find_map(|l| l.strip_prefix("IDS "))
        .map(|l| l.split(' ').filter_map(|n| n.trim().parse().ok()).collect())
        .unwrap_or_default();
    assert_eq!(ids.len(), 2, "helper output: {text}");
    let _c = Cleanup(ids.clone());
    assert!(
        gone(ids[0], Duration::from_secs(10)),
        "the shell outlived the app"
    );
    assert!(
        gone(ids[1], Duration::from_secs(10)),
        "the console job outlived the app"
    );
}

/// ProxyCommand keeps its whole-tree kill: dropping the guard ends `cmd.exe` and the real proxy
/// program under it (the job there has no breakaway, unlike the one of a terminal tab).
#[cfg(feature = "ssh")]
#[test]
fn proxy_command_tree_dies_with_its_guard() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mut cmd = crate::platform::shell_command("ping -t 127.0.0.1 >nul").unwrap();
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null());
        let child = cmd.spawn().unwrap();
        let cmd_pid = child.id().unwrap();
        let guard = crate::platform::guard_child(&child).unwrap();
        let ping = wait_for("the proxy program", Duration::from_secs(15), || {
            child_named(cmd_pid, "ping.exe")
        });
        let _c = Cleanup(vec![cmd_pid, ping]);
        drop(guard);
        assert!(gone(cmd_pid, Duration::from_secs(10)), "cmd.exe survived");
        assert!(
            gone(ping, Duration::from_secs(10)),
            "the proxy program survived"
        );
        drop(child);
    });
}
