//! Session-log rotation while another program holds a log file open without delete sharing
//! (an editor, a viewer, an indexer). Windows only: elsewhere an open file can be renamed.

use nekoterm_core::log::{LogConfig, LogStats, SessionLog};
use std::fs::{File, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const CHUNK: usize = 100;
const LIMIT: u64 = 300;

/// Open for reading and writing, but without `FILE_SHARE_DELETE`: the file can then not be
/// renamed or deleted while this handle lives.
fn hold(p: &Path) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(1 | 2) // FILE_SHARE_READ | FILE_SHARE_WRITE
        .open(p)
        .unwrap()
}

fn numbered(p: &Path, n: usize) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(format!(".{n}"));
    PathBuf::from(s)
}

fn chunk(i: usize) -> Vec<u8> {
    // One distinct, recognisable run of bytes per chunk.
    let mut v = format!("<{i:03}>").into_bytes();
    v.resize(CHUNK, b'a' + (i % 26) as u8);
    v
}

fn all_text(p: &Path, keep: usize) -> Vec<u8> {
    let mut v = std::fs::read(p).unwrap_or_default();
    for n in 1..=keep + 1 {
        v.extend(std::fs::read(numbered(p, n)).unwrap_or_default());
    }
    v
}

fn count_present(all: &[u8], range: std::ops::Range<usize>) -> usize {
    range
        .filter(|&i| all.windows(CHUNK).any(|w| w == chunk(i).as_slice()))
        .count()
}

fn wait_written(log: &SessionLog, bytes: u64) -> LogStats {
    let t0 = Instant::now();
    loop {
        let st = log.stats();
        if st.bytes_written >= bytes || t0.elapsed() > Duration::from_secs(10) {
            return st;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Wait until every chunk in `range` is on disk. The logger buffers its writes and flushes them
/// within a second of going idle, so `bytes_written` can run ahead of what the files hold.
fn wait_on_disk(p: &Path, keep: usize, range: std::ops::Range<usize>) -> usize {
    let t0 = Instant::now();
    loop {
        let n = count_present(&all_text(p, keep), range.clone());
        if n == range.len() || t0.elapsed() > Duration::from_secs(10) {
            return n;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// No gap: a numbered file exists only if every lower number does.
fn assert_no_gap(p: &Path, keep: usize) {
    let mut missing = false;
    for n in 1..=keep {
        let there = numbered(p, n).exists();
        assert!(
            !(missing && there),
            "gap before {}",
            numbered(p, n).display()
        );
        missing |= !there;
    }
    assert!(!numbered(p, keep + 1).exists(), "more files than keep");
}

fn held_while_logging(hold_current: bool) {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("held.log");
    let keep = 2;
    let log = SessionLog::open(LogConfig::new(&p).rotate(LIMIT, keep)).unwrap();
    let mut sent = 0;
    // Enough to create name.log.1 and name.log.2 normally.
    for _ in 0..8 {
        log.output(&chunk(sent));
        sent += 1;
    }
    let st = wait_written(&log, sent as u64 * CHUNK as u64);
    assert!(
        st.rotations >= 2 && st.error.is_none() && st.rotation_error.is_none(),
        "{st:?}"
    );
    assert!(numbered(&p, 1).exists() && numbered(&p, 2).exists());
    let rotations_before = st.rotations;

    // A program opens the file without delete sharing; logging goes on past several limits.
    let holder = hold(&if hold_current {
        p.clone()
    } else {
        numbered(&p, 1)
    });
    let first_held = sent;
    for _ in 0..12 {
        log.output(&chunk(sent));
        sent += 1;
    }
    let st = wait_written(&log, sent as u64 * CHUNK as u64);
    assert_eq!(st.dropped_bytes, 0, "{st:?}");
    assert!(
        st.rotation_error.is_some() && st.error.is_none(),
        "the failure must be visible: {st:?}"
    );
    assert_eq!(st.rotations, rotations_before, "{st:?}");
    assert_no_gap(&p, keep);
    assert!(numbered(&p, 1).exists(), "name.log.1 vanished");
    // Nothing logged while held is lost: it all reaches the files.
    assert_eq!(wait_on_disk(&p, keep, first_held..sent), sent - first_held);

    // Released: rotation resumes on a later write.
    drop(holder);
    std::thread::sleep(Duration::from_millis(1200));
    let resumed_from = sent;
    for _ in 0..6 {
        log.output(&chunk(sent));
        sent += 1;
    }
    let st = wait_written(&log, sent as u64 * CHUNK as u64);
    assert!(st.rotations > rotations_before, "{st:?}");
    assert!(st.rotation_error.is_none() && st.error.is_none(), "{st:?}");
    let st = log.finish();
    assert_eq!(st.dropped_bytes, 0, "{st:?}");
    assert_no_gap(&p, keep);
    assert!(numbered(&p, 1).exists());
    let all = all_text(&p, keep);
    // The newest chunks are all kept, and the current file is back under the limit.
    assert_eq!(count_present(&all, resumed_from..sent), sent - resumed_from);
    assert!(std::fs::metadata(&p).unwrap().len() <= LIMIT);
}

#[test]
fn a_holder_on_the_current_file_loses_nothing_and_rotation_resumes() {
    held_while_logging(true);
}

#[test]
fn a_holder_on_a_rotated_file_loses_nothing_and_rotation_resumes() {
    held_while_logging(false);
}

#[test]
fn a_holder_with_delete_sharing_does_not_disturb_rotation() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("shared.log");
    let log = SessionLog::open(LogConfig::new(&p).rotate(LIMIT, 2)).unwrap();
    for i in 0..4 {
        log.output(&chunk(i));
    }
    wait_written(&log, 4 * CHUNK as u64);
    let _holder = File::open(numbered(&p, 1)).unwrap(); // std opens with delete sharing
    for i in 4..12 {
        log.output(&chunk(i));
    }
    let st = log.finish();
    assert!(
        st.error.is_none() && st.rotation_error.is_none() && st.rotations >= 3,
        "{st:?}"
    );
    assert_no_gap(&p, 2);
}
