//! Throughput numbers for the stream sessions and the logger. Ignored by default (they take
//! seconds and their output is the point):
//!
//! `cargo test --release -p nekoterm-core --test stream_bench -- --ignored --nocapture --test-threads 1`
//!
//! Limits: loopback TCP and a Linux pty, one machine, producer and consumer in the same
//! process. CPU figures come from `getrusage` (the producer thread's CPU is reported separately
//! so it can be subtracted); they say nothing about a real network or UART.
#![cfg(all(unix, feature = "telnet", feature = "serial", target_os = "linux"))]

use bytes::Bytes;
use nekoterm_core::log::{LogConfig, SessionLog};
use nekoterm_core::serial::*;
use nekoterm_core::stream::SessionEvent;
use nekoterm_core::telnet::*;
use std::io::Write;
use std::net::TcpListener;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

fn cpu(who: i32) -> f64 {
    // SAFETY: getrusage fills a zeroed struct.
    unsafe {
        let mut r: libc::rusage = std::mem::zeroed();
        libc::getrusage(who, &mut r);
        r.ru_utime.tv_sec as f64
            + r.ru_utime.tv_usec as f64 / 1e6
            + r.ru_stime.tv_sec as f64
            + r.ru_stime.tv_usec as f64 / 1e6
    }
}

/// Terminal-like text: coloured lines, CRLF, a few multi-byte characters.
fn text_block() -> Vec<u8> {
    let mut v = Vec::new();
    for i in 0..1000 {
        v.extend_from_slice(format!("\x1b[3{}mline {i:06}\x1b[0m the quick brown fox \u{3053}\u{3093}\u{306b}\u{3061}\u{306f} jumps over the lazy dog\r\n", i % 8).as_bytes());
    }
    v
}

fn report(name: &str, bytes: u64, wall: Duration, total_cpu: f64, producer_cpu: f64, frames: u64) {
    let mb = bytes as f64 / 1e6;
    println!(
        "{name}: {mb:.0} MB in {:.2}s = {:.0} MB/s | frames {frames} (avg {:.0} KB) | CPU total {total_cpu:.2}s, producer thread {producer_cpu:.2}s, rest {:.2}s ({:.0}% of one core)",
        wall.as_secs_f64(),
        mb / wall.as_secs_f64(),
        bytes as f64 / frames.max(1) as f64 / 1024.0,
        total_cpu - producer_cpu,
        (total_cpu - producer_cpu) / wall.as_secs_f64() * 100.0
    );
}

fn drain(
    mut rx: tokio::sync::mpsc::Receiver<SessionEvent>,
    mut each: impl FnMut(&[u8]),
) -> (u64, u64) {
    let (mut bytes, mut frames) = (0u64, 0u64);
    while let Some(ev) = rx.blocking_recv() {
        match ev {
            SessionEvent::Data(b) => {
                bytes += b.len() as u64;
                frames += 1;
                each(&b);
            }
            SessionEvent::End(_) => break,
            _ => {}
        }
    }
    (bytes, frames)
}

/// Run a telnet flood of `total` bytes of `block`, with `each` called per output frame.
fn telnet_flood(
    total: usize,
    block: Vec<u8>,
    each: impl FnMut(&[u8]),
) -> (u64, u64, Duration, f64, f64) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let producer = std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let c0 = cpu(libc::RUSAGE_THREAD);
        let mut sent = 0;
        while sent < total {
            if s.write_all(&block).is_err() {
                break;
            }
            sent += block.len();
        }
        let _ = s.shutdown(std::net::Shutdown::Write);
        cpu(libc::RUSAGE_THREAD) - c0
    });
    let (s, rx) = TelnetSession::connect("127.0.0.1", port, TelnetOptions::new(80, 24)).unwrap();
    let (c0, t0) = (cpu(libc::RUSAGE_SELF), Instant::now());
    let (bytes, frames) = drain(rx, each);
    let wall = t0.elapsed();
    let total_cpu = cpu(libc::RUSAGE_SELF) - c0;
    let pcpu = producer.join().unwrap();
    drop(s);
    (bytes, frames, wall, total_cpu, pcpu)
}

#[test]
#[ignore]
fn telnet_flood_plain_text() {
    let block = text_block();
    let reps = 512 * 1024 * 1024 / block.len();
    let (bytes, frames, wall, cpu_t, cpu_p) = telnet_flood(reps * block.len(), block, |_| {});
    report(
        "telnet 512 MiB coloured text",
        bytes,
        wall,
        cpu_t,
        cpu_p,
        frames,
    );
}

#[test]
#[ignore]
fn telnet_flood_with_iac_escapes() {
    // One 0xFF (doubled on the wire) every 64 bytes: the slow path of the parser.
    let mut block = Vec::new();
    for _ in 0..16 * 1024 {
        block.extend_from_slice(&[b'x'; 63]);
        block.extend_from_slice(&[0xff, 0xff]);
    }
    let reps = 256 * 1024 * 1024 / block.len();
    let (bytes, frames, wall, cpu_t, cpu_p) = telnet_flood(reps * block.len(), block, |_| {});
    report(
        "telnet 256 MiB with an escaped 0xFF every 64 bytes (wire size)",
        bytes,
        wall,
        cpu_t,
        cpu_p,
        frames,
    );
}

#[test]
#[ignore]
fn serial_over_pty_flood() {
    let (mut m, mut s) = (0, 0);
    // SAFETY: openpty fills the descriptors; the name is not needed (we use ttyname below).
    let r = unsafe {
        libc::openpty(
            &mut m,
            &mut s,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    assert_eq!(r, 0);
    // SAFETY: fresh descriptors we own.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(m), OwnedFd::from_raw_fd(s)) };
    // SAFETY: ttyname returns a static buffer for a valid tty descriptor.
    let path = unsafe { std::ffi::CStr::from_ptr(libc::ttyname(slave.as_raw_fd())) }
        .to_string_lossy()
        .into_owned();
    let (sess, rx) = SerialSession::open(&path, SerialOptions::new(115_200)).unwrap();
    drop(slave);
    let block = text_block();
    let total = 256 * 1024 * 1024 / block.len() * block.len();
    let producer = std::thread::spawn(move || {
        let c0 = cpu(libc::RUSAGE_THREAD);
        let mut f = std::fs::File::from(master);
        let mut sent = 0;
        while sent < total {
            if f.write_all(&block).is_err() {
                break;
            }
            sent += block.len();
        }
        let cpu_used = cpu(libc::RUSAGE_THREAD) - c0;
        // Let the reader finish, then stop it.
        std::thread::sleep(Duration::from_millis(500));
        drop(f);
        cpu_used
    });
    let (c0, t0) = (cpu(libc::RUSAGE_SELF), Instant::now());
    let mut got = 0u64;
    let mut frames = 0u64;
    let mut rx = rx;
    let mut last = Instant::now();
    while got < total as u64 {
        match rx.try_recv() {
            Ok(SessionEvent::Data(b)) => {
                got += b.len() as u64;
                frames += 1;
                last = Instant::now();
            }
            Ok(SessionEvent::End(_)) => break,
            Ok(_) => {}
            Err(_) => {
                if last.elapsed() > Duration::from_secs(5) {
                    break;
                }
                std::thread::sleep(Duration::from_micros(200));
            }
        }
    }
    let wall = t0.elapsed() - Duration::from_millis(0);
    let total_cpu = cpu(libc::RUSAGE_SELF) - c0;
    let pcpu = producer.join().unwrap();
    sess.close();
    report(
        "serial over pty, 256 MiB coloured text",
        got,
        wall,
        total_cpu,
        pcpu,
        frames,
    );
    let _ = Bytes::new();
}

/// Overhead of logging on a 50 MB flood (telnet loopback). `drops` shows when the writer
/// could not keep up with an unthrottled producer.
fn logged_flood(label: &str, cfg: Option<LogConfig>) {
    let block = text_block();
    let reps = 50_000_000 / block.len();
    let log = cfg.map(|c| SessionLog::open(c).unwrap());
    let (bytes, frames, wall, cpu_t, cpu_p) = telnet_flood(reps * block.len(), block, |b| {
        if let Some(l) = &log {
            l.output(b);
        }
    });
    let st = log.map(|l| {
        let t = Instant::now();
        let s = l.finish();
        (s, t.elapsed())
    });
    report(label, bytes, wall, cpu_t, cpu_p, frames);
    if let Some((s, fin)) = st {
        println!(
            "    log: in {} MB, written {} MB, dropped {} chunks / {} MB, rotations {}, finish() took {:.2}s",
            s.bytes_in / 1_000_000,
            s.bytes_written / 1_000_000,
            s.dropped_chunks,
            s.dropped_bytes / 1_000_000,
            s.rotations,
            fin.as_secs_f64()
        );
    }
}

#[test]
#[ignore]
fn logging_overhead_on_a_50_mb_flood() {
    let d = tempfile::tempdir().unwrap();
    logged_flood("50 MB, no logging", None);
    let mut big = LogConfig::new(d.path().join("raw.log"));
    big.queue_bytes = 256 * 1024 * 1024;
    logged_flood("50 MB, raw log (queue 256 MiB: nothing dropped)", Some(big));
    logged_flood(
        "50 MB, raw log (default 8 MiB queue)",
        Some(LogConfig::new(d.path().join("raw2.log"))),
    );
    let mut t = LogConfig::new(d.path().join("text.log")).text();
    t.queue_bytes = 256 * 1024 * 1024;
    logged_flood("50 MB, text log (stripped, queue 256 MiB)", Some(t));
    logged_flood(
        "50 MB, text log (default 8 MiB queue, unthrottled producer: drops expected)",
        Some(LogConfig::new(d.path().join("text2.log")).text()),
    );
    let mut t = LogConfig::new(d.path().join("ts.log")).text().timestamps();
    t.queue_bytes = 256 * 1024 * 1024;
    logged_flood("50 MB, text log with timestamps (queue 256 MiB)", Some(t));
    let mut t = LogConfig::new(d.path().join("rot.log"))
        .text()
        .timestamps()
        .rotate(10_000_000, 3);
    t.queue_bytes = 256 * 1024 * 1024;
    logged_flood(
        "50 MB, text log with timestamps and 10 MB rotation",
        Some(t),
    );
}
