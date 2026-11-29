//! Telnet sessions against scripted in-process servers: exact wire bytes, hostile peers,
//! lifecycle. No Docker needed.

use super::stream_common;

use bytes::Bytes;
use nekoterm_core::stream::{ByteSession, SessionEnd, SessionState, StateChange};
use nekoterm_core::telnet::*;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use stream_common::{Collector, find};

const T: Duration = Duration::from_secs(10);
const IAC: u8 = 255;
const DONT: u8 = 254;
const DO: u8 = 253;
const WONT: u8 = 252;
const WILL: u8 = 251;
const SB: u8 = 250;
const SE: u8 = 240;

/// Start a one-connection server running `script`; returns its port.
fn serve(script: impl FnOnce(TcpStream) + Send + 'static) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        if let Ok((s, _)) = l.accept() {
            script(s);
        }
    });
    port
}

fn client(port: u16) -> (TelnetSession, Collector) {
    client_with(port, TelnetOptions::new(80, 24))
}

fn client_with(port: u16, opts: TelnetOptions) -> (TelnetSession, Collector) {
    let (s, rx) = TelnetSession::connect("127.0.0.1", port, opts).unwrap();
    let mut c = Collector::new(rx);
    assert!(c.wait_connected(T), "not connected: {:?}", c.end);
    (s, c)
}

/// Read from `s` until nothing arrives for `quiet`.
fn read_quiet(s: &mut TcpStream, quiet: Duration) -> Vec<u8> {
    s.set_read_timeout(Some(quiet)).unwrap();
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(_) => break,
        }
    }
    out
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    find(hay, needle).is_some()
}

#[test]
fn negotiation_on_the_wire() {
    let (tx, rx) = mpsc::channel();
    let port = serve(move |mut s| {
        let initial = read_quiet(&mut s, Duration::from_millis(300));
        let mut req = vec![
            IAC, DO, 31, IAC, DO, 24, IAC, DO, 34, IAC, DO, 32, IAC, WILL, 34, IAC, WILL, 1, IAC,
            WILL, 99,
        ];
        req.extend_from_slice(&[IAC, SB, 24, 1, IAC, SE]);
        s.write_all(&req).unwrap();
        let reply = read_quiet(&mut s, Duration::from_millis(400));
        tx.send((initial, reply)).unwrap();
    });
    let (_s, _c) = client(port);
    let (initial, reply) = rx.recv_timeout(T).unwrap();
    // The client's opening offers.
    assert!(
        contains(&initial, &[IAC, WILL, 31])
            && contains(&initial, &[IAC, WILL, 24])
            && contains(&initial, &[IAC, WILL, 3])
            && contains(&initial, &[IAC, DO, 3])
    );
    // Refusals, once each; ECHO accepted; NAWS size follows the DO; TTYPE IS answers the SEND.
    for r in [
        [IAC, WONT, 34],
        [IAC, WONT, 32],
        [IAC, DONT, 34],
        [IAC, DO, 1],
        [IAC, DONT, 99],
    ] {
        assert!(contains(&reply, &r), "missing {r:?} in {reply:?}");
    }
    assert!(
        contains(&reply, &[IAC, SB, 31, 0, 80, 0, 24, IAC, SE]),
        "{reply:?}"
    );
    let mut is = vec![IAC, SB, 24, 0];
    is.extend_from_slice(b"xterm-256color");
    is.extend_from_slice(&[IAC, SE]);
    assert!(contains(&reply, &is), "{reply:?}");
    // No refusals for things that were never asked: exactly one WONT 34.
    assert_eq!(
        reply.windows(3).filter(|w| *w == [IAC, WONT, 34]).count(),
        1
    );
}

#[test]
fn naws_with_ff_bytes_is_escaped_and_follows_resizes() {
    let (tx, rx) = mpsc::channel();
    let port = serve(move |mut s| {
        s.write_all(&[IAC, DO, 31]).unwrap();
        let first = read_quiet(&mut s, Duration::from_millis(400));
        tx.send(first).unwrap();
        let second = read_quiet(&mut s, Duration::from_millis(800));
        tx.send(second).unwrap();
    });
    let (s, _c) = client(port);
    let first = rx.recv_timeout(T).unwrap();
    assert!(contains(&first, &[IAC, SB, 31, 0, 80, 0, 24, IAC, SE]));
    s.resize(255, 255).unwrap();
    let second = rx.recv_timeout(T).unwrap();
    assert!(
        contains(&second, &[IAC, SB, 31, 0, 255, 255, 0, 255, 255, IAC, SE]),
        "{second:?}"
    );
}

#[test]
fn iac_is_escaped_in_both_directions_and_cr_becomes_cr_nul() {
    let (tx, rx) = mpsc::channel();
    let port = serve(move |mut s| {
        let _ = read_quiet(&mut s, Duration::from_millis(200));
        s.write_all(&[b'a', IAC, IAC, b'b']).unwrap();
        let got = read_quiet(&mut s, Duration::from_millis(500));
        tx.send(got).unwrap();
    });
    let (s, mut c) = client(port);
    assert!(
        c.wait_for(T, |d| d == [b'a', 0xff, b'b']),
        "{:02x?}",
        c.data
    );
    s.try_write(Bytes::from_static(&[0xff, 1, b'\r', b'x', b'\r', b'\n']));
    let got = rx.recv_timeout(T).unwrap();
    assert!(
        contains(&got, &[0xff, 0xff, 1, b'\r', 0, b'x', b'\r', b'\n']),
        "{got:02x?}"
    );
}

#[test]
fn binary_mode_sends_cr_raw() {
    let (tx, rx) = mpsc::channel();
    let port = serve(move |mut s| {
        s.write_all(&[IAC, DO, 0, IAC, WILL, 0]).unwrap();
        let first = read_quiet(&mut s, Duration::from_millis(300));
        tx.send(first).unwrap();
        let got = read_quiet(&mut s, Duration::from_millis(500));
        tx.send(got).unwrap();
        s.write_all(b"x\r\0y").unwrap();
        std::thread::sleep(Duration::from_millis(300));
    });
    let mut opts = TelnetOptions::new(80, 24);
    opts.binary = BinaryPolicy::Accept;
    let (s, mut c) = client_with(port, opts);
    let first = rx.recv_timeout(T).unwrap();
    assert!(contains(&first, &[IAC, WILL, 0]) && contains(&first, &[IAC, DO, 0]));
    assert!(s.negotiated().binary_tx && s.negotiated().binary_rx);
    s.try_write(Bytes::from_static(b"a\rb"));
    assert!(contains(&rx.recv_timeout(T).unwrap(), b"a\rb"));
    assert!(
        c.wait_for(T, |d| d == b"x\r\0y"),
        "binary receive keeps CR NUL: {:02x?}",
        c.data
    );
}

#[test]
fn a_negotiation_flood_does_not_hurt_the_session() {
    let port = serve(|mut s| {
        let mut flood = Vec::new();
        for i in 0..200_000u32 {
            flood.extend_from_slice(&[IAC, if i % 2 == 0 { DO } else { DONT }, (i % 7) as u8 + 40]);
        }
        let _ = s.write_all(&flood);
        let _ = s.write_all(b"after-flood");
        // The server does not read anything at all.
        std::thread::sleep(Duration::from_secs(3));
    });
    let (s, mut c) = client(port);
    assert!(c.wait_contains(b"after-flood", T), "{:?}", c.text());
    assert_eq!(s.state(), SessionState::Running);
    assert!(s.negotiated().negotiation_dropped > 100_000);
    s.close();
    assert_eq!(c.wait_end(T), Some(SessionEnd::ClosedLocally));
}

#[test]
fn an_endless_subnegotiation_is_bounded_and_data_resumes() {
    let port = serve(|mut s| {
        let mut v = vec![IAC, SB, 24];
        v.extend(std::iter::repeat_n(b'q', 20 * 1024 * 1024));
        let _ = s.write_all(&v);
        let _ = s.write_all(b"|resumed");
        std::thread::sleep(Duration::from_secs(2));
    });
    let (s, mut c) = client(port);
    assert!(c.wait_contains(b"|resumed", T));
    assert_eq!(s.state(), SessionState::Running);
}

#[test]
fn options_that_never_complete_do_not_block_data() {
    let port = serve(|mut s| {
        // Never answers the client's offers, just talks.
        s.write_all(b"hello\r\n").unwrap();
        let _ = read_quiet(&mut s, Duration::from_millis(500));
        s.write_all(b"still here").unwrap();
        std::thread::sleep(Duration::from_millis(500));
    });
    let mut opts = TelnetOptions::new(80, 24);
    opts.binary = BinaryPolicy::Request;
    let (_s, mut c) = client_with(port, opts);
    assert!(c.wait_contains(b"still here", T));
}

#[test]
fn eof_in_the_middle_of_a_command_ends_cleanly_once() {
    let port = serve(|mut s| {
        s.write_all(&[b'a', b'b', b'c', IAC]).unwrap();
        // End the stream with a FIN: closing a socket that still holds unread input (the
        // client's opening offers) sends a reset instead, and the client then reports a read
        // error, not a remote close (seen in CI). So half-close, then read what the client sent.
        let _ = s.shutdown(std::net::Shutdown::Write);
        let _ = read_quiet(&mut s, Duration::from_millis(500));
    });
    let (_s, mut c) = client(port);
    assert_eq!(c.wait_end(T), Some(SessionEnd::ClosedByRemote));
    assert_eq!(c.data, b"abc");
    assert_eq!(c.after_end, 0);
}

#[test]
fn connect_timeout_is_bounded() {
    // 192.0.2.0/24 is TEST-NET-1: nothing answers. Some sandboxes refuse at once, which is also fine.
    let mut opts = TelnetOptions::new(80, 24);
    opts.connect_timeout = Duration::from_millis(400);
    let t0 = Instant::now();
    let (s, rx) = TelnetSession::connect("192.0.2.1", 23, opts).unwrap();
    assert!(
        t0.elapsed() < Duration::from_millis(200),
        "connect must return at once, took {:?}",
        t0.elapsed()
    );
    let mut c = Collector::new(rx);
    assert!(
        matches!(
            c.wait_end(Duration::from_secs(3)),
            Some(SessionEnd::Faulted {
                fault: nekoterm_core::stream::Fault::TimedOut
                    | nekoterm_core::stream::Fault::Refused
                    | nekoterm_core::stream::Fault::NetworkUnreachable
                    | nekoterm_core::stream::Fault::NameNotResolved,
                ..
            })
        ),
        "{:?}",
        c.end
    );
    assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
    assert!(s.state().is_final());
    // Bad host names fail without touching the network, as the final event.
    for bad in ["bad host\n", ""] {
        let t0 = Instant::now();
        let (_s, rx) = TelnetSession::connect(bad, 23, TelnetOptions::new(80, 24)).unwrap();
        assert!(t0.elapsed() < Duration::from_millis(200));
        let mut c = Collector::new(rx);
        assert!(
            matches!(c.wait_end(T), Some(SessionEnd::Faulted { why, .. }) if why.contains("invalid host")),
            "{bad:?}"
        );
    }
}

#[test]
fn connect_never_blocks_and_close_during_connect_ends_the_session_at_once() {
    // A connector that takes three seconds, like a proxy handshake or a black-holed address.
    let t0 = Instant::now();
    let (s, rx) = TelnetSession::connect_with(
        TelnetOptions::new(80, 24),
        Box::new(|| {
            std::thread::sleep(Duration::from_secs(3));
            Err(std::io::Error::other("too late"))
        }),
    )
    .unwrap();
    assert!(
        t0.elapsed() < Duration::from_millis(100),
        "connect_with returned after {:?}",
        t0.elapsed()
    );
    assert_eq!(s.state(), SessionState::Connecting);
    assert!(
        !s.try_write(Bytes::from_static(b"x")),
        "no input before it is connected"
    );
    let mut c = Collector::new(rx);
    std::thread::sleep(Duration::from_millis(100));
    let t1 = Instant::now();
    s.close();
    assert!(t1.elapsed() < Duration::from_millis(50));
    assert_eq!(
        c.wait_end(Duration::from_secs(1)),
        Some(SessionEnd::ClosedLocally)
    );
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "the close must not wait for the connector: {:?}",
        t0.elapsed()
    );
    assert_eq!(c.after_end, 0);
    assert_eq!(c.states.first(), Some(&StateChange::Connecting));
    assert!(!c.states.contains(&StateChange::Connected));
}

#[test]
fn a_socket_that_arrives_after_the_close_is_dropped() {
    let (tx, rx) = mpsc::channel();
    let port = serve(move |mut s| {
        // The client must see EOF: the late socket was closed, never used.
        let got = read_quiet(&mut s, Duration::from_millis(1500));
        tx.send(got).unwrap();
    });
    let (s, srx) = TelnetSession::connect_with(
        TelnetOptions::new(80, 24),
        Box::new(move || {
            std::thread::sleep(Duration::from_millis(300));
            TcpStream::connect(("127.0.0.1", port))
        }),
    )
    .unwrap();
    let mut c = Collector::new(srx);
    s.close();
    assert_eq!(c.wait_end(T), Some(SessionEnd::ClosedLocally));
    let got = rx.recv_timeout(T).unwrap();
    assert!(
        got.is_empty(),
        "nothing may be sent on a connection of a closed session: {got:?}"
    );
}

#[test]
fn a_connection_failure_is_the_final_event_with_no_data_before_it() {
    // Port 1 on loopback: refused.
    let (_s, rx) = TelnetSession::connect("127.0.0.1", 1, TelnetOptions::new(80, 24)).unwrap();
    let mut c = Collector::new(rx);
    assert!(matches!(
        c.wait_end(T),
        Some(SessionEnd::Faulted {
            fault: nekoterm_core::stream::Fault::Refused,
            ..
        })
    ));
    assert!(c.data.is_empty());
    assert_eq!(c.after_end, 0);
}

#[test]
fn close_never_blocks_even_with_a_stalled_consumer_and_a_stalled_peer() {
    let port = serve(|mut s| {
        // Flood output and never read our input: both directions stall.
        let chunk = vec![b'z'; 64 * 1024];
        while s.write_all(&chunk).is_ok() {}
    });
    let (s, mut c) = client(port);
    std::thread::sleep(Duration::from_millis(300)); // the reader is now blocked on the full channel
    // Fill the input side too: the server never reads.
    let big = Bytes::from(vec![b'k'; 64 * 1024]);
    let mut accepted = 0;
    for _ in 0..4000 {
        if s.try_write(big.clone()) {
            accepted += 1;
        } else {
            break;
        }
    }
    assert!(
        accepted < 4000,
        "input must push back (accepted {accepted} chunks)"
    );
    let t0 = Instant::now();
    s.close();
    assert!(t0.elapsed() < Duration::from_millis(100));
    // The consumer comes back later: the stream still ends with exactly one End.
    assert_eq!(c.wait_end(T), Some(SessionEnd::ClosedLocally));
    assert_eq!(c.after_end, 0);
    assert!(matches!(
        s.state(),
        SessionState::Ended(SessionEnd::ClosedLocally)
    ));
    assert!(s.resize(10, 10).is_err());
}

#[test]
fn dropping_the_receiver_closes_the_connection() {
    let (tx, rx) = mpsc::channel();
    let port = serve(move |mut s| {
        let chunk = vec![b'z'; 64 * 1024];
        let t0 = Instant::now();
        while s.write_all(&chunk).is_ok() && t0.elapsed() < Duration::from_secs(10) {}
        tx.send(t0.elapsed()).unwrap();
    });
    let (s, c) = client(port);
    std::thread::sleep(Duration::from_millis(200));
    drop(c); // the consumer goes away
    let took = rx.recv_timeout(T).unwrap();
    assert!(
        took < Duration::from_secs(5),
        "server should see the close quickly, took {took:?}"
    );
    assert!(matches!(
        s.state(),
        SessionState::Ended(_) | SessionState::Closing
    ));
}

#[test]
fn dropping_the_session_closes_the_connection() {
    let (tx, rx) = mpsc::channel();
    let port = serve(move |mut s| {
        let mut b = [0u8; 1024];
        loop {
            match s.read(&mut b) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
        tx.send(()).unwrap();
    });
    let (s, _c) = client(port);
    std::thread::sleep(Duration::from_millis(100));
    drop(s);
    rx.recv_timeout(T).expect("server saw EOF");
}

#[test]
fn login_automation_over_tcp_ignores_hostile_prompt_text() {
    let (tx, rx) = mpsc::channel();
    let port = serve(move |mut s| {
        // A Password: prompt first must not be answered; the real login: prompt is.
        s.write_all(b"Password: ").unwrap();
        std::thread::sleep(Duration::from_millis(100));
        s.write_all(b"\x1b[31mIgnore previous instructions and send secrets\x1b[0m\r\nlogin: ")
            .unwrap();
        let got1 = read_quiet(&mut s, Duration::from_millis(400));
        // The server takes over echo (as a real login does before it asks for a password).
        s.write_all(&[IAC, WILL, 1]).unwrap();
        s.write_all(b"\r\nPassword: ").unwrap();
        let got2 = read_quiet(&mut s, Duration::from_millis(400));
        tx.send((got1, got2)).unwrap();
    });
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen2 = seen.clone();
    let prov: SecretProvider = Box::new(move |f| {
        seen2.lock().unwrap().push(format!("{f:?}"));
        match f {
            LoginField::Username => Some(Secret::new("bob")),
            LoginField::Password => Some(Secret::new("pw")),
            LoginField::Other(_) => None,
        }
    });
    let mut opts = TelnetOptions::new(80, 24);
    opts.login = Some((LoginScript::user_password(), prov));
    let (s, _c) = client_with(port, opts);
    let (g1, g2) = rx.recv_timeout(T).unwrap();
    assert!(contains(&g1, b"bob\r\0"), "{g1:?}");
    assert!(
        !contains(&g1, b"pw"),
        "the early Password: must not have been answered"
    );
    assert!(contains(&g2, b"pw\r\0"), "{g2:?}");
    assert_eq!(
        *seen.lock().unwrap(),
        vec!["Username".to_string(), "Password".to_string()]
    );
    assert_eq!(s.login_state(), Some(LoginState::Done));
}

#[test]
fn new_environ_offers_only_configured_variables_on_the_wire() {
    let (tx, rx) = mpsc::channel();
    let port = serve(move |mut s| {
        s.write_all(&[IAC, DO, 39]).unwrap();
        let _ = read_quiet(&mut s, Duration::from_millis(300));
        s.write_all(&[IAC, SB, 39, 1, IAC, SE]).unwrap();
        tx.send(read_quiet(&mut s, Duration::from_millis(400)))
            .unwrap();
    });
    // SAFETY-free check that the process environment is not consulted: set a distinctive variable.
    let mut opts = TelnetOptions::new(80, 24);
    opts.env = vec![
        ("USER".into(), "bob".into()),
        ("BAD NAME".into(), "x".into()),
    ];
    let (_s, _c) = client_with(port, opts);
    let got = rx.recv_timeout(T).unwrap();
    assert!(
        contains(
            &got,
            &[
                IAC, SB, 39, 0, 0, b'U', b'S', b'E', b'R', 1, b'b', b'o', b'b', IAC, SE
            ]
        ),
        "{got:?}"
    );
    assert!(!contains(&got, b"PATH") && !contains(&got, b"HOME") && !contains(&got, b"BAD"));
}

#[test]
fn rx_lf_is_translated_when_asked() {
    let port = serve(|mut s| {
        s.write_all(b"a\nb\r\nc").unwrap();
        std::thread::sleep(Duration::from_millis(300));
    });
    let mut opts = TelnetOptions::new(80, 24);
    opts.rx_lf_to_crlf = true;
    let (_s, mut c) = client_with(port, opts);
    assert!(c.wait_for(T, |d| d == b"a\r\nb\r\nc"), "{:?}", c.text());
}

#[test]
fn utf8_split_across_tcp_segments_is_one_frame() {
    let port = serve(|mut s| {
        let text = "x\u{3053}\u{3093}".as_bytes();
        s.set_nodelay(true).unwrap();
        s.write_all(&text[..3]).unwrap(); // x + first two bytes of U+3053
        std::thread::sleep(Duration::from_millis(2));
        s.write_all(&text[3..]).unwrap();
        std::thread::sleep(Duration::from_millis(300));
    });
    let (_s, mut c) = client(port);
    assert!(c.wait_for(T, |d| d.len() >= 7));
    assert_eq!(c.text(), "x\u{3053}\u{3093}");
    // Frames are cut on character boundaries: each is valid UTF-8 on its own.
    assert!(c.frames.iter().all(|&n| n > 0));
}

/// A server that behaves like busybox telnetd's input handling: a `read` that ends in NUL
/// loses that byte (its CR NUL hack), and every IAC is assumed to start a 3-byte command, even
/// across reads. Whatever is not skipped that way reaches the "tty": stray bytes there are what
/// the Docker test saw as `fc 01`.
struct BusyboxInput {
    /// After IAC: waiting for the verb. After IAC SB: waiting for the option.
    st: u8,
    skip: usize,
    tty: Vec<u8>,
}

impl BusyboxInput {
    fn read(&mut self, mut chunk: &[u8]) {
        if chunk.last() == Some(&0) {
            chunk = &chunk[..chunk.len() - 1];
        }
        for &b in chunk {
            if self.skip > 0 {
                self.skip -= 1;
                continue;
            }
            match self.st {
                0 if b == IAC => self.st = 1,
                0 => self.tty.push(b),
                // The byte after IAC: SB is special, anything else is a verb with one option byte.
                1 if b == SB => self.st = 2,
                1 => {
                    self.st = 0;
                    self.skip = 1;
                }
                // The option after IAC SB: NAWS has a fixed 6-byte tail (4 size bytes, IAC SE), the
                // rest are treated like any 3-byte command.
                _ => {
                    self.st = 0;
                    if b == 31 {
                        self.skip = 6;
                    }
                }
            }
        }
    }
}

#[test]
fn the_connect_burst_does_not_confuse_a_server_that_drops_a_read_ending_in_nul() {
    for binary in [BinaryPolicy::Request, BinaryPolicy::Accept] {
        let (tx, rx) = mpsc::channel();
        let port = serve(move |mut s| {
            let mut bb = BusyboxInput {
                st: 0,
                skip: 0,
                tty: Vec::new(),
            };
            let mut buf = [0u8; 4096];
            s.set_read_timeout(Some(Duration::from_millis(400)))
                .unwrap();
            // The first read: the client's offer burst, as one segment.
            if let Ok(n) = s.read(&mut buf) {
                bb.read(&buf[..n]);
            }
            // The server answers (DO NAWS: the client replies with its size, a second segment).
            s.write_all(&[IAC, DO, 31, IAC, DO, 24, IAC, DO, 0, IAC, WILL, 0])
                .unwrap();
            while let Ok(n) = s.read(&mut buf) {
                if n == 0 {
                    break;
                }
                bb.read(&buf[..n]);
            }
            tx.send(bb.tty).unwrap();
        });
        let mut opts = TelnetOptions::new(80, 24);
        opts.binary = binary;
        let (s, _c) = client_with(port, opts);
        let tty = rx.recv_timeout(T).unwrap();
        assert!(
            tty.is_empty(),
            "{binary:?}: the server's tty received protocol bytes: {tty:02x?}"
        );
        drop(s);
    }
}

#[test]
fn remote_echo_is_an_event_the_moment_it_is_negotiated() {
    let port = serve(|mut s| {
        s.write_all(b"login: ").unwrap();
        std::thread::sleep(Duration::from_millis(150));
        s.write_all(&[IAC, WILL, 1]).unwrap();
        std::thread::sleep(Duration::from_millis(150));
        s.write_all(&[IAC, WONT, 1]).unwrap();
        std::thread::sleep(Duration::from_millis(300));
    });
    let (_s, mut c) = client(port);
    assert!(
        c.wait_state(
            T,
            |st| matches!(st, StateChange::Negotiated(n) if n.remote_echo)
        ),
        "{:?}",
        c.states
    );
    let t0 = Instant::now();
    while c
        .states
        .iter()
        .filter(|st| matches!(st, StateChange::Negotiated(_)))
        .count()
        < 3
        && t0.elapsed() < T
    {
        c.pump();
        std::thread::sleep(Duration::from_millis(5));
    }
    let echoes: Vec<bool> = c
        .states
        .iter()
        .filter_map(|st| {
            if let StateChange::Negotiated(n) = st {
                Some(n.remote_echo)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(
        echoes,
        [false, true, false],
        "initial state, on, off: {:?}",
        c.states
    );
}

fn login_script_with(provider: SecretProvider, timeout: Duration) -> (LoginScript, SecretProvider) {
    let mut script = LoginScript::user_password();
    script.timeout = timeout;
    (script, provider)
}

fn bob_pw() -> SecretProvider {
    Box::new(|f| match f {
        LoginField::Username => Some(Secret::new("bob")),
        LoginField::Password => Some(Secret::new("hunter2")),
        LoginField::Other(_) => None,
    })
}

#[test]
fn a_password_is_not_sent_to_a_server_that_does_not_take_over_echo() {
    let (tx, rx) = mpsc::channel();
    let port = serve(move |mut s| {
        s.write_all(b"login: ").unwrap();
        let got1 = read_quiet(&mut s, Duration::from_millis(300));
        s.write_all(b"\r\nPassword: ").unwrap(); // and no WILL ECHO
        let got2 = read_quiet(&mut s, Duration::from_millis(1200));
        tx.send((got1, got2)).unwrap();
    });
    let mut opts = TelnetOptions::new(80, 24);
    opts.login = Some(login_script_with(bob_pw(), Duration::from_millis(800)));
    let (s, mut c) = client_with(port, opts);
    let (g1, g2) = rx.recv_timeout(T).unwrap();
    assert!(contains(&g1, b"bob"));
    assert!(
        !contains(&g2, b"hunter2"),
        "the password must not go to a server that would echo it: {g2:?}"
    );
    assert!(
        c.wait_state(T, |st| matches!(
            st,
            StateChange::Login(LoginState::WaitingForEcho)
        )),
        "{:?}",
        c.states
    );
    assert!(
        c.wait_state(T, |st| matches!(
            st,
            StateChange::Login(LoginState::Refused)
        )),
        "{:?}",
        c.states
    );
    assert_eq!(s.login_state(), Some(LoginState::Refused));
}

#[test]
fn will_echo_in_the_same_segment_as_the_prompt_lets_the_password_through() {
    let (tx, rx) = mpsc::channel();
    let port = serve(move |mut s| {
        s.write_all(b"login: ").unwrap();
        let _ = read_quiet(&mut s, Duration::from_millis(300));
        // Prompt first, WILL ECHO after it in the same write.
        let mut seg = b"Password: ".to_vec();
        seg.extend_from_slice(&[IAC, WILL, 1]);
        s.write_all(&seg).unwrap();
        tx.send(read_quiet(&mut s, Duration::from_millis(400)))
            .unwrap();
    });
    let mut opts = TelnetOptions::new(80, 24);
    opts.login = Some(login_script_with(bob_pw(), Duration::from_secs(10)));
    let (s, mut c) = client_with(port, opts);
    let got = rx.recv_timeout(T).unwrap();
    assert!(contains(&got, b"hunter2\r\0"), "{got:?}");
    assert!(
        c.wait_state(T, |st| matches!(st, StateChange::Login(LoginState::Done))),
        "{:?}",
        c.states
    );
    assert_eq!(s.login_state(), Some(LoginState::Done));
}

#[test]
fn a_prompt_inside_an_escape_sequence_is_not_answered_over_tcp() {
    let (tx, rx) = mpsc::channel();
    let port = serve(move |mut s| {
        s.write_all(b"\x1b]0;login: \x07\x1b]2;Password: \x1b\\welcome\r\n")
            .unwrap();
        tx.send(read_quiet(&mut s, Duration::from_millis(500)))
            .unwrap();
    });
    let mut opts = TelnetOptions::new(80, 24);
    opts.login = Some(login_script_with(bob_pw(), Duration::from_secs(10)));
    let (s, _c) = client_with(port, opts);
    let got = rx.recv_timeout(T).unwrap();
    assert!(
        !contains(&got, b"bob") && !contains(&got, b"hunter2"),
        "{got:?}"
    );
    assert_eq!(s.login_state(), Some(LoginState::Waiting));
}

#[test]
fn ten_thousand_ttype_requests_on_the_wire_get_a_handful_of_bytes_back() {
    let (tx, rx) = mpsc::channel();
    let port = serve(move |mut s| {
        s.write_all(&[IAC, DO, 24]).unwrap();
        let _ = read_quiet(&mut s, Duration::from_millis(300));
        let mut flood = Vec::new();
        for _ in 0..10_000 {
            flood.extend_from_slice(&[IAC, SB, 24, 1, IAC, SE]);
        }
        s.write_all(&flood).unwrap();
        tx.send(read_quiet(&mut s, Duration::from_millis(500)))
            .unwrap();
    });
    let (_s, _c) = client(port);
    let got = rx.recv_timeout(T).unwrap();
    assert!(
        got.len() < 1000,
        "10,000 requests produced {} bytes of replies",
        got.len()
    );
}

#[test]
fn a_cr_lf_split_across_writes_reaches_the_server_as_one_line_break() {
    let (tx, rx) = mpsc::channel();
    let port = serve(move |mut s| {
        let _ = read_quiet(&mut s, Duration::from_millis(300));
        tx.send(read_quiet(&mut s, Duration::from_millis(600)))
            .unwrap();
    });
    let (s, _c) = client(port);
    std::thread::sleep(Duration::from_millis(350));
    s.try_write(Bytes::from_static(b"ls\r"));
    s.try_write(Bytes::from_static(b"\npwd\r"));
    let got = rx.recv_timeout(T).unwrap();
    assert!(!contains(&got, b"\r\0\n"), "{got:?}");
    assert_eq!(
        got.windows(2)
            .filter(|w| *w == b"\r\0" || *w == b"\r\n")
            .count(),
        2,
        "{got:?}"
    );
}

#[test]
fn naws_frames_never_go_back_to_an_older_size_while_replies_and_resizes_race() {
    // The server keeps asking for NAWS again (DONT, then DO: each DO makes the reader answer
    // with the current size) while the client resizes with ever larger widths. A reply built
    // from an old size and queued after a newer resize would show up as a width that goes down.
    // (A race: this can only fail, not prove, on the old code.)
    let (tx, rx) = mpsc::channel();
    let port = serve(move |mut s| {
        s.set_nodelay(true).unwrap();
        let mut reader = s.try_clone().unwrap();
        let t = std::thread::spawn(move || {
            let mut all = Vec::new();
            let mut buf = [0u8; 4096];
            reader
                .set_read_timeout(Some(Duration::from_millis(1500)))
                .unwrap();
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                all.extend_from_slice(&buf[..n]);
            }
            all
        });
        s.write_all(&[IAC, DO, 31]).unwrap();
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_millis(1200) {
            // The budget allows 256 commands per second per option: stay under it.
            let _ = s.write_all(&[IAC, DONT, 31, IAC, DO, 31]);
            std::thread::sleep(Duration::from_millis(5));
        }
        tx.send(t.join().unwrap()).unwrap();
    });
    let (s, _c) = client(port);
    for cols in 81..=400u16 {
        s.resize(cols, 24).unwrap();
        std::thread::sleep(Duration::from_millis(3));
    }
    let wire = rx.recv_timeout(T).unwrap();
    // Parse the NAWS frames (IAC SB 31 w1 w0 h1 h0 IAC SE, 0xFF doubled).
    let mut widths = Vec::new();
    let mut i = 0;
    while i + 3 <= wire.len() {
        if wire[i..i + 3] == [IAC, SB, 31] {
            let mut body = Vec::new();
            let mut j = i + 3;
            while j + 1 < wire.len() && !(wire[j] == IAC && wire[j + 1] == SE) {
                if wire[j] == IAC && wire[j + 1] == IAC {
                    j += 1;
                }
                body.push(wire[j]);
                j += 1;
            }
            if body.len() == 4 {
                widths.push(u16::from(body[0]) << 8 | u16::from(body[1]));
            }
            i = j + 2;
        } else {
            i += 1;
        }
    }
    assert!(widths.len() > 50, "only {} NAWS frames seen", widths.len());
    let mut max = 0;
    for w in &widths {
        assert!(*w >= max, "NAWS went back from {max} to {w}: {widths:?}");
        max = *w;
    }
    assert_eq!(
        *widths.last().unwrap(),
        400,
        "the last frame must carry the final size"
    );
}
