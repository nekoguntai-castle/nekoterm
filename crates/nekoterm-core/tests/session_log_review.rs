//! Regression tests for the review of the logger: runaway escape strings, 8-bit C1 bytes,
//! file safety (permissions, hard links, FIFOs, planted rotation targets), non-blocking drop,
//! timestamps at arrival.

use nekoterm_core::log::{LogConfig, SessionLog};
use std::time::{Duration, Instant};

fn dir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn read(p: &std::path::Path) -> Vec<u8> {
    std::fs::read(p).unwrap_or_default()
}

/// Poll a file until `pred` holds for its content (the writer thread is asynchronous).
fn wait_for(p: &std::path::Path, pred: impl Fn(&[u8]) -> bool) -> bool {
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(5) {
        if pred(&read(p)) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

#[test]
fn an_unterminated_osc_does_not_swallow_the_rest_of_the_session() {
    let d = dir();
    let p = d.path().join("osc.log");
    let log = SessionLog::open(LogConfig::new(&p).text()).unwrap();
    log.output(b"before\r\n\x1b]0;a title that never ends ");
    for _ in 0..200 {
        log.output(&[b'x'; 1024]);
    }
    log.output(b"\r\nafter the runaway string\r\n");
    let st = log.finish();
    let text = String::from_utf8(read(&p)).unwrap();
    assert!(text.starts_with("before\n"), "{text:.60}");
    assert!(
        text.contains("after the runaway string\n"),
        "the session after the string vanished from the log"
    );
    assert_eq!(st.overlong_sequences, 1);
    assert!(
        text.contains("[nekoterm-log: 1 escape sequence(s) longer than the limit were abandoned]")
    );
}

#[test]
fn a_dropped_chunk_that_held_the_terminator_does_not_hide_what_follows() {
    let d = dir();
    let p = d.path().join("drop.log");
    // The writer is slow and the queue tiny: the second chunk (which carries the BEL that ends
    // the title) is dropped.
    let mut cfg = LogConfig::new(&p)
        .text()
        .debug_stall(Duration::from_millis(150));
    cfg.queue_bytes = 100;
    let log = SessionLog::open(cfg).unwrap();
    log.output(b"start \x1b]0;a title ");
    std::thread::sleep(Duration::from_millis(40)); // the writer has taken the chunk and is stalling
    log.output(&[b'x'; 300]); // over the cap: dropped
    log.output(b"\x07dropped terminator");
    std::thread::sleep(Duration::from_millis(10));
    log.output(b"visible line\r\n");
    let st = log.finish();
    assert!(st.dropped_chunks >= 1, "{st:?}");
    let text = String::from_utf8(read(&p)).unwrap();
    assert!(
        text.contains("visible line"),
        "the drop marker must reset the escape parser: {text:?}"
    );
    assert!(text.contains("bytes dropped"));
}

#[test]
fn text_logs_contain_no_raw_c1_bytes_no_escapes_and_no_control_characters() {
    let d = dir();
    let p = d.path().join("c1.log");
    let log = SessionLog::open(LogConfig::new(&p).text()).unwrap();
    log.output(b"a\x9b31mb\r\n");
    log.output(b"\x80\x8d\x90\x9d\x9f ok \xc3\xa9 \xff\xfe\r\n");
    log.finish();
    let text = String::from_utf8(read(&p)).expect("a text log is valid UTF-8");
    assert_eq!(text.lines().next(), Some("a\u{fffd}31mb"));
    assert!(text.contains('\u{e9}'), "valid UTF-8 survives");
    for c in text.chars() {
        assert!(
            !c.is_control() || c == '\n' || c == '\t',
            "control character U+{:04X} in {text:?}",
            c as u32
        );
    }
}

#[test]
fn random_bytes_in_a_text_log_always_give_clean_utf8() {
    let d = dir();
    let p = d.path().join("rand.log");
    let log = SessionLog::open(LogConfig::new(&p).text()).unwrap();
    let mut x = 0x2545_F491u32;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x
    };
    for _ in 0..500 {
        let n = (next() % 300) as usize;
        let chunk: Vec<u8> = (0..n)
            .map(|_| {
                if next() % 4 == 0 {
                    0x80 + (next() % 0x20) as u8
                } else if next() % 9 == 0 {
                    0x1b
                } else {
                    next() as u8
                }
            })
            .collect();
        log.output(&chunk);
    }
    log.finish();
    let text = String::from_utf8(read(&p)).expect("valid UTF-8");
    for c in text.chars() {
        assert!(
            !c.is_control() || c == '\n' || c == '\t',
            "U+{:04X}",
            c as u32
        );
        assert!(!('\u{80}'..='\u{9f}').contains(&c));
    }
}

#[cfg(unix)]
#[test]
fn an_existing_world_readable_log_becomes_private() {
    use std::os::unix::fs::PermissionsExt;
    let d = dir();
    let p = d.path().join("old.log");
    std::fs::write(&p, b"earlier session\n").unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
    let log = SessionLog::open(LogConfig::new(&p)).unwrap();
    log.output(b"more");
    log.finish();
    assert_eq!(
        std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(read(&p), b"earlier session\nmore");
}

#[cfg(unix)]
#[test]
fn a_planted_hard_link_fifo_or_directory_is_refused() {
    let d = dir();
    let victim = d.path().join("victim");
    std::fs::write(&victim, b"precious").unwrap();
    let link = d.path().join("session.log");
    std::fs::hard_link(&victim, &link).unwrap();
    assert!(
        SessionLog::open(LogConfig::new(&link)).is_err(),
        "must not append through a second name of somebody's file"
    );
    assert_eq!(read(&victim), b"precious");
    // A FIFO must neither block the open nor be written to.
    let fifo = d.path().join("fifo.log");
    let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    // SAFETY: mkfifo with a valid NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let t0 = Instant::now();
    assert!(SessionLog::open(LogConfig::new(&fifo)).is_err());
    assert!(t0.elapsed() < Duration::from_secs(1));
    assert!(SessionLog::open(LogConfig::new(d.path())).is_err());
}

#[cfg(unix)]
#[test]
fn rotation_never_deletes_or_replaces_files_it_did_not_create() {
    use std::os::unix::fs::symlink;
    // A rotated name that is a hard link to somebody's file.
    let d = dir();
    let p = d.path().join("rot.log");
    let victim = d.path().join("victim");
    std::fs::write(&victim, b"precious").unwrap();
    std::fs::hard_link(&victim, d.path().join("rot.log.1")).unwrap();
    let log = SessionLog::open(LogConfig::new(&p).rotate(100, 1)).unwrap();
    for _ in 0..5 {
        log.output(&[b'z'; 60]);
    }
    // The logger has stopped: later output is dropped and counted.
    std::thread::sleep(Duration::from_millis(300));
    log.output(b"after the stop");
    let st = log.finish();
    assert!(st.dropped_chunks >= 1, "{st:?}");
    assert!(
        st.error
            .as_deref()
            .is_some_and(|e| e.contains("refusing to rotate")),
        "{st:?}"
    );
    assert_eq!(read(&victim), b"precious");
    assert_eq!(read(&d.path().join("rot.log.1")), b"precious");

    // The same with a symbolic link: the target and the link both stay.
    let d = dir();
    let p = d.path().join("rot.log");
    let target = d.path().join("target");
    std::fs::write(&target, b"target data").unwrap();
    symlink(&target, d.path().join("rot.log.1")).unwrap();
    let log = SessionLog::open(LogConfig::new(&p).rotate(100, 1)).unwrap();
    for _ in 0..5 {
        log.output(&[b'z'; 60]);
    }
    // The logger has stopped: later output is dropped and counted.
    std::thread::sleep(Duration::from_millis(300));
    log.output(b"after the stop");
    let st = log.finish();
    assert!(st.dropped_chunks >= 1, "{st:?}");
    assert!(st.error.is_some(), "{st:?}");
    assert_eq!(read(&target), b"target data");
    assert!(
        std::fs::symlink_metadata(d.path().join("rot.log.1"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[test]
fn dropping_the_log_does_not_wait_for_a_hung_disk() {
    let d = dir();
    let p = d.path().join("hung.log");
    let log = SessionLog::open(
        LogConfig::new(&p)
            .text()
            .debug_stall(Duration::from_secs(1)),
    )
    .unwrap();
    log.output(b"line\r\n");
    log.output(b"another\r\n");
    let t0 = Instant::now();
    drop(log);
    assert!(
        t0.elapsed() < Duration::from_millis(200),
        "drop blocked for {:?}",
        t0.elapsed()
    );
    // The data still gets written, by the detached thread.
    assert!(wait_for(&p, |c| c == b"line\nanother\n"), "{:?}", read(&p));
}

#[test]
fn finish_timeout_gives_up_on_a_hung_disk_and_finish_waits() {
    let d = dir();
    let p = d.path().join("hung2.log");
    let log =
        SessionLog::open(LogConfig::new(&p).debug_stall(Duration::from_millis(1200))).unwrap();
    log.output(b"data");
    let t0 = Instant::now();
    let (_stats, finished) = log.finish_timeout(Duration::from_millis(150));
    assert!(!finished);
    assert!(
        t0.elapsed() < Duration::from_millis(600),
        "{:?}",
        t0.elapsed()
    );
    let log = SessionLog::open(LogConfig::new(d.path().join("ok.log"))).unwrap();
    log.output(b"data");
    let (stats, finished) = log.finish_timeout(Duration::from_secs(5));
    assert!(finished);
    assert_eq!(stats.bytes_written, 4);
}

fn ms_of_day(ts: &str) -> u64 {
    // "[YYYY-MM-DD HH:MM:SS.mmmZ] ..."
    let h: u64 = ts[12..14].parse().unwrap();
    let m: u64 = ts[15..17].parse().unwrap();
    let s: u64 = ts[18..20].parse().unwrap();
    let ms: u64 = ts[21..24].parse().unwrap();
    ((h * 60 + m) * 60 + s) * 1000 + ms
}

fn now_ms_of_day() -> u64 {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    (d.as_secs() % 86_400) * 1000 + u64::from(d.subsec_millis())
}

#[test]
fn timestamps_are_taken_when_the_data_arrives_not_when_the_writer_gets_to_it() {
    let d = dir();
    let p = d.path().join("ts.log");
    let log = SessionLog::open(
        LogConfig::new(&p)
            .text()
            .timestamps()
            .debug_stall(Duration::from_millis(700)),
    )
    .unwrap();
    let t_push = now_ms_of_day();
    log.output(b"early line\r\n");
    log.finish();
    let text = String::from_utf8(read(&p)).unwrap();
    let stamped = ms_of_day(&text);
    let late = (stamped + 86_400_000 - t_push) % 86_400_000;
    assert!(
        late < 300,
        "the line was stamped {late} ms after it arrived (the writer was stalled for 700 ms)"
    );
}

#[test]
fn a_line_continued_after_rotation_starts_the_new_file_with_its_timestamp() {
    let d = dir();
    let p = d.path().join("cont.log");
    let log = SessionLog::open(LogConfig::new(&p).text().timestamps().rotate(60, 2)).unwrap();
    log.output(b"login: ");
    // The idle flush writes the partial line (timestamp included) into the first file.
    assert!(wait_for(&p, |c| c.ends_with(b"login: ")));
    log.output(b"alice and a good deal more text\r\n");
    let st = log.finish();
    assert!(st.rotations >= 1, "{st:?}");
    let new = String::from_utf8(read(&p)).unwrap();
    assert!(
        new.starts_with('[') && new.contains("alice"),
        "the continuation lost its timestamp: {new:?}"
    );
}

#[test]
fn session_events_are_logged_as_output_and_local_echo_is_not() {
    use bytes::Bytes;
    use nekoterm_core::stream::{Notice, NoticeKind, SessionEnd, SessionEvent, StateChange};
    let d = dir();
    let p = d.path().join("ev.log");
    let log = SessionLog::open(LogConfig::new(&p)).unwrap();
    log.event(&SessionEvent::Data(Bytes::from_static(
        b"device says hi\r\n",
    )));
    log.event(&SessionEvent::Echo(Bytes::from_static(b"typed-secret")));
    log.event(&SessionEvent::Notice(Notice {
        kind: NoticeKind::LinkDown,
        text: "x".into(),
    }));
    log.event(&SessionEvent::StateChanged(StateChange::LinkDown));
    log.event(&SessionEvent::End(SessionEnd::ClosedLocally));
    log.finish();
    assert_eq!(read(&p), b"device says hi\r\n");
}
