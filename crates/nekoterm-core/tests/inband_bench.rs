//! Numbers, not assertions (except the detector overhead bound): run with
//! `cargo test --release -p nekoterm-core --features "inband ssh" --test inband_bench -- --ignored --nocapture --test-threads 1`
//! The Docker-based transfer throughput needs the fixture (`NEKOTERM_INBAND_TESTS=skip` skips it).
#![cfg(all(feature = "inband", unix))]

mod inband_common;

use bytes::Bytes;
use inband_common::*;
use nekoterm_core::SpawnSpec;
use nekoterm_core::inband::testkit::Rng;
use nekoterm_core::inband::*;
use nekoterm_core::stream::{SessionEvent, spawn_pty};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn mbps(bytes: usize, d: Duration) -> f64 {
    bytes as f64 / d.as_secs_f64() / 1e6
}

/// The detector on its own, over different kinds of "ordinary" output, in typical chunk sizes.
#[test]
#[ignore]
fn detector_alone() {
    let mut rng = Rng::new(1);
    let text: Vec<u8> = {
        let line = b"2026-11-26T12:00:00Z INFO server: request handled in 12ms path=/api/v1/items?id=42 status=200\r\n";
        line.iter().cycle().take(64 << 20).copied().collect()
    };
    let random = rng.bytes(64 << 20);
    let b64: Vec<u8> = {
        let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut v: Vec<u8> = (0..64 << 20)
            .map(|_| alphabet[rng.below(64) as usize])
            .collect();
        for i in (76..v.len()).step_by(77) {
            v[i] = b'\n';
        }
        v
    };
    let stars: Vec<u8> = {
        let line = b"*** ** * ::: :: : ::TRZSZ no signature here ** \x18 B00 star ** \r\n";
        line.iter().cycle().take(64 << 20).copied().collect()
    };
    for (name, data) in [
        ("text", &text),
        ("random bytes", &random),
        ("base64", &b64),
        ("near misses", &stars),
    ] {
        for chunk in [4096usize, 65536] {
            let mut d = Detector::new(DetectorConfig::default());
            let now = Instant::now();
            let t0 = Instant::now();
            let mut passed = 0usize;
            let mut rounds = 0;
            while t0.elapsed() < Duration::from_millis(1500) {
                for c in data.chunks(chunk) {
                    let sc = d.feed(c, now);
                    passed += sc.pass_end + sc.head.len();
                    debug_assert!(sc.trigger.is_none());
                }
                d.flush();
                rounds += 1;
            }
            let el = t0.elapsed();
            let total = rounds * data.len();
            eprintln!(
                "detector alone: {name:<12} chunk {chunk:>6}: {:>8.0} MB/s ({} of {} bytes passed)",
                mbps(total, el),
                passed,
                total
            );
        }
    }
}

async fn flood(through_driver: bool, mb: usize) -> (f64, f64) {
    let spec = SpawnSpec {
        exec: "/bin/sh".into(),
        args: vec![
            "-c".into(),
            format!(
                "yes '2026-11-26T12:00:00Z INFO server: request handled in 12ms path=/api/v1/items?id=42 status=200' | head -c {}",
                mb << 20
            ),
        ],
        cwd: None,
        env: vec![("PATH".into(), std::env::var_os("PATH").unwrap_or_default())],
        cols: 120,
        rows: 40,
    };
    let (s, mut rx) = spawn_pty("bench", spec);
    let t0 = Instant::now();
    let cpu0 = cpu_seconds();
    let mut got = 0usize;
    if through_driver {
        let mut ib = attach(Arc::from(s), rx, InbandOptions::default());
        while let Some(ev) = ib.events.recv().await {
            match ev {
                InbandEvent::Session(SessionEvent::Data(b)) => got += b.len(),
                InbandEvent::Session(SessionEvent::End(_)) => break,
                _ => {}
            }
        }
    } else {
        let _keep = s;
        while let Some(ev) = rx.recv().await {
            match ev {
                SessionEvent::Data(b) => got += b.len(),
                SessionEvent::End(_) => break,
                _ => {}
            }
        }
    }
    let el = t0.elapsed();
    let cpu = cpu_seconds() - cpu0;
    let _ = got;
    (mbps(got, el), cpu)
}

fn cpu_seconds() -> f64 {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    let t = |tv: libc::timeval| tv.tv_sec as f64 + tv.tv_usec as f64 / 1e6;
    t(ru.ru_utime) + t(ru.ru_stime)
}

/// A flood of ordinary output through a local PTY, with and without the driver in the path.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn flood_through_a_pty_with_and_without_the_driver() {
    let mut without = Vec::new();
    let mut with = Vec::new();
    for round in 0..6 {
        // Alternate the order so that neither side gets the warm cache every time.
        let order = if round % 2 == 0 {
            [false, true]
        } else {
            [true, false]
        };
        for through in order {
            let (m, cpu) = flood(through, 512).await;
            if through {
                with.push((m, cpu))
            } else {
                without.push((m, cpu))
            }
        }
    }
    let med = |v: &mut Vec<(f64, f64)>| {
        v.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
        v[v.len() / 2]
    };
    let (a, ac) = med(&mut without);
    let (b, bc) = med(&mut with);
    eprintln!(
        "flood 512 MiB over a PTY (median of 6): without {a:.0} MB/s ({ac:.2} s cpu), with detector+driver {b:.0} MB/s ({bc:.2} s cpu); throughput change {:+.2} %",
        (b / a - 1.0) * 100.0
    );
    eprintln!("all: without {:?}", without);
    eprintln!("all: with    {:?}", with);
}

/// The same, for the in-memory path only: bytes from a channel through the driver.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn flood_in_memory_with_and_without_the_driver() {
    let chunk: Vec<u8> = b"2026-11-26T12:00:00Z INFO server: request handled in 12ms path=/api/v1/items?id=42 status=200\r\n".iter().cycle().take(32 * 1024).copied().collect();
    let total = 4usize << 30;
    let n = total / chunk.len();
    let chunk = Bytes::from(chunk);
    let mut results = Vec::new();
    for with_driver in [false, true, false, true, false, true] {
        let (session, tx, rx, _wrx) = fake_session();
        let c = chunk.clone();
        let prod = tokio::spawn(async move {
            for _ in 0..n {
                if tx.send(SessionEvent::Data(c.clone())).await.is_err() {
                    return;
                }
            }
            let _ = tx
                .send(SessionEvent::End(
                    nekoterm_core::stream::SessionEnd::ClosedByRemote,
                ))
                .await;
        });
        let t0 = Instant::now();
        let mut got = 0usize;
        if with_driver {
            let mut ib = attach(session, rx, InbandOptions::default());
            while let Some(ev) = ib.events.recv().await {
                match ev {
                    InbandEvent::Session(SessionEvent::Data(b)) => got += b.len(),
                    InbandEvent::Session(SessionEvent::End(_)) => break,
                    _ => {}
                }
            }
        } else {
            let mut rx = rx;
            while let Some(ev) = rx.recv().await {
                match ev {
                    SessionEvent::Data(b) => got += b.len(),
                    SessionEvent::End(_) => break,
                    _ => {}
                }
            }
        }
        let _ = prod.await;
        assert_eq!(got, total);
        results.push((with_driver, mbps(got, t0.elapsed())));
    }
    let med = |w: bool| {
        let mut v: Vec<f64> = results.iter().filter(|r| r.0 == w).map(|r| r.1).collect();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        v[v.len() / 2]
    };
    eprintln!(
        "in-memory flood 4 GiB in 32 KiB chunks (median of 3): without {:.0} MB/s, with detector+driver {:.0} MB/s ({:+.1} %)",
        med(false),
        med(true),
        (med(true) / med(false) - 1.0) * 100.0
    );
    eprintln!("  runs: {results:?}");
}
