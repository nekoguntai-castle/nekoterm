//! Session logs: unique names per session, folders, opening off the caller's thread, markers.

use nekoterm_core::log::{LogConfig, LogState, SessionLog};
use std::time::{Duration, Instant};

fn dir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn read(p: &std::path::Path) -> Vec<u8> {
    std::fs::read(p).unwrap_or_default()
}

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for {what}");
}

#[test]
fn unique_logs_never_share_a_file_and_never_append_to_an_old_one() {
    let d = dir();
    let p = d.path().join("2026-11-26_local.log");
    std::fs::write(&p, "an earlier run\n").unwrap();
    let cfg = || LogConfig::new(&p).text().unique();
    let a = SessionLog::open_background(cfg());
    let b = SessionLog::open_background(cfg());
    a.output(b"from a\n");
    b.output(b"from b\n");
    wait_until("both open", || {
        a.state() == LogState::Running && b.state() == LogState::Running
    });
    let (pa, pb) = (a.path(), b.path());
    assert_ne!(pa, pb);
    assert_ne!(pa, p);
    assert_ne!(pb, p);
    a.finish();
    b.finish();
    assert_eq!(read(&p), b"an earlier run\n", "the old file is untouched");
    assert_eq!(read(&pa), b"from a\n");
    assert_eq!(read(&pb), b"from b\n");
    let name = pa.file_name().unwrap().to_string_lossy().into_owned();
    assert!(
        name.starts_with("2026-11-26_local-") && name.ends_with(".log"),
        "{name}"
    );
}

#[test]
fn the_planned_name_is_used_when_it_is_free() {
    let d = dir();
    let p = d.path().join("free.log");
    let l = SessionLog::open_background(LogConfig::new(&p).unique());
    l.output(b"x");
    wait_until("open", || l.state() == LogState::Running);
    assert_eq!(l.path(), p);
    l.finish();
}

#[test]
fn rotation_of_one_session_does_not_touch_the_other_sessions_file() {
    let d = dir();
    let p = d.path().join("shared.log");
    let cfg = || LogConfig::new(&p).unique().rotate(2000, 2);
    let a = SessionLog::open_background(cfg());
    let b = SessionLog::open_background(cfg());
    b.output(b"b-first\n");
    for _ in 0..40 {
        a.output(&[b'a'; 100]);
    }
    a.output(b"a-last\n");
    b.output(b"b-after-a-rotated\n");
    wait_until("both open", || {
        a.state() == LogState::Running && b.state() == LogState::Running
    });
    let (pa, pb) = (a.path(), b.path());
    let sa = a.finish();
    let sb = b.finish();
    assert!(sa.rotations >= 1, "a rotated: {sa:?}");
    assert_eq!(sb.rotations, 0);
    assert_eq!(sb.error, None);
    assert_eq!(read(&pb), b"b-first\nb-after-a-rotated\n");
    assert!(read(&pa).ends_with(b"a-last\n"));
}

#[cfg(unix)]
#[test]
fn only_a_folder_made_by_the_log_is_restricted() {
    use std::os::unix::fs::PermissionsExt;
    let d = dir();
    // An existing folder keeps its permissions, however open they are.
    let existing = d.path().join("shared");
    std::fs::create_dir(&existing).unwrap();
    std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o755)).unwrap();
    let l = SessionLog::open(LogConfig::new(existing.join("a.log")).create_dir()).unwrap();
    l.finish();
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        mode(&existing),
        0o755,
        "an existing folder is left as it is"
    );
    assert_eq!(mode(&existing.join("a.log")), 0o600, "the file is private");
    // A folder the log creates is private.
    let made = d.path().join("outer/inner");
    let l = SessionLog::open(LogConfig::new(made.join("b.log")).create_dir()).unwrap();
    l.finish();
    assert_eq!(mode(&made), 0o700);
    assert!(nekoterm_core::platform::dir_is_shared(&existing));
    assert!(!nekoterm_core::platform::dir_is_shared(&made));
}

#[test]
fn a_hung_open_does_not_block_the_caller_and_loses_no_output() {
    let d = dir();
    let p = d.path().join("slow.log");
    let t = Instant::now();
    let l = SessionLog::open_background(
        LogConfig::new(&p)
            .text()
            .unique()
            .debug_open_stall(Duration::from_millis(800)),
    );
    for i in 0..100 {
        l.output(format!("line {i}\n").as_bytes());
    }
    assert!(
        t.elapsed() < Duration::from_millis(300),
        "open_background and output() return at once, took {:?}",
        t.elapsed()
    );
    assert_eq!(l.state(), LogState::Opening);
    l.finish();
    let got = String::from_utf8(read(&p)).unwrap();
    assert!(
        got.starts_with("line 0\n") && got.ends_with("line 99\n"),
        "{got}"
    );
    assert_eq!(got.lines().count(), 100);
}

#[test]
fn a_failed_open_reports_the_reason_drops_what_was_queued_and_stays_failed() {
    let d = dir();
    let p = d.path().join("no/such/folder/x.log");
    let l = SessionLog::open_background(
        LogConfig::new(&p)
            .unique()
            .debug_open_stall(Duration::from_millis(200)),
    );
    l.output(&vec![b'x'; 5000]);
    wait_until("failure", || matches!(l.state(), LogState::Failed(_)));
    let LogState::Failed(why) = l.state() else {
        unreachable!()
    };
    assert!(!why.is_empty());
    l.output(b"later");
    let st = l.stats();
    assert!(st.dropped_bytes >= 5000, "{st:?}");
}

#[test]
fn notes_are_lines_of_their_own_in_order() {
    let d = dir();
    let p = d.path().join("n.log");
    let l = SessionLog::open(LogConfig::new(&p).text().log_input()).unwrap();
    assert!(l.logs_input());
    l.input(b"ls\n");
    l.note("[input not logged: echo off]");
    l.output(b"Password: ");
    l.note("[input not logged: echo off]");
    l.output(b"\nok\n");
    l.finish();
    assert_eq!(
        String::from_utf8(read(&p)).unwrap(),
        "ls\n[input not logged: echo off]\nPassword: \n[input not logged: echo off]\n\nok\n"
    );
}

#[test]
fn many_sessions_with_one_planned_name_rotate_without_failing_each_other() {
    // Rotation briefly leaves the planned name free (between moving the file aside and creating
    // the new one); a session that opens in that gap must not take it from the one rotating.
    let d = dir();
    let p = d.path().join("shared.log");
    let cfg = || LogConfig::new(&p).unique().rotate(300, 2);
    for round in 0..40 {
        let logs: Vec<SessionLog> = (0..8).map(|_| SessionLog::open_background(cfg())).collect();
        for chunk in 0..10 {
            for (i, l) in logs.iter().enumerate() {
                l.output(
                    format!(
                        "round {round} session {i} chunk {chunk} {}\n",
                        "x".repeat(80)
                    )
                    .as_bytes(),
                );
            }
        }
        for l in logs {
            let s = l.finish();
            assert_eq!(s.error, None, "round {round}: {s:?}");
        }
    }
}
