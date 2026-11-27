//! Session logging: text mode, rotation, overflow accounting, permissions, and the guarantee
//! that typed input is not logged unless it was asked for.

use nekoterm_core::log::{LogConfig, SessionLog};
use std::time::{Duration, Instant};

fn dir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn read(p: &std::path::Path) -> Vec<u8> {
    std::fs::read(p).unwrap_or_default()
}

#[test]
fn raw_mode_keeps_every_byte() {
    let d = dir();
    let p = d.path().join("raw.log");
    let log = SessionLog::open(LogConfig::new(&p)).unwrap();
    let all: Vec<u8> = (0..=255u8).collect();
    log.output(&all);
    log.output(b"\x1b[31mcolour\x1b[0m\r\n");
    let st = log.finish();
    let mut want = all;
    want.extend_from_slice(b"\x1b[31mcolour\x1b[0m\r\n");
    assert_eq!(read(&p), want);
    assert_eq!(st.dropped_bytes, 0);
    assert_eq!(st.bytes_written as usize, want.len());
}

#[test]
fn text_mode_strips_escapes_even_when_split_across_chunks() {
    let d = dir();
    let p = d.path().join("t.log");
    let log = SessionLog::open(LogConfig::new(&p).text()).unwrap();
    let stream =
        b"\x1b[1;31mred\x1b[0m text\r\n\x1b]0;title\x07next \x1b[2Kline\r\nlast without newline";
    for c in stream.chunks(2) {
        log.output(c);
    }
    log.finish();
    assert_eq!(
        String::from_utf8(read(&p)).unwrap(),
        "red text\nnext line\nlast without newline\n"
    );
}

#[test]
fn text_mode_applies_backspace_and_drops_other_controls() {
    let d = dir();
    let p = d.path().join("t.log");
    let log = SessionLog::open(LogConfig::new(&p).text()).unwrap();
    log.output(
        "abc\u{8}\u{8}X\u{7}Y\r\nd\u{3053}\u{8}e\r\nprogress 10%\rprogress 100%\r\n".as_bytes(),
    );
    log.finish();
    assert_eq!(
        String::from_utf8(read(&p)).unwrap(),
        "aXY\nde\nprogress 10%progress 100%\n"
    );
}

#[test]
fn timestamps_prefix_each_line_once() {
    let d = dir();
    let p = d.path().join("t.log");
    let log = SessionLog::open(LogConfig::new(&p).text().timestamps()).unwrap();
    log.output(b"one\r\ntwo\r\n");
    log.finish();
    let text = String::from_utf8(read(&p)).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2);
    for (l, body) in lines.iter().zip(["one", "two"]) {
        // [YYYY-MM-DD HH:MM:SS.mmmZ] body
        assert!(l.starts_with('[') && l.ends_with(body), "{l}");
        assert_eq!(&l[25..27], "] ", "{l}");
        assert_eq!(&l[11..12], " ");
        assert!(l.as_bytes()[1..5].iter().all(u8::is_ascii_digit));
    }
}

#[test]
fn an_idle_partial_line_is_written_without_a_second_timestamp() {
    let d = dir();
    let p = d.path().join("t.log");
    let log = SessionLog::open(LogConfig::new(&p).text().timestamps()).unwrap();
    log.output(b"login: ");
    // The writer flushes partial lines after a second of silence.
    let t0 = Instant::now();
    while read(&p).is_empty() && t0.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        String::from_utf8_lossy(&read(&p)).ends_with("login: "),
        "prompt visible while the line is still open"
    );
    log.output(b"bob\r\n");
    log.finish();
    let text = String::from_utf8(read(&p)).unwrap();
    assert_eq!(text.matches('[').count(), 1, "{text}");
    assert!(text.ends_with("login: bob\n"));
}

#[test]
fn rotation_keeps_the_newest_files_and_loses_nothing_within_them() {
    let d = dir();
    let p = d.path().join("r.log");
    let log = SessionLog::open(LogConfig::new(&p).rotate(1000, 2)).unwrap();
    for i in 0..30u8 {
        log.output(&[b'a' + (i % 26); 100]);
    }
    let st = log.finish();
    assert!(st.rotations >= 2, "{st:?}");
    let p1 = d.path().join("r.log.1");
    let p2 = d.path().join("r.log.2");
    assert!(p1.exists() && p2.exists());
    assert!(!d.path().join("r.log.3").exists(), "keep = 2");
    for f in [&p, &p1, &p2] {
        assert!(read(f).len() <= 1000, "{f:?} has {}", read(f).len());
    }
    // The newest chunk is in the live file; the files hold consecutive data in order.
    let live = read(&p);
    assert_eq!(live.last().copied(), Some(b'a' + 29 % 26));
    assert_eq!(st.bytes_written, 3000);
}

#[cfg(unix)]
#[test]
fn files_are_private_and_symlinks_are_refused() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let d = dir();
    let p = d.path().join("perm.log");
    let log = SessionLog::open(LogConfig::new(&p).rotate(50, 1)).unwrap();
    log.output(&[b'x'; 40]);
    log.output(&[b'y'; 40]);
    log.finish();
    for f in [p.clone(), d.path().join("perm.log.1")] {
        let mode = std::fs::metadata(&f).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{f:?}");
    }
    let target = d.path().join("target");
    std::fs::write(&target, b"keep me").unwrap();
    let link = d.path().join("link.log");
    symlink(&target, &link).unwrap();
    assert!(SessionLog::open(LogConfig::new(&link)).is_err());
    assert_eq!(std::fs::read(&target).unwrap(), b"keep me");
}

#[test]
fn typed_input_is_not_logged_unless_enabled() {
    let d = dir();
    for (name, enable) in [("off.log", false), ("on.log", true)] {
        let p = d.path().join(name);
        let mut cfg = LogConfig::new(&p).text();
        if enable {
            cfg = cfg.log_input();
        }
        let log = SessionLog::open(cfg).unwrap();
        log.output(b"Password: ");
        log.input(b"hunter2-secret\r");
        log.output(b"\r\nWelcome\r\n");
        log.finish();
        let text = String::from_utf8(read(&p)).unwrap();
        assert!(text.contains("Welcome"));
        assert_eq!(text.contains("hunter2-secret"), enable, "{name}: {text}");
    }
}

#[test]
fn overflow_drops_chunks_counts_them_and_leaves_a_marker_without_blocking() {
    let d = dir();
    let p = d.path().join("o.log");
    let mut cfg = LogConfig::new(&p);
    cfg.queue_bytes = 64 * 1024;
    let log = SessionLog::open(cfg).unwrap();
    let chunk = vec![b'z'; 16 * 1024];
    let t0 = Instant::now();
    // Far more than the queue holds, as fast as possible.
    for _ in 0..4000 {
        log.output(&chunk);
    }
    let call_time = t0.elapsed();
    let st = log.finish();
    // 64 MB offered. Drops are accounted exactly: accepted + dropped = offered.
    assert_eq!(st.bytes_in + st.dropped_bytes, 4000 * chunk.len() as u64);
    assert!(
        st.dropped_chunks > 0,
        "the queue should have overflowed: {st:?}"
    );
    let data = read(&p);
    let marker = b"bytes dropped";
    assert!(
        data.windows(marker.len()).any(|w| w == marker),
        "no marker in the log"
    );
    // Never blocking: 4000 calls returned in well under what 64 MB of disk writes would take
    // is not provable, but they must not have waited for the writer: generous bound.
    assert!(call_time < Duration::from_secs(5), "{call_time:?}");
    // Everything accepted reached the file (plus markers).
    assert!(st.bytes_written >= st.bytes_in);
}

#[test]
fn a_dead_path_stops_logging_and_reports_it_without_panicking() {
    let d = dir();
    let p = d.path().join("gone.log");
    let log = SessionLog::open(LogConfig::new(&p).rotate(10, 1)).unwrap();
    log.output(b"0123456789");
    std::thread::sleep(Duration::from_millis(100));
    // Remove the directory: the next rotation cannot create the new file.
    std::fs::remove_dir_all(d.path()).unwrap();
    log.output(b"abcdefghij");
    log.output(b"klmnopqrst");
    std::thread::sleep(Duration::from_millis(200));
    // The logger has stopped: later output is dropped and counted.
    std::thread::sleep(Duration::from_millis(300));
    log.output(b"after the stop");
    let st = log.finish();
    assert!(st.dropped_chunks >= 1, "{st:?}");
    assert!(st.error.is_some(), "{st:?}");
}

#[test]
fn drop_flushes_like_finish() {
    let d = dir();
    let p = d.path().join("d.log");
    {
        let log = SessionLog::open(LogConfig::new(&p).text()).unwrap();
        log.output(b"unfinished line");
    }
    // Dropping does not wait for the writer thread: it finishes in the background.
    let t0 = Instant::now();
    while read(&p) != b"unfinished line\n" && t0.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(read(&p), b"unfinished line\n");
}

#[test]
fn a_new_session_never_takes_over_an_earlier_sessions_rotated_files() {
    let d = dir();
    let p = d.path().join("s.log");
    // An earlier session's log was deleted, but its rotated files remain.
    std::fs::write(d.path().join("s.log.1"), b"earlier session, newest rotated").unwrap();
    std::fs::write(d.path().join("s.log.2"), b"earlier session, older rotated").unwrap();
    let log = SessionLog::open(LogConfig::new(&p).unique().rotate(500, 2)).unwrap();
    assert_ne!(log.path(), p, "the name is taken by its rotated siblings");
    for i in 0..20u8 {
        log.output(&[b'a' + i; 100]);
    }
    let st = log.finish();
    assert!(st.rotations >= 1, "{st:?}");
    assert_eq!(
        read(&d.path().join("s.log.1")),
        b"earlier session, newest rotated"
    );
    assert_eq!(
        read(&d.path().join("s.log.2")),
        b"earlier session, older rotated"
    );
}
