//! The in-band transfer machines (ZMODEM, XMODEM, XMODEM-CRC, XMODEM-1K, YMODEM, YMODEM-G,
//! trzsz), both roles, fed arbitrary bytes as if from the remote, plus the start detector. The
//! first two bytes pick protocol, role, pipe properties and chunking. Checked: no panic, no
//! hang (a virtual clock drives the timers), exactly one final event when the phase leaves
//! `Running` and none after, memory bounded (a hostile size or name must not allocate more
//! than the limits).

#![no_main]

use libfuzzer_sys::fuzz_target;
use nekoterm_core::inband::{
    Control, Detector, DetectorConfig, Io, Limits, MemSink, MemSource, Phase, PipeProps, Protocol,
    Role, TransferEvent, XmodemKind, build_machine,
};
use std::time::{Duration, Instant};

fn is_final(e: &TransferEvent) -> bool {
    matches!(
        e,
        TransferEvent::Finished { .. } | TransferEvent::Cancelled { .. } | TransferEvent::Failed(_)
    )
}

fuzz_target!(|data: &[u8]| {
    if data.len() < 2 {
        return;
    }
    let (a, b, rest) = (data[0], data[1], &data[2..]);
    let protocol = match a % 7 {
        0 => Protocol::Zmodem,
        1 => Protocol::Xmodem(XmodemKind::Checksum),
        2 => Protocol::Xmodem(XmodemKind::Crc),
        3 => Protocol::Xmodem(XmodemKind::OneK),
        4 => Protocol::Ymodem { g: false },
        5 => Protocol::Ymodem { g: true },
        _ => Protocol::Trzsz,
    };
    let props = if a & 0x80 != 0 {
        PipeProps::CAUTIOUS
    } else {
        PipeProps::CLEAN
    };
    let send = a & 0x40 != 0;
    let chunk = match b % 4 {
        0 => 1,
        1 => 1 + usize::from(b >> 2) % 32,
        2 => 1 + usize::from(b >> 2) * 17,
        _ => rest.len().max(1),
    };
    let mut limits = Limits::default();
    limits.max_file_bytes = 1 << 20;
    limits.max_batch_bytes = 4 << 20;
    limits.max_files = 64;
    let role = if send {
        Role::Send(vec![MemSource::file("a.bin", vec![0x5a; 3000])])
    } else {
        Role::Receive(Box::new(MemSink::new()))
    };
    let t0 = Instant::now();
    let mut m = build_machine(protocol, role, props, limits, t0);
    let mut out = Vec::new();
    let mut events = Vec::new();
    let mut clock = t0;
    let mut finals = 0usize;
    let mut after_final = false;
    // Detector first: whatever it says, it must not panic.
    let mut det = Detector::new(DetectorConfig::default());
    let _ = det.feed(rest, t0);
    let _ = det.flush();
    for (i, part) in rest.chunks(chunk).enumerate() {
        clock += Duration::from_millis(50);
        let mut io = Io {
            out: &mut out,
            events: &mut events,
            now: clock,
        };
        m.input(&mut io, part);
        if m.wants_pump() {
            m.pump(&mut io);
        }
        if i % 7 == 6 {
            clock += Duration::from_secs(6);
            let mut io = Io {
                out: &mut out,
                events: &mut events,
                now: clock,
            };
            m.tick(&mut io);
        }
        if i % 31 == 30 {
            let mut io = Io {
                out: &mut out,
                events: &mut events,
                now: clock,
            };
            m.control(&mut io, Control::Skip);
        }
        for e in events.drain(..) {
            assert!(!after_final, "event after the final event");
            if is_final(&e) {
                finals += 1;
                after_final = true;
            }
        }
        out.clear();
        if m.phase() != Phase::Running {
            break;
        }
    }
    // Let timers run out: the machine must end by itself.
    for _ in 0..200 {
        if m.phase() != Phase::Running {
            break;
        }
        clock += Duration::from_secs(40);
        let mut io = Io {
            out: &mut out,
            events: &mut events,
            now: clock,
        };
        m.tick(&mut io);
        if m.wants_pump() {
            m.pump(&mut io);
        }
        for e in events.drain(..) {
            assert!(!after_final, "event after the final event");
            if is_final(&e) {
                finals += 1;
                after_final = true;
            }
        }
        out.clear();
    }
    if m.phase() == Phase::Running && !m.wants_pump() {
        // A machine that waits for nothing it can time out on (a sender with data waits on the
        // pipe by design); report a stuck receiver.
        if !send {
            panic!("receiver still running after 200 x 40 s of silence");
        }
    }
    if m.phase() != Phase::Running {
        assert_eq!(finals, 1, "phase left Running with {finals} final events");
    }
    let _ = m.take_rest();
});
