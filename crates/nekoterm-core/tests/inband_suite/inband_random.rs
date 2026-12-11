//! Randomised pipe faults through the whole stack (detector, driver, machines) against a scripted
//! remote that runs the opposite side of the same protocol. A checker verifies, for every run:
//!
//! * every file reported `Done` has exactly the content that was sent (by SHA-256);
//! * exactly one final event, within a bounded time, whatever the damage;
//! * afterwards the pipe is back in terminal mode: a line of text sent by the remote arrives as
//!   ordinary output, unchanged;
//! * with no faults the transfer must succeed.
//!
//! `INBAND_RANDOM_ITERS` (default 40) sets the number of runs and `INBAND_RANDOM_SEED` the first
//! seed (default: derived from the clock; the failing seed is printed).

use super::inband_common;

use bytes::Bytes;
use inband_common::*;
use nekoterm_core::inband::testkit::{Faults, Rng};
use nekoterm_core::inband::*;
use nekoterm_core::stream::SessionEvent;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
struct Scenario {
    seed: u64,
    protocol: Protocol,
    direction: Direction,
    sizes: Vec<usize>,
    props: PipeProps,
    down: Faults,
    up: Faults,
    cut: usize,
    clean: bool,
}

fn scenario(seed: u64) -> Scenario {
    let mut r = Rng::new(seed);
    let protocol = match r.below(7) {
        0 => Protocol::Zmodem,
        1 => Protocol::Zmodem,
        2 => Protocol::Xmodem(XmodemKind::Checksum),
        3 => Protocol::Xmodem(if r.below(2) == 0 {
            XmodemKind::Crc
        } else {
            XmodemKind::OneK
        }),
        4 => Protocol::Ymodem { g: r.below(3) == 0 },
        _ => Protocol::Trzsz,
    };
    let direction = if r.below(2) == 0 {
        Direction::Download
    } else {
        Direction::Upload
    };
    let nfiles = match protocol {
        Protocol::Xmodem(_) => 1,
        _ => 1 + r.below(3) as usize,
    };
    let sizes = (0..nfiles)
        .map(|_| match r.below(6) {
            0 => 0,
            1 => 1 + r.below(300) as usize,
            2 => 1023 + r.below(3) as usize,
            3 => 1 + r.below(20_000) as usize,
            _ => 1 + r.below(300_000) as usize,
        })
        .collect::<Vec<_>>();
    let sizes = if matches!(protocol, Protocol::Xmodem(_)) {
        sizes.into_iter().map(|s| s.max(1)).collect()
    } else {
        sizes
    };
    let level = r.below(10);
    let (c, d, g) = match level {
        0..=3 => (0, 0, 0),
        4..=6 => (
            20 + r.below(200) as u32,
            20 + r.below(200) as u32,
            r.below(100) as u32,
        ),
        _ => (
            300 + r.below(2500) as u32,
            300 + r.below(2500) as u32,
            r.below(500) as u32,
        ),
    };
    // Heavy damage makes a transfer crawl (every error costs a retry timer): keep those files small.
    let sizes = if c + d > 500 {
        sizes.into_iter().map(|n| n.min(40_000)).collect()
    } else {
        sizes
    };
    // XMODEM has neither a file size nor an end-to-end check, and its control bytes are unprotected: a
    // lost byte shifts the framing, a flipped or inserted byte can pass for an EOT, and the file ends
    // short with nobody the wiser (seen with the checksum, the CRC and the 1K kinds alike). The XMODEM
    // kinds run on a clean pipe here; YMODEM, ZMODEM and trzsz carry sizes and whole-file checks.
    let (c, d, g) = if matches!(protocol, Protocol::Xmodem(_)) {
        (0, 0, 0)
    } else {
        (c, d, g)
    };
    let mut down = Faults {
        corrupt_ppm: c,
        drop_ppm: d,
        garbage_ppm: g,
        seed: seed ^ 1,
        ..Faults::default()
    };
    let mut up = Faults {
        corrupt_ppm: c / 2,
        drop_ppm: d / 2,
        seed: seed ^ 2,
        ..Faults::default()
    };
    // Pipes that eat flow control / strip the 8th bit, with the escaping that copes with them.
    let mut props = PipeProps::CLEAN;
    match protocol {
        Protocol::Zmodem if r.below(3) == 0 => {
            props = PipeProps::CAUTIOUS;
            down.eat_flow_control = true;
            up.eat_flow_control = true;
        }
        Protocol::Trzsz if r.below(2) == 0 => {
            props = PipeProps::CAUTIOUS;
            down.strip_high_bit = true;
            up.strip_high_bit = true;
        }
        _ => {}
    }
    let clean = c == 0 && d == 0 && g == 0;
    Scenario {
        seed,
        protocol,
        direction,
        sizes,
        props,
        down,
        up,
        cut: [1, 7, 100, 4096, 65536][r.below(5) as usize],
        clean,
    }
}

fn limits() -> Limits {
    Limits {
        stall_timeout: Duration::from_secs(3),
        retry_timeout: Duration::from_millis(500),
        max_retries: 25,
        ..Limits::default()
    }
}

/// The remote peer: the opposite side of the protocol.
fn peer(s: &Scenario, files: &[(String, Vec<u8>)], sink: MemSink) -> Box<dyn Machine> {
    let t0 = Instant::now();
    let outs = || {
        files
            .iter()
            .map(|(n, d)| MemSource::file(n, d.clone()))
            .collect::<Vec<_>>()
    };
    match (s.protocol, s.direction) {
        (Protocol::Zmodem, Direction::Download) => {
            Box::new(zmodem::Sender::new(s.props, limits(), outs(), t0))
        }
        (Protocol::Zmodem, Direction::Upload) => {
            Box::new(zmodem::Receiver::new(s.props, limits(), Box::new(sink), t0))
        }
        (Protocol::Xmodem(k), Direction::Download) => Box::new(xmodem::Sender::new(
            s.protocol,
            k,
            s.props,
            limits(),
            outs(),
            t0,
        )),
        (Protocol::Xmodem(k), Direction::Upload) => Box::new(xmodem::Receiver::new(
            s.protocol,
            k,
            s.props,
            limits(),
            Box::new(sink),
            t0,
        )),
        (Protocol::Ymodem { .. }, Direction::Download) => Box::new(xmodem::Sender::new(
            s.protocol,
            XmodemKind::OneK,
            s.props,
            limits(),
            outs(),
            t0,
        )),
        (Protocol::Ymodem { .. }, Direction::Upload) => Box::new(xmodem::Receiver::new(
            s.protocol,
            XmodemKind::OneK,
            s.props,
            limits(),
            Box::new(sink),
            t0,
        )),
        (Protocol::Trzsz, Direction::Download) => Box::new(trzsz::Sender::server(
            s.props,
            limits(),
            outs(),
            trzsz::ServerCfg::default(),
            t0,
        )),
        (Protocol::Trzsz, Direction::Upload) => Box::new(trzsz::Receiver::server(
            s.props,
            limits(),
            Box::new(sink),
            trzsz::ServerCfg::default(),
            t0,
        )),
    }
}

fn expect_same(name: &str, want: &[u8], got: &[u8], protocol: Protocol) -> Result<(), String> {
    match protocol {
        // XMODEM keeps the padding of its last block.
        Protocol::Xmodem(k) => {
            let block = if k == XmodemKind::OneK { 1024 } else { 128 };
            if got.len() < want.len()
                || got.len() >= want.len() + block
                || sha256_hex(&got[..want.len()]) != sha256_hex(want)
            {
                return Err(format!(
                    "{name}: content differs ({} vs {} bytes)",
                    got.len(),
                    want.len()
                ));
            }
            Ok(())
        }
        _ => {
            if sha256_hex(got) != sha256_hex(want) {
                return Err(format!(
                    "{name}: content differs ({} vs {} bytes)",
                    got.len(),
                    want.len()
                ));
            }
            Ok(())
        }
    }
}

async fn run(s: Scenario) -> Result<String, String> {
    let mut rng = Rng::new(s.seed ^ 0x1234);
    let files: Vec<(String, Vec<u8>)> = s
        .sizes
        .iter()
        .enumerate()
        .map(|(i, &n)| (format!("f{i} ü.bin"), rng.bytes(n)))
        .collect();
    let (session, tx, rx, wrx) = fake_session();
    let (session, rx) = traced(session, rx);
    let opts = InbandOptions {
        limits: limits(),
        props: Some(s.props),
        offer_timeout: Duration::from_secs(5),
        ..InbandOptions::default()
    };
    let mut ib = attach(session, rx, opts);
    let local_sink = MemSink::new();
    let peer_sink = MemSink::new();
    let manual = matches!(s.protocol, Protocol::Xmodem(_) | Protocol::Ymodem { .. });
    let role = |files: &[(String, Vec<u8>)]| match s.direction {
        Direction::Download => Role::Receive(Box::new(local_sink.clone())),
        Direction::Upload => Role::Send(
            files
                .iter()
                .map(|(n, d)| MemSource::file(n, d.clone()))
                .collect(),
        ),
    };
    let mut tid: TransferId = 0;
    if manual {
        tid = ib
            .control
            .start(s.protocol, role(&files))
            .expect("driver gone");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let started = Instant::now();
    let tx2 = tx.clone();
    let m = peer(&s, &files, peer_sink.clone());
    let _remote = run_peer_faulty(
        m,
        b"$ rz\r\n".to_vec(),
        Vec::new(),
        tx,
        wrx,
        s.seed,
        s.cut,
        s.down.clone(),
        s.up.clone(),
    );
    let mut all = Vec::new();
    let mut text = Vec::new();
    if !manual {
        let seen = collect(&mut ib, 20, |x| x.tx_events.iter().any(is_offer)).await;
        text.extend_from_slice(&seen.text);
        all.extend(seen.tx_events.clone());
        if !seen.tx_events.iter().any(is_offer) {
            // A damaged signature may never be recognised: that is a bounded outcome too, as long
            // as the bytes were shown (nothing to check here but that nothing hangs).
            return Ok(format!(
                "{:?} {:?}: no offer ({} bytes shown)",
                s.protocol,
                s.direction,
                text.len()
            ));
        }
        tid = seen.offer_id();
        ib.control.accept(tid, role(&files));
    }
    let mut seen = collect(&mut ib, 12, |x| x.tx_events.iter().any(is_final)).await;
    if !seen.tx_events.iter().any(is_final) && !all.iter().any(is_final) {
        // Still progressing, just slowly (a pipe this damaged): the user would stop it.
        ib.control.cancel(tid);
        let more = collect(&mut ib, 8, |x| x.tx_events.iter().any(is_final)).await;
        seen.tx_events.extend(more.tx_events);
        seen.text.extend(more.text);
    }
    all.extend(seen.tx_events);
    let elapsed = started.elapsed();
    let finals: Vec<_> = all.iter().filter(|e| is_final(e)).collect();
    if finals.len() != 1 {
        return Err(format!(
            "{} final events: {:?}",
            finals.len(),
            all.iter()
                .filter(|e| !matches!(e, TransferEvent::Progress { .. }))
                .collect::<Vec<_>>()
        ));
    }
    if elapsed > Duration::from_secs(30) {
        return Err(format!("took {elapsed:?}"));
    }
    // Content of every file reported done.
    let done: Vec<(u32, &str)> = all
        .iter()
        .filter_map(|e| {
            if let TransferEvent::FileDone {
                index,
                name,
                result: FileResult::Done { .. },
            } = e
            {
                Some((*index, name.as_str()))
            } else {
                None
            }
        })
        .collect();
    let got = if s.direction == Direction::Download {
        local_sink.taken()
    } else {
        peer_sink.taken()
    };
    let completed: Vec<&MemFile> = got.iter().filter(|f| f.complete).collect();
    // XMODEM and YMODEM have no end-to-end confirmation: a damaged ACK can make a sender believe a
    // file arrived. The receiver's own copy is what the content check below covers.
    let unconfirmed = s.direction == Direction::Upload
        && matches!(s.protocol, Protocol::Xmodem(_) | Protocol::Ymodem { .. });
    if !unconfirmed && done.len() > completed.len() {
        return Err(format!(
            "{} files reported done but only {} stored complete",
            done.len(),
            completed.len()
        ));
    }
    for c in &completed {
        // Nothing the receiver marked complete may differ from a file that was sent.
        let ok = files.iter().any(|(n, d)| {
            (c.meta.name == *n || matches!(s.protocol, Protocol::Xmodem(_)))
                && expect_same(n, d, &c.data, s.protocol).is_ok()
        });
        if !ok {
            return Err(format!(
                "{} stored as complete with wrong content ({} bytes)",
                c.meta.name,
                c.data.len()
            ));
        }
    }
    if s.clean && !matches!(finals[0], TransferEvent::Finished { .. }) {
        return Err(format!("a clean pipe failed: {:?}", finals[0]));
    }
    if s.clean && done.len() != files.len() {
        return Err(format!(
            "a clean pipe lost files: {} of {}",
            done.len(),
            files.len()
        ));
    }
    // The pipe is back in terminal mode: text arrives as text, unchanged, and nothing is held back.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let line = b"\r\nuser@host:~$ echo done\r\ndone\r\n";
    // Sent from a task: the remote may still be flooding, and the channel only drains while we collect.
    // The remote's machine can still be answering what it had already read (a slow run is stopped
    // by the user, so its backlog of ACKs and prompts is late); the driver drops text held behind
    // such protocol bytes, as designed. A real prompt is shown again, so the line is sent again
    // until the remote has gone quiet.
    tokio::spawn(async move {
        for _ in 0..4 {
            if tx2
                .send(SessionEvent::Data(Bytes::from_static(line)))
                .await
                .is_err()
            {
                break;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });
    let mut after = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(9);
    while Instant::now() < deadline {
        let seen = collect(&mut ib, 1, |x| {
            x.text.windows(line.len()).any(|w| w == line)
        })
        .await;
        after.extend_from_slice(&seen.text);
        if after.windows(line.len()).any(|w| w == line) {
            break;
        }
    }
    if !after.windows(line.len()).any(|w| w == line) {
        return Err(format!(
            "the terminal did not come back: saw {} bytes after the transfer",
            after.len()
        ));
    }
    Ok(format!(
        "{:?} {:?} sizes {:?} -> {:?} in {:?}",
        s.protocol,
        s.direction,
        s.sizes,
        match finals[0] {
            TransferEvent::Finished { .. } => "finished".to_string(),
            o => format!("{o:?}"),
        },
        elapsed
    ))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn random_faults_never_corrupt_a_file_and_always_return_the_terminal() {
    let iters: u64 = std::env::var("INBAND_RANDOM_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40);
    let base: u64 = std::env::var("INBAND_RANDOM_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(1)
        });
    eprintln!("INBAND_RANDOM_SEED={base} INBAND_RANDOM_ITERS={iters}");
    let mut failures = Vec::new();
    let mut ok = 0;
    // Several scenarios at once: each one mostly waits for timers.
    let seeds: Vec<u64> = (0..iters).map(|i| base.wrapping_add(i)).collect();
    for batch in seeds.chunks(6) {
        let runs = batch.iter().map(|&seed| {
            let s = scenario(seed);
            async move {
                let res = match tokio::time::timeout(Duration::from_secs(90), run(s.clone())).await
                {
                    Ok(r) => r,
                    Err(_) => Err("the scenario did not end in 90 s".to_string()),
                };
                (s, res)
            }
        });
        for (s, res) in futures_util::future::join_all(runs).await {
            match res {
                Ok(msg) => {
                    ok += 1;
                    eprintln!("seed {}: {msg}", s.seed);
                }
                Err(e) => {
                    eprintln!("seed {} FAILED: {e}\n  {:?}", s.seed, s);
                    failures.push((s.seed, e));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {iters} runs failed ({ok} ok): {failures:?}",
        failures.len()
    );
}
