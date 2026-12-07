//! Serial sessions over a pseudo-terminal pair, standing in for a device: the test holds the
//! master end ("the device") and the session opens the slave by path.
//!
//! What a pty can show: termios settings (data bits, parity, stop bits, flow control flags,
//! baud as a termios value), data both ways, line-ending translation, echo, lifecycle,
//! closing while a read is blocked, and the master vanishing (unplug). What it cannot show:
//! that anything reaches a wire, that DTR/RTS/BREAK move physical lines, or how a real USB
//! driver reports unplugging. Data bits and parity are ALSO invisible here: the Linux pty driver
//! forces CS8 and no parity on both ends whatever is requested, so those two settings are only
//! checked to be accepted without error (the settings tests below cover stop bits, flow
//! control flags and the baud rate, which a pty does keep).

use super::stream_common;

use bytes::Bytes;
use nekoterm_core::serial::*;
use nekoterm_core::stream::{SessionEnd, SessionState, StateChange};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};
use stream_common::Collector;

const T: Duration = Duration::from_secs(10);

/// Pty numbers are reused as soon as a pty closes; two tests running at once could end up
/// reopening each other's device (a reconnect loop would happily attach to it). So these
/// tests run one at a time.
fn one_at_a_time() -> std::sync::MutexGuard<'static, ()> {
    static M: std::sync::Mutex<()> = std::sync::Mutex::new(());
    M.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct Pty {
    master: Option<OwnedFd>,
    /// Held open to read the slave's termios (a master read does not show what the session set).
    keeper: Option<OwnedFd>,
    path: String,
}

impl Pty {
    fn new() -> Pty {
        let (mut m, mut s) = (0, 0);
        let mut name = [0 as libc::c_char; 128];
        // SAFETY: openpty fills the descriptors and the name buffer (128 bytes is ample for /dev/pts/N).
        let r = unsafe {
            libc::openpty(
                &mut m,
                &mut s,
                name.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        assert_eq!(r, 0, "openpty failed");
        // SAFETY: two fresh descriptors we own.
        let (master, slave) = unsafe { (OwnedFd::from_raw_fd(m), OwnedFd::from_raw_fd(s)) };
        // SAFETY: openpty NUL-terminates the name.
        let path = unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        // Non-blocking master so the test can poll it.
        // SAFETY: flag update on a descriptor we own.
        unsafe {
            let fl = libc::fcntl(master.as_raw_fd(), libc::F_GETFL);
            libc::fcntl(master.as_raw_fd(), libc::F_SETFL, fl | libc::O_NONBLOCK);
        }
        Pty {
            master: Some(master),
            keeper: Some(slave),
            path,
        }
    }

    fn fd(&self) -> i32 {
        self.master.as_ref().map_or(-1, |m| m.as_raw_fd())
    }

    /// The device sends bytes.
    fn send(&self, data: &[u8]) {
        let mut off = 0;
        let t0 = Instant::now();
        while off < data.len() && t0.elapsed() < T {
            // SAFETY: writing from a valid slice to a descriptor we own.
            let n =
                unsafe { libc::write(self.fd(), data[off..].as_ptr().cast(), data.len() - off) };
            if n > 0 {
                off += n as usize;
            } else {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        assert_eq!(off, data.len());
    }

    /// Read what the session wrote, until `want` bytes or the timeout.
    fn recv(&self, want: usize, timeout: Duration) -> Vec<u8> {
        let mut out = Vec::new();
        let t0 = Instant::now();
        let mut buf = [0u8; 8192];
        while out.len() < want && t0.elapsed() < timeout {
            // SAFETY: reading into a local buffer from a descriptor we own.
            let n = unsafe { libc::read(self.fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                out.extend_from_slice(&buf[..n as usize]);
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        out
    }

    fn kfd(&self) -> i32 {
        self.keeper.as_ref().map_or(-1, |m| m.as_raw_fd())
    }

    fn termios(&self) -> libc::termios {
        // SAFETY: tcgetattr into a zeroed struct on our descriptor.
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(self.kfd(), &mut t), 0);
            t
        }
    }

    fn termios2_speed(&self) -> u32 {
        // SAFETY: TCGETS2 into a zeroed termios2 on our descriptor.
        unsafe {
            let mut t: libc::termios2 = std::mem::zeroed();
            assert_eq!(libc::ioctl(self.kfd(), libc::TCGETS2, &mut t), 0);
            t.c_ospeed
        }
    }

    /// Hang up: the device is unplugged.
    fn unplug(&mut self) {
        self.master = None;
        self.keeper = None;
    }
}

fn open(p: &Pty, opts: SerialOptions) -> (SerialSession, Collector) {
    let (s, rx) = SerialSession::open(&p.path, opts).expect("start the session");
    let mut c = Collector::new(rx);
    assert!(
        c.wait_connected(T),
        "could not open the pty slave: {:?}",
        c.end
    );
    (s, c)
}

/// Open and report how it ended if it did not come up.
fn open_result(path: &str, opts: SerialOptions) -> Result<(SerialSession, Collector), SessionEnd> {
    let (s, rx) = SerialSession::open(path, opts).expect("start the session");
    let mut c = Collector::new(rx);
    if c.wait_connected(T) {
        Ok((s, c))
    } else {
        Err(c.end.clone().expect("an end"))
    }
}

#[test]
fn settings_reach_the_terminal_8n1() {
    let _g = one_at_a_time();
    let p = Pty::new();
    let (_s, _c) = open(&p, SerialOptions::new(115_200));
    let t = p.termios();
    assert_eq!(t.c_cflag & libc::CSTOPB, 0);
    assert_eq!(t.c_cflag & libc::CRTSCTS, 0);
    assert_eq!(t.c_iflag & (libc::IXON | libc::IXOFF), 0);
    assert_eq!(p.termios2_speed(), 115_200);
}

#[test]
fn settings_reach_the_terminal_7e2_with_hardware_flow_control() {
    let _g = one_at_a_time();
    let p = Pty::new();
    let mut o = SerialOptions::new(9600);
    o.settings.data_bits = DataBits::Seven;
    o.settings.parity = Parity::Even;
    o.settings.stop_bits = StopBits::Two;
    o.settings.flow = FlowControl::RtsCts;
    let (_s, _c) = open(&p, o);
    let t = p.termios();
    assert_ne!(t.c_cflag & libc::CSTOPB, 0);
    assert_ne!(t.c_cflag & libc::CRTSCTS, 0);
    assert_eq!(p.termios2_speed(), 9600);
}

#[test]
fn settings_reach_the_terminal_6o1_with_software_flow_control() {
    let _g = one_at_a_time();
    let p = Pty::new();
    let mut o = SerialOptions::new(19_200);
    o.settings.data_bits = DataBits::Six;
    o.settings.parity = Parity::Odd;
    o.settings.flow = FlowControl::XonXoff;
    let (_s, _c) = open(&p, o);
    let t = p.termios();
    assert_eq!(t.c_cflag & libc::CSTOPB, 0);
    assert_eq!(t.c_cflag & libc::CRTSCTS, 0);
    assert_eq!(
        t.c_iflag & (libc::IXON | libc::IXOFF),
        libc::IXON | libc::IXOFF
    );
}

#[test]
fn a_custom_baud_rate_is_applied_and_can_be_changed() {
    let _g = one_at_a_time();
    let p = Pty::new();
    let (s, _c) = open(&p, SerialOptions::new(250_000));
    assert_eq!(p.termios2_speed(), 250_000);
    s.set_baud_rate(74_880).expect("set_baud_rate");
    assert_eq!(p.termios2_speed(), 74_880);
    s.set_baud_rate(57_600).expect("standard rate");
    assert_eq!(p.termios2_speed(), 57_600);
    assert!(s.set_baud_rate(0).is_err());
}

#[test]
fn data_flows_both_ways_and_bytes_are_untouched_by_default() {
    let _g = one_at_a_time();
    let p = Pty::new();
    let (s, mut c) = open(&p, SerialOptions::new(115_200));
    let all: Vec<u8> = (0..=255u8).collect();
    p.send(&all);
    assert!(c.wait_for(T, |d| d.len() >= 256), "{:02x?}", c.data);
    assert_eq!(c.data, all, "receive: all 256 byte values arrive unchanged");
    s.try_write(Bytes::from(all.clone()));
    let got = p.recv(256, T);
    assert_eq!(got, all, "transmit: all 256 byte values arrive unchanged");
}

#[test]
fn receive_line_ending_translation() {
    let _g = one_at_a_time();
    for (mode, input, want) in [
        (Eol::LfToCrLf, &b"a\nb\r\nc"[..], &b"a\r\nb\r\nc"[..]),
        (Eol::CrToCrLf, b"a\rb\r\nc", b"a\r\nb\r\nc"),
        (Eol::AnyToCrLf, b"a\rb\nc\r\nd", b"a\r\nb\r\nc\r\nd"),
    ] {
        let p = Pty::new();
        let mut o = SerialOptions::new(9600);
        o.rx_eol = mode;
        let (_s, mut c) = open(&p, o);
        p.send(input);
        assert!(
            c.wait_for(T, |d| d.len() >= want.len()),
            "{mode:?}: {:?}",
            c.text()
        );
        assert_eq!(c.data, want, "{mode:?}");
    }
}

#[test]
fn transmit_line_ending_translation() {
    let _g = one_at_a_time();
    for (mode, want) in [
        (Eol::Keep, &b"ls\r"[..]),
        (Eol::CrToCrLf, b"ls\r\n"),
        (Eol::CrToLf, b"ls\n"),
    ] {
        let p = Pty::new();
        let mut o = SerialOptions::new(9600);
        o.tx_eol = mode;
        let (s, _c) = open(&p, o);
        s.try_write(Bytes::from_static(b"ls\r"));
        let got = p.recv(want.len(), T);
        assert_eq!(got, want, "{mode:?}");
    }
}

#[test]
fn local_echo_shows_typed_text_with_a_proper_newline_and_still_transmits() {
    let _g = one_at_a_time();
    let p = Pty::new();
    let mut o = SerialOptions::new(9600);
    o.local_echo = true;
    let (s, mut c) = open(&p, o);
    s.try_write(Bytes::from_static(b"hi\r"));
    let t0 = Instant::now();
    while c.echo.len() < 4 && t0.elapsed() < T {
        c.pump();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(c.echo, b"hi\r\n", "local echo is an Echo event");
    assert!(c.data.is_empty(), "and never output: {:?}", c.data);
    assert_eq!(
        p.recv(3, T),
        b"hi\r",
        "the device receives exactly what was typed"
    );
    // Without the option nothing is echoed.
    let p2 = Pty::new();
    let (s2, mut c2) = open(&p2, SerialOptions::new(9600));
    s2.try_write(Bytes::from_static(b"hi\r"));
    assert_eq!(p2.recv(3, T), b"hi\r");
    std::thread::sleep(Duration::from_millis(200));
    c2.pump();
    assert!(c2.data.is_empty() && c2.echo.is_empty());
}

#[test]
fn close_while_a_read_is_blocked_returns_at_once_and_ends_once() {
    let _g = one_at_a_time();
    let p = Pty::new();
    let (s, mut c) = open(&p, SerialOptions::new(9600));
    std::thread::sleep(Duration::from_millis(150)); // the reader is now inside its read
    let t0 = Instant::now();
    s.close();
    assert!(
        t0.elapsed() < Duration::from_millis(50),
        "close() took {:?}",
        t0.elapsed()
    );
    let t1 = Instant::now();
    assert_eq!(c.wait_end(T), Some(SessionEnd::ClosedLocally));
    assert!(
        t1.elapsed() < Duration::from_millis(600),
        "the end event came after {:?}",
        t1.elapsed()
    );
    assert_eq!(c.after_end, 0);
    assert!(matches!(
        s.state(),
        SessionState::Ended(SessionEnd::ClosedLocally)
    ));
    close_is_repeatable(&s);
}

fn close_is_repeatable(s: &SerialSession) {
    s.close();
    s.kill();
    assert!(s.resize(10, 10).is_err());
}

#[test]
fn the_port_is_released_after_close() {
    let _g = one_at_a_time();
    let p = Pty::new();
    let (s, mut c) = open(&p, SerialOptions::new(9600));
    s.close();
    assert_eq!(c.wait_end(T), Some(SessionEnd::ClosedLocally));
    // The handle is still alive, yet the port is free again (the exclusive lock is gone).
    let t0 = Instant::now();
    loop {
        match open_result(&p.path, SerialOptions::new(9600)) {
            Ok(_) => break,
            Err(e) => {
                if t0.elapsed() > T {
                    let fds: Vec<String> = std::fs::read_dir("/proc/self/fd")
                        .unwrap()
                        .filter_map(|e| std::fs::read_link(e.unwrap().path()).ok())
                        .map(|p| p.display().to_string())
                        .filter(|p| p.contains("pts"))
                        .collect();
                    panic!(
                        "port still busy: {e}; open pts fds: {fds:?}; ours {}",
                        p.path
                    );
                }
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_second_open_of_a_busy_port_fails() {
    let _g = one_at_a_time();
    let p = Pty::new();
    let (_s, _c) = open(&p, SerialOptions::new(9600));
    assert!(matches!(
        open_result(&p.path, SerialOptions::new(9600)),
        Err(SessionEnd::Failed(_) | SessionEnd::Faulted { .. })
    ));
}

#[test]
fn unplugging_without_reconnect_ends_the_session_as_failed_exactly_once() {
    let _g = one_at_a_time();
    let mut p = Pty::new();
    let (s, mut c) = open(&p, SerialOptions::new(9600));
    p.send(b"before");
    assert!(c.wait_contains(b"before", T));
    p.unplug();
    match c.wait_end(T) {
        Some(SessionEnd::Faulted { why, .. } | SessionEnd::Failed(why)) => assert!(
            why.contains("read failed") || why.contains("closed"),
            "{why}"
        ),
        other => panic!("expected Failed, got {other:?}"),
    }
    assert_eq!(c.after_end, 0);
    assert!(s.state().is_final());
}

#[test]
fn unplug_and_replug_reconnects_and_drops_input_while_away() {
    let _g = one_at_a_time();
    // The "device node" is a symlink the test retargets, like udev giving the replugged adapter the same name.
    let dir = tempfile::tempdir().unwrap();
    let link = dir.path().join("ttyFAKE0");
    let mut p1 = Pty::new();
    std::os::unix::fs::symlink(&p1.path, &link).unwrap();
    let mut o = SerialOptions::new(9600);
    o.reconnect = Some(Reconnect {
        interval: Duration::from_millis(100),
        give_up_after: None,
        same_device_only: true,
    });
    let (s, mut c) = open_result(link.to_str().unwrap(), o).unwrap();
    p1.send(b"one");
    assert!(c.wait_contains(b"one", T));
    assert_eq!(s.link(), Link::Up);

    // The device node vanishes with the device (udev removes /dev/ttyUSB0). A symlink left pointing at
    // the old pty number would be reopened by the session as soon as ANY process (another test, a
    // shell) is given that number, and the session would attach to a stranger's terminal: input and
    // output of an unrelated pty, interleaved with ours. That was the 1-in-30 failure under load.
    // Remove the symlink BEFORE hanging up the master FD so a concurrent process (for example
    // another nextest worker) reusing the freed `/dev/pts/N` number can never be opened by the
    // reconnect loop.
    std::fs::remove_file(&link).unwrap();
    p1.unplug();
    let t0 = Instant::now();
    while s.link() != Link::Down && t0.elapsed() < T {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(s.link(), Link::Down);
    assert_eq!(
        s.state(),
        SessionState::Running,
        "the session survives the unplug"
    );
    assert!(c.wait_state(T, |st| *st == StateChange::LinkDown));
    c.pump();
    assert!(
        c.notices.iter().any(|n| n.text.contains("disconnected")),
        "{:?}",
        c.notices
    );
    assert!(
        !String::from_utf8_lossy(&c.data).contains("disconnected"),
        "notices are not output"
    );
    // Typing while away is dropped and counted, never replayed.
    s.try_write(Bytes::from_static(b"stale"));
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(s.discarded_input(), 5);

    // Replug: a new pty behind the same name.
    let p2 = Pty::new();
    std::os::unix::fs::symlink(&p2.path, &link).unwrap();
    let t0 = Instant::now();
    while s.link() != Link::Up && t0.elapsed() < T {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(s.link(), Link::Up);
    assert_eq!(s.reconnects(), 1);
    assert!(c.wait_state(T, |st| *st == StateChange::LinkUp));
    c.pump();
    assert!(
        c.notices.iter().any(|n| n.text.contains("reconnected")),
        "{:?}",
        c.notices
    );
    p2.send(b"two");
    assert!(c.wait_contains(b"two", T));
    s.try_write(Bytes::from_static(b"fresh"));
    assert_eq!(
        p2.recv(5, T),
        b"fresh",
        "only post-reconnect input reaches the device"
    );
    s.close();
    assert_eq!(c.wait_end(T), Some(SessionEnd::ClosedLocally));
}

#[test]
fn reconnect_gives_up_after_the_limit() {
    let _g = one_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    let link = dir.path().join("ttyGIVEUP0");
    let mut p = Pty::new();
    std::os::unix::fs::symlink(&p.path, &link).unwrap();
    let mut o = SerialOptions::new(9600);
    o.reconnect = Some(Reconnect {
        interval: Duration::from_millis(50),
        give_up_after: Some(Duration::from_millis(400)),
        same_device_only: true,
    });
    let (_s, mut c) = open_result(link.to_str().unwrap(), o).unwrap();
    // Unlink before hanging up the master FD so another process (such as a parallel nextest test)
    // cannot recycle `/dev/pts/N` under the reconnect loop's feet.
    std::fs::remove_file(&link).unwrap();
    p.unplug();
    match c.wait_end(T) {
        Some(SessionEnd::Failed(_) | SessionEnd::Faulted { .. }) => {}
        other => panic!("{other:?}"),
    }
}

#[test]
fn input_pushes_back_when_the_device_does_not_read_and_close_still_works() {
    let _g = one_at_a_time();
    let p = Pty::new();
    let (s, mut c) = open(&p, SerialOptions::new(9600));
    let big = Bytes::from(vec![b'k'; 64 * 1024]);
    let mut accepted = 0;
    for _ in 0..4000 {
        if s.try_write(big.clone()) {
            accepted += 1;
        } else {
            break;
        }
        if accepted % 8 == 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    // A pty buffers a few KiB; the rest must back up into the bounded queues, not memory.
    assert!(accepted < 4000, "accepted {accepted} chunks of 64 KiB");
    let t0 = Instant::now();
    s.close();
    assert!(t0.elapsed() < Duration::from_millis(50));
    assert_eq!(c.wait_end(T), Some(SessionEnd::ClosedLocally));
}

#[test]
fn control_lines_and_break_report_errors_instead_of_panicking() {
    let _g = one_at_a_time();
    let p = Pty::new();
    let (s, _c) = open(&p, SerialOptions::new(9600));
    // A pty has no modem lines: whatever the kernel says, it must come back as a value.
    let dtr = s.set_dtr(true);
    let rts = s.set_rts(false);
    let brk = s.send_break(Duration::from_millis(50));
    eprintln!("pty: set_dtr = {dtr:?}, set_rts = {rts:?}, send_break = {brk:?}");
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(s.state(), SessionState::Running);
    s.close();
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        s.set_dtr(true).is_err(),
        "after close there is no port to control"
    );
    assert!(s.send_break(Duration::from_millis(1)).is_err());
}

#[test]
fn bad_arguments_are_errors() {
    let _g = one_at_a_time();
    // Nothing here blocks or returns an error from `open`: the failure is the session's final event.
    for (name, baud) in [
        ("", 9600),
        ("/dev/nekoterm-no-such-port", 9600),
        ("/dev/nul\0l", 9600),
    ] {
        assert!(
            matches!(
                open_result(name, SerialOptions::new(baud)),
                Err(SessionEnd::Failed(_) | SessionEnd::Faulted { .. })
            ),
            "{name:?}"
        );
    }
    let p = Pty::new();
    assert!(
        matches!(open_result(&p.path, SerialOptions::new(0)), Err(SessionEnd::Failed(m) | SessionEnd::Faulted { why: m, .. }) if m.contains("baud"))
    );
}

#[test]
fn dropping_the_receiver_closes_the_session() {
    let _g = one_at_a_time();
    let p = Pty::new();
    let (s, c) = open(&p, SerialOptions::new(9600));
    drop(c);
    p.send(b"x");
    let t0 = Instant::now();
    while !matches!(s.state(), SessionState::Ended(_)) && t0.elapsed() < T {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        matches!(s.state(), SessionState::Ended(_)),
        "{:?}",
        s.state()
    );
}
