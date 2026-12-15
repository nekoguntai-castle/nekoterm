//! PTY session lifecycle tests: spawn, exit status, signals, closing, reaping,
//! backpressure, coalescing, environment. They run real child processes.

use nekoterm_core::{CLOSE_GRACE, Event, Session, SpawnOptions, SpawnSpec, State};
use std::ffi::OsString;
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{Receiver, error::TryRecvError};

fn env() -> Vec<(OsString, OsString)> {
    vec![
        ("PATH".into(), "/usr/bin:/bin".into()),
        ("TERM".into(), "xterm".into()),
    ]
}

fn sh(script: &str) -> SpawnSpec {
    SpawnSpec {
        exec: "/bin/sh".into(),
        args: vec!["-c".into(), script.into()],
        cwd: None,
        env: env(),
        cols: 80,
        rows: 24,
    }
}

#[derive(Default, Debug)]
struct Got {
    data: Vec<u8>,
    frames: Vec<Vec<u8>>,
    end: Option<State>,
    /// Events seen after the final one (must stay 0).
    after_end: usize,
    /// The channel closed (the reader thread is gone).
    closed: bool,
}

/// Read events until the channel closes or `timeout` passes.
fn collect(rx: &mut Receiver<Event>, timeout: Duration) -> Got {
    let mut g = Got::default();
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        match rx.try_recv() {
            Ok(Event::Data(b)) => {
                if g.end.is_some() {
                    g.after_end += 1;
                }
                g.data.extend_from_slice(&b);
                g.frames.push(b.to_vec());
            }
            Ok(Event::Exit(s)) => {
                if g.end.is_some() {
                    g.after_end += 1;
                }
                g.end = Some(s);
            }
            Err(TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(2)),
            Err(TryRecvError::Disconnected) => {
                g.closed = true;
                break;
            }
        }
    }
    g
}

fn proc_gone(pid: u32) -> bool {
    // A reaped child has no /proc entry; a zombie still has one.
    !Path::new(&format!("/proc/{pid}")).exists()
}

fn wait_until(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + timeout;
    while Instant::now() < end {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    f()
}

#[test]
fn exit_status_is_reported_once_after_the_output() {
    let (s, mut rx) = Session::spawn("t-exit", sh("echo hello; exit 7")).expect("spawn");
    let pid = s.pid();
    let g = collect(&mut rx, Duration::from_secs(10));
    assert!(String::from_utf8_lossy(&g.data).contains("hello"));
    assert_eq!(g.end, Some(State::Exited(7)));
    assert_eq!(g.end.as_ref().and_then(State::code), Some(7));
    assert_eq!(g.after_end, 0);
    assert!(g.closed, "the channel closes after the final event");
    assert!(proc_gone(pid), "child reaped");
    assert_eq!(s.state(), State::Exited(7));
}

#[test]
fn clean_exit_is_code_zero() {
    let (_s, mut rx) = Session::spawn("t-zero", sh("exit 0")).expect("spawn");
    assert_eq!(
        collect(&mut rx, Duration::from_secs(10)).end,
        Some(State::Exited(0))
    );
}

#[test]
fn signal_death_has_no_exit_code() {
    let (s, mut rx) = Session::spawn("t-sig", sh("kill -TERM $$; sleep 5")).expect("spawn");
    let g = collect(&mut rx, Duration::from_secs(10));
    let end = g.end.expect("final event");
    assert_eq!(end, State::Signaled(libc_sigterm()));
    assert_eq!(
        end.code(),
        None,
        "a signal death must not look like exit code 0"
    );
    assert_eq!(end.signal(), Some(libc_sigterm()));
    assert_eq!(s.state(), end);
}

fn libc_sigterm() -> i32 {
    15
}

#[test]
fn kill_reports_closed_and_leaves_no_zombie() {
    let (s, mut rx) = Session::spawn("t-kill", sh("exec sleep 60")).expect("spawn");
    let pid = s.pid();
    assert!(Path::new(&format!("/proc/{pid}")).exists());
    s.kill();
    let g = collect(&mut rx, Duration::from_secs(10));
    assert_eq!(g.end, Some(State::Closed), "{g:?}");
    assert_eq!(g.after_end, 0);
    assert!(g.closed);
    assert!(proc_gone(pid), "reaped before the final event");
    s.kill(); // idempotent
    assert_eq!(s.state(), State::Closed);
}

#[test]
fn dropping_a_session_closes_it() {
    let (s, mut rx) = Session::spawn("t-drop", sh("exec sleep 60")).expect("spawn");
    let pid = s.pid();
    drop(s);
    let g = collect(&mut rx, Duration::from_secs(10));
    assert_eq!(g.end, Some(State::Closed), "{g:?}");
    assert!(proc_gone(pid));
}

#[test]
fn dropping_session_and_receiver_leaves_nothing_behind() {
    let (s, rx) = Session::spawn("t-dropall", sh("exec sleep 60")).expect("spawn");
    let pid = s.pid();
    drop(s);
    drop(rx);
    assert!(
        wait_until(Duration::from_secs(5), || proc_gone(pid)),
        "shell must die and be reaped"
    );
}

#[test]
fn a_shell_that_ignores_hangup_is_killed_and_reaped() {
    let (s, mut rx) = Session::spawn("t-nohup", sh("trap '' HUP; exec sleep 60")).expect("spawn");
    let pid = s.pid();
    // Let the trap take effect before the HUP.
    std::thread::sleep(Duration::from_millis(300));
    let t0 = Instant::now();
    s.kill();
    let g = collect(&mut rx, CLOSE_GRACE + Duration::from_secs(8));
    assert_eq!(g.end, Some(State::Closed), "{g:?}");
    let took = t0.elapsed();
    assert!(
        took >= CLOSE_GRACE - Duration::from_millis(200),
        "escalated too early: {took:?}"
    );
    assert!(proc_gone(pid), "no zombie");
}

#[test]
fn receiver_dropped_while_idle_hangs_up_the_child() {
    let (s, rx) = Session::spawn("t-rxidle", sh("exec cat")).expect("spawn");
    let pid = s.pid();
    std::thread::sleep(Duration::from_millis(200));
    drop(rx);
    assert!(
        wait_until(Duration::from_secs(5), || proc_gone(pid)),
        "idle child must be closed when nobody listens"
    );
    assert_eq!(s.state(), State::Closed);
}

#[test]
fn receiver_dropped_during_output_gets_sighup_before_sigkill() {
    let dir = tempfile::tempdir().expect("tempdir");
    let marker = dir.path().join("hup");
    let script = format!(
        "trap 'echo got-hup > {m}; exit 0' HUP; while :; do echo spam spam spam spam; done",
        m = marker.display()
    );
    let (s, mut rx) = Session::spawn("t-rxbusy", sh(&script)).expect("spawn");
    let pid = s.pid();
    // Make sure it is producing output, then walk away.
    let g = collect(&mut rx, Duration::from_millis(300));
    assert!(!g.data.is_empty());
    drop(rx);
    assert!(
        wait_until(Duration::from_secs(1), || marker.exists()),
        "SIGHUP must arrive well before the 2 s SIGKILL"
    );
    assert!(wait_until(Duration::from_secs(5), || proc_gone(pid)));
    drop(s);
}

#[test]
fn eof_while_a_grandchild_still_holds_the_tty() {
    let t0 = Instant::now();
    let (_s, mut rx) = Session::spawn("t-grand", sh("sleep 4 & echo started")).expect("spawn");
    let g = collect(&mut rx, Duration::from_secs(3));
    assert_eq!(g.end, Some(State::Exited(0)), "{g:?}");
    assert!(String::from_utf8_lossy(&g.data).contains("started"));
    assert!(
        t0.elapsed() < Duration::from_secs(3),
        "must not wait for the grandchild's hold on the tty"
    );
}

#[test]
fn slow_consumer_bounds_memory_and_loses_nothing() {
    const TOTAL: usize = 100 * 1024 * 1024;
    let (s, mut rx) =
        Session::spawn("t-bp", sh(&format!("exec head -c {TOTAL} /dev/zero"))).expect("spawn");
    let pid = s.pid();
    // Do not read at all. The child must stall once the pipeline is full.
    std::thread::sleep(Duration::from_millis(800));
    let wchar = |pid: u32| -> u64 {
        std::fs::read_to_string(format!("/proc/{pid}/io"))
            .ok()
            .and_then(|t| {
                t.lines().find_map(|l| {
                    l.strip_prefix("wchar: ")
                        .and_then(|v| v.trim().parse().ok())
                })
            })
            .unwrap_or(0)
    };
    let a = wchar(pid);
    std::thread::sleep(Duration::from_millis(500));
    let b = wchar(pid);
    assert_eq!(a, b, "the child must be blocked, not still writing");
    // 8 frames of at most 64 KiB, one 256 KiB read arena and the kernel's pty buffers.
    assert!(
        b < 4 * 1024 * 1024,
        "buffered {b} bytes before blocking; expected a few MiB at most"
    );
    // Now drain everything.
    let g = collect(&mut rx, Duration::from_secs(60));
    assert_eq!(g.data.len(), TOTAL);
    assert_eq!(g.end, Some(State::Exited(0)));
}

#[test]
fn small_writes_are_coalesced() {
    let (_s, mut rx) = Session::spawn(
        "t-coal",
        sh("i=0; while [ $i -lt 400 ]; do printf x; i=$((i+1)); done"),
    )
    .expect("spawn");
    let g = collect(&mut rx, Duration::from_secs(10));
    assert_eq!(g.data.len(), 400);
    assert!(
        g.frames.len() < 100,
        "{} frames for 400 tiny writes",
        g.frames.len()
    );
}

#[test]
fn frames_never_split_a_utf8_character() {
    let (_s, mut rx) = Session::spawn(
        "t-utf8",
        sh("i=0; while [ $i -lt 30 ]; do printf '\\343\\201'; printf '\\223'; i=$((i+1)); done"),
    )
    .expect("spawn");
    let g = collect(&mut rx, Duration::from_secs(10));
    assert_eq!(
        String::from_utf8_lossy(&g.data).matches('\u{3053}').count(),
        30
    );
    for f in &g.frames {
        assert!(
            std::str::from_utf8(f).is_ok(),
            "frame split inside a character: {f:?}"
        );
    }
}

#[test]
fn default_shell_env_is_scrubbed_of_terminal_identity() {
    let parent: Vec<(OsString, OsString)> = [
        ("PATH", "/usr/bin:/bin"),
        ("HOME", "/tmp"),
        ("TMUX", "/tmp/tmux-1000/default,1,0"),
        ("TMUX_PANE", "%3"),
        ("TERM_PROGRAM", "tmux"),
        ("TERM_PROGRAM_VERSION", "3.4"),
        ("KITTY_WINDOW_ID", "7"),
        ("KITTY_PID", "99"),
        ("VTE_VERSION", "7600"),
        ("WEZTERM_PANE", "1"),
        ("ALACRITTY_SOCKET", "/run/x"),
        ("WINDOWID", "12345"),
        ("TERMINFO", "/opt/kitty/terminfo"),
        ("TERM", "screen-256color"),
        ("COLUMNS", "300"),
        ("MY_OWN_VARIABLE", "keep"),
    ]
    .iter()
    .map(|(k, v)| (OsString::from(k), OsString::from(v)))
    .collect();
    let mut spec = SpawnSpec::default_shell_with_env(80, 24, parent);
    spec.exec = "/bin/sh".into();
    spec.args = vec!["-c".into(), "env".into()];
    let (_s, mut rx) = Session::spawn("t-env", spec).expect("spawn");
    let g = collect(&mut rx, Duration::from_secs(10));
    let text = String::from_utf8_lossy(&g.data).replace('\r', "");
    let vars: std::collections::HashMap<&str, &str> =
        text.lines().filter_map(|l| l.split_once('=')).collect();
    for gone in [
        "TMUX",
        "TMUX_PANE",
        "KITTY_WINDOW_ID",
        "KITTY_PID",
        "VTE_VERSION",
        "WEZTERM_PANE",
        "ALACRITTY_SOCKET",
        "WINDOWID",
        "TERMINFO",
        "COLUMNS",
    ] {
        assert!(
            !vars.contains_key(gone),
            "{gone} leaked into the shell:\n{text}"
        );
    }
    assert_eq!(vars.get("TERM_PROGRAM"), Some(&"NekoTerm"));
    assert!(
        vars.get("TERM_PROGRAM_VERSION")
            .is_some_and(|v| !v.is_empty() && *v != "3.4")
    );
    assert_eq!(vars.get("TERM"), Some(&"xterm-256color"));
    assert_eq!(vars.get("COLORTERM"), Some(&"truecolor"));
    assert_eq!(vars.get("MY_OWN_VARIABLE"), Some(&"keep"));
}

#[test]
fn spawn_failure_is_an_error_not_a_zombie() {
    let mut spec = sh("true");
    spec.exec = "/nonexistent/definitely-not-here".into();
    let e = Session::spawn("t-bad", spec).err().expect("must fail");
    assert!(
        e.contains("failed to execute") || e.contains("cannot start"),
        "{e}"
    );
    let mut spec = sh("true");
    spec.exec = "no-such-program-xyz".into();
    assert!(Session::spawn("t-bad2", spec).is_err());
}

#[test]
fn child_gets_a_controlling_tty_the_right_size_and_no_stray_descriptors() {
    let (s, mut rx) =
        Session::spawn("t-tty", sh("stty size; tty; ls /proc/self/fd")).expect("spawn");
    let _ = &s;
    let g = collect(&mut rx, Duration::from_secs(10));
    let text = String::from_utf8_lossy(&g.data).replace('\r', "");
    assert!(text.contains("24 80"), "{text}");
    assert!(text.contains("/dev/pts/"), "{text}");
    // 0,1,2 plus the directory descriptor `ls` itself opened.
    let fds: Vec<&str> = text.lines().skip(2).collect();
    assert!(fds.len() <= 4, "leaked descriptors: {fds:?}");
}

#[test]
fn resize_reaches_the_child() {
    let (s, mut rx) = Session::spawn("t-resize", sh("read x; stty size")).expect("spawn");
    s.resize(100, 30).expect("resize");
    assert!(s.try_write("\n".into()));
    let g = collect(&mut rx, Duration::from_secs(10));
    assert!(String::from_utf8_lossy(&g.data).contains("30 100"));
}

#[test]
fn input_reaches_the_child() {
    let (s, mut rx) = Session::spawn("t-in", sh("read a; echo got:$a")).expect("spawn");
    assert!(s.write_blocking("ping\r".into()));
    let g = collect(&mut rx, Duration::from_secs(10));
    assert!(String::from_utf8_lossy(&g.data).contains("got:ping"));
}

/// Voluntary context switches of the thread whose name starts with `prefix`.
fn thread_switches(prefix: &str) -> u64 {
    for e in std::fs::read_dir("/proc/self/task")
        .expect("task dir")
        .flatten()
    {
        let comm = std::fs::read_to_string(e.path().join("comm")).unwrap_or_default();
        if comm.trim() == prefix {
            let st = std::fs::read_to_string(e.path().join("status")).unwrap_or_default();
            return st
                .lines()
                .find_map(|l| {
                    l.strip_prefix("voluntary_ctxt_switches:")
                        .and_then(|v| v.trim().parse().ok())
                })
                .unwrap_or(0);
        }
    }
    panic!("thread {prefix} not found");
}

#[test]
fn an_idle_session_costs_no_wakeups() {
    let (s, _rx) = Session::spawn("idle", sh("exec cat")).expect("spawn");
    std::thread::sleep(Duration::from_millis(400));
    let a = thread_switches("pty-read-idle");
    std::thread::sleep(Duration::from_millis(1500));
    let b = thread_switches("pty-read-idle");
    // The old waitpid poll woke up 10 times a second (15 here).
    assert!(
        b - a <= 1,
        "reader woke {} times in 1.5 s while idle",
        b - a
    );
    drop(s);
}

#[test]
fn without_pidfd_the_fallback_still_detects_exit_and_close() {
    let opts = SpawnOptions {
        poll_fallback: true,
    };
    let (_s, mut rx) = Session::spawn_with("t-fb1", sh("sleep 0.3; exit 5"), opts).expect("spawn");
    assert_eq!(
        collect(&mut rx, Duration::from_secs(10)).end,
        Some(State::Exited(5))
    );
    let (s, mut rx) = Session::spawn_with("t-fb2", sh("exec sleep 60"), opts).expect("spawn");
    let pid = s.pid();
    s.kill();
    assert_eq!(
        collect(&mut rx, Duration::from_secs(10)).end,
        Some(State::Closed)
    );
    assert!(proc_gone(pid));
    // And it is the polling kind: it does wake up while idle.
    let (s, _rx) = Session::spawn_with("fbidle", sh("exec cat"), opts).expect("spawn");
    std::thread::sleep(Duration::from_millis(300));
    let a = thread_switches("pty-read-fbidle");
    std::thread::sleep(Duration::from_millis(1000));
    assert!(thread_switches("pty-read-fbidle") - a >= 5);
    drop(s);
}

#[test]
fn many_sessions_can_be_opened_and_dropped() {
    let mut pids = Vec::new();
    for i in 0..20 {
        let (s, rx) = Session::spawn(&format!("t-many{i}"), sh("exec sleep 60")).expect("spawn");
        pids.push(s.pid());
        drop(s);
        drop(rx);
    }
    for pid in pids {
        assert!(
            wait_until(Duration::from_secs(5), || proc_gone(pid)),
            "pid {pid} left behind"
        );
    }
}

/// A start folder that does not exist: the shell starts elsewhere, and the spawn says which
/// folder it could not use (audit 4, F3).
#[test]
fn spawn_reports_the_folder_it_could_not_use() {
    let missing = std::env::temp_dir().join("nekoterm-no-such-start-folder-f3");
    assert!(!missing.exists());
    let mut spec = sh("exit 0");
    spec.cwd = Some(missing.clone());
    let (s, _rx) = Session::spawn("t-nocwd", spec).expect("spawn");
    let fb = s.cwd_fallback().expect("the unused folder is reported");
    assert_eq!(fb.folder, missing);
    assert_eq!(fb.reason, nekoterm_core::DirCheck::NotDir);
    // A folder that is there is used and nothing is reported; nor without a folder.
    let mut spec = sh("exit 0");
    spec.cwd = Some(std::env::temp_dir());
    let (ok, _rx) = Session::spawn("t-cwd", spec).expect("spawn");
    assert!(ok.cwd_fallback().is_none());
    let (none, _rx) = Session::spawn("t-nocwd2", sh("exit 0")).expect("spawn");
    assert!(none.cwd_fallback().is_none());
}
