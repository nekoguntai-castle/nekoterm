//! Telnet against a real telnetd (busybox, in a container; see tests/fixture/telnet-fixture.sh).
//! A missing fixture fails the test unless NEKOTERM_TELNET_TESTS=skip.
#![cfg(all(feature = "telnet", unix))]

mod stream_common;

use bytes::Bytes;
use nekoterm_core::stream::SessionEnd;
use nekoterm_core::telnet::*;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;
use stream_common::{Collector, find};

const T: Duration = Duration::from_secs(15);

fn port() -> Option<u16> {
    static P: OnceLock<Option<u16>> = OnceLock::new();
    *P.get_or_init(|| {
        // Skip means skip: do not start or probe a fixture at all. A fixture that starts
        // but is not reachable from this process (a CI job in a container) must not run.
        if std::env::var("NEKOTERM_TELNET_TESTS").is_ok_and(|v| v.eq_ignore_ascii_case("skip")) {
            eprintln!("SKIP (NEKOTERM_TELNET_TESTS=skip)");
            return None;
        }
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixture/telnet-fixture.sh");
        let out = Command::new("bash").arg(&script).arg("start").output();
        let port = out.ok().filter(|o| o.status.success()).and_then(|o| {
            String::from_utf8_lossy(&o.stdout).lines().find_map(|l| l.strip_prefix("TELNET_PORT=").and_then(|p| p.parse().ok()))
        });
        if port.is_none() {
            if std::env::var("NEKOTERM_TELNET_TESTS").is_ok_and(|v| v.eq_ignore_ascii_case("skip")) {
                eprintln!("SKIP (NEKOTERM_TELNET_TESTS=skip): the telnet fixture is unavailable");
            } else {
                panic!("the telnet test fixture is unavailable (needs docker, see tests/fixture/telnet-fixture.sh; NEKOTERM_TELNET_TESTS=skip skips on purpose)");
            }
        }
        port
    })
}

macro_rules! fixture_port {
    () => {
        match port() {
            Some(p) => p,
            None => return,
        }
    };
}

fn user_pass() -> (LoginScript, SecretProvider) {
    let prov: SecretProvider = Box::new(|f| match f {
        LoginField::Username => Some(Secret::new("tester")),
        LoginField::Password => Some(Secret::new("secret-pw")),
        LoginField::Other(_) => None,
    });
    (LoginScript::user_password(), prov)
}

fn connect(port: u16, mut opts: TelnetOptions) -> (TelnetSession, Collector) {
    // `dumb`: no cursor-position queries or colour sequences from the shell's line editor.
    opts.term = "dumb".into();
    opts.login = Some(user_pass());
    let (s, rx) = TelnetSession::connect("127.0.0.1", port, opts).expect("connect");
    let mut c = Collector::new(rx);
    assert!(c.wait_connected(T), "not connected: {:?}", c.end);
    (s, c)
}

/// Log in (automation) and wait until the shell answers a marker command.
fn logged_in(port: u16, opts: TelnetOptions) -> (TelnetSession, Collector) {
    let (s, mut c) = connect(port, opts);
    // Wait for login automation, then probe the shell.
    let t0 = std::time::Instant::now();
    loop {
        if s.login_state() == Some(LoginState::Done) || t0.elapsed() > T {
            break;
        }
        c.pump();
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        s.login_state(),
        Some(LoginState::Done),
        "login did not complete; output: {:02x?}",
        c.data
    );
    // Typing before the shell has printed its first prompt makes it replay the input oddly.
    assert!(
        c.wait_for(T, |d| d.ends_with(b"$ ")),
        "no first prompt: {:?}",
        c.text()
    );
    std::thread::sleep(Duration::from_millis(300));
    s.try_write(Bytes::from_static(b"echo READY$((40+2))\r"));
    assert!(c.wait_contains(b"READY42", T), "no shell: {:?}", c.text());
    // The next prompt: input typed before the shell is back at its prompt can be garbled by the
    // shell's own terminal setup, which says nothing about this client.
    assert!(
        c.wait_for(T, |d| find(d, b"READY42")
            .is_some_and(|p| d[p..].ends_with(b"$ "))),
        "no prompt: {:?}",
        c.text()
    );
    std::thread::sleep(Duration::from_millis(300));
    c.clear();
    (s, c)
}

#[test]
fn login_automation_and_shell() {
    let port = fixture_port!();
    let (s, mut c) = logged_in(port, TelnetOptions::new(80, 24));
    s.try_write(Bytes::from_static(b"echo hello-$((6*7)) && id -un\r"));
    assert!(c.wait_contains(b"hello-42", T), "{:?}", c.text());
    assert!(c.wait_contains(b"tester", T));
    let n = s.negotiated();
    assert!(n.naws, "NAWS should be on: {n:?}");
    assert!(n.remote_echo, "busybox telnetd sends WILL ECHO: {n:?}");
}

#[test]
fn naws_reaches_the_server_and_follows_a_resize() {
    let port = fixture_port!();
    let (s, mut c) = logged_in(port, TelnetOptions::new(80, 24));
    s.try_write(Bytes::from_static(b"stty size\r"));
    assert!(c.wait_contains(b"24 80", T), "{:?}", c.text());
    c.clear();
    s.resize(132, 50).expect("resize");
    std::thread::sleep(Duration::from_millis(300));
    s.try_write(Bytes::from_static(b"stty size\r"));
    assert!(c.wait_contains(b"50 132", T), "{:?}", c.text());
    c.clear();
    // 300 columns = 0x012C. A 0xFF size byte is checked against a scripted server (telnet_session.rs):
    // busybox telnetd does not unescape IAC IAC inside NAWS, which is its bug, not ours.
    s.resize(300, 40).expect("resize");
    std::thread::sleep(Duration::from_millis(300));
    s.try_write(Bytes::from_static(b"stty size\r"));
    assert!(c.wait_contains(b"40 300", T), "{:?}", c.text());
}

fn hex_of(bytes: impl Iterator<Item = u8>) -> String {
    bytes.map(|b| format!("{b:02x}")).collect()
}

#[test]
fn all_256_byte_values_survive_in_both_directions() {
    let port = fixture_port!();
    let mut opts = TelnetOptions::new(200, 24);
    // busybox refuses BINARY; the bytes must survive anyway. (This test used to fail about one
    // run in ten: with Request the connect burst ended in `IAC DO BINARY` = `ff fd 00`, busybox
    // drops a read that ends in NUL and assumes every IAC command is 3 bytes, so it then ate
    // the first bytes of our next segment and fed `fc 01` to the tty. The offers now go first
    // in the burst. tests/telnet_session.rs has a scripted server with that behaviour, and
    // scripts/ci/telnet-tests.sh can run this one many times.)
    opts.binary = BinaryPolicy::Request;
    let (s, mut c) = logged_in(port, opts);
    // Client -> server: raw tty, read exactly 256 bytes, print them as hex.
    s.try_write(Bytes::from_static(b"stty raw -echo; dd bs=1 count=256 2>/dev/null | od -An -tx1 -v | tr -d ' \\n'; echo; stty sane; echo DONE$((0+1))\r"));
    std::thread::sleep(Duration::from_millis(500));
    c.clear();
    let all: Vec<u8> = (0..=255u8).collect();
    s.try_write(Bytes::from(all.clone()));
    assert!(c.wait_contains(b"DONE1", T), "{:?}", c.text());
    let want = hex_of(all.iter().copied());
    let got = c.text();
    assert!(
        got.contains(&want),
        "client->server bytes changed.\nwant {want}\ngot  {got}"
    );
    c.clear();
    // Server -> client: print all 256 values between markers.
    s.try_write(Bytes::from_static(
        b"stty raw -echo; printf BEG%s IN; i=0; while [ $i -lt 256 ]; do printf \"\\\\$(printf %03o $i)\"; i=$((i+1)); done; printf EN%s D; stty sane\r",
    ));
    let have_all = |d: &[u8]| {
        let b = d.windows(5).rposition(|w| w == b"BEGIN");
        let e = d.windows(3).rposition(|w| w == b"END");
        matches!((b, e), (Some(b), Some(e)) if e >= b + 5 + 256)
    };
    assert!(c.wait_for(T, have_all), "{:02x?}", c.data);
    let b = c
        .data
        .windows(5)
        .rposition(|w| w == b"BEGIN")
        .expect("begin");
    let e = c.data.windows(3).rposition(|w| w == b"END").expect("end");
    let body = &c.data[b + 5..e];
    let want: Vec<u8> = (0..=255u8).collect();
    assert_eq!(body.len(), 256, "length {} body {:02x?}", body.len(), body);
    assert_eq!(body, &want[..]);
}

#[test]
fn utf8_text_arrives_intact() {
    let port = fixture_port!();
    let (s, mut c) = logged_in(port, TelnetOptions::new(80, 24));
    s.try_write(Bytes::from(
        "echo 'こんにちは 😀 ünï'\r".as_bytes().to_vec(),
    ));
    assert!(
        c.wait_contains("こんにちは 😀 ünï".as_bytes(), T),
        "{:?}",
        c.text()
    );
    // Whatever way frames were cut, they never split a character.
    let text = c.data.clone();
    assert!(
        std::str::from_utf8(&text).is_ok(),
        "output is not valid UTF-8"
    );
}

#[test]
fn local_close_ends_with_exactly_one_event() {
    let port = fixture_port!();
    let (s, mut c) = logged_in(port, TelnetOptions::new(80, 24));
    let t0 = std::time::Instant::now();
    s.close();
    assert!(
        t0.elapsed() < Duration::from_millis(100),
        "close() must not block"
    );
    assert_eq!(c.wait_end(T), Some(SessionEnd::ClosedLocally));
    assert_eq!(c.after_end, 0);
}

#[test]
fn remote_exit_ends_closed_by_remote() {
    let port = fixture_port!();
    let (s, mut c) = logged_in(port, TelnetOptions::new(80, 24));
    s.try_write(Bytes::from_static(b"exit\r"));
    assert_eq!(c.wait_end(T), Some(SessionEnd::ClosedByRemote));
    assert_eq!(c.after_end, 0);
    assert!(s.state().is_final());
}

#[test]
fn a_big_download_flows_with_backpressure() {
    let port = fixture_port!();
    let (s, mut c) = logged_in(port, TelnetOptions::new(80, 24));
    // 8 MiB of text from the server while the consumer is slow to start reading.
    s.try_write(Bytes::from_static(
        b"head -c 8388608 /dev/zero | tr '\\0' 'a'; echo; echo FINISH$((1+1))\r",
    ));
    std::thread::sleep(Duration::from_millis(800)); // reader is blocked on the full channel
    assert!(c.wait_contains(b"FINISH2", Duration::from_secs(60)));
    assert!(c.data.iter().filter(|&&b| b == b'a').count() >= 8 * 1024 * 1024);
}
