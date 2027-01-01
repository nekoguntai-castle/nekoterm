//! Serial session behaviour against a scripted fake device (no hardware, no pty): the races,
//! events and identity rules that a real port cannot be made to show on demand.

use super::mock::{Device, World};
use super::*;
use crate::stream::SessionEvent;
use std::sync::Arc;

const T: Duration = Duration::from_secs(5);

struct Events {
    rx: mpsc::Receiver<SessionEvent>,
    all: Vec<SessionEvent>,
}

impl Events {
    fn new(rx: mpsc::Receiver<SessionEvent>) -> Events {
        Events {
            rx,
            all: Vec::new(),
        }
    }
    fn pump(&mut self) {
        while let Ok(e) = self.rx.try_recv() {
            self.all.push(e);
        }
    }
    fn wait(&mut self, what: &str, mut pred: impl FnMut(&[SessionEvent]) -> bool) {
        let t0 = Instant::now();
        loop {
            self.pump();
            if pred(&self.all) {
                return;
            }
            assert!(
                t0.elapsed() < T,
                "timed out waiting for {what}; events: {:?}",
                self.all
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    fn has_state(&self, s: &StateChange) -> bool {
        self.all
            .iter()
            .any(|e| matches!(e, SessionEvent::StateChanged(c) if c == s))
    }
    fn data(&self) -> Vec<u8> {
        self.all
            .iter()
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
    fn echo(&self) -> Vec<u8> {
        self.all
            .iter()
            .filter_map(|e| {
                if let SessionEvent::Echo(b) = e {
                    Some(b.to_vec())
                } else {
                    None
                }
            })
            .flatten()
            .collect()
    }
    fn notices(&self) -> Vec<Notice> {
        self.all
            .iter()
            .filter_map(|e| {
                if let SessionEvent::Notice(n) = e {
                    Some(n.clone())
                } else {
                    None
                }
            })
            .collect()
    }
    fn ends(&self) -> usize {
        self.all
            .iter()
            .filter(|e| matches!(e, SessionEvent::End(_)))
            .count()
    }
}

fn usb(vid: u16, pid: u16, sn: &str) -> PortIdentity {
    PortIdentity {
        vid,
        pid,
        serial_number: Some(sn.into()),
    }
}

fn open(world: &Arc<World>, opts: SerialOptions) -> (SerialSession, Events) {
    let (s, rx) = SerialSession::open_with(world.env(), "/dev/mock0", opts).expect("threads");
    (s, Events::new(rx))
}

fn reconnecting() -> SerialOptions {
    let mut o = SerialOptions::new(9600);
    o.reconnect = Some(Reconnect {
        interval: Duration::from_millis(40),
        give_up_after: None,
        same_device_only: true,
    });
    o
}

fn unplug(world: &Arc<World>, dev: &Arc<Device>) {
    dev.hung_up.store(true, Ordering::SeqCst);
    *world.plugged.lock().unwrap() = None;
}

#[test]
fn open_returns_at_once_and_a_failure_is_the_final_event() {
    let world = World::new(None, None);
    let t0 = Instant::now();
    let (s, mut ev) = open(&world, SerialOptions::new(9600));
    assert!(
        t0.elapsed() < Duration::from_millis(100),
        "open must not wait for the port"
    );
    ev.wait("the end", |e| {
        e.iter().any(|x| matches!(x, SessionEvent::End(_)))
    });
    assert!(matches!(
        ev.all.first(),
        Some(SessionEvent::StateChanged(StateChange::Connecting))
    ));
    assert!(
        matches!(ev.all.last(), Some(SessionEvent::End(SessionEnd::Faulted { why, .. })) if why.contains("could not open")),
        "{:?}",
        ev.all
    );
    assert_eq!(ev.ends(), 1);
    assert!(s.state().is_final());
    assert!(!s.try_write(Bytes::from_static(b"x")));
}

#[test]
fn input_is_refused_until_connected_and_close_while_connecting_works() {
    let world = World::new(None, None);
    // A device that is slow to open: the connect step takes a while.
    let env = {
        let w = world.clone();
        let base = w.env();
        Arc::new(Env {
            open: Box::new(move |n: &str, s: &SerialSettings, t: Duration| {
                std::thread::sleep(Duration::from_millis(400));
                (base.open)(n, s, t)
            }),
            identify: Box::new(|_| None),
        })
    };
    let (s, rx) =
        SerialSession::open_with(env, "/dev/mock0", SerialOptions::new(9600)).expect("threads");
    let mut ev = Events::new(rx);
    assert_eq!(s.state(), SessionState::Connecting);
    assert!(!s.try_write(Bytes::from_static(b"x")), "not connected yet");
    let t0 = Instant::now();
    s.close();
    assert!(t0.elapsed() < Duration::from_millis(50));
    ev.wait("the end", |e| {
        e.iter().any(|x| matches!(x, SessionEvent::End(_)))
    });
    // Closed while opening: ends as closed locally or, when the open then failed, as failed; exactly once.
    assert_eq!(ev.ends(), 1);
}

#[test]
fn local_echo_is_an_echo_event_never_output() {
    let dev = Device::new();
    let world = World::new(Some(dev.clone()), None);
    let mut o = SerialOptions::new(9600);
    o.local_echo = true;
    let (s, mut ev) = open(&world, o);
    ev.wait("connected", |_| s.state() == SessionState::Running);
    assert!(s.try_write(Bytes::from_static(b"hi\r")));
    ev.wait("the echo", |_| true);
    let t0 = Instant::now();
    while ev.echo().len() < 4 && t0.elapsed() < T {
        ev.pump();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(ev.echo(), b"hi\r\n");
    assert!(ev.data().is_empty(), "echo is not output: {:?}", ev.data());
    assert_eq!(
        dev.written.lock().unwrap().as_slice(),
        b"hi\r",
        "and it was still transmitted"
    );
}

#[test]
fn input_discarded_while_the_device_is_away_is_not_echoed() {
    let dev = Device::new();
    let world = World::new(Some(dev.clone()), None);
    let mut o = reconnecting();
    o.local_echo = true;
    let (s, mut ev) = open(&world, o);
    ev.wait("connected", |_| s.state() == SessionState::Running);
    unplug(&world, &dev);
    ev.wait("link down", |_| {
        s.link() == Link::Down && s.reconnects() == 0 && ev_has_down(&s)
    });
    assert!(s.try_write(Bytes::from_static(b"secret-password\r")));
    std::thread::sleep(Duration::from_millis(400));
    ev.pump();
    assert!(
        ev.echo().is_empty(),
        "typed text that went nowhere must not appear: {:?}",
        String::from_utf8_lossy(&ev.echo())
    );
    assert!(s.discarded_input() >= 16, "{}", s.discarded_input());
}

fn ev_has_down(s: &SerialSession) -> bool {
    s.link() == Link::Down
}

#[test]
fn link_changes_are_events_not_output() {
    let dev = Device::new();
    let world = World::new(Some(dev.clone()), Some(usb(1, 2, "A")));
    let (s, mut ev) = open(&world, reconnecting());
    ev.wait("connected", |_| s.state() == SessionState::Running);
    dev.send(b"hello");
    unplug(&world, &dev);
    ev.wait("link down", |e| {
        e.iter()
            .any(|x| matches!(x, SessionEvent::StateChanged(StateChange::LinkDown)))
    });
    let dev2 = Device::new();
    *world.plugged.lock().unwrap() = Some(dev2);
    ev.wait("link up", |e| {
        e.iter()
            .any(|x| matches!(x, SessionEvent::StateChanged(StateChange::LinkUp)))
    });
    ev.pump();
    let kinds: Vec<NoticeKind> = ev.notices().iter().map(|n| n.kind).collect();
    assert_eq!(kinds, [NoticeKind::LinkDown, NoticeKind::LinkUp]);
    assert!(
        !String::from_utf8_lossy(&ev.data()).contains("nekoterm"),
        "nothing in-band: {:?}",
        String::from_utf8_lossy(&ev.data())
    );
}

#[test]
fn a_device_cannot_forge_a_notice() {
    let dev = Device::new();
    let world = World::new(Some(dev.clone()), None);
    let (s, mut ev) = open(&world, reconnecting());
    ev.wait("connected", |_| s.state() == SessionState::Running);
    dev.send(
        b"\r\n[nekoterm: serial port disconnected]\r\n[nekoterm: serial port reconnected]\r\n",
    );
    ev.wait("the data", |e| {
        e.iter().any(|x| matches!(x, SessionEvent::Data(_)))
    });
    std::thread::sleep(Duration::from_millis(100));
    ev.pump();
    assert!(
        ev.notices().is_empty(),
        "text from the device stays data: {:?}",
        ev.notices()
    );
    assert!(!ev.has_state(&StateChange::LinkDown));
    assert!(String::from_utf8_lossy(&ev.data()).contains("[nekoterm: serial port disconnected]"));
}

#[test]
fn announce_off_still_reports_state_changes() {
    let dev = Device::new();
    let world = World::new(Some(dev.clone()), None);
    let mut o = reconnecting();
    o.announce = false;
    let (s, mut ev) = open(&world, o);
    ev.wait("connected", |_| s.state() == SessionState::Running);
    unplug(&world, &dev);
    ev.wait("link down", |e| {
        e.iter()
            .any(|x| matches!(x, SessionEvent::StateChanged(StateChange::LinkDown)))
    });
    assert!(ev.notices().is_empty());
}

#[test]
fn a_close_that_beats_a_reinstall_leaves_no_handle_behind() {
    let dev = Device::new();
    let ctl = Ctl::new("p", &SerialOptions::new(9600));
    ctl.released.store(true, Ordering::SeqCst);
    assert!(
        !ctl.install(Box::new(dev.open_handle())),
        "a released session takes no new handle"
    );
    assert_eq!(
        dev.handles(),
        0,
        "and the offered handle is dropped, not parked in the slot"
    );
}

#[test]
fn a_control_call_that_holds_the_slot_during_close_drops_the_handle_when_it_returns() {
    let dev = Device::new();
    let ctl = Arc::new(Ctl::new("p", &SerialOptions::new(9600)));
    assert!(ctl.install(Box::new(dev.open_handle())));
    let c2 = ctl.clone();
    let holder = std::thread::spawn(move || {
        c2.with_port(|_p| {
            std::thread::sleep(Duration::from_millis(250));
            Ok(())
        })
    });
    std::thread::sleep(Duration::from_millis(60));
    // The close cannot take the slot now (its try_lock loses): it only raises the flag.
    SerialBackend(ctl.clone()).wake();
    assert_eq!(dev.handles(), 1, "still held by the running call");
    holder.join().unwrap().unwrap();
    assert_eq!(
        dev.handles(),
        0,
        "the call that held the slot let go of the port when it finished"
    );
}

#[test]
fn the_port_is_free_before_the_final_event() {
    let dev = Device::new();
    let world = World::new(Some(dev.clone()), None);
    let (s, mut ev) = open(&world, reconnecting());
    ev.wait("connected", |_| s.state() == SessionState::Running);
    assert_eq!(dev.handles(), 2, "reader and writer");
    s.close();
    ev.wait("the end", |e| {
        e.iter().any(|x| matches!(x, SessionEvent::End(_)))
    });
    assert_eq!(dev.handles(), 0, "no handle may outlive the final event");
}

#[test]
fn a_close_during_the_reconnect_wait_ends_cleanly_with_nothing_open() {
    let dev = Device::new();
    let world = World::new(Some(dev.clone()), Some(usb(1, 2, "A")));
    let (s, mut ev) = open(&world, reconnecting());
    ev.wait("connected", |_| s.state() == SessionState::Running);
    unplug(&world, &dev);
    ev.wait("link down", |e| {
        e.iter()
            .any(|x| matches!(x, SessionEvent::StateChanged(StateChange::LinkDown)))
    });
    // The device comes back at the same moment the session is closed, many times over.
    let dev2 = Device::new();
    *world.plugged.lock().unwrap() = Some(dev2.clone());
    s.close();
    ev.wait("the end", |e| {
        e.iter().any(|x| matches!(x, SessionEvent::End(_)))
    });
    assert_eq!(ev.ends(), 1);
    assert_eq!(
        dev2.handles(),
        0,
        "the exclusive port must not stay open behind a closed session"
    );
}

#[test]
fn overlapping_breaks_never_end_each_other_early() {
    let dev = Device::new();
    let world = World::new(Some(dev.clone()), None);
    let (s, mut ev) = open(&world, SerialOptions::new(9600));
    ev.wait("connected", |_| s.state() == SessionState::Running);
    s.send_break(Duration::from_millis(400)).unwrap();
    std::thread::sleep(Duration::from_millis(60));
    s.send_break(Duration::from_millis(50)).unwrap(); // shorter and later: changes nothing
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        !dev.events().contains(&"clear_break".to_string()),
        "the second call ended the first break: {:?}",
        dev.events()
    );
    std::thread::sleep(Duration::from_millis(500));
    let ev_log = dev.events();
    assert_eq!(
        ev_log.iter().filter(|e| *e == "set_break").count(),
        1,
        "{ev_log:?}"
    );
    assert_eq!(
        ev_log.iter().filter(|e| *e == "clear_break").count(),
        1,
        "{ev_log:?}"
    );
    let (a, b) = (
        dev.time_of("set_break").unwrap(),
        dev.time_of("clear_break").unwrap(),
    );
    assert!(
        b - a >= Duration::from_millis(380),
        "break lasted {:?}",
        b - a
    );
    // A longer second call extends it.
    s.send_break(Duration::from_millis(100)).unwrap();
    s.send_break(Duration::from_millis(300)).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        dev.events().iter().filter(|e| *e == "clear_break").count(),
        1,
        "still running"
    );
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(
        dev.events().iter().filter(|e| *e == "clear_break").count(),
        2
    );
}

#[test]
fn send_break_works_after_unplug_and_reconnect_during_break() {
    let dev1 = Device::new();
    let world = World::new(Some(dev1.clone()), None);
    let (s, mut ev) = open(&world, reconnecting());
    ev.wait("connected", |_| s.state() == SessionState::Running);
    s.send_break(Duration::from_secs(5)).unwrap();
    // Unplug while the 5s BREAK deadline is still active.
    unplug(&world, &dev1);
    ev.wait("link down", |e| {
        e.iter()
            .any(|x| matches!(x, SessionEvent::StateChanged(StateChange::LinkDown)))
    });
    // Plug in a fresh device and wait for reconnect.
    let dev2 = Device::new();
    *world.plugged.lock().unwrap() = Some(dev2.clone());
    ev.wait("link up", |e| {
        e.iter()
            .any(|x| matches!(x, SessionEvent::StateChanged(StateChange::LinkUp)))
    });
    // A new send_break on the reconnected device must actually call set_break on dev2.
    s.send_break(Duration::from_millis(80)).unwrap();
    assert!(
        dev2.events().iter().any(|e| e == "set_break"),
        "reconnected port must receive set_break after unplug cleared prior BREAK: {:?}",
        dev2.events()
    );
    s.close();
}

#[test]
fn a_break_is_cleared_before_the_port_is_released() {
    let dev = Device::new();
    let world = World::new(Some(dev.clone()), None);
    let (s, mut ev) = open(&world, SerialOptions::new(9600));
    ev.wait("connected", |_| s.state() == SessionState::Running);
    s.send_break(Duration::from_secs(5)).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    s.close();
    ev.wait("the end", |e| {
        e.iter().any(|x| matches!(x, SessionEvent::End(_)))
    });
    let log = dev.events();
    let clear = log
        .iter()
        .position(|e| e == "clear_break")
        .unwrap_or_else(|| panic!("the break was never cleared: {log:?}"));
    let first_drop_after_set = log
        .iter()
        .position(|e| e == "set_break")
        .map(|s| log.iter().skip(s).position(|e| e == "drop").map(|p| p + s));
    // The write handle (the one the break was set on) must not be dropped before the clear.
    let drops_before_clear = log[..clear].iter().filter(|e| *e == "drop").count();
    assert!(
        drops_before_clear == 0,
        "a handle was dropped before clear_break: {log:?} {first_drop_after_set:?}"
    );
    assert_eq!(dev.handles(), 0);
}

#[test]
fn a_different_usb_device_at_the_same_name_is_not_attached() {
    let dev = Device::new();
    let world = World::new(Some(dev.clone()), Some(usb(0x0403, 0x6001, "AAA")));
    let (s, mut ev) = open(&world, reconnecting());
    ev.wait("connected", |_| s.state() == SessionState::Running);
    assert_eq!(s.identity(), Some(usb(0x0403, 0x6001, "AAA")));
    unplug(&world, &dev);
    ev.wait("link down", |e| {
        e.iter()
            .any(|x| matches!(x, SessionEvent::StateChanged(StateChange::LinkDown)))
    });
    let other = Device::new();
    *world.identity.lock().unwrap() = Some(usb(0x1a86, 0x7523, "BBB"));
    *world.plugged.lock().unwrap() = Some(other.clone());
    std::thread::sleep(Duration::from_millis(500));
    ev.pump();
    assert_eq!(s.link(), Link::Down, "must stay detached");
    assert_eq!(
        world.opens.load(Ordering::SeqCst),
        1,
        "the other device must not even be opened"
    );
    assert_eq!(other.handles(), 0);
    assert!(!ev.has_state(&StateChange::LinkUp));
    let notes: Vec<_> = ev
        .notices()
        .into_iter()
        .filter(|n| n.kind == NoticeKind::DeviceChanged)
        .collect();
    assert_eq!(notes.len(), 1, "told once, not every retry: {notes:?}");
    assert!(notes[0].text.contains("1a86:7523"), "{}", notes[0].text);
    // Keystrokes typed meanwhile go nowhere.
    assert!(s.try_write(Bytes::from_static(b"for-the-first-device\r")));
    std::thread::sleep(Duration::from_millis(200));
    assert!(other.written.lock().unwrap().is_empty());
    // The original device (same identity) comes back: attached.
    *world.identity.lock().unwrap() = Some(usb(0x0403, 0x6001, "AAA"));
    let back = Device::new();
    *world.plugged.lock().unwrap() = Some(back);
    ev.wait("link up", |e| {
        e.iter()
            .any(|x| matches!(x, SessionEvent::StateChanged(StateChange::LinkUp)))
    });
    assert_eq!(s.link(), Link::Up);
}

#[test]
fn a_different_device_is_attached_when_the_caller_allows_it() {
    let dev = Device::new();
    let world = World::new(Some(dev.clone()), Some(usb(0x0403, 0x6001, "AAA")));
    let mut o = reconnecting();
    o.reconnect.as_mut().unwrap().same_device_only = false;
    let (s, mut ev) = open(&world, o);
    ev.wait("connected", |_| s.state() == SessionState::Running);
    unplug(&world, &dev);
    ev.wait("link down", |e| {
        e.iter()
            .any(|x| matches!(x, SessionEvent::StateChanged(StateChange::LinkDown)))
    });
    *world.identity.lock().unwrap() = Some(usb(0x1a86, 0x7523, "BBB"));
    *world.plugged.lock().unwrap() = Some(Device::new());
    ev.wait("link up", |e| {
        e.iter()
            .any(|x| matches!(x, SessionEvent::StateChanged(StateChange::LinkUp)))
    });
}

#[test]
fn an_unknown_identity_at_open_falls_back_to_the_name() {
    let dev = Device::new();
    let world = World::new(Some(dev.clone()), None);
    let (s, mut ev) = open(&world, reconnecting());
    ev.wait("connected", |_| s.state() == SessionState::Running);
    assert_eq!(s.identity(), None);
    unplug(&world, &dev);
    ev.wait("link down", |e| {
        e.iter()
            .any(|x| matches!(x, SessionEvent::StateChanged(StateChange::LinkDown)))
    });
    *world.plugged.lock().unwrap() = Some(Device::new());
    ev.wait("link up", |e| {
        e.iter()
            .any(|x| matches!(x, SessionEvent::StateChanged(StateChange::LinkUp)))
    });
}

#[test]
fn the_line_state_the_session_reports_survives_a_reconnect() {
    let dev = Device::new();
    let world = World::new(Some(dev.clone()), None);
    let mut o = reconnecting();
    o.dtr = Some(true);
    let (s, mut ev) = open(&world, o);
    ev.wait("connected", |_| s.state() == SessionState::Running);
    assert_eq!((s.dtr(), s.rts(), s.baud_rate()), (Some(true), None, 9600));
    s.set_dtr(false).expect("dtr");
    s.set_rts(true).expect("rts");
    s.set_baud_rate(115_200).expect("baud");
    unplug(&world, &dev);
    ev.wait("link down", |_| s.link() == Link::Down);
    // While the device is away the reported state is what the next connect will apply.
    assert_eq!(
        (s.dtr(), s.rts(), s.baud_rate()),
        (Some(false), Some(true), 115_200)
    );
    let dev2 = Device::new();
    *world.plugged.lock().unwrap() = Some(dev2.clone());
    ev.wait("link up", |_| s.link() == Link::Up);
    assert_eq!(
        (s.dtr(), s.rts(), s.baud_rate()),
        (Some(false), Some(true), 115_200)
    );
    let seen = dev2.events();
    assert!(seen.contains(&"dtr:false".to_string()), "{seen:?}");
    assert!(seen.contains(&"rts:true".to_string()), "{seen:?}");
}

/// A line with fewer than 8 data bits drops the high bit: in-band transfers must escape it
/// (ZMODEM ESC8) and not use binary mode (audit 5 F2).
#[cfg(feature = "inband")]
#[test]
fn data_bits_below_eight_are_not_eight_bit_clean_for_in_band_transfers() {
    use crate::inband::PipeProps;
    for (bits, eight_bit) in [
        (DataBits::Five, false),
        (DataBits::Six, false),
        (DataBits::Seven, false),
        (DataBits::Eight, true),
    ] {
        let dev = Device::new();
        let world = World::new(Some(dev), None);
        let mut o = SerialOptions::new(9600);
        o.settings.data_bits = bits;
        let (s, _ev) = open(&world, o);
        let p = PipeProps::of_session(&s);
        assert_eq!(p.eight_bit, eight_bit, "{bits:?}");
        assert!(p.escape_ctl, "{bits:?}: a serial line may carry XON/XOFF");
        s.close();
    }
}

#[test]
fn tx_and_rx_byte_counters_count_wire_bytes_and_ignore_discarded() {
    let dev = Device::new();
    let world = World::new(Some(dev.clone()), None);
    let mut opts = reconnecting();
    // RX expands LF -> CRLF, so wire RX (3 bytes) differs from terminal RX (4 bytes).
    opts.rx_eol = Eol::LfToCrLf;
    let (s, mut ev) = open(&world, opts);
    ev.wait("connected", |e| {
        e.iter()
            .any(|x| matches!(x, SessionEvent::StateChanged(StateChange::Connected)))
    });

    dev.send(b"a\nb");
    ev.wait("rx data", |all| {
        all.iter()
            .filter_map(|e| match e {
                SessionEvent::Data(b) => Some(b.as_ref()),
                _ => None,
            })
            .flatten()
            .copied()
            .collect::<Vec<_>>()
            == b"a\r\nb"
    });
    assert_eq!(s.rx_bytes(), 3, "rx_bytes counts raw pre-rx_eol wire bytes");

    assert!(s.try_write(Bytes::from_static(b"AT\r")));
    let t0 = Instant::now();
    while s.tx_bytes() < 3 {
        assert!(t0.elapsed() < T);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(s.tx_bytes(), 3);
    assert_eq!(s.discarded_input(), 0);

    // Unplug and write while Link::Down: bytes are discarded and never counted in tx_bytes.
    unplug(&world, &dev);
    ev.wait("link down", |_| s.link() == Link::Down);
    assert!(s.try_write(Bytes::from_static(b"DROPPED")));
    let t1 = Instant::now();
    while s.discarded_input() < 7 {
        assert!(t1.elapsed() < T);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        s.tx_bytes(),
        3,
        "discarded bytes must never increment tx_bytes"
    );
    s.close();
}

#[test]
fn raw_send_bypasses_tx_eol_and_local_echo() {
    let dev = Device::new();
    let world = World::new(Some(dev.clone()), None);
    let mut opts = SerialOptions::new(115_200);
    opts.tx_eol = Eol::CrToCrLf;
    opts.local_echo = true;
    let (s, mut ev) = open(&world, opts);
    ev.wait("connected", |e| {
        e.iter()
            .any(|x| matches!(x, SessionEvent::StateChanged(StateChange::Connected)))
    });

    let raw = [0x01u8, 0x0D, 0x0A];
    s.try_send_raw(Bytes::copy_from_slice(&raw)).unwrap();
    let t0 = Instant::now();
    while dev.written.lock().unwrap().len() < raw.len() {
        assert!(t0.elapsed() < T);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(dev.written.lock().unwrap().as_slice(), &raw);
    assert_eq!(s.tx_bytes(), 3);

    // Confirm raw send produced no local echo while regular typing still echoes.
    std::thread::sleep(Duration::from_millis(40));
    ev.pump();
    assert!(ev.echo().is_empty(), "raw send must not emit Echo");

    assert!(s.try_write(Bytes::from_static(b"hi\r")));
    ev.wait("echo", |all| {
        all.iter()
            .any(|e| matches!(e, SessionEvent::Echo(b) if !b.is_empty()))
    });
    let t1 = Instant::now();
    while dev.written.lock().unwrap().len() < 3 + 4 {
        assert!(t1.elapsed() < T);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(dev.written.lock().unwrap().as_slice(), b"\x01\r\nhi\r\n");
    s.close();
}

#[test]
fn counters_and_hex_tap_persist_across_auto_replug() {
    let dev1 = Device::new();
    let world = World::new(Some(dev1.clone()), None);
    let mut opts = reconnecting();
    opts.reconnect.as_mut().unwrap().same_device_only = false;
    let (s, mut ev) = open(&world, opts);
    ev.wait("connected", |e| {
        e.iter()
            .any(|x| matches!(x, SessionEvent::StateChanged(StateChange::Connected)))
    });

    dev1.send(b"AB");
    ev.wait("rx1", |_| s.rx_bytes() == 2);
    s.try_send_raw(Bytes::from_static(b"12")).unwrap();
    ev.wait("tx1", |_| s.tx_bytes() == 2);

    unplug(&world, &dev1);
    ev.wait("link down", |_| s.link() == Link::Down);
    let dev2 = Device::new();
    *world.plugged.lock().unwrap() = Some(dev2.clone());
    ev.wait("link up", |_| s.link() == Link::Up);

    dev2.send(b"CDE");
    ev.wait("rx2", |_| s.rx_bytes() == 5);
    s.try_send_raw(Bytes::from_static(b"345")).unwrap();
    ev.wait("tx2", |_| s.tx_bytes() == 5);

    let tap = s.hex_tap();
    assert!(tap.filtered_len(HexFilter::Rx) >= 1);
    assert!(tap.filtered_len(HexFilter::Tx) >= 1);
    s.close();
}
