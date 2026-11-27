//! Windows-only stress and edge-case tests of the ConPTY backend, on a real pseudoconsole (no window
//! is opened). They share `close_tests::lock()` with the close tests, so only one session test runs at a time.
//!
//! Long ones are `#[ignore]`; run them with
//! `cargo test -p nekoterm-core --lib pty::windows::stress_tests -- --ignored --test-threads=1`.
//! The `sideloaded_*` tests copy the test executable next to Microsoft's `conpty.dll` + `OpenConsole.exe`
//! (`NEKOTERM_CONPTY_PKG=<extracted package dir>`, see docs/windows-arm64.md) and run the stress test in
//! that copy, which must then report `ConptySource::Sideloaded`; without the variable they print SKIPPED.

use super::close_tests::{lock, no_console_host_left, our_console_hosts, wait_for};
use super::{ConptySource, Event, Session, State};
use crate::spec::SpawnSpec;
use bytes::Bytes;
use std::path::PathBuf;
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};

const GRACE_SLACK: Duration = Duration::from_secs(8);

fn spec(exec: &str, args: &[&str]) -> SpawnSpec {
    SpawnSpec {
        exec: exec.into(),
        args: args.iter().map(|s| s.to_string()).collect(),
        cwd: None,
        env: std::env::vars_os().collect(),
        cols: 100,
        rows: 30,
    }
}

/// When the test runs in the sideloaded copy, the session must say so (and the other way round).
fn check_source(s: &Session) {
    if let Ok(want) = std::env::var("NEKOTERM_EXPECT_CONPTY") {
        let want = if want == "sideloaded" {
            ConptySource::Sideloaded
        } else {
            ConptySource::Kernel32
        };
        assert_eq!(s.conpty_source(), want);
    }
}

fn open(args: &[&str]) -> (Session, std_mpsc::Receiver<Collected>) {
    open_spec(spec("cmd.exe", args))
}

fn open_spec(sp: SpawnSpec) -> (Session, std_mpsc::Receiver<Collected>) {
    let (s, rx) = Session::spawn("t-stress", sp).expect("spawn");
    check_source(&s);
    (s, collect(rx))
}

struct Collected {
    state: State,
    /// The last bytes of output (at most 64 KiB kept).
    tail: Vec<u8>,
    total: usize,
    first_data: Option<Instant>,
    last_data: Option<Instant>,
}

impl Collected {
    fn tail_str(&self) -> String {
        String::from_utf8_lossy(&self.tail).into_owned()
    }
}

/// Consume the events on a thread (as the app does), until the final one.
fn collect(mut rx: tokio::sync::mpsc::Receiver<Event>) -> std_mpsc::Receiver<Collected> {
    let (tx, out) = std_mpsc::channel();
    std::thread::spawn(move || {
        let mut c = Collected {
            state: State::Failed("channel closed without a final event".into()),
            tail: Vec::new(),
            total: 0,
            first_data: None,
            last_data: None,
        };
        while let Some(ev) = rx.blocking_recv() {
            match ev {
                Event::Data(b) => {
                    c.total += b.len();
                    let now = Instant::now();
                    c.first_data.get_or_insert(now);
                    c.last_data = Some(now);
                    c.tail.extend_from_slice(&b);
                    if c.tail.len() > 128 * 1024 {
                        let cut = c.tail.len() - 64 * 1024;
                        c.tail.drain(..cut);
                    }
                }
                Event::Exit(st) => {
                    c.state = st;
                    break;
                }
            }
        }
        let _ = tx.send(c);
    });
    out
}

fn finish(rx: &std_mpsc::Receiver<Collected>, within: Duration) -> Collected {
    rx.recv_timeout(within)
        .unwrap_or_else(|_| panic!("no final event within {within:?}"))
}

/// xorshift64: reproducible "random" sizes.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn handle_count() -> u32 {
    let mut n = 0u32;
    // SAFETY: the pseudo handle of the current process and a valid out pointer.
    unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut n) };
    n
}

// ---------------------------------------------------------------------------
// 1. Resize storm while the child floods output
// ---------------------------------------------------------------------------

const FLOOD: &str = "for /l %i in (1,1,20000) do @echo line %i";

fn resize_storm() {
    let _g = lock();
    let before = our_console_hosts();
    let (s, rx) = open(&["/c", FLOOD]);
    let t0 = Instant::now();
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut at: Vec<Instant> = Vec::new();
    let mut err = 0u32;
    for i in 0..500 {
        let (c, r) = match i {
            0 => (0, 0),
            1 => (0, 40),
            2 => (120, 0),
            3 => (1, 1),
            4 => (500, 200),
            // The last ones stay wide enough that the final line cannot wrap.
            490.. => (40 + rng.below(461) as u16, rng.below(201) as u16),
            _ => (rng.below(501) as u16, rng.below(201) as u16),
        };
        match s.resize(c, r) {
            Ok(()) => at.push(Instant::now()),
            Err(_) => {
                // Only the end of the session may refuse (the exit can land at any moment).
                assert!(i > 4, "resize {c}x{r} refused at the start of the storm");
                err += 1;
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let storm = t0.elapsed();
    let _ = s.resize(300, 40); // wide, before the tail is looked at (refused if the child is already gone)
    let c = finish(&rx, Duration::from_secs(60));
    // Overlap: resizes made after the first and before the last output.
    let (first, last) = (c.first_data, c.last_data);
    let during = at
        .iter()
        .filter(|t| Some(**t) > first && Some(**t) < last)
        .count();
    println!(
        "resize storm: {} ok, {err} refused, {during} while output was flowing, storm {storm:?}, session {:?}, {} bytes",
        at.len(),
        t0.elapsed(),
        c.total
    );
    assert!(during >= 50, "only {during} resizes overlapped the output");
    assert_eq!(c.state, State::Exited(0), "tail: {}", c.tail_str());
    assert!(
        c.tail_str().contains("line 20000"),
        "tail lost: {}",
        c.tail_str()
    );
    drop(s);
    no_console_host_left(&before);
}

#[test]
fn resize_storm_under_flood() {
    resize_storm();
}

// ---------------------------------------------------------------------------
// 2. Resize after exit and after kill
// ---------------------------------------------------------------------------

#[test]
fn resize_after_exit_and_after_kill_is_an_error() {
    let _g = lock();
    // After a natural exit.
    let (s, rx) = open(&["/c", "exit 3"]);
    let c = finish(&rx, Duration::from_secs(20));
    assert_eq!(c.state, State::Exited(3));
    for (cols, rows) in [(80, 24), (0, 0), (500, 200)] {
        assert!(
            s.resize(cols, rows).is_err(),
            "resize {cols}x{rows} after exit"
        );
    }
    assert_eq!(s.state(), State::Exited(3), "state changed by resize");
    s.kill();
    assert_eq!(s.state(), State::Exited(3), "kill replaced the exit state");

    // After kill(): refused at once (Closing), and after the final event (Closed).
    let (s, rx) = open(&["/K"]);
    std::thread::sleep(Duration::from_millis(300));
    s.resize(90, 20).expect("resize while running");
    // Zero sizes are clamped, not refused, on a live session.
    for (cols, rows) in [(0, 0), (0, 40), (120, 0)] {
        s.resize(cols, rows)
            .unwrap_or_else(|e| panic!("resize {cols}x{rows} on a live session: {e}"));
    }
    s.kill();
    assert!(s.resize(80, 24).is_err(), "resize while closing");
    let c = finish(&rx, Duration::from_secs(10));
    assert_eq!(c.state, State::Closed);
    assert!(s.resize(80, 24).is_err(), "resize after Closed");
    assert!(s.resize(0, 0).is_err());
    assert_eq!(s.state(), State::Closed);
    s.kill_hard();
    assert_eq!(s.state(), State::Closed);
}

// ---------------------------------------------------------------------------
// 3. A huge input write
// ---------------------------------------------------------------------------

/// 1 MB through `write_blocking` to a child that does not read (`ping`), and to one that reads late (`more`
/// after a pause); the API returns at once, and `kill()` ends the session although the writer thread is
/// blocked in `WriteFile`.
fn huge_write(child: &str) {
    let _g = lock();
    let before = our_console_hosts();
    let (s, rx) = open(&["/c", child]);
    let big = Bytes::from(vec![b'a'; 1024 * 1024]);
    let t0 = Instant::now();
    assert!(s.write_blocking(big.clone()));
    let first = t0.elapsed();
    // Keep queueing until the bounded queue refuses (the writer is stuck), never blocking this thread.
    let mut queued = 1;
    while s.try_write(big.clone()) && queued < 400 {
        queued += 1;
    }
    println!(
        "{child}: first 1 MB write_blocking took {first:?}, {queued} MB queued after {:?}",
        t0.elapsed()
    );
    assert!(
        first < Duration::from_secs(2),
        "write_blocking blocked: {first:?}"
    );
    std::thread::sleep(Duration::from_millis(500));
    // A producer blocked on a full queue is released by the close.
    let blocked = {
        let tx = s.input_tx.clone();
        let big = big.clone();
        std::thread::spawn(move || {
            let mut n = 0;
            while tx.blocking_send(big.clone()).is_ok() {
                n += 1;
                if n > 1000 {
                    return false;
                }
            }
            true
        })
    };
    std::thread::sleep(Duration::from_millis(300));
    let t1 = Instant::now();
    s.kill();
    let c = finish(&rx, Duration::from_secs(2) + GRACE_SLACK);
    println!("{child}: kill() -> {:?} in {:?}", c.state, t1.elapsed());
    assert_eq!(c.state, State::Closed);
    wait_for("the blocked producer to be released", GRACE_SLACK, || {
        blocked.is_finished().then_some(())
    });
    assert!(
        blocked.join().unwrap_or(false),
        "the producer was not released by the close"
    );
    drop(s);
    no_console_host_left(&before);
}

#[test]
fn huge_write_to_a_child_that_does_not_read_then_kill() {
    huge_write("ping -n 60 127.0.0.1 >nul");
}

#[test]
fn huge_write_to_a_child_that_reads_late_then_kill() {
    huge_write("ping -n 4 127.0.0.1 >nul & more");
}

// ---------------------------------------------------------------------------
// 4. Many concurrent sessions
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Tally {
    done: u32,
    bad: Vec<String>,
}

fn many_sessions(threads: usize, run_for: Duration) {
    let _g = lock();
    // Warm up: loads conpty.dll once and lets lazily created handles exist before the baseline.
    {
        let (_s, rx) = open(&["/c", "exit 0"]);
        finish(&rx, Duration::from_secs(20));
    }
    no_console_host_left(&[]);
    std::thread::sleep(Duration::from_millis(500));
    let h0 = handle_count();
    let hosts0 = our_console_hosts();
    let tally = Arc::new(Mutex::new(Tally::default()));
    let end = Instant::now() + run_for;
    let t0 = Instant::now();
    let workers: Vec<_> = (0..threads)
        .map(|w| {
            let tally = tally.clone();
            std::thread::spawn(move || {
                let mut rng = Rng(0x1234_5678_9ABC_DEF1 ^ ((w as u64 + 1) * 0x9E37_79B9));
                let mut i = 0u64;
                while Instant::now() < end {
                    let r = one_session(&mut rng, i + w as u64);
                    let mut t = tally.lock().unwrap_or_else(|e| e.into_inner());
                    t.done += 1;
                    if let Err(e) = r {
                        t.bad.push(e);
                    }
                    i += 1;
                }
            })
        })
        .collect();
    for w in workers {
        w.join().expect("worker panicked");
    }
    let took = t0.elapsed();
    no_console_host_left(&hosts0);
    // The detached close / worker threads of dropped sessions are still finishing.
    let h1 = wait_for("handles to settle", Duration::from_secs(20), || {
        let h = handle_count();
        (h.abs_diff(h0) <= 4).then_some(h)
    });
    let t = tally.lock().unwrap_or_else(|e| e.into_inner());
    println!(
        "{} sessions on {threads} threads in {took:?}; handles {h0} -> {h1}; failures {}",
        t.done,
        t.bad.len()
    );
    assert!(t.bad.is_empty(), "{:?}", &t.bad[..t.bad.len().min(5)]);
    assert!(t.done as usize >= threads);
}

fn one_session(rng: &mut Rng, i: u64) -> Result<(), String> {
    match i % 4 {
        0 => {
            let (s, rx) = Session::spawn("t-many", spec("cmd.exe", &["/c", "echo hi"]))?;
            let c = collect(rx);
            let c = c
                .recv_timeout(Duration::from_secs(60))
                .map_err(|_| "echo: no exit")?;
            drop(s);
            if c.state != State::Exited(0) || !c.tail_str().contains("hi") {
                return Err(format!("echo: {:?} {:?}", c.state, c.tail_str()));
            }
        }
        1 => {
            let (s, rx) = Session::spawn("t-many", spec("cmd.exe", &["/K"]))?;
            let c = collect(rx);
            std::thread::sleep(Duration::from_millis(rng.below(150)));
            s.kill();
            let c = c
                .recv_timeout(Duration::from_secs(30))
                .map_err(|_| "kill: no exit")?;
            if c.state != State::Closed {
                return Err(format!("kill: {:?}", c.state));
            }
        }
        2 => {
            let (s, rx) = Session::spawn("t-many", spec("cmd.exe", &["/K"]))?;
            std::thread::sleep(Duration::from_millis(rng.below(100)));
            drop(s);
            drop(rx);
        }
        _ => {
            let (s, rx) = Session::spawn("t-many", spec("cmd.exe", &["/c", "exit 7"]))?;
            let c = collect(rx);
            let c = c
                .recv_timeout(Duration::from_secs(60))
                .map_err(|_| "exit: no exit")?;
            drop(s);
            if c.state != State::Exited(7) {
                return Err(format!("exit: {:?}", c.state));
            }
        }
    }
    Ok(())
}

/// The 3 s version (the 30-session one is below); ignored to keep the default suite fast.
#[test]
#[ignore = "3 s: cargo test -p nekoterm-core --lib pty::windows::stress_tests::ten_concurrent -- --ignored"]
fn ten_concurrent_sessions_for_three_seconds() {
    many_sessions(10, Duration::from_secs(3));
}

fn stress_secs() -> u64 {
    std::env::var("NEKOTERM_STRESS_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20)
}

#[test]
#[ignore = "20 s: cargo test -p nekoterm-core --lib pty::windows::stress_tests::thirty_concurrent -- --ignored"]
fn thirty_concurrent_sessions_for_twenty_seconds() {
    many_sessions(30, Duration::from_secs(stress_secs()));
}

// ---------------------------------------------------------------------------
// 5. Odd bytes from the child
// ---------------------------------------------------------------------------

/// Helper run as a child of the session by the test below: writes odd bytes, a marker, exits 5.
#[test]
#[ignore = "helper process of the tests below"]
fn helper_writes_odd_output() {
    use windows_sys::Win32::Storage::FileSystem::WriteFile;
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_OUTPUT_HANDLE, WriteConsoleW};
    // Only the session started by `odd_output` sets this; a plain `--ignored` run must not exit here.
    let Ok(mode) = std::env::var("NEKOTERM_STRESS_MODE") else {
        return;
    };
    // SAFETY: the standard output handle of this process (the pseudoconsole); buffers are live slices.
    unsafe {
        let h = GetStdHandle(STD_OUTPUT_HANDLE);
        let raw = |b: &[u8]| {
            let mut n = 0u32;
            WriteFile(
                h,
                b.as_ptr().cast(),
                b.len() as u32,
                &mut n,
                std::ptr::null_mut(),
            );
        };
        let wide = |w: &[u16]| {
            let mut n = 0u32;
            WriteConsoleW(
                h,
                w.as_ptr().cast(),
                w.len() as u32,
                &mut n,
                std::ptr::null(),
            );
        };
        match mode.as_str() {
            "bytes" => {
                raw(b"a\xff\xfe\x80\xc0\xaf\xed\xa0\x80\xf8\x88\x80\x80\x80 b\r\n");
                raw(b"nul:\0\0\0:end\r\n");
                raw(b"esc:\x1b[\x1b]\x1b[999999999;999999999H\x1bP\x07\x1b\\\r\n");
                raw(&[0x80u8; 5000]);
            }
            "surrogates" => {
                wide(&[
                    0xD800,
                    b'x' as u16,
                    0xDC00,
                    0xDC00,
                    0xD800,
                    0xD800,
                    b'\r' as u16,
                    b'\n' as u16,
                ]);
                wide(&[0xDBFF, 0xDFFF, 0xFFFF, 0xFFFE, 0, 0xD83D, 0xDE00]);
            }
            "longline" => {
                let line = vec![b'z'; 1024 * 1024];
                raw(&line);
            }
            _ => {}
        }
        raw(b"\r\nEND-MARKER\r\n");
    }
    std::process::exit(5);
}

fn odd_output(mode: &str) {
    let _g = lock();
    let me = std::env::current_exe().expect("current exe");
    let mut sp = spec(
        &me.to_string_lossy(),
        &[
            "--exact",
            "pty::windows::stress_tests::helper_writes_odd_output",
            "--ignored",
            "--nocapture",
        ],
    );
    sp.env.push(("NEKOTERM_STRESS_MODE".into(), mode.into()));
    let t0 = Instant::now();
    let (s, rx) = open_spec(sp);
    let c = finish(&rx, Duration::from_secs(60));
    println!(
        "{mode}: {} bytes in {:?}, state {:?}",
        c.total,
        t0.elapsed(),
        c.state
    );
    assert_eq!(c.state, State::Exited(5), "tail: {}", c.tail_str());
    assert!(c.tail_str().contains("END-MARKER"), "marker lost");
    if mode == "longline" {
        assert!(c.total >= 1024 * 1024, "only {} bytes arrived", c.total);
    }
    drop(s);
}

#[test]
fn invalid_utf8_nul_and_escape_bytes_pass_through() {
    odd_output("bytes");
}

#[test]
fn lone_surrogates_pass_through() {
    odd_output("surrogates");
}

#[test]
fn one_megabyte_line_without_newline_passes_through() {
    odd_output("longline");
}

// ---------------------------------------------------------------------------
// 6. The sideloaded pair
// ---------------------------------------------------------------------------

/// Run `cmd` to the end, killing it after `limit`. Returns (succeeded, stdout, stderr).
fn run_with_timeout(cmd: &mut std::process::Command, limit: Duration) -> (bool, String, String) {
    use std::io::Read;
    use std::process::Stdio;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run the copy");
    fn drain<R: Read + Send + 'static>(r: Option<R>) -> std::thread::JoinHandle<String> {
        std::thread::spawn(move || {
            let mut v = Vec::new();
            if let Some(mut r) = r {
                let _ = r.read_to_end(&mut v);
            }
            String::from_utf8_lossy(&v).into_owned()
        })
    }
    let out = drain(child.stdout.take());
    let err = drain(child.stderr.take());
    let end = Instant::now() + limit;
    let mut timed_out = false;
    let ok = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st.success(),
            Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                timed_out = true;
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
        }
    };
    let (o, e) = (
        out.join().unwrap_or_default(),
        err.join().unwrap_or_default(),
    );
    if timed_out {
        return (false, o, format!("{e}\n(killed after {limit:?})"));
    }
    (ok && o.contains("1 passed"), o, e)
}

/// Run `test` (an exact test path under this module) in a copy of the test exe that sits next to the
/// ARM64/x64 `conpty.dll` + `OpenConsole.exe`, which it must then use.
fn in_sideloaded_copy(test: &str, extra_env: &[(&str, &str)]) {
    let Some(pkg) = std::env::var_os("NEKOTERM_CONPTY_PKG") else {
        println!("SKIPPED: NEKOTERM_CONPTY_PKG not set");
        return;
    };
    let (dll, host) = if cfg!(target_arch = "aarch64") {
        (
            r"runtimes\win-arm64\native\conpty.dll",
            r"build\native\runtimes\arm64\OpenConsole.exe",
        )
    } else {
        (
            r"runtimes\win-x64\native\conpty.dll",
            r"build\native\runtimes\x64\OpenConsole.exe",
        )
    };
    let pkg = PathBuf::from(pkg);
    if !pkg.join(dll).is_file() || !pkg.join(host).is_file() {
        println!("SKIPPED: package files not present in {}", pkg.display());
        return;
    }
    let _g = lock();
    let dir = tempfile::tempdir().expect("tempdir");
    let exe = dir.path().join("stress-copy.exe");
    std::fs::copy(std::env::current_exe().expect("exe"), &exe).expect("copy test exe");
    std::fs::copy(pkg.join(dll), dir.path().join("conpty.dll")).expect("copy dll");
    std::fs::copy(pkg.join(host), dir.path().join("OpenConsole.exe")).expect("copy host");
    let mut cmd = std::process::Command::new(&exe);
    cmd.args([
        "--exact",
        test,
        "--include-ignored",
        "--nocapture",
        "--test-threads=1",
    ])
    .env("NEKOTERM_EXPECT_CONPTY", "sideloaded");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let t0 = Instant::now();
    let (ok, text, stderr) = run_with_timeout(&mut cmd, Duration::from_secs(120));
    println!("sideloaded {test}: {:?}\n{text}", t0.elapsed());
    assert!(ok, "{text}\n{stderr}");
    assert!(text.contains("1 passed"), "{text}");
}

/// Passes (printing SKIPPED) when `NEKOTERM_CONPTY_PKG` is not set: it then proves nothing about the
/// sideloaded pair. With the variable set it runs the storm in a copy that must use `conpty.dll`.
#[test]
fn sideloaded_resize_storm_skipped_without_conpty_pkg() {
    in_sideloaded_copy("pty::windows::stress_tests::resize_storm_under_flood", &[]);
}

#[test]
#[ignore = "about 25 s: needs NEKOTERM_CONPTY_PKG; cargo test -p nekoterm-core --lib pty::windows::stress_tests::sideloaded_many -- --ignored"]
fn sideloaded_many_sessions() {
    in_sideloaded_copy(
        "pty::windows::stress_tests::thirty_concurrent_sessions_for_twenty_seconds",
        &[],
    );
}
