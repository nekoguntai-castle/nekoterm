#![cfg(feature = "ssh")]
//! X11 forwarding. Three kinds of test:
//!
//! * protocol attacks against the client side, with a small hostile SSH server and a fake X
//!   server that records what reaches it (no docker, no X server needed);
//! * real X clients (`xdpyinfo`) on the docker fixture's sshd, forwarded to a local Xvfb that
//!   the test starts (`-auth`, so the real cookie matters);
//! * flood, concurrency and cancel behaviour through a raw X client on the remote side.
//!
//! The fixture tests skip with `NEKOTERM_SSH_TESTS=skip`, before anything is started. Xvfb must
//! be installed otherwise (`xvfb` on Debian).

mod common;
use common::hostile::{Behavior, Hostile};
use common::*;
use nekoterm_core::ssh::*;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Notify, broadcast};

const MIT: &[u8] = b"MIT-MAGIC-COOKIE-1";

// ------------------------------------------------------------------ helpers

fn local_hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "localhost".into())
}

fn xauth_entry(family: u16, addr: &[u8], number: u32, cookie: &[u8]) -> Vec<u8> {
    let mut v = family.to_be_bytes().to_vec();
    for s in [addr, number.to_string().as_bytes(), MIT, cookie] {
        v.extend_from_slice(&(s.len() as u16).to_be_bytes());
        v.extend_from_slice(s);
    }
    v
}

struct AuthFile {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

fn auth_file(entries: &[Vec<u8>]) -> AuthFile {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("Xauthority");
    std::fs::write(&path, entries.concat()).unwrap();
    AuthFile { _dir: dir, path }
}

fn random16() -> [u8; 16] {
    let mut b = [0u8; 16];
    getrandom_fill(&mut b);
    b
}

fn getrandom_fill(b: &mut [u8]) {
    getrandom::fill(b).expect("the operating system's random source");
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}

/// An X connection setup as a client sends it.
fn setup_bytes(little: bool, name: &[u8], cookie: &[u8]) -> Vec<u8> {
    let pad = |n: usize| (n + 3) & !3;
    let u16b = |v: u16| {
        if little {
            v.to_le_bytes()
        } else {
            v.to_be_bytes()
        }
    };
    let mut v = vec![if little { b'l' } else { b'B' }, 0];
    v.extend_from_slice(&u16b(11));
    v.extend_from_slice(&u16b(0));
    v.extend_from_slice(&u16b(name.len() as u16));
    v.extend_from_slice(&u16b(cookie.len() as u16));
    v.extend_from_slice(&[0, 0]);
    v.extend_from_slice(name);
    v.resize(12 + pad(name.len()), 0);
    v.extend_from_slice(cookie);
    v.resize(12 + pad(name.len()) + pad(cookie.len()), 0);
    v
}

/// A real X server for the test: Xvfb with an authority file of its own.
struct Xvfb {
    child: Child,
    number: u32,
    cookie: [u8; 16],
    auth: AuthFile,
}

static NEXT: AtomicU32 = AtomicU32::new(0);

impl Xvfb {
    fn start(listen_tcp: bool, extra: &[&str]) -> Xvfb {
        let cookie = random16();
        for attempt in 0..30u32 {
            let number =
                700 + (std::process::id() % 400) + NEXT.fetch_add(1, SeqCst) * 7 + attempt * 3;
            let number = number % 3000 + 100;
            if Path::new(&format!("/tmp/.X11-unix/X{number}")).exists()
                || Path::new(&format!("/tmp/.X{number}-lock")).exists()
            {
                continue;
            }
            let auth = auth_file(&[
                xauth_entry(256, local_hostname().as_bytes(), number, &cookie),
                xauth_entry(0, &[127, 0, 0, 1], number, &cookie),
            ]);
            let mut cmd = Command::new("Xvfb");
            cmd.arg(format!(":{number}"))
                .args(["-screen", "0", "640x480x24", "-auth"])
                .arg(&auth.path)
                .arg(if listen_tcp { "-listen" } else { "-nolisten" })
                .arg("tcp")
                .args(extra)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let mut child = cmd
                .spawn()
                .expect("cannot start Xvfb (install the `xvfb` package)");
            let t0 = Instant::now();
            loop {
                if Path::new(&format!("/tmp/.X11-unix/X{number}")).exists() {
                    return Xvfb {
                        child,
                        number,
                        cookie,
                        auth,
                    };
                }
                if child.try_wait().unwrap().is_some() || t0.elapsed() > Duration::from_secs(10) {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        panic!("could not start Xvfb on any display number");
    }
    fn display(&self) -> String {
        format!(":{}", self.number)
    }
    /// Stop the server (SIGTERM, so its socket and lock file go) and wait for it.
    fn stop(&mut self) {
        let _ = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status();
        let _ = self.child.wait();
    }
    /// Stop it and start another on the same display number with the same authority file: an X
    /// server restart, as the user sees it.
    fn restart(&mut self) {
        self.stop();
        self.child = Command::new("Xvfb")
            .arg(format!(":{}", self.number))
            .args(["-screen", "0", "640x480x24", "-auth"])
            .arg(&self.auth.path)
            .args(["-nolisten", "tcp"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("cannot start Xvfb");
        let t0 = Instant::now();
        while !Path::new(&format!("/tmp/.X11-unix/X{}", self.number)).exists() {
            assert!(
                t0.elapsed() < Duration::from_secs(10),
                "Xvfb did not come back"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Xvfb {
    fn drop(&mut self) {
        // SIGTERM lets Xvfb remove its socket and lock file.
        let _ = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status();
        for _ in 0..100 {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Clone, Copy)]
enum Mode {
    /// Answer with what was read (the setup too).
    Echo,
    /// Read and count.
    Sink,
    /// Do not read at all until `release` is notified, then act as a sink.
    Stall,
    /// After the setup, write 64 KiB chunks for ever (counted in `written`) and ignore input.
    Flood,
}

/// A fake X server on TCP `127.0.0.1:6000+n`. It never authenticates anything: it only records
/// what a connection sent first.
struct FakeX {
    number: u32,
    conns: Arc<AtomicUsize>,
    closed: Arc<AtomicUsize>,
    bytes: Arc<AtomicU64>,
    /// Bytes the fake server managed to write to its clients (`Mode::Flood`).
    written: Arc<AtomicU64>,
    setups: Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
    release: Arc<Notify>,
    task: tokio::task::JoinHandle<()>,
}

impl FakeX {
    async fn start(mode: Mode) -> FakeX {
        let mut found = None;
        for k in 0..400u32 {
            let n = 80 + (std::process::id() + NEXT.fetch_add(1, SeqCst) * 13 + k) % 500;
            if let Ok(l) = TcpListener::bind(("127.0.0.1", (6000 + n) as u16)).await {
                found = Some((n, l));
                break;
            }
        }
        let (number, listener) = found.expect("no free port in 6000..");
        let conns = Arc::new(AtomicUsize::new(0));
        let closed = Arc::new(AtomicUsize::new(0));
        let bytes = Arc::new(AtomicU64::new(0));
        let written = Arc::new(AtomicU64::new(0));
        let setups = Arc::new(std::sync::Mutex::new(Vec::new()));
        let release = Arc::new(Notify::new());
        let (c2, cl2, b2, s2, r2, w2) = (
            conns.clone(),
            closed.clone(),
            bytes.clone(),
            setups.clone(),
            release.clone(),
            written.clone(),
        );
        let task = tokio::spawn(async move {
            // Held so that a stalled connection stays open after its task would otherwise end.
            while let Ok((mut s, _)) = listener.accept().await {
                let (c, cl, b, st, r, w) = (
                    c2.clone(),
                    cl2.clone(),
                    b2.clone(),
                    s2.clone(),
                    r2.clone(),
                    w2.clone(),
                );
                tokio::spawn(async move {
                    let mut head = [0u8; 12];
                    if s.read_exact(&mut head).await.is_err() {
                        cl.fetch_add(1, SeqCst);
                        return;
                    }
                    let little = head[0] == b'l';
                    let rd = |i: usize| {
                        let v = [head[i], head[i + 1]];
                        usize::from(if little {
                            u16::from_le_bytes(v)
                        } else {
                            u16::from_be_bytes(v)
                        })
                    };
                    let pad = |n: usize| (n + 3) & !3;
                    let mut rest = vec![0u8; pad(rd(6)) + pad(rd(8))];
                    if s.read_exact(&mut rest).await.is_err() {
                        cl.fetch_add(1, SeqCst);
                        return;
                    }
                    let mut full = head.to_vec();
                    full.extend_from_slice(&rest);
                    st.lock().unwrap().push(full.clone());
                    c.fetch_add(1, SeqCst);
                    if let Mode::Echo = mode {
                        let _ = s.write_all(&full).await;
                    }
                    if let Mode::Stall = mode {
                        r.notified().await;
                    }
                    if let Mode::Flood = mode {
                        let chunk = vec![0xC3u8; 64 * 1024];
                        while let Ok(n) = s.write(&chunk).await {
                            w.fetch_add(n as u64, SeqCst);
                        }
                        cl.fetch_add(1, SeqCst);
                        return;
                    }
                    let mut buf = vec![0u8; 64 * 1024];
                    loop {
                        match s.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                b.fetch_add(n as u64, SeqCst);
                                if let Mode::Echo = mode
                                    && s.write_all(&buf[..n]).await.is_err()
                                {
                                    break;
                                }
                            }
                        }
                    }
                    cl.fetch_add(1, SeqCst);
                });
            }
        });
        FakeX {
            number,
            conns,
            closed,
            bytes,
            written,
            setups,
            release,
            task,
        }
    }
    fn display(&self) -> String {
        format!("127.0.0.1:{}", self.number)
    }
    fn auth(&self, real: &[u8]) -> AuthFile {
        auth_file(&[xauth_entry(0, &[127, 0, 0, 1], self.number, real)])
    }
    fn setup(&self, i: usize) -> Vec<u8> {
        self.setups.lock().unwrap()[i].clone()
    }
}

impl Drop for FakeX {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Events {
    rx: broadcast::Receiver<X11Event>,
    seen: Vec<X11Event>,
}

impl Events {
    fn new(c: &SshConnection) -> Events {
        Events {
            rx: c.x11_events().expect("forward_x11 is on"),
            seen: Vec::new(),
        }
    }
    fn pull(&mut self) {
        while let Ok(e) = self.rx.try_recv() {
            self.seen.push(e);
        }
    }
    async fn wait(&mut self, secs: u64, pred: impl Fn(&X11Event) -> bool) -> bool {
        self.pull();
        if self.seen.iter().any(&pred) {
            return true;
        }
        let end = tokio::time::Instant::now() + Duration::from_secs(secs);
        loop {
            match tokio::time::timeout_at(end, self.rx.recv()).await {
                Ok(Ok(e)) => {
                    let hit = pred(&e);
                    self.seen.push(e);
                    if hit {
                        return true;
                    }
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                _ => return false,
            }
        }
    }
}

/// The remote account has one `~/.Xauthority` that every session's sshd edits under a lock: tests
/// that use the fixture's X11 take turns, so they do not fight over that file (which is a
/// property of the shared fixture, not of what is tested).
async fn remote_lock() -> tokio::sync::MutexGuard<'static, ()> {
    static L: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    L.lock().await
}

async fn until(secs: u64, mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if f() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    f()
}

fn with_x11(mut o: Opts, display: &str, auth: &Path, trusted: bool) -> Opts {
    o.opts.forward_x11 = true;
    o.opts.forward_x11_trusted = trusted;
    o.opts.x11_display = Some(display.to_string());
    o.opts.x11_xauthority = Some(auth.to_path_buf());
    o
}

/// Run a command (no pty) with forwarding requested and return its output.
async fn run(c: &SshConnection, cmd: &str) -> String {
    let (_s, out) = run_keep(c, cmd).await;
    out
}

async fn run_keep(c: &SshConnection, cmd: &str) -> (ShellSession, String) {
    let mut o = c.shell_defaults();
    o.pty = false;
    o.command = Some(cmd.to_string());
    let (s, mut rx) = c.open_shell(&o).await.expect("open shell");
    let mut out = String::new();
    let end = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        match tokio::time::timeout_at(end, rx.recv()).await {
            Ok(Some(ShellEvent::Data(d))) => out.push_str(&String::from_utf8_lossy(&d)),
            Ok(Some(ShellEvent::EnvRefused(_))) => {}
            Ok(Some(ShellEvent::End(_))) | Ok(None) => break,
            Err(_) => panic!("command timed out: {cmd}\n{out}"),
        }
    }
    (s, out)
}

fn field(out: &str, key: &str) -> String {
    out.lines()
        .find_map(|l| l.strip_prefix(key))
        .unwrap_or("")
        .trim()
        .to_string()
}

async fn fixture_conn(
    fx: &Fx,
    display: &str,
    auth: &Path,
    trusted: bool,
) -> (SshConnection, Events) {
    let o = with_x11(
        key_opts(fx, fx.modern(), "id_ed25519"),
        display,
        auth,
        trusted,
    );
    let p = Arc::new(Script::new().accepting());
    let c = connect(&o.opts, &p).await.expect("connect");
    let ev = Events::new(&c);
    // Options stay alive for the known_hosts temp dir.
    std::mem::forget(o);
    (c, ev)
}

// ------------------------------------------------------------------ real X clients (docker + Xvfb)

#[tokio::test(flavor = "multi_thread")]
async fn xdpyinfo_works_over_the_forwarded_display() {
    let fx = fx!();
    let _serial = remote_lock().await;
    let x = Xvfb::start(false, &[]);
    let (c, mut ev) = fixture_conn(fx, &x.display(), &x.auth.path, true).await;
    let out = run(
        &c,
        "XLIST='for i in 1 2 3 4 5 6; do xauth list \"$DISPLAY\" 2>&1 | grep MIT && break; sleep 0.5; done'; echo DISPLAY=$DISPLAY; eval \"$XLIST\"; xdpyinfo >/tmp/info.$$.txt 2>&1; echo rc=$?; grep -m1 'vendor string' /tmp/info.$$.txt",
    )
    .await;
    assert_eq!(field(&out, "rc="), "0", "xdpyinfo failed: {out}");
    assert!(out.contains("vendor string"), "{out}");
    // The server side only ever saw the fake cookie.
    assert!(!out.contains(&hex(&x.cookie)), "real cookie leaked: {out}");
    assert!(out.contains("MIT-MAGIC-COOKIE-1"), "{out}");
    assert!(ev.wait(5, |e| *e == X11Event::Requested).await);
    assert!(ev.wait(5, |e| *e == X11Event::Active).await);
    assert!(
        ev.wait(5, |e| matches!(e, X11Event::Windows { open: 1 }))
            .await
    );
    assert!(
        ev.wait(5, |e| matches!(e, X11Event::Windows { open: 0 }))
            .await
    );
    let st = c.x11_status().unwrap();
    assert!(st.total_windows >= 1, "{st:?}");
    assert!(st.bytes_to_server > 0 && st.bytes_from_server > 0, "{st:?}");
    assert_eq!(st.refused_channels, 0, "{st:?}");
    assert!(until(5, || c.x11_status().unwrap().open_windows == 0).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn xdpyinfo_works_over_a_tcp_display() {
    let fx = fx!();
    let _serial = remote_lock().await;
    let x = Xvfb::start(true, &[]);
    let disp = format!("127.0.0.1:{}", x.number);
    let (c, _ev) = fixture_conn(fx, &disp, &x.auth.path, true).await;
    let out = run(&c, "xdpyinfo >/tmp/info.$$.txt 2>&1; echo rc=$?").await;
    assert_eq!(field(&out, "rc="), "0", "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn restricted_forwarding_limits_what_remote_clients_see() {
    let fx = fx!();
    let _serial = remote_lock().await;
    let x = Xvfb::start(false, &[]);
    let list = "xdpyinfo -queryExtensions >/tmp/info.$$.txt 2>&1; echo rc=$?; grep -c XTEST /tmp/info.$$.txt";
    let (c, _) = fixture_conn(fx, &x.display(), &x.auth.path, true).await;
    let trusted = run(&c, list).await;
    assert_eq!(field(&trusted, "rc="), "0", "{trusted}");
    assert!(
        trusted
            .lines()
            .any(|l| l.trim() != "0" && !l.starts_with("rc=")),
        "a trusted client should see XTEST: {trusted}"
    );
    let (c, mut ev) = fixture_conn(fx, &x.display(), &x.auth.path, false).await;
    let restricted = run(&c, list).await;
    assert_eq!(field(&restricted, "rc="), "0", "{restricted}");
    assert!(
        restricted.lines().any(|l| l.trim() == "0"),
        "a restricted client must not see XTEST: {restricted}"
    );
    assert!(ev.wait(5, |e| *e == X11Event::Active).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn restricted_mode_that_the_x_server_cannot_do_opens_the_shell_without_x11() {
    let fx = fx!();
    let _serial = remote_lock().await;
    let x = Xvfb::start(false, &["-extension", "SECURITY"]);
    let (c, mut ev) = fixture_conn(fx, &x.display(), &x.auth.path, false).await;
    // The shell opens and runs; it is only X11 that is off, and that is reported.
    let out = run(&c, "echo still-running; echo DISPLAY=${DISPLAY:-none}").await;
    assert!(out.contains("still-running"), "{out}");
    assert_eq!(
        field(&out, "DISPLAY="),
        "none",
        "no DISPLAY was set up: {out}"
    );
    let st = c.x11_status().unwrap();
    assert_eq!(st.state, X11State::Unavailable);
    assert_eq!(st.total_windows, 0);
    let Some(X11Refusal::RestrictedUnavailable(text)) = st.last_refusal else {
        panic!("wrong refusal: {:?}", c.x11_status());
    };
    assert!(text.contains("SECURITY"), "{text}");
    assert!(
        text.contains("ForwardX11Trusted"),
        "says how to opt out: {text}"
    );
    assert!(
        ev.wait(5, |e| matches!(
            e,
            X11Event::Unavailable(X11Refusal::RestrictedUnavailable(_))
        ))
        .await,
        "{:?}",
        ev.seen
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_cookie_injected_on_the_remote_side_never_reaches_the_x_server() {
    let fx = fx!();
    let _serial = remote_lock().await;
    let x = FakeX::start(Mode::Sink).await;
    let real = random16();
    let auth = x.auth(&real);
    let (c, mut ev) = fixture_conn(fx, &x.display(), &auth.path, true).await;
    // The remote user tampers with their cookie: xdpyinfo then presents a wrong one.
    let out = run(
        &c,
        "XAUTHORITY=/tmp/bad xauth add \"$DISPLAY\" . 00112233445566778899aabbccddeeff; XAUTHORITY=/tmp/bad xdpyinfo >/dev/null 2>&1; echo rc=$?",
    )
    .await;
    assert_ne!(field(&out, "rc="), "0", "{out}");
    assert!(
        ev.wait(5, |e| *e
            == X11Event::ChannelRefused(X11Refusal::WrongCookie))
            .await,
        "{:?}",
        ev.seen
    );
    assert_eq!(x.conns.load(SeqCst), 0, "the X server was contacted");
    assert_eq!(x.bytes.load(SeqCst), 0);
    let st = c.x11_status().unwrap();
    assert_eq!(st.last_refusal, Some(X11Refusal::WrongCookie));
    assert!(st.refused_channels >= 1);
    // The right cookie takes the same path and does reach it.
    // (The fake X server never answers, so the client is cut off by `timeout`.)
    let out = run(&c, "timeout 3 xdpyinfo >/dev/null 2>&1; echo rc=$?").await;
    assert!(!out.is_empty());
    assert!(
        until(5, || x.conns.load(SeqCst) == 1).await,
        "the real client should get through"
    );
    // And what it received was the real cookie, not the fake one.
    let setup = x.setup(0);
    assert!(contains(&setup, &real));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_cookie_connects_without_authorization_and_the_denial_is_reported() {
    let fx = fx!();
    let _serial = remote_lock().await;
    // A server that requires the cookie, and an authority file that has none for it.
    let x = Xvfb::start(false, &[]);
    let empty = auth_file(&[]);
    let (c, mut ev) = fixture_conn(fx, &x.display(), &empty.path, true).await;
    let out = run(&c, "xdpyinfo >/dev/null 2>&1; echo rc=$?").await;
    assert_ne!(field(&out, "rc="), "0", "{out}");
    assert!(
        ev.wait(5, |e| matches!(
            e,
            X11Event::ChannelRefused(X11Refusal::LocalServerDenied {
                had_cookie: false,
                ..
            })
        ))
        .await,
        "{:?}",
        ev.seen
    );
    let text = format!("{:?}", c.x11_status().unwrap().last_refusal);
    assert!(text.contains("LocalServerDenied"), "{text}");
    // A denied connection is a refusal, not a window.
    let st = c.x11_status().unwrap();
    assert_eq!(st.total_windows, 0, "{st:?}");
    assert!(until(5, || c.x11_status().unwrap().open_windows == 0).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_local_x_server_is_reported() {
    let fx = fx!();
    let _serial = remote_lock().await;
    let auth = auth_file(&[]);
    // A display nobody serves.
    let (c, mut ev) = fixture_conn(fx, ":2999", &auth.path, true).await;
    let out = run(&c, "xdpyinfo >/dev/null 2>&1; echo rc=$?").await;
    assert_ne!(field(&out, "rc="), "0", "{out}");
    assert!(
        ev.wait(5, |e| matches!(
            e,
            X11Event::ChannelRefused(X11Refusal::NoLocalServer(_))
        ))
        .await,
        "{:?}",
        ev.seen
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_refuses_x11_is_reported_and_the_session_goes_on() {
    let fx = fx!();
    let _serial = remote_lock().await;
    let mut o = base_opts(fx, fx.port("PORT_KBD"), &[AuthMethod::KeyboardInteractive]);
    o.opts.forward_x11 = true;
    o.opts.forward_x11_trusted = true;
    o.opts.x11_display = Some(":0".into());
    let p = Arc::new(Script::new().with_kbd(&["secret-pw"]).accepting());
    let c = connect(&o.opts, &p).await.expect("connect");
    let mut ev = Events::new(&c);
    let out = run(&c, "echo still-running").await;
    assert!(out.contains("still-running"), "{out}");
    assert!(ev.wait(5, |e| *e == X11Event::Requested).await);
    assert!(
        ev.wait(5, |e| *e == X11Event::RefusedByServer).await,
        "{:?}",
        ev.seen
    );
    assert_eq!(c.x11_status().unwrap().state, X11State::RefusedByServer);
}

#[tokio::test(flavor = "multi_thread")]
async fn many_concurrent_x_clients() {
    let fx = fx!();
    let _serial = remote_lock().await;
    let x = Xvfb::start(false, &[]);
    let (c, _) = fixture_conn(fx, &x.display(), &x.auth.path, true).await;
    let out = run(
        &c,
        "for i in $(seq 32); do (xdpyinfo >/dev/null 2>&1 && echo OK) & done; wait",
    )
    .await;
    let ok = out.lines().filter(|l| l.trim() == "OK").count();
    assert_eq!(ok, 32, "{out}");
    let st = c.x11_status().unwrap();
    assert!(st.total_windows >= 32, "{st:?}");
    assert_eq!(st.refused_channels, 0, "{st:?}");
    assert!(until(5, || c.x11_status().unwrap().open_windows == 0).await);
}

// ------------------------------------------------------------------ raw clients through sshd

/// A long-lived session with forwarding on and the display and cookie the remote side was given.
struct Remote {
    _session: ShellSession,
    port: u16,
    fake: Vec<u8>,
    /// The shell ended, with this status (`None` while it runs).
    ended: Arc<std::sync::Mutex<Option<ShellEnd>>>,
}

async fn remote_display(c: &SshConnection) -> Remote {
    remote_display_then(c, "sleep 600").await
}

/// Like [`remote_display`], with `after` run once the display is ready (it ends the session).
async fn remote_display_then(c: &SshConnection, after: &str) -> Remote {
    let mut o = c.shell_defaults();
    o.pty = false;
    o.command = Some(format!(
        "echo D=$DISPLAY; for i in 1 2 3 4 5 6; do xauth list \"$DISPLAY\" 2>&1 | grep MIT && break; sleep 0.5; done; echo READY; {after}"
    ));
    let (s, mut rx) = c.open_shell(&o).await.expect("shell");
    let mut out = String::new();
    while !out.contains("READY") {
        match tokio::time::timeout(Duration::from_secs(20), rx.recv()).await {
            Ok(Some(ShellEvent::Data(d))) => out.push_str(&String::from_utf8_lossy(&d)),
            other => panic!("no display from the remote side: {other:?} {out}"),
        }
    }
    // Keep reading so the session never stalls on output.
    let ended = Arc::new(std::sync::Mutex::new(None));
    let e2 = ended.clone();
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            if let ShellEvent::End(end) = ev {
                *e2.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(end);
            }
        }
    });
    let d = field(&out, "D=");
    // localhost:10.0
    let n: u16 = d
        .rsplit_once(':')
        .and_then(|(_, r)| r.split('.').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("odd DISPLAY {d:?} in {out:?}"));
    let cookie = out
        .lines()
        .find(|l| l.contains("MIT-MAGIC-COOKIE-1"))
        .and_then(|l| l.split_whitespace().last())
        .unwrap_or_else(|| panic!("no cookie in {out:?}"));
    Remote {
        _session: s,
        port: 6000 + n,
        fake: unhex(cookie),
        ended,
    }
}

async fn raw_client(c: &SshConnection, r: &Remote) -> ChannelIo {
    let mut s = c
        .open_direct_tcpip("127.0.0.1", r.port)
        .await
        .expect("connect to the display");
    s.write_all(&setup_bytes(true, MIT, &r.fake))
        .await
        .expect("setup");
    s
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_and_close_in_the_middle_of_a_stream() {
    let fx = fx!();
    let _serial = remote_lock().await;
    let x = FakeX::start(Mode::Sink).await;
    let real = random16();
    let auth = x.auth(&real);
    let (c, mut ev) = fixture_conn(fx, &x.display(), &auth.path, true).await;
    let r = remote_display(&c).await;

    // The remote client goes away in the middle of a stream.
    let mut s = raw_client(&c, &r).await;
    assert!(until(10, || x.conns.load(SeqCst) == 1).await);
    let chunk = vec![7u8; 64 * 1024];
    for _ in 0..200 {
        s.write_all(&chunk).await.unwrap();
    }
    drop(s);
    assert!(
        until(10, || c.x11_status().unwrap().open_windows == 0).await,
        "{:?}",
        c.x11_status()
    );
    assert!(
        until(10, || x.closed.load(SeqCst) == 1).await,
        "the local side was left open"
    );

    // The whole connection goes away in the middle of a stream.
    let mut s = raw_client(&c, &r).await;
    assert!(until(10, || x.conns.load(SeqCst) == 2).await);
    let t = tokio::spawn(async move {
        loop {
            if s.write_all(&chunk).await.is_err() {
                return;
            }
        }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let st = c.x11_status().unwrap();
    assert_eq!(st.open_windows, 1);
    c.disconnect().await;
    drop(c);
    assert!(
        until(10, || x.closed.load(SeqCst) == 2).await,
        "closing the connection must close the X connection"
    );
    t.abort();
    assert!(ev.wait(5, |e| *e == X11Event::Ended).await, "{:?}", ev.seen);
}

#[tokio::test(flavor = "multi_thread")]
async fn ending_the_session_ends_forwarding() {
    let fx = fx!();
    let _serial = remote_lock().await;
    let x = FakeX::start(Mode::Sink).await;
    let auth = x.auth(&random16());
    let (c, mut ev) = fixture_conn(fx, &x.display(), &auth.path, true).await;
    let r = remote_display(&c).await;
    assert_eq!(c.x11_status().unwrap().state, X11State::Active);
    drop(r);
    assert!(
        ev.wait(10, |e| *e == X11Event::Ended).await,
        "{:?}",
        ev.seen
    );
    assert_eq!(c.x11_status().unwrap().state, X11State::Ended);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_that_ends_with_a_failure_leaves_its_window_open_until_forwarding_is_halted() {
    let fx = fx!();
    let _serial = remote_lock().await;
    let x = FakeX::start(Mode::Sink).await;
    let auth = x.auth(&random16());
    let (c, _ev) = fixture_conn(fx, &x.display(), &auth.path, true).await;
    // The shell exits with status 1 a moment after the display is ready.
    let r = remote_display_then(&c, "sleep 3; exit 1").await;
    let _client = raw_client(&c, &r).await;
    assert!(until(10, || x.conns.load(SeqCst) == 1).await);
    assert!(until(10, || c.x11_status().unwrap().open_windows == 1).await);
    assert!(
        until(20, || r
            .ended
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some())
        .await,
        "the shell did not end"
    );
    // The engine on its own keeps an open window after the session ends (its documented
    // "ended, windows open" state). The app does not want that: it halts when the session ends.
    assert_ne!(c.x11_status().unwrap().state, X11State::Halted);
    c.x11_halt();
    assert!(
        until(10, || c.x11_status().unwrap().open_windows == 0).await,
        "{:?}",
        c.x11_status()
    );
    assert!(
        until(10, || x.closed.load(SeqCst) == 1).await,
        "the local X connection was left open after the halt"
    );
    assert_eq!(c.x11_status().unwrap().state, X11State::Halted);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_flood_toward_a_stalled_x_server_holds_memory_flat() {
    let fx = fx!();
    let _serial = remote_lock().await;
    let x = FakeX::start(Mode::Stall).await;
    let auth = x.auth(&random16());
    let (c, _ev) = fixture_conn(fx, &x.display(), &auth.path, true).await;
    let r = remote_display(&c).await;
    let mut s = raw_client(&c, &r).await;
    assert!(until(10, || x.conns.load(SeqCst) == 1).await);
    let rss0 = rss_kb();
    let chunk = vec![0xA5u8; 64 * 1024];
    let mut sent: u64 = 0;
    let mut peak = rss0;
    // Write until the path pushes back (a stalled reader must stop the writer).
    let t0 = Instant::now();
    loop {
        match tokio::time::timeout(Duration::from_secs(2), s.write_all(&chunk)).await {
            Ok(Ok(())) => sent += chunk.len() as u64,
            Ok(Err(e)) => panic!("write failed: {e}"),
            Err(_) => break,
        }
        peak = peak.max(rss_kb());
        assert!(
            sent < 512 * 1024 * 1024 && t0.elapsed() < Duration::from_secs(120),
            "no backpressure after {sent} bytes"
        );
    }
    eprintln!(
        "x11 flood into a stalled server: writer stopped after {} MiB, RSS {} -> {} KiB",
        sent >> 20,
        rss0,
        peak
    );
    assert!(
        sent < 96 * 1024 * 1024,
        "{sent} bytes accepted by a server that reads nothing"
    );
    assert!(
        peak < rss0 + 48 * 1024,
        "RSS grew from {rss0} to {peak} KiB"
    );
    // Let the server read: everything that was accepted arrives, nothing is lost.
    x.release.notify_waiters();
    x.release.notify_one();
    assert!(
        until(60, || x.bytes.load(SeqCst) >= sent).await,
        "{} of {sent} bytes arrived",
        x.bytes.load(SeqCst)
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    // The write that timed out may have delivered part of its chunk.
    let got = x.bytes.load(SeqCst);
    assert!(
        got >= sent && got - sent < chunk.len() as u64,
        "{got} bytes arrived for {sent} sent"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_client_that_reads_nothing_stalls_only_its_own_channel() {
    let fx = fx!();
    let _serial = remote_lock().await;
    let x = FakeX::start(Mode::Flood).await;
    let auth = x.auth(&random16());
    let (c, _ev) = fixture_conn(fx, &x.display(), &auth.path, true).await;
    let r = remote_display(&c).await;
    // This client sends its setup and then never reads while the X server floods it.
    let mut stalled = raw_client(&c, &r).await;
    assert!(until(10, || x.conns.load(SeqCst) == 1).await);
    let rss0 = rss_kb();
    // Wait until the TCP + SSH windows fill and backpressure stops reading from the X server
    // (a 1 s quiet period with no further writes). Under heavy load filling ~11 MiB can take
    // slightly over 3 s; if backpressure were broken, writes would continue past the 15 s
    // deadline or exceed the 96 MiB bound below.
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut w1 = x.written.load(SeqCst);
    let mut w2 = w1;
    let mut settled = false;
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_secs(1)).await;
        w2 = x.written.load(SeqCst);
        if w2 > 0 && w1 == w2 {
            settled = true;
            break;
        }
        w1 = w2;
    }
    eprintln!(
        "x11 flood from a local server to a client that reads nothing: server wrote {} MiB then stopped (RSS {} -> {} KiB)",
        w2 >> 20,
        rss0,
        rss_kb()
    );
    assert!(
        settled,
        "the server is still being read from (w1={w1}, w2={w2})"
    );
    assert!(
        w2 < 96 * 1024 * 1024,
        "{w2} bytes taken from a server nobody reads"
    );
    assert!(rss_kb() < rss0 + 48 * 1024);
    // The connection is otherwise fine: shells and a second X client work.
    let out = run(&c, "echo alive").await;
    assert!(out.contains("alive"));
    // Reading resumes the flow; what arrives is exactly what the server wrote.
    let mut got = 0u64;
    let mut buf = vec![0u8; 256 * 1024];
    let t0 = Instant::now();
    while got < w2 && t0.elapsed() < Duration::from_secs(30) {
        let n = stalled.read(&mut buf).await.unwrap();
        assert!(n > 0, "closed after {got} of {w2}");
        got += n as u64;
    }
    assert!(got >= w2);
}

#[tokio::test(flavor = "multi_thread")]
async fn throughput_and_added_latency() {
    let fx = fx!();
    let _serial = remote_lock().await;
    let x = FakeX::start(Mode::Echo).await;
    let auth = x.auth(&random16());
    let (c, _ev) = fixture_conn(fx, &x.display(), &auth.path, true).await;
    let r = remote_display(&c).await;

    // Round trips of a request-sized message: through X11 forwarding, and through a plain
    // direct-tcpip channel to an echo service on the same remote host (the baseline).
    async fn rtts(s: &mut ChannelIo, n: usize) -> Vec<f64> {
        let msg = [3u8; 32];
        let mut buf = [0u8; 32];
        let mut v = Vec::new();
        for _ in 0..n {
            let t = Instant::now();
            s.write_all(&msg).await.unwrap();
            s.read_exact(&mut buf).await.unwrap();
            v.push(t.elapsed().as_secs_f64() * 1e6);
        }
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        v
    }
    let mut s = raw_client(&c, &r).await;
    // The echo server sends the setup back first.
    let mut echoed = vec![0u8; setup_bytes(true, MIT, &r.fake).len()];
    s.read_exact(&mut echoed).await.unwrap();
    let _ = rtts(&mut s, 50).await;
    let x11 = rtts(&mut s, 500).await;
    drop(s);
    let mut base = c.open_direct_tcpip("127.0.0.1", 9000).await.unwrap();
    let _ = rtts(&mut base, 50).await;
    let plain = rtts(&mut base, 500).await;
    drop(base);
    let med = |v: &[f64]| v[v.len() / 2];
    let p99 = |v: &[f64]| v[v.len() * 99 / 100];
    eprintln!(
        "x11 round trip: median {:.0} us, p99 {:.0} us; plain direct-tcpip echo: median {:.0} us, p99 {:.0} us; added (median) {:.0} us",
        med(&x11),
        p99(&x11),
        med(&plain),
        p99(&plain),
        med(&x11) - med(&plain)
    );
    assert!(
        med(&x11) < 20_000.0,
        "a round trip should be milliseconds at most"
    );

    // Bulk: client to server through sshd, the SSH connection and this relay, into a sink.
    drop(x);
    let x = FakeX::start(Mode::Sink).await;
    let auth = x.auth(&random16());
    let (c, _ev) = fixture_conn(fx, &x.display(), &auth.path, true).await;
    let r = remote_display(&c).await;
    let mut s = raw_client(&c, &r).await;
    assert!(until(10, || x.conns.load(SeqCst) == 1).await);
    let chunk = vec![1u8; 64 * 1024];
    let total: u64 = 256 * 1024 * 1024;
    let rss0 = rss_kb();
    let t0 = Instant::now();
    let mut sent = 0u64;
    while sent < total {
        s.write_all(&chunk).await.unwrap();
        sent += chunk.len() as u64;
    }
    assert!(until(60, || x.bytes.load(SeqCst) >= sent).await);
    let secs = t0.elapsed().as_secs_f64();
    eprintln!(
        "x11 bulk to the X server: {} MiB in {:.2} s = {:.0} MB/s (RSS {} -> {} KiB)",
        sent >> 20,
        secs,
        sent as f64 / 1e6 / secs,
        rss0,
        rss_kb()
    );

    // And back: the server floods the client.
    drop(s);
    let _ = r;
}

// ------------------------------------------------------------------ attacks (no docker)

fn hostile_opts(port: u16, display: &str, auth: &Path) -> ConnectOptions {
    let tmp = std::env::temp_dir().join(format!("nekoterm-x11-{}-{port}", std::process::id()));
    let mut o = ConnectOptions::new("127.0.0.1", port, "tester");
    o.target.auth = vec![AuthMethod::KeyboardInteractive, AuthMethod::Password];
    o.target.identities_only = true;
    o.target.agent_socket = Some("/nonexistent/agent.sock".into());
    o.known_hosts = Some(tmp.join("known_hosts"));
    o.strict_host_key_checking = StrictHostKeyChecking::AcceptNew;
    o.connect_timeout_secs = 10;
    o.forward_x11 = true;
    o.forward_x11_trusted = true;
    o.x11_display = Some(display.to_string());
    o.x11_xauthority = Some(auth.to_path_buf());
    o
}

struct Setup {
    h: Hostile,
    c: SshConnection,
    ev: Events,
    x: FakeX,
    real: [u8; 16],
    fake: Vec<u8>,
    _auth: AuthFile,
    _session: Option<(ShellSession, tokio::sync::mpsc::Receiver<ShellEvent>)>,
}

/// A hostile server, a fake X server, and a client with forwarding requested on one shell.
async fn hostile_setup(mode: Mode, behavior: Behavior, shell: bool) -> Setup {
    let h = Hostile::start(behavior).await;
    let x = FakeX::start(mode).await;
    let real = random16();
    let auth = x.auth(&real);
    let o = hostile_opts(h.port, &x.display(), &auth.path);
    let c = connect(&o, &Arc::new(Script::new()))
        .await
        .expect("connect");
    let ev = Events::new(&c);
    let mut session = None;
    let mut fake = Vec::new();
    if shell {
        let mut so = c.shell_defaults();
        so.pty = false;
        session = Some(c.open_shell(&so).await.expect("shell"));
        let reqs = h.x11_requests();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].0, "MIT-MAGIC-COOKIE-1");
        assert_eq!(reqs[0].1.len(), 32, "a 16 byte cookie as hex");
        fake = unhex(&reqs[0].1);
        assert_ne!(fake, real, "the server must get a fake cookie");
        assert!(!reqs[0].1.contains(&hex(&real)));
    }
    Setup {
        h,
        c,
        ev,
        x,
        real,
        fake,
        _auth: auth,
        _session: session,
    }
}

/// Did the client close this channel (and so refuse it) within `secs`?
async fn closed_by_client(ch: &mut russh::Channel<russh::server::Msg>, secs: u64) -> bool {
    let end = tokio::time::Instant::now() + Duration::from_secs(secs);
    loop {
        match tokio::time::timeout_at(end, ch.wait()).await {
            Ok(Some(russh::ChannelMsg::Close)) | Ok(None) | Ok(Some(russh::ChannelMsg::Eof)) => {
                return true;
            }
            Ok(Some(_)) => {}
            Err(_) => return false,
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_x11_channel_nobody_asked_for_is_refused_and_reported() {
    let mut s = hostile_setup(Mode::Sink, Behavior::default(), false).await;
    assert!(s.h.open_x11_channel().await.is_err());
    assert!(
        s.ev.wait(5, |e| *e
            == X11Event::ChannelRefused(X11Refusal::NotRequested))
            .await,
        "{:?}",
        s.ev.seen
    );
    let st = s.c.x11_status().unwrap();
    assert_eq!(st.state, X11State::NotRequested);
    assert_eq!(st.refused_channels, 1);
    assert_eq!(s.x.conns.load(SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn x11_is_never_accepted_when_it_was_not_enabled() {
    let h = Hostile::start(Behavior::default()).await;
    let mut o = hostile_opts(h.port, ":0", Path::new("/nonexistent"));
    o.forward_x11 = false;
    let c = connect(&o, &Arc::new(Script::new()))
        .await
        .expect("connect");
    assert!(c.x11_status().is_none() && c.x11_events().is_none());
    let mut so = c.shell_defaults();
    so.pty = false;
    let (_s, _rx) = c.open_shell(&so).await.expect("shell");
    assert!(
        h.x11_requests().is_empty(),
        "no request without forward_x11"
    );
    assert!(h.open_x11_channel().await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_servers_refusal_of_the_request_is_a_notice() {
    let mut s = hostile_setup(
        Mode::Sink,
        Behavior {
            deny_x11: true,
            ..Behavior::default()
        },
        true,
    )
    .await;
    assert!(
        s.ev.wait(5, |e| *e == X11Event::RefusedByServer).await,
        "{:?}",
        s.ev.seen
    );
    assert_eq!(s.c.x11_status().unwrap().state, X11State::RefusedByServer);
    // Having been refused, forwarding is off: a channel the server opens anyway is refused.
    assert!(s.h.open_x11_channel().await.is_err());
    assert_eq!(
        s.c.x11_status().unwrap().last_refusal,
        Some(X11Refusal::NotRequested)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_right_cookie_is_replaced_in_both_byte_orders() {
    let s = hostile_setup(Mode::Echo, Behavior::default(), true).await;
    for (i, little) in [true, false].into_iter().enumerate() {
        let mut ch = s.h.open_x11_channel().await.expect("accepted");
        let mut wire = setup_bytes(little, MIT, &s.fake);
        let setup_len = wire.len();
        // Protocol bytes pipelined behind the setup must arrive untouched.
        wire.extend_from_slice(b"PIPELINED-REQUEST-BYTES!");
        ch.data(&wire[..]).await.unwrap();
        assert!(until(10, || s.x.conns.load(SeqCst) == i + 1).await);
        let got = s.x.setup(i);
        assert_eq!(
            got.len(),
            setup_len,
            "same shape: the cookie is the same length"
        );
        assert_eq!(got[0], wire[0], "byte order is kept");
        assert!(
            contains(&got, &s.real),
            "the real cookie reaches the X server"
        );
        assert!(!contains(&got, &s.fake), "the fake cookie must not");
        // The echo comes back: the setup, then the pipelined bytes.
        let mut back = Vec::new();
        let end = tokio::time::Instant::now() + Duration::from_secs(10);
        while back.len() < setup_len + 24 {
            match tokio::time::timeout_at(end, ch.wait()).await {
                Ok(Some(russh::ChannelMsg::Data { data })) => back.extend_from_slice(&data),
                Ok(Some(_)) => {}
                _ => break,
            }
        }
        assert!(
            back.ends_with(b"PIPELINED-REQUEST-BYTES!"),
            "{} bytes back",
            back.len()
        );
        let _ = ch.close().await;
    }
    assert!(until(10, || s.c.x11_status().unwrap().open_windows == 0).await);
    assert_eq!(s.c.x11_status().unwrap().refused_channels, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn bad_setups_are_refused_before_the_x_server_is_contacted() {
    let s = hostile_setup(Mode::Sink, Behavior::default(), true).await;

    let mut wrong = s.fake.clone();
    wrong[0] ^= 0x80;
    let mut name_too_long = setup_bytes(true, MIT, &s.fake);
    name_too_long[6..8].copy_from_slice(&60000u16.to_le_bytes());
    let mut data_too_long = setup_bytes(false, MIT, &s.fake);
    data_too_long[8..10].copy_from_slice(&40000u16.to_be_bytes());
    let cases: Vec<(&str, Vec<u8>, X11Refusal)> = vec![
        (
            "wrong cookie",
            setup_bytes(true, MIT, &wrong),
            X11Refusal::WrongCookie,
        ),
        (
            "wrong cookie, big endian",
            setup_bytes(false, MIT, &wrong),
            X11Refusal::WrongCookie,
        ),
        (
            "no cookie",
            setup_bytes(true, b"", b""),
            X11Refusal::WrongProtocol,
        ),
        (
            "other protocol",
            setup_bytes(true, b"XDM-AUTHORIZATION-1", &s.fake),
            X11Refusal::WrongProtocol,
        ),
        (
            "short cookie",
            setup_bytes(true, MIT, &s.fake[..8]),
            X11Refusal::WrongCookie,
        ),
        (
            "not X11",
            b"GET / HTTP/1.1\r\nHost: x\r\n\r\n".to_vec(),
            X11Refusal::MalformedSetup(String::new()),
        ),
        (
            "name too long",
            name_too_long,
            X11Refusal::MalformedSetup(String::new()),
        ),
        (
            "data too long",
            data_too_long,
            X11Refusal::MalformedSetup(String::new()),
        ),
    ];
    for (i, (name, bytes, want)) in cases.into_iter().enumerate() {
        let mut ch = s.h.open_x11_channel().await.expect("opened");
        ch.data(&bytes[..]).await.unwrap();
        assert!(
            closed_by_client(&mut ch, 10).await,
            "{name}: the channel must be closed"
        );
        let expected = i as u64 + 1;
        assert!(
            until(5, || s.c.x11_status().unwrap().refused_channels == expected).await,
            "{name}"
        );
        let got = s.c.x11_status().unwrap().last_refusal.unwrap();
        match (&got, &want) {
            (X11Refusal::MalformedSetup(_), X11Refusal::MalformedSetup(_)) => {}
            _ => assert_eq!(got, want, "{name}"),
        }
    }
    // A flood of junk without any setup structure: still refused, memory not an issue.
    let mut ch = s.h.open_x11_channel().await.expect("opened");
    let mut junk = vec![b'l'; 200_000];
    junk[6] = 0;
    junk[7] = 0;
    junk[8] = 250;
    junk[9] = 0;
    // 250 byte data is within the limit, so the setup is "complete" at 12+250 and the cookie is wrong.
    let _ = ch.data(&junk[..]).await;
    assert!(closed_by_client(&mut ch, 10).await);
    // Closing before the setup is complete.
    let mut ch = s.h.open_x11_channel().await.expect("opened");
    ch.data(&setup_bytes(true, MIT, &s.fake)[..20])
        .await
        .unwrap();
    ch.eof().await.unwrap();
    assert!(closed_by_client(&mut ch, 10).await);
    assert_eq!(
        s.x.conns.load(SeqCst),
        0,
        "nothing of this reached the X server"
    );
    assert_eq!(s.x.bytes.load(SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_never_finishes_its_setup_is_dropped() {
    let mut s = hostile_setup(Mode::Sink, Behavior::default(), true).await;
    let mut ch = s.h.open_x11_channel().await.expect("opened");
    ch.data(&setup_bytes(true, MIT, &s.fake)[..30])
        .await
        .unwrap();
    let t0 = Instant::now();
    assert!(closed_by_client(&mut ch, 20).await);
    let waited = t0.elapsed();
    assert!(
        waited >= X11_SETUP_TIMEOUT - Duration::from_millis(500),
        "closed too early: {waited:?}"
    );
    assert!(
        s.ev.wait(1, |e| *e
            == X11Event::ChannelRefused(X11Refusal::SetupTimeout))
            .await,
        "{:?}",
        s.ev.seen
    );
    assert_eq!(s.x.conns.load(SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn at_most_the_limit_of_channels_are_open() {
    let mut s = hostile_setup(Mode::Sink, Behavior::default(), true).await;
    let mut held = Vec::new();
    for i in 0..MAX_X11_CHANNELS {
        let ch =
            s.h.open_x11_channel()
                .await
                .unwrap_or_else(|e| panic!("channel {i}: {e}"));
        ch.data(&setup_bytes(true, MIT, &s.fake)[..]).await.unwrap();
        held.push(ch);
    }
    assert!(until(20, || s.x.conns.load(SeqCst) == MAX_X11_CHANNELS).await);
    assert_eq!(s.c.x11_status().unwrap().open_windows, MAX_X11_CHANNELS);
    assert!(
        s.h.open_x11_channel().await.is_err(),
        "one past the limit must be refused"
    );
    assert!(
        s.ev.wait(5, |e| *e
            == X11Event::ChannelRefused(X11Refusal::TooManyChannels))
            .await,
        "{:?}",
        s.ev.seen
    );
    assert_eq!(s.c.x11_status().unwrap().open_windows, MAX_X11_CHANNELS);
    // Closing one makes room.
    let one = held.pop().unwrap();
    one.close().await.unwrap();
    assert!(
        until(10, || s.c.x11_status().unwrap().open_windows
            == MAX_X11_CHANNELS - 1)
        .await
    );
    let ch = s.h.open_x11_channel().await.expect("room again");
    held.push(ch);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_forwarding_timeout_refuses_late_channels() {
    let h = Hostile::start(Behavior::default()).await;
    let x = FakeX::start(Mode::Sink).await;
    let auth = x.auth(&random16());
    let mut o = hostile_opts(h.port, &x.display(), &auth.path);
    o.forward_x11_timeout_secs = Some(2);
    let c = connect(&o, &Arc::new(Script::new()))
        .await
        .expect("connect");
    let mut ev = Events::new(&c);
    let mut so = c.shell_defaults();
    so.pty = false;
    let _session = c.open_shell(&so).await.expect("shell");
    let fake = unhex(&h.x11_requests()[0].1);
    let ch = h.open_x11_channel().await.expect("in time");
    ch.data(&setup_bytes(true, MIT, &fake)[..]).await.unwrap();
    assert!(until(10, || x.conns.load(SeqCst) == 1).await);
    tokio::time::sleep(Duration::from_millis(2200)).await;
    assert!(h.open_x11_channel().await.is_err(), "after the timeout");
    assert!(
        ev.wait(5, |e| *e == X11Event::ChannelRefused(X11Refusal::Expired))
            .await
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hostile_server_flooding_a_stalled_x_server_cannot_grow_memory() {
    let s = hostile_setup(Mode::Stall, Behavior::default(), true).await;
    let ch = s.h.open_x11_channel().await.expect("opened");
    ch.data(&setup_bytes(true, MIT, &s.fake)[..]).await.unwrap();
    assert!(until(10, || s.x.conns.load(SeqCst) == 1).await);
    let rss0 = rss_kb();
    let chunk = vec![0x5Au8; 32 * 1024];
    let mut sent = 0u64;
    let mut peak = rss0;
    loop {
        match tokio::time::timeout(Duration::from_secs(2), ch.data(&chunk[..])).await {
            Ok(Ok(())) => sent += chunk.len() as u64,
            Ok(Err(e)) => panic!("{e}"),
            Err(_) => break,
        }
        peak = peak.max(rss_kb());
        assert!(sent < 512 << 20, "no backpressure");
    }
    eprintln!(
        "hostile flood into a stalled X server: stopped after {} MiB, RSS {} -> {} KiB",
        sent >> 20,
        rss0,
        peak
    );
    assert!(sent < 96 << 20);
    assert!(peak < rss0 + 48 * 1024, "{rss0} -> {peak}");
    s.x.release.notify_waiters();
    s.x.release.notify_one();
    assert!(until(60, || s.x.bytes.load(SeqCst) >= sent).await);
    // The client stays healthy.
    assert!(s.c.ping().await.is_ok());
}

/// What the X server answers a client that connects through the forward: the first reply bytes.
async fn x_reply(
    ch: &mut russh::Channel<russh::server::Msg>,
    fake: &[u8],
    little: bool,
) -> Vec<u8> {
    ch.data(&setup_bytes(little, MIT, fake)[..]).await.unwrap();
    let mut got = Vec::new();
    let end = tokio::time::Instant::now() + Duration::from_secs(10);
    while got.len() < 8 {
        match tokio::time::timeout_at(end, ch.wait()).await {
            Ok(Some(russh::ChannelMsg::Data { data })) => got.extend_from_slice(&data),
            Ok(Some(russh::ChannelMsg::Close)) | Ok(None) | Err(_) => break,
            Ok(Some(_)) => {}
        }
    }
    got
}

#[tokio::test(flavor = "multi_thread")]
async fn a_real_x_server_accepts_both_kinds_of_cookie_through_the_forward() {
    if skip_allowed() {
        eprintln!("SKIPPED (NEKOTERM_SSH_TESTS=skip): needs Xvfb");
        return;
    }
    let x = Xvfb::start(false, &[]);
    for trusted in [true, false] {
        let h = Hostile::start(Behavior::default()).await;
        let mut o = hostile_opts(h.port, &x.display(), &x.auth.path);
        o.forward_x11_trusted = trusted;
        let c = connect(&o, &Arc::new(Script::new()))
            .await
            .expect("connect");
        let mut so = c.shell_defaults();
        so.pty = false;
        let _session = c.open_shell(&so).await.expect("shell");
        let fake = unhex(&h.x11_requests()[0].1);
        for little in [true, false] {
            let mut ch = h.open_x11_channel().await.expect("opened");
            let reply = x_reply(&mut ch, &fake, little).await;
            assert!(reply.len() >= 8, "trusted={trusted}: no reply");
            assert_eq!(
                reply[0],
                1,
                "trusted={trusted} little={little}: the X server said {:?}",
                String::from_utf8_lossy(&reply)
            );
        }
        assert_eq!(c.x11_status().unwrap().refused_channels, 0);
    }
}

// ------------------------------------------------------------------ review fixes (no docker)

/// Open a shell (no pty) and return the session; panics if it does not open.
async fn open_plain(c: &SshConnection) -> (ShellSession, tokio::sync::mpsc::Receiver<ShellEvent>) {
    let mut so = c.shell_defaults();
    so.pty = false;
    tokio::time::timeout(Duration::from_secs(20), c.open_shell(&so))
        .await
        .expect("open_shell did not finish")
        .expect("the shell must open")
}

#[tokio::test(flavor = "multi_thread")]
async fn x11_setup_failures_never_stop_the_shell_from_opening() {
    // Each case: a display, an authority file, which kind of forwarding, what must be reported.
    let dir = tempfile::tempdir().unwrap();
    let a_dir = dir.path().to_path_buf();
    let x = FakeX::start(Mode::Sink).await;
    let ok_auth = x.auth(&random16());
    type Check = fn(&X11Refusal) -> bool;
    let cases: Vec<(&str, String, PathBuf, bool, Check)> = vec![
        (
            "no X server",
            "localhost:2999".into(),
            PathBuf::from("/nonexistent"),
            false,
            |r| matches!(r, X11Refusal::NoLocalServer(_)),
        ),
        (
            "bad display",
            "not a display".into(),
            PathBuf::from("/nonexistent"),
            false,
            |r| matches!(r, X11Refusal::BadDisplay(_)),
        ),
        (
            "bad display, trusted",
            "not a display".into(),
            PathBuf::from("/nonexistent"),
            true,
            |r| matches!(r, X11Refusal::BadDisplay(_)),
        ),
        (
            "authority file is a directory",
            x.display(),
            a_dir,
            false,
            |r| matches!(r, X11Refusal::AuthFile(_)),
        ),
        (
            "display on another machine",
            "192.0.2.1:0".into(),
            ok_auth.path.clone(),
            false,
            |r| matches!(r, X11Refusal::RemoteDisplay(_)),
        ),
        (
            "display on another machine, trusted",
            "192.0.2.1:0".into(),
            ok_auth.path.clone(),
            true,
            |r| matches!(r, X11Refusal::RemoteDisplay(_)),
        ),
    ];
    for (label, display, auth, trusted, check) in cases {
        let h = Hostile::start(Behavior::default()).await;
        let mut o = hostile_opts(h.port, &display, &auth);
        o.forward_x11_trusted = trusted;
        let c = connect(&o, &Arc::new(Script::new()))
            .await
            .expect("connect");
        let mut ev = Events::new(&c);
        let _s = open_plain(&c).await;
        assert!(
            h.x11_requests().is_empty(),
            "{label}: nothing was requested"
        );
        let st = c.x11_status().unwrap();
        assert_eq!(st.state, X11State::Unavailable, "{label}: {st:?}");
        let r = st.last_refusal.clone().expect("a reason");
        assert!(check(&r), "{label}: wrong reason {r:?}");
        assert!(
            ev.wait(5, |e| matches!(e, X11Event::Unavailable(x) if check(x)))
                .await,
            "{label}: {:?}",
            ev.seen
        );
        assert!(h.open_x11_channel().await.is_err(), "{label}");
        assert_eq!(st.total_windows, 0, "{label}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_display_is_refused_unless_allowed() {
    let h = Hostile::start(Behavior::default()).await;
    let mut o = hostile_opts(h.port, "192.0.2.1:0", Path::new("/nonexistent"));
    o.allow_remote_display = true;
    let c = connect(&o, &Arc::new(Script::new()))
        .await
        .expect("connect");
    let _s = open_plain(&c).await;
    // Allowed: the request goes out (the display is never reached in this test).
    assert_eq!(h.x11_requests().len(), 1);
    assert_eq!(c.x11_status().unwrap().state, X11State::Active);
    // Loopback in every spelling is never "remote".
    for d in ["127.0.0.1:0", "localhost:0", "[::1]:0"] {
        let h = Hostile::start(Behavior::default()).await;
        let c = connect(
            &hostile_opts(h.port, d, Path::new("/nonexistent")),
            &Arc::new(Script::new()),
        )
        .await
        .expect("connect");
        let _s = open_plain(&c).await;
        assert_eq!(h.x11_requests().len(), 1, "{d}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_expiry_of_one_session_does_not_hide_the_other_and_ended_is_sent_once() {
    let h = Hostile::start(Behavior::default()).await;
    let x = FakeX::start(Mode::Sink).await;
    let auth = x.auth(&random16());
    let mut o = hostile_opts(h.port, &x.display(), &auth.path);
    o.forward_x11_timeout_secs = Some(2);
    let c = connect(&o, &Arc::new(Script::new()))
        .await
        .expect("connect");
    let mut ev = Events::new(&c);
    let a = open_plain(&c).await;
    let fake = unhex(&h.x11_requests()[0].1);
    let ch = h.open_x11_channel().await.expect("in time");
    ch.data(&setup_bytes(true, MIT, &fake)[..]).await.unwrap();
    assert!(until(10, || x.conns.load(SeqCst) == 1).await);
    tokio::time::sleep(Duration::from_millis(2200)).await;
    let b = open_plain(&c).await;
    // The second session could not get forwarding (the time is up) and says so, but the first
    // one still has it: the state is not overwritten.
    let st = c.x11_status().unwrap();
    assert_eq!(st.state, X11State::Active, "{st:?}");
    assert_eq!(st.last_refusal, Some(X11Refusal::Expired));
    drop(b);
    assert_eq!(c.x11_status().unwrap().state, X11State::Active);
    drop(a);
    assert!(ev.wait(5, |e| *e == X11Event::Ended).await, "{:?}", ev.seen);
    // The channel of the first session is still open: ended, but with a window.
    let st = c.x11_status().unwrap();
    assert_eq!(st.state, X11State::EndedWindowsOpen, "{st:?}");
    assert_eq!(st.open_windows, 1);
    let _ = ch.close().await;
    assert!(until(5, || c.x11_status().unwrap().state == X11State::Ended).await);
    tokio::time::sleep(Duration::from_millis(200)).await;
    ev.pull();
    assert_eq!(
        ev.seen.iter().filter(|e| **e == X11Event::Ended).count(),
        1,
        "{:?}",
        ev.seen
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn windows_events_never_go_backwards() {
    let mut s = hostile_setup(Mode::Sink, Behavior::default(), true).await;
    // Many channels opened and closed at once.
    let mut chans = Vec::new();
    for _ in 0..40 {
        chans.push(s.h.open_x11_channel().await.expect("opened"));
    }
    assert!(until(10, || s.c.x11_status().unwrap().open_windows == 40).await);
    for ch in &chans {
        let _ = ch.close().await;
    }
    assert!(until(10, || s.c.x11_status().unwrap().open_windows == 0).await);
    s.ev.pull();
    let seen: Vec<usize> =
        s.ev.seen
            .iter()
            .filter_map(|e| match e {
                X11Event::Windows { open } => Some(*open),
                _ => None,
            })
            .collect();
    let mut prev = 0usize;
    for (i, n) in seen.iter().enumerate() {
        assert_eq!(
            n.abs_diff(prev),
            1,
            "event {i}: {prev} -> {n}; all: {seen:?}"
        );
        prev = *n;
    }
    assert_eq!(prev, 0, "{seen:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_timeout_clock_starts_when_the_server_accepts() {
    // The server takes 1.5 s to answer the request; the timeout is 2 s. A channel opened one
    // second after the answer is in time.
    let h = Hostile::start(Behavior {
        x11_reply_delay_ms: 1500,
        ..Behavior::default()
    })
    .await;
    let x = FakeX::start(Mode::Sink).await;
    let auth = x.auth(&random16());
    let mut o = hostile_opts(h.port, &x.display(), &auth.path);
    o.forward_x11_timeout_secs = Some(2);
    let c = connect(&o, &Arc::new(Script::new()))
        .await
        .expect("connect");
    let _s = open_plain(&c).await;
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert!(h.open_x11_channel().await.is_ok(), "{:?}", c.x11_status());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_burst_of_refusals_is_summed_up() {
    let mut s = hostile_setup(Mode::Sink, Behavior::default(), true).await;
    let mut wrong = s.fake.clone();
    wrong[0] ^= 1;
    let mut chans = Vec::new();
    for _ in 0..30 {
        let ch = s.h.open_x11_channel().await.expect("opened");
        ch.data(&setup_bytes(true, MIT, &wrong)[..]).await.unwrap();
        chans.push(ch);
    }
    assert!(until(10, || s.c.x11_status().unwrap().refused_channels == 30).await);
    assert!(
        s.ev.wait(5, |e| matches!(e, X11Event::ChannelsRefused { .. }))
            .await,
        "{:?}",
        s.ev.seen
    );
    tokio::time::sleep(Duration::from_millis(1200)).await;
    s.ev.pull();
    let singles =
        s.ev.seen
            .iter()
            .filter(|e| matches!(e, X11Event::ChannelRefused(_)))
            .count();
    let summed: u64 =
        s.ev.seen
            .iter()
            .map(|e| match e {
                X11Event::ChannelsRefused { count, first, last } => {
                    assert_eq!(first, &X11Refusal::WrongCookie);
                    assert_eq!(last, &X11Refusal::WrongCookie);
                    *count
                }
                _ => 0,
            })
            .sum();
    assert!(
        singles <= 3,
        "a flood is not reported one by one: {singles}"
    );
    assert_eq!(singles as u64 + summed, 30, "{:?}", s.ev.seen);
    // The status is exact all the same.
    assert_eq!(s.c.x11_status().unwrap().refused_channels, 30);
}

#[test]
fn a_channel_that_has_not_authenticated_is_dropped_quickly() {
    // It holds one of the 64 slots until then; a real client's setup arrives in milliseconds
    // (measured: at most 0.8 ms from the channel being served to the setup being complete,
    // through the docker fixture).
    assert!(X11_SETUP_TIMEOUT <= Duration::from_secs(5));
    assert!(X11_SETUP_TIMEOUT >= Duration::from_secs(1));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_authority_file_that_is_not_a_small_regular_file_is_refused_quickly() {
    let dir = tempfile::tempdir().unwrap();
    let big = dir.path().join("big");
    std::fs::write(&big, vec![0u8; 2 * 1024 * 1024]).unwrap();
    // A named pipe is a Unix notion (`mkfifo`); Windows has no such file to hand to the client.
    #[cfg_attr(not(unix), allow(unused_mut, clippy::useless_vec))]
    let mut files: Vec<(&str, PathBuf)> = vec![("2 MiB file", big)];
    #[cfg(unix)]
    {
        let fifo = dir.path().join("fifo");
        assert!(
            Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        files.insert(0, ("fifo", fifo));
    }
    let x = FakeX::start(Mode::Sink).await;
    for (label, path) in files.iter().map(|(l, p)| (*l, p)) {
        // Trusted: the channel is refused, promptly, and nothing is held.
        let h = Hostile::start(Behavior::default()).await;
        let o = hostile_opts(h.port, &x.display(), path);
        let c = connect(&o, &Arc::new(Script::new()))
            .await
            .expect("connect");
        let mut ev = Events::new(&c);
        let _sess = open_plain(&c).await;
        let fake = unhex(&h.x11_requests()[0].1);
        let mut ch = h.open_x11_channel().await.expect("opened");
        ch.data(&setup_bytes(true, MIT, &fake)[..]).await.unwrap();
        let t0 = Instant::now();
        assert!(closed_by_client(&mut ch, 8).await, "{label}: trusted hangs");
        assert!(t0.elapsed() < Duration::from_secs(7), "{label}");
        assert!(
            ev.wait(2, |e| matches!(
                e,
                X11Event::ChannelRefused(X11Refusal::AuthFile(_))
            ))
            .await,
            "{label}: {:?}",
            ev.seen
        );
        assert_eq!(x.conns.load(SeqCst), 0);
        // Restricted: the shell opens without forwarding, promptly, and a second one too (the
        // restricted lock is not left held).
        let h = Hostile::start(Behavior::default()).await;
        let mut o = hostile_opts(h.port, &x.display(), path);
        o.forward_x11_trusted = false;
        let c = connect(&o, &Arc::new(Script::new()))
            .await
            .expect("connect");
        let t0 = Instant::now();
        let _a = open_plain(&c).await;
        let _b = open_plain(&c).await;
        assert!(t0.elapsed() < Duration::from_secs(7), "{label}: restricted");
        let st = c.x11_status().unwrap();
        assert_eq!(st.state, X11State::Unavailable, "{label}");
        assert!(
            matches!(st.last_refusal, Some(X11Refusal::AuthFile(_))),
            "{label}: {st:?}"
        );
    }
}

// ------------------------------------------------------------------ a real X server (Xvfb, no docker)

/// Minimal X11 client over a forwarded channel, enough to ask a few questions.
struct RawX {
    ch: russh::Channel<russh::server::Msg>,
    buf: Vec<u8>,
    root: u32,
    seq: u16,
}

enum Answer {
    Reply(Vec<u8>),
    Error(u8),
}

impl RawX {
    async fn fill(&mut self, n: usize) {
        let end = tokio::time::Instant::now() + Duration::from_secs(10);
        while self.buf.len() < n {
            match tokio::time::timeout_at(end, self.ch.wait()).await {
                Ok(Some(russh::ChannelMsg::Data { data })) => self.buf.extend_from_slice(&data),
                Ok(Some(russh::ChannelMsg::Close)) | Ok(None) | Err(_) => {
                    panic!("the X connection ended")
                }
                Ok(Some(_)) => {}
            }
        }
    }
    async fn take(&mut self, n: usize) -> Vec<u8> {
        self.fill(n).await;
        self.buf.drain(..n).collect()
    }
    async fn connect(h: &Hostile, fake: &[u8]) -> RawX {
        let ch = h.open_x11_channel().await.expect("opened");
        ch.data(&setup_bytes(true, MIT, fake)[..]).await.unwrap();
        let mut x = RawX {
            ch,
            buf: Vec::new(),
            root: 0,
            seq: 0,
        };
        let head = x.take(8).await;
        assert_eq!(head[0], 1, "the X server refused the connection");
        let extra = x
            .take(usize::from(u16::from_le_bytes([head[6], head[7]])) * 4)
            .await;
        let pad = |n: usize| (n + 3) & !3;
        let vlen = usize::from(u16::from_le_bytes([extra[16], extra[17]]));
        let off = 32 + pad(vlen) + 8 * usize::from(extra[21]);
        x.root = u32::from_le_bytes([extra[off], extra[off + 1], extra[off + 2], extra[off + 3]]);
        x
    }
    async fn request(&mut self, data: &[u8]) -> Answer {
        self.seq = self.seq.wrapping_add(1);
        self.ch.data(data).await.unwrap();
        loop {
            let h = self.take(32).await;
            let seq = u16::from_le_bytes([h[2], h[3]]);
            match h[0] {
                0 if seq == self.seq => return Answer::Error(h[1]),
                1 => {
                    let words = u32::from_le_bytes([h[4], h[5], h[6], h[7]]) as usize;
                    let extra = self.take(words * 4).await;
                    if seq == self.seq {
                        let mut all = h;
                        all.extend_from_slice(&extra);
                        return Answer::Reply(all);
                    }
                }
                _ => {}
            }
        }
    }
    async fn extension_present(&mut self, name: &[u8]) -> bool {
        let pad = (name.len() + 3) & !3;
        let mut d = vec![98, 0];
        d.extend_from_slice(&((2 + pad / 4) as u16).to_le_bytes());
        d.extend_from_slice(&(name.len() as u16).to_le_bytes());
        d.extend_from_slice(&[0, 0]);
        d.extend_from_slice(name);
        d.resize(8 + pad, 0);
        match self.request(&d).await {
            Answer::Reply(r) => r[8] != 0,
            Answer::Error(e) => panic!("QueryExtension failed with error {e}"),
        }
    }
    async fn get_image_root(&mut self) -> Answer {
        let mut d = vec![73, 2];
        d.extend_from_slice(&5u16.to_le_bytes());
        d.extend_from_slice(&self.root.to_le_bytes());
        d.extend_from_slice(&[0, 0, 0, 0, 10, 0, 10, 0]);
        d.extend_from_slice(&0xffff_ffffu32.to_le_bytes());
        self.request(&d).await
    }
    async fn grab_keyboard_root(&mut self) -> Answer {
        let mut d = vec![31, 0];
        d.extend_from_slice(&4u16.to_le_bytes());
        d.extend_from_slice(&self.root.to_le_bytes());
        d.extend_from_slice(&[0, 0, 0, 0, 1, 1, 0, 0]);
        self.request(&d).await
    }
    async fn query_tree_root(&mut self) -> Answer {
        let mut d = vec![15, 0];
        d.extend_from_slice(&2u16.to_le_bytes());
        d.extend_from_slice(&self.root.to_le_bytes());
        self.request(&d).await
    }
}

const BAD_ACCESS: u8 = 10;

#[tokio::test(flavor = "multi_thread")]
async fn what_a_restricted_client_is_denied_is_pinned() {
    if skip_allowed() {
        eprintln!("SKIPPED (NEKOTERM_SSH_TESTS=skip): needs Xvfb");
        return;
    }
    let x = Xvfb::start(false, &[]);
    for trusted in [true, false] {
        let h = Hostile::start(Behavior::default()).await;
        let mut o = hostile_opts(h.port, &x.display(), &x.auth.path);
        o.forward_x11_trusted = trusted;
        let c = connect(&o, &Arc::new(Script::new()))
            .await
            .expect("connect");
        let _s = open_plain(&c).await;
        let fake = unhex(&h.x11_requests()[0].1);
        let mut cl = RawX::connect(&h, &fake).await;
        let xtest = cl.extension_present(b"XTEST").await;
        let record = cl.extension_present(b"RECORD").await;
        let xinput = cl.extension_present(b"XInputExtension").await;
        let image = cl.get_image_root().await;
        let grab = cl.grab_keyboard_root().await;
        let tree = cl.query_tree_root().await;
        if trusted {
            // The control: the same questions with the user's own cookie.
            assert!(xtest, "a trusted client sees XTEST");
            assert!(
                matches!(image, Answer::Reply(_)),
                "a trusted client can read the screen"
            );
            assert!(matches!(grab, Answer::Reply(_)));
        } else {
            // Denied to a restricted client.
            assert!(!xtest, "XTEST must be hidden");
            assert!(!record, "RECORD must be hidden");
            assert!(!xinput, "XInput must be hidden");
            assert!(
                matches!(image, Answer::Error(BAD_ACCESS)),
                "GetImage on the root must be denied"
            );
            assert!(
                matches!(grab, Answer::Error(BAD_ACCESS)),
                "GrabKeyboard must be denied"
            );
            // Allowed (and documented as such in the README): listing the windows.
            assert!(matches!(tree, Answer::Reply(_)));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_x_server_is_noticed_and_never_replaced_by_trusted_access() {
    if skip_allowed() {
        eprintln!("SKIPPED (NEKOTERM_SSH_TESTS=skip): needs Xvfb");
        return;
    }
    let mut x = Xvfb::start(false, &[]);
    let h = Hostile::start(Behavior::default()).await;
    let mut o = hostile_opts(h.port, &x.display(), &x.auth.path);
    o.forward_x11_trusted = false;
    let c = connect(&o, &Arc::new(Script::new()))
        .await
        .expect("connect");
    let mut ev = Events::new(&c);
    let _first = open_plain(&c).await;
    let fake = unhex(&h.x11_requests()[0].1);
    let mut cl = RawX::connect(&h, &fake).await;
    assert!(!cl.extension_present(b"XTEST").await);
    drop(cl);
    x.restart();
    assert!(
        ev.wait(10, |e| matches!(
            e,
            X11Event::Unavailable(X11Refusal::RestrictedLost(_))
        ))
        .await,
        "{:?}",
        ev.seen
    );
    let st = c.x11_status().unwrap();
    assert_eq!(st.state, X11State::Unavailable, "{st:?}");
    // The server is back, with the user's cookie, but the restricted one is gone. A client on
    // the remote side must be refused, not served with the user's own cookie.
    let mut ch = h.open_x11_channel().await.expect("armed, so accepted");
    ch.data(&setup_bytes(true, MIT, &fake)[..]).await.unwrap();
    assert!(closed_by_client(&mut ch, 10).await);
    assert!(
        ev.wait(5, |e| matches!(
            e,
            X11Event::ChannelRefused(X11Refusal::RestrictedLost(_))
        ))
        .await,
        "{:?}",
        ev.seen
    );
    // The next shell makes a new restricted authorization and forwarding works again.
    let _second = open_plain(&c).await;
    assert_eq!(h.x11_requests().len(), 2);
    assert_eq!(c.x11_status().unwrap().state, X11State::Active);
    let mut cl = RawX::connect(&h, &fake).await;
    assert!(
        !cl.extension_present(b"XTEST").await,
        "the new authorization is restricted too"
    );
}

// ------------------------------------------------------------------ stop forwarding (no docker)

#[tokio::test(flavor = "multi_thread")]
async fn halting_closes_open_channels_and_refuses_later_ones() {
    let s = hostile_setup(Mode::Echo, Behavior::default(), true).await;
    let mut open = s.h.open_x11_channel().await.expect("accepted");
    open.data(&setup_bytes(true, MIT, &s.fake)[..])
        .await
        .unwrap();
    assert!(until(10, || s.c.x11_status().unwrap().open_windows == 1).await);
    s.c.x11_halt();
    assert!(
        closed_by_client(&mut open, 10).await,
        "the open channel must be closed"
    );
    assert!(until(10, || s.c.x11_status().unwrap().open_windows == 0).await);
    assert_eq!(s.c.x11_status().unwrap().state, X11State::Halted);
    let before = s.c.x11_status().unwrap().total_windows;
    // A server that opens channels after the stop gets none, and each is counted as a refusal.
    for _ in 0..3 {
        assert!(s.h.open_x11_channel().await.is_err());
    }
    let st = s.c.x11_status().unwrap();
    assert_eq!(st.total_windows, before);
    assert_eq!(st.refused_channels, 3);
    assert_eq!(st.last_refusal, Some(X11Refusal::Halted));
    assert_eq!(st.state, X11State::Halted);
    // A shell opened after the stop does not request forwarding again.
    let mut so = s.c.shell_defaults();
    so.pty = false;
    let _again = s.c.open_shell(&so).await.expect("shell");
    assert_eq!(s.h.x11_requests().len(), 1, "no new x11-req after the stop");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_racing_a_server_that_opens_channels_in_a_loop_leaves_none_open() {
    let s = hostile_setup(Mode::Sink, Behavior::default(), true).await;
    let h = Arc::new(s.h);
    let opener = {
        let h = h.clone();
        tokio::spawn(async move {
            for _ in 0..200 {
                let _ = h.open_x11_channel().await;
            }
        })
    };
    tokio::time::sleep(Duration::from_millis(5)).await;
    s.c.x11_halt();
    let _ = opener.await;
    assert!(
        until(10, || s.c.x11_status().unwrap().open_windows == 0).await,
        "{:?}",
        s.c.x11_status()
    );
    assert_eq!(s.c.x11_status().unwrap().state, X11State::Halted);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_mode_can_change_only_before_the_first_session_asks() {
    let h = Hostile::start(Behavior::default()).await;
    let x = FakeX::start(Mode::Sink).await;
    let auth = x.auth(&random16());
    let mut o = hostile_opts(h.port, &x.display(), &auth.path);
    o.forward_x11_trusted = false;
    let c = connect(&o, &Arc::new(Script::new()))
        .await
        .expect("connect");
    assert!(
        c.host_key_fingerprint()
            .is_some_and(|f| f.starts_with("SHA256:"))
    );
    assert!(c.x11_set_trusted(true));
    assert!(c.x11_set_trusted(false));
    let mut so = c.shell_defaults();
    so.pty = false;
    let _s = c.open_shell(&so).await.expect("shell");
    assert!(
        !c.x11_set_trusted(true),
        "too late once a session has asked"
    );
}
