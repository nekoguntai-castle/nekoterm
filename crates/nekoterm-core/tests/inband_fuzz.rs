//! Hostile and damaged input against every decoder, with fixed seeds: whatever the remote sends,
//! a transfer ends in bounded virtual time with exactly one final event, and garbage ZMODEM
//! headers spend a bounded retry budget instead of refreshing the stall timer.
#![cfg(feature = "inband")]
use nekoterm_core::inband::testkit::{Chunking, Rng, Sim};
use nekoterm_core::inband::*;
use std::time::{Duration, Instant};

fn protos() -> Vec<Protocol> {
    vec![
        Protocol::Zmodem,
        Protocol::Xmodem(XmodemKind::Checksum),
        Protocol::Xmodem(XmodemKind::Crc),
        Protocol::Xmodem(XmodemKind::OneK),
        Protocol::Ymodem { g: false },
        Protocol::Ymodem { g: true },
        Protocol::Trzsz,
    ]
}

fn mk(p: Protocol, send: bool, t: Instant, seed: u64) -> Box<dyn Machine> {
    let role = if send {
        Role::Send(vec![MemSource::file("f.bin", Rng::new(seed).bytes(5000))])
    } else {
        Role::Receive(Box::new(MemSink::new()))
    };
    build_machine(p, role, PipeProps::CLEAN, Limits::default(), t)
}

/// Record a clean conversation between our own peers, to mutate.
fn transcript(p: Protocol, seed: u64) -> (Vec<u8>, Vec<u8>) {
    let t = Instant::now();
    if p == Protocol::Trzsz {
        let bin = seed.is_multiple_of(2);
        let cfg = trzsz::ServerCfg {
            binary: bin,
            ..Default::default()
        };
        let file = || vec![MemSource::file("f.bin", Rng::new(seed).bytes(50000))];
        // download: remote tsz -> our receiver
        let a: Box<dyn Machine> = Box::new(trzsz::Sender::server(
            PipeProps::CLEAN,
            Limits::default(),
            file(),
            cfg.clone(),
            t,
        ));
        let b: Box<dyn Machine> = Box::new(trzsz::Receiver::new(
            PipeProps::CLEAN,
            Limits::default(),
            Box::new(MemSink::new()),
            t,
        ));
        let mut sim = Sim::new(a, b, Chunking::Whole);
        sim.keep_log = true;
        let _ = sim.run(100_000);
        let down = sim.log_a_to_b.clone();
        // upload: remote trz -> our sender
        let a: Box<dyn Machine> = Box::new(trzsz::Receiver::server(
            PipeProps::CLEAN,
            Limits::default(),
            Box::new(MemSink::new()),
            cfg,
            t,
        ));
        let b: Box<dyn Machine> = Box::new(trzsz::Sender::new(
            PipeProps::CLEAN,
            Limits::default(),
            file(),
            t,
        ));
        let mut sim = Sim::new(a, b, Chunking::Whole);
        sim.keep_log = true;
        let _ = sim.run(100_000);
        return (down, sim.log_a_to_b.clone());
    }
    let a = mk(p, true, t, seed);
    let b = mk(p, false, t, seed);
    let mut sim = Sim::new(a, b, Chunking::Whole);
    sim.keep_log = true;
    let _ = sim.run(100_000);
    (sim.log_a_to_b.clone(), sim.log_b_to_a.clone())
}

fn mutate(rng: &mut Rng, src: &[u8]) -> Vec<u8> {
    let mut v = src.to_vec();
    let n = 1 + rng.below(20) as usize;
    for _ in 0..n {
        if v.is_empty() {
            v.push(rng.next() as u8);
            continue;
        }
        let i = rng.below(v.len() as u64) as usize;
        match rng.below(6) {
            0 => v[i] ^= 1 << rng.below(8),
            1 => {
                v.remove(i);
            }
            2 => v.insert(i, rng.next() as u8),
            3 => {
                v[i] = [0x18, b'*', 0x10, 0x04, 0x01, 0x02, b'#', b'\n', 0xff, 0]
                    [rng.below(10) as usize]
            }
            4 => {
                let j = (i + rng.below(200) as usize).min(v.len());
                let piece = v[i..j].to_vec();
                let k = rng.below(v.len() as u64) as usize;
                for (o, b) in piece.into_iter().enumerate() {
                    v.insert(k + o, b);
                }
            }
            _ => v.truncate(i),
        }
    }
    v
}

/// Every decoder against mutated recordings of a clean conversation and against random bytes.
/// Fixed seeds and a fixed count: the same inputs on every run (raise `ITERS` to hunt).
const ITERS: u64 = 300;

#[test]
fn every_decoder_ends_in_bounded_time_with_one_final_event_whatever_it_is_fed() {
    let iters = ITERS;
    for p in protos() {
        for tseed in [1u64, 2] {
            let (a2b, b2a) = transcript(p, tseed);
            eprintln!("{p}: transcript {} / {} bytes", a2b.len(), b2a.len());
            for it in 0..iters {
                let mut rng = Rng::new(it * 7919 + 13);
                for receiving in [true, false] {
                    // the receiver gets mutated sender bytes; the sender gets mutated receiver bytes
                    let base = if receiving { &a2b } else { &b2a };
                    let input = if rng.below(5) == 0 {
                        let k = rng.below(20000) as usize;
                        rng.bytes(k)
                    } else {
                        mutate(&mut rng, base)
                    };
                    let t0 = Instant::now();
                    let mut m = mk(p, !receiving, t0, 1);
                    let mut out = Vec::new();
                    let mut ev = Vec::new();
                    let mut now = t0;
                    {
                        let mut io = Io {
                            out: &mut out,
                            events: &mut ev,
                            now,
                        };
                        m.pump(&mut io);
                    }
                    let mut i = 0;
                    while i < input.len() {
                        let n = (1 + rng.below(3000) as usize).min(input.len() - i);
                        let mut io = Io {
                            out: &mut out,
                            events: &mut ev,
                            now,
                        };
                        m.input(&mut io, &input[i..i + n]);
                        if m.wants_pump() {
                            m.pump(&mut io);
                        }
                        i += n;
                        out.clear();
                    }
                    // then silence: everything must end in bounded virtual time
                    for _ in 0..200 {
                        if m.phase() != Phase::Running {
                            break;
                        }
                        now = m
                            .deadline()
                            .map_or(now + Duration::from_secs(1), |d| d.max(now));
                        let mut io = Io {
                            out: &mut out,
                            events: &mut ev,
                            now,
                        };
                        m.tick(&mut io);
                        if m.wants_pump() {
                            m.pump(&mut io);
                        }
                        out.clear();
                    }
                    let finals = ev
                        .iter()
                        .filter(|e| {
                            matches!(
                                e,
                                TransferEvent::Finished { .. }
                                    | TransferEvent::Cancelled { .. }
                                    | TransferEvent::Failed(_)
                                    | TransferEvent::OfferExpired
                            )
                        })
                        .count();
                    if finals != 1 || m.phase() == Phase::Running {
                        panic!(
                            "{p} receiving={receiving} it={it}: finals={finals} phase={:?} after {:?}",
                            m.phase(),
                            now - t0
                        );
                    }
                }
            }
        }
    }
}

/// ZMODEM: a remote that sends nothing but bad headers (one every 500 ms) must not keep the transfer
/// alive. Documented bound: `max_retries + 1` bad headers in a row end it with `TooManyErrors`,
/// that is `(max_retries + 1) * 500 ms` here, long before the stall timeout (30 s).
#[test]
fn garbage_zmodem_headers_end_the_receiver_within_the_retry_budget() {
    let t0 = Instant::now();
    let limits = Limits::default();
    let mut m = zmodem::Receiver::new(
        PipeProps::CLEAN,
        limits.clone(),
        Box::new(MemSink::new()),
        t0,
    );
    let (mut out, mut ev) = (Vec::new(), Vec::new());
    let mut now = t0;
    let mut sent = 0usize;
    for _ in 0..600 {
        now += Duration::from_millis(500);
        let mut io = Io {
            out: &mut out,
            events: &mut ev,
            now,
        };
        m.tick(&mut io);
        m.input(&mut io, b"**\x18Bzz");
        m.pump(&mut io);
        sent += out.len();
        out.clear();
        if m.phase() != Phase::Running {
            break;
        }
    }
    assert_eq!(m.phase(), Phase::Aborted);
    assert!(
        matches!(
            ev.last(),
            Some(TransferEvent::Failed(FailReason::TooManyErrors))
        ),
        "{:?}",
        ev.last()
    );
    let bound = Duration::from_millis(500) * (limits.max_retries + 2);
    assert!(
        now - t0 <= bound,
        "ended after {:?}, bound {bound:?}",
        now - t0
    );
    // And what we said back is bounded too: a few small headers, not one per byte received.
    assert!(sent < 2_000, "{sent} bytes sent back");
}

#[test]
fn garbage_zmodem_headers_end_the_sender_within_the_retry_budget() {
    let t0 = Instant::now();
    let limits = Limits::default();
    let mut m = zmodem::Sender::new(
        PipeProps::CLEAN,
        limits.clone(),
        vec![MemSource::file("f", Rng::new(1).bytes(100_000))],
        t0,
    );
    let (mut out, mut ev) = (Vec::new(), Vec::new());
    let mut now = t0;
    for i in 0..600 {
        now += Duration::from_millis(500);
        let mut io = Io {
            out: &mut out,
            events: &mut ev,
            now,
        };
        m.tick(&mut io);
        // One valid ZRINIT to get going, then nothing but garbage.
        if i == 0 {
            let mut z = Vec::new();
            zmodem::write_hex_header(&mut z, zmodem::ZRINIT, [0, 0, 0, 0x27]);
            m.input(&mut io, &z);
        } else {
            m.input(&mut io, b"**\x18Bzz");
        }
        out.clear();
        if m.phase() != Phase::Running {
            break;
        }
    }
    assert_eq!(m.phase(), Phase::Aborted);
    assert!(
        matches!(
            ev.last(),
            Some(TransferEvent::Failed(FailReason::TooManyErrors))
        ),
        "{:?}",
        ev.last()
    );
    let bound = Duration::from_millis(500) * (limits.max_retries + 3);
    assert!(
        now - t0 <= bound,
        "ended after {:?}, bound {bound:?}",
        now - t0
    );
}
