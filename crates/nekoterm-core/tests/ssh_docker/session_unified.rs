//! The unified session API over all four kinds: one trait object, one event type, exactly one
//! final event (always last, nothing after it, the receiver then reports closed), structured
//! exit information, and constructors that never block.
//!
//! PTY: always. Telnet: against a scripted server. Serial: over a pty pair (Linux). SSH: needs
//! the Docker fixture (`NEKOTERM_SSH_TESTS=skip` skips, like the other SSH tests).
#![allow(clippy::type_complexity)]
// The PTY tests (and their helpers) are Unix-only; the others run wherever their feature does.
#![cfg_attr(not(unix), allow(dead_code, unused_imports))]

#[cfg(feature = "ssh")]
use super::common;

use bytes::Bytes;
use nekoterm_core::SpawnSpec;
use nekoterm_core::stream::{
    ByteSession, SessionEnd, SessionEvent, SessionKind, SessionState, Signal, failed, spawn_pty,
};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const T: Duration = Duration::from_secs(15);

type Rx = mpsc::Receiver<SessionEvent>;

/// Collect every event until the final one, then check nothing follows it and the channel closes.
fn collect(rx: &mut Rx) -> Vec<SessionEvent> {
    let mut evs = Vec::new();
    let t0 = Instant::now();
    loop {
        match rx.try_recv() {
            Ok(e) => {
                let last = matches!(e, SessionEvent::End(_));
                evs.push(e);
                if last {
                    break;
                }
            }
            Err(mpsc::error::TryRecvError::Empty) => {
                assert!(
                    t0.elapsed() < T,
                    "no final event after {:?}: {evs:?}",
                    t0.elapsed()
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(mpsc::error::TryRecvError::Disconnected) => {
                panic!("the channel closed without a final event: {evs:?}")
            }
        }
    }
    // The sender goes away after the final event: closed, never another event.
    let t1 = Instant::now();
    loop {
        match rx.try_recv() {
            Err(mpsc::error::TryRecvError::Disconnected) => break,
            Err(mpsc::error::TryRecvError::Empty) => {
                assert!(
                    t1.elapsed() < Duration::from_secs(2),
                    "the channel stayed open after the final event"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(e) => panic!("event after the final one: {e:?}"),
        }
    }
    evs
}

fn end_of(evs: &[SessionEvent]) -> SessionEnd {
    assert_eq!(
        evs.iter()
            .filter(|e| matches!(e, SessionEvent::End(_)))
            .count(),
        1,
        "{evs:?}"
    );
    match evs.last() {
        Some(SessionEvent::End(e)) => e.clone(),
        other => panic!("the last event is not End: {other:?}"),
    }
}

fn data_of(evs: &[SessionEvent]) -> Vec<u8> {
    evs.iter()
        .filter_map(|e| {
            if let SessionEvent::Data(b) = e {
                Some(b.to_vec())
            } else {
                None
            }
        })
        .flatten()
        .collect()
}

fn sh(cmd: &str) -> SpawnSpec {
    SpawnSpec {
        exec: "/bin/sh".into(),
        args: vec!["-c".into(), cmd.into()],
        cwd: None,
        env: vec![("PATH".into(), "/usr/bin:/bin".into())],
        cols: 80,
        rows: 24,
    }
}

#[cfg(unix)]
#[test]
fn pty_exit_status_stays_structured() {
    let (s, mut rx) = spawn_pty("u1", sh("echo hello-unified; exit 3"));
    assert_eq!(s.kind(), SessionKind::Pty);
    let evs = collect(&mut rx);
    assert_eq!(end_of(&evs), SessionEnd::Exited(3));
    assert!(String::from_utf8_lossy(&data_of(&evs)).contains("hello-unified"));
    assert_eq!(s.state(), SessionState::Ended(SessionEnd::Exited(3)));
    assert!(!end_of(&evs).is_clean());
    assert!(
        s.downcast_ref::<nekoterm_core::stream::PtySession>()
            .is_some()
    );
}

#[cfg(unix)]
#[test]
fn pty_signal_is_a_number_not_a_string() {
    let (_s, mut rx) = spawn_pty("u2", sh("kill -9 $$"));
    assert_eq!(
        end_of(&collect(&mut rx)),
        SessionEnd::Signaled(Signal::Number(9))
    );
}

#[cfg(unix)]
#[test]
fn pty_close_and_drop_of_the_receiver() {
    let (s, mut rx) = spawn_pty("u3", sh("sleep 30"));
    assert!(matches!(s.state(), SessionState::Running));
    let t0 = Instant::now();
    s.close();
    s.close();
    assert!(
        t0.elapsed() < Duration::from_millis(100),
        "close() must not block"
    );
    let evs = collect(&mut rx);
    assert_eq!(end_of(&evs), SessionEnd::ClosedLocally);
    assert!(end_of(&evs).is_clean());

    // Dropping the receiver closes the session behind it.
    let (s, rx) = spawn_pty("u4", sh("sleep 30"));
    drop(rx);
    let t0 = Instant::now();
    while !s.state().is_final() && t0.elapsed() < T {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(s.state().is_final(), "{:?}", s.state());
}

#[cfg(unix)]
#[test]
fn pty_input_and_resize_through_the_trait_object() {
    let (s, mut rx) = spawn_pty("u5", sh("read x; echo got-$x; exit 0"));
    let s: Box<dyn ByteSession> = s;
    assert!(s.resize(100, 30).is_ok());
    assert!(s.try_write(Bytes::from_static(b"abc\r")));
    let evs = collect(&mut rx);
    assert_eq!(end_of(&evs), SessionEnd::Exited(0));
    assert!(String::from_utf8_lossy(&data_of(&evs)).contains("got-abc"));
}

#[cfg(unix)]
#[test]
fn pty_that_cannot_start_still_gives_a_session_and_one_final_event() {
    let mut spec = sh("true");
    spec.exec = "/nonexistent/nekoterm-test-shell".into();
    let t0 = Instant::now();
    let (s, mut rx) = spawn_pty("u6", spec);
    assert!(t0.elapsed() < Duration::from_secs(2));
    let evs = collect(&mut rx);
    let end = end_of(&evs);
    assert!(
        matches!(
            end,
            SessionEnd::Failed(_) | SessionEnd::Faulted { .. } | SessionEnd::Exited(_)
        ),
        "{end:?}"
    );
    assert!(s.state().is_final());
    assert!(!s.try_write(Bytes::from_static(b"x")));
}

#[test]
fn a_session_that_failed_before_starting_reports_it_once() {
    let (s, mut rx) = failed(SessionKind::Serial, "no such device");
    assert_eq!(
        end_of(&collect(&mut rx)),
        SessionEnd::Failed("no such device".into())
    );
    assert!(s.state().is_final());
    assert!(s.resize(1, 1).is_err());
}

#[cfg(feature = "telnet")]
mod telnet {
    use super::*;
    use nekoterm_core::stream::{StateChange, connect_telnet};
    use nekoterm_core::telnet::{TelnetOptions, TelnetSession};
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn serve(script: impl FnOnce(std::net::TcpStream) + Send + 'static) -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((s, _)) = l.accept() {
                script(s);
            }
        });
        port
    }

    #[test]
    fn remote_close_local_close_and_failure_each_end_once() {
        // The server says something and hangs up.
        let port = serve(|mut s| {
            // Read the client's opening offers first: closing a socket with unread input resets
            // the connection, and the client would then see a reset instead of a clean close.
            s.set_read_timeout(Some(Duration::from_millis(300)))
                .unwrap();
            let mut b = [0u8; 256];
            let _ = s.read(&mut b);
            s.write_all(b"hello\r\n").unwrap();
        });
        let t0 = Instant::now();
        let (s, mut rx) = connect_telnet("127.0.0.1", port, TelnetOptions::new(80, 24));
        assert!(
            t0.elapsed() < Duration::from_millis(200),
            "connect_telnet blocked for {:?}",
            t0.elapsed()
        );
        assert_eq!(s.kind(), SessionKind::Telnet);
        let evs = collect(&mut rx);
        assert_eq!(end_of(&evs), SessionEnd::ClosedByRemote);
        assert_eq!(data_of(&evs), b"hello\r\n");
        assert!(matches!(
            evs.first(),
            Some(SessionEvent::StateChanged(StateChange::Connecting))
        ));
        assert!(evs.contains(&SessionEvent::StateChanged(StateChange::Connected)));
        assert!(s.downcast_ref::<TelnetSession>().is_some());

        // We close it.
        let port = serve(|mut s| {
            let mut b = [0u8; 256];
            while s.read(&mut b).is_ok_and(|n| n > 0) {}
        });
        let (s, mut rx) = connect_telnet("127.0.0.1", port, TelnetOptions::new(80, 24));
        let t0 = Instant::now();
        while s.state() != SessionState::Running && t0.elapsed() < T {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(s.try_write(Bytes::from_static(b"x")));
        s.close();
        assert_eq!(end_of(&collect(&mut rx)), SessionEnd::ClosedLocally);

        // Nobody listens.
        let (s, mut rx) = connect_telnet("127.0.0.1", 1, TelnetOptions::new(80, 24));
        let end = end_of(&collect(&mut rx));
        assert!(
            matches!(
                end,
                SessionEnd::Faulted {
                    fault: nekoterm_core::stream::Fault::Refused,
                    ..
                }
            ),
            "{end:?}"
        );
        assert!(s.state().is_final());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn async_write_works_through_the_trait_object() {
        let (tx, got) = std::sync::mpsc::channel();
        let port = serve(move |mut s| {
            let mut b = [0u8; 256];
            let mut all = Vec::new();
            while let Ok(n) = s.read(&mut b) {
                if n == 0 {
                    break;
                }
                all.extend_from_slice(&b[..n]);
                if all.windows(5).any(|w| w == b"async") {
                    break;
                }
            }
            let _ = tx.send(all);
        });
        let (s, mut rx) = connect_telnet("127.0.0.1", port, TelnetOptions::new(80, 24));
        let t0 = Instant::now();
        while s.state() != SessionState::Running && t0.elapsed() < T {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(s.write(Bytes::from_static(b"async")).await);
        let all = tokio::task::spawn_blocking(move || got.recv_timeout(T).unwrap())
            .await
            .unwrap();
        assert!(all.windows(5).any(|w| w == b"async"));
        s.close();
        while let Some(e) = rx.recv().await {
            if matches!(e, SessionEvent::End(_)) {
                break;
            }
        }
    }
}

#[cfg(all(feature = "serial", target_os = "linux"))]
mod serial {
    use super::*;
    use nekoterm_core::serial::{SerialOptions, SerialSession};
    use nekoterm_core::stream::{StateChange, open_serial};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    /// A pty master (the "device") and the path of its slave.
    fn pty() -> (OwnedFd, String) {
        // SAFETY: standard pty setup; every descriptor is checked and owned.
        unsafe {
            let m = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
            assert!(m >= 0);
            let m = OwnedFd::from_raw_fd(m);
            assert_eq!(libc::grantpt(m.as_raw_fd()), 0);
            assert_eq!(libc::unlockpt(m.as_raw_fd()), 0);
            let mut buf = [0 as libc::c_char; 128];
            assert_eq!(
                libc::ptsname_r(m.as_raw_fd(), buf.as_mut_ptr(), buf.len()),
                0
            );
            let name = std::ffi::CStr::from_ptr(buf.as_ptr())
                .to_string_lossy()
                .into_owned();
            (m, name)
        }
    }

    #[test]
    fn local_close_unplug_and_open_failure_each_end_once() {
        let (master, path) = pty();
        let t0 = Instant::now();
        let (s, mut rx) = open_serial(&path, SerialOptions::new(9600));
        assert!(
            t0.elapsed() < Duration::from_millis(200),
            "open_serial blocked for {:?}",
            t0.elapsed()
        );
        assert_eq!(s.kind(), SessionKind::Serial);
        let t0 = Instant::now();
        while s.state() != SessionState::Running && t0.elapsed() < T {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(s.state(), SessionState::Running);
        assert!(s.downcast_ref::<SerialSession>().is_some());
        s.close();
        let evs = collect(&mut rx);
        assert_eq!(end_of(&evs), SessionEnd::ClosedLocally);
        assert!(evs.contains(&SessionEvent::StateChanged(StateChange::Connected)));
        drop(master);

        // The device vanishes.
        let (master, path) = pty();
        let (s, mut rx) = open_serial(&path, SerialOptions::new(9600));
        let t0 = Instant::now();
        while s.state() != SessionState::Running && t0.elapsed() < T {
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(master);
        assert!(matches!(
            end_of(&collect(&mut rx)),
            SessionEnd::Failed(_) | SessionEnd::Faulted { .. }
        ));

        // Nothing there.
        let (s, mut rx) = open_serial("/dev/nekoterm-no-such-port", SerialOptions::new(9600));
        assert!(matches!(
            end_of(&collect(&mut rx)),
            SessionEnd::Failed(_) | SessionEnd::Faulted { .. }
        ));
        assert!(s.state().is_final());
    }
}

#[cfg(feature = "ssh")]
mod ssh {
    use super::*;
    use common::*;
    use nekoterm_core::stream::{SessionState, SshShell, adopt_ssh_shell};
    use std::sync::Arc;

    async fn collect_async(rx: &mut Rx) -> Vec<SessionEvent> {
        let mut evs = Vec::new();
        let t0 = Instant::now();
        loop {
            match tokio::time::timeout(Duration::from_secs(1), rx.recv()).await {
                Ok(Some(e)) => {
                    let last = matches!(e, SessionEvent::End(_));
                    evs.push(e);
                    if last {
                        break;
                    }
                }
                Ok(None) => panic!("closed without a final event: {evs:?}"),
                Err(_) => assert!(t0.elapsed() < T, "no final event: {evs:?}"),
            }
        }
        // Closed afterwards, nothing else.
        assert!(
            tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("the channel must close")
                .is_none()
        );
        evs
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn exit_status_signal_and_local_close_stay_structured() {
        let fx = fx!();
        let o = key_opts(fx, fx.modern(), "id_ed25519");
        let c = connect(&o.opts, &Arc::new(Script::new().accepting()))
            .await
            .expect("connect");

        let (shell, rx0) = c.open_shell(&c.shell_defaults()).await.expect("shell");
        let (s, mut rx) = adopt_ssh_shell(shell, rx0);
        assert_eq!(s.kind(), SessionKind::Ssh);
        assert_eq!(s.state(), SessionState::Running);
        assert!(s.downcast_ref::<SshShell>().is_some());
        assert!(
            s.write(Bytes::from_static(b"echo unified-$((6*7))\r"))
                .await
        );
        assert!(s.try_write(Bytes::from_static(b"exit 3\r")));
        let evs = collect_async(&mut rx).await;
        assert_eq!(end_of(&evs), SessionEnd::Exited(3));
        assert!(String::from_utf8_lossy(&data_of(&evs)).contains("unified-42"));
        assert_eq!(s.state(), SessionState::Ended(SessionEnd::Exited(3)));

        let (shell, rx0) = c.open_shell(&c.shell_defaults()).await.expect("shell");
        let (s, mut rx) = adopt_ssh_shell(shell, rx0);
        assert!(s.try_write(Bytes::from_static(b"kill -9 $$\r")));
        let end = end_of(&collect_async(&mut rx).await);
        assert_eq!(
            end,
            SessionEnd::Signaled(Signal::Name("KILL".into())),
            "{end:?}"
        );

        let (shell, rx0) = c.open_shell(&c.shell_defaults()).await.expect("shell");
        let (s, mut rx) = adopt_ssh_shell(shell, rx0);
        s.close();
        s.close();
        assert_eq!(
            end_of(&collect_async(&mut rx).await),
            SessionEnd::ClosedLocally
        );
        assert_eq!(s.state(), SessionState::Ended(SessionEnd::ClosedLocally));
        assert!(
            s.resize(10, 10).is_ok(),
            "a resize after the end is not an error to act on"
        );
    }
}
