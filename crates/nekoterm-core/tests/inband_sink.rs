//! Regression tests for `DirSink` (the filesystem sink), from an independent review: a received
//! file must never touch a file that was already there, whatever its name; there is no receive-side
//! resume; hidden names and directories are refused unless the caller opts in; a received tree
//! never merges into an existing directory.
#![cfg(feature = "inband")]

use nekoterm_core::inband::*;
use std::fs;
use std::path::Path;

const COLLISIONS: [Collision; 3] = [Collision::Skip, Collision::Rename, Collision::Overwrite];

fn names(d: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(d)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

fn receive(s: &mut DirSink, meta: &FileMeta, data: &[u8], complete: bool) -> Option<String> {
    match s.open(meta).unwrap() {
        SinkOpen::Skip => None,
        SinkOpen::Fresh => {
            s.write(data).unwrap();
            s.finish(complete).unwrap()
        }
    }
}

/// A user's unrelated file whose name ends in `.part` (an in-progress download of another tool).
#[test]
fn an_existing_part_file_is_never_truncated_appended_to_or_removed() {
    for coll in COLLISIONS {
        for complete in [true, false] {
            let d = tempfile::tempdir().unwrap();
            fs::write(d.path().join("thesis.pdf.part"), b"PRECIOUS USER DATA").unwrap();
            let mut s = DirSink::new(d.path(), coll);
            receive(
                &mut s,
                &FileMeta::file("thesis.pdf", Some(3)),
                b"abc",
                complete,
            );
            assert_eq!(
                fs::read(d.path().join("thesis.pdf.part")).unwrap(),
                b"PRECIOUS USER DATA",
                "{coll:?} complete={complete}"
            );
            if complete {
                assert_eq!(fs::read(d.path().join("thesis.pdf")).unwrap(), b"abc");
            }
        }
    }
}

#[test]
fn a_receive_never_resumes_from_a_file_that_is_there() {
    let d = tempfile::tempdir().unwrap();
    fs::write(d.path().join("x.part"), b"USER").unwrap();
    fs::write(d.path().join("x"), b"OLDER").unwrap();
    let mut s = DirSink::new(d.path(), Collision::Rename);
    let r = s.open(&FileMeta::file("x", Some(1_000_000))).unwrap();
    assert_eq!(r, SinkOpen::Fresh);
    s.write(b"REMOTE").unwrap();
    assert_eq!(s.finish(true).unwrap().as_deref(), Some("x (1)"));
    assert_eq!(fs::read(d.path().join("x (1)")).unwrap(), b"REMOTE");
    assert_eq!(fs::read(d.path().join("x")).unwrap(), b"OLDER");
    assert_eq!(fs::read(d.path().join("x.part")).unwrap(), b"USER");
}

#[test]
fn the_temporary_file_has_a_name_only_we_use_and_is_gone_after_cancel_or_drop() {
    let d = tempfile::tempdir().unwrap();
    let mut s = DirSink::new(d.path(), Collision::Rename);
    assert_eq!(
        s.open(&FileMeta::file("a.bin", None)).unwrap(),
        SinkOpen::Fresh
    );
    s.write(b"half").unwrap();
    let during = names(d.path());
    assert_eq!(during.len(), 1);
    assert!(is_temp_name(&during[0]), "{during:?}");
    assert!(!during[0].contains("a.bin"));
    assert_eq!(s.finish(false).unwrap(), None);
    assert!(names(d.path()).is_empty(), "{:?}", names(d.path()));
    // Dropped in the middle of a file: removed too.
    s.open(&FileMeta::file("b.bin", None)).unwrap();
    s.write(b"x").unwrap();
    drop(s);
    assert!(names(d.path()).is_empty());
}

#[test]
fn a_name_that_appears_while_receiving_is_never_replaced() {
    for coll in [Collision::Skip, Collision::Rename] {
        let d = tempfile::tempdir().unwrap();
        let mut s = DirSink::new(d.path(), coll);
        s.open(&FileMeta::file("race", None)).unwrap();
        s.write(b"remote").unwrap();
        fs::write(d.path().join("race"), b"user").unwrap();
        let r = s.finish(true);
        assert_eq!(fs::read(d.path().join("race")).unwrap(), b"user");
        match coll {
            Collision::Rename => {
                assert_eq!(r.unwrap().as_deref(), Some("race (1)"));
                assert_eq!(fs::read(d.path().join("race (1)")).unwrap(), b"remote");
            }
            _ => assert!(r.is_err()),
        }
        // No temporary file is left either way.
        assert!(
            names(d.path()).iter().all(|n| !is_temp_name(n)),
            "{:?}",
            names(d.path())
        );
    }
}

#[test]
fn skip_and_overwrite_decide_by_choice_only() {
    let d = tempfile::tempdir().unwrap();
    fs::write(d.path().join("f"), b"old").unwrap();
    let mut s = DirSink::new(d.path(), Collision::Skip);
    assert_eq!(s.open(&FileMeta::file("f", None)).unwrap(), SinkOpen::Skip);
    assert_eq!(fs::read(d.path().join("f")).unwrap(), b"old");
    let mut s = DirSink::new(d.path(), Collision::Overwrite);
    assert_eq!(
        receive(&mut s, &FileMeta::file("f", None), b"new", true).as_deref(),
        Some("f")
    );
    assert_eq!(fs::read(d.path().join("f")).unwrap(), b"new");
    assert_eq!(names(d.path()), ["f"]);
}

#[test]
fn hidden_names_are_refused_by_default_and_prefixed_on_request() {
    let d = tempfile::tempdir().unwrap();
    let mut s = DirSink::new(d.path(), Collision::Rename);
    assert!(s.open(&FileMeta::file(".bashrc", None)).is_err());
    assert!(names(d.path()).is_empty());
    let mut s = DirSink::new(d.path(), Collision::Rename).hidden_names(HiddenNames::Prefix);
    assert_eq!(
        receive(&mut s, &FileMeta::file(".bashrc", None), b"x", true).as_deref(),
        Some("_.bashrc")
    );
    assert_eq!(names(d.path()), ["_.bashrc"]);
}

#[test]
fn directories_are_refused_unless_enabled() {
    let d = tempfile::tempdir().unwrap();
    let mut s = DirSink::new(d.path(), Collision::Rename);
    assert!(s.make_dir(&["tree".to_string()]).is_err());
    let mut m = FileMeta::file("f", None);
    m.dir = vec!["tree".into()];
    assert!(s.open(&m).is_err());
    assert!(names(d.path()).is_empty());
}

#[test]
fn a_received_tree_never_merges_into_an_existing_directory() {
    for coll in COLLISIONS {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir(d.path().join("tree")).unwrap();
        fs::write(d.path().join("tree/mine.txt"), b"mine").unwrap();
        let mut s = DirSink::new(d.path(), coll).allow_directories(true);
        let top = vec!["tree".to_string()];
        let r = s.make_dir(&top);
        let mut m = FileMeta::file("mine.txt", None);
        m.dir = top.clone();
        let o = if r.is_ok() { s.open(&m).ok() } else { None };
        if coll == Collision::Rename {
            assert!(r.is_ok());
            assert_eq!(o, Some(SinkOpen::Fresh));
            s.write(b"remote").unwrap();
            s.finish(true).unwrap();
            assert_eq!(
                fs::read(d.path().join("tree (1)/mine.txt")).unwrap(),
                b"remote"
            );
        } else {
            assert!(r.is_err(), "{coll:?}");
            assert!(o.is_none());
        }
        // The existing tree is exactly as it was.
        assert_eq!(fs::read(d.path().join("tree/mine.txt")).unwrap(), b"mine");
        assert_eq!(names(&d.path().join("tree")), ["mine.txt"]);
    }
}

#[test]
fn a_tree_into_a_fresh_name_and_nested_directories_work_when_enabled() {
    let d = tempfile::tempdir().unwrap();
    let mut s = DirSink::new(d.path(), Collision::Rename).allow_directories(true);
    s.make_dir(&["t".into()]).unwrap();
    s.make_dir(&["t".into(), "sub".into()]).unwrap();
    let mut m = FileMeta::file("f", None);
    m.dir = vec!["t".into(), "sub".into()];
    assert_eq!(receive(&mut s, &m, b"deep", true).as_deref(), Some("f"));
    assert_eq!(fs::read(d.path().join("t/sub/f")).unwrap(), b"deep");
}

#[test]
fn the_remote_modification_time_is_never_in_the_future() {
    // 4e12 s is far beyond any real clock; the huge values are past the range of `SystemTime`
    // on Windows (about the year 30828) and must not panic there.
    for claim in [4_000_000_000_000_i64, 1 << 40, i64::MAX, -5] {
        let d = tempfile::tempdir().unwrap();
        let mut s = DirSink::new(d.path(), Collision::Rename);
        let mut m = FileMeta::file("future", None);
        m.mtime = Some(claim);
        receive(&mut s, &m, b"x", true);
        let got = fs::metadata(d.path().join("future"))
            .unwrap()
            .modified()
            .unwrap();
        assert!(got <= std::time::SystemTime::now(), "{claim}");
        // Clamped to the present, not dropped: the time was set, and it is recent.
        let age = std::time::SystemTime::now()
            .duration_since(got)
            .unwrap_or_default();
        if claim >= 0 {
            assert!(age < std::time::Duration::from_secs(60), "{claim}: {age:?}");
        }
    }
}

// ----- second review: Overwrite never replaces what the remote could have chosen blindly -----------------

/// Two different remote names that sanitise to the same local name: under Overwrite the second
/// used to replace the first of the same batch silently.
#[test]
fn overwrite_never_replaces_a_file_of_the_same_batch() {
    let d = tempfile::tempdir().unwrap();
    let a = sanitize_name(b"report:v1").unwrap();
    let b = sanitize_name(b"report?v1").unwrap();
    assert_eq!(a, b);
    let mut s = DirSink::new(d.path(), Collision::Overwrite);
    let first = receive(&mut s, &FileMeta::file(a.clone(), None), b"first", true);
    let second = receive(&mut s, &FileMeta::file(b.clone(), None), b"second", true);
    assert_eq!(first.as_deref(), Some(a.as_str()));
    assert_ne!(
        second.as_deref(),
        Some(a.as_str()),
        "the name used is reported"
    );
    assert_eq!(fs::read(d.path().join(&a)).unwrap(), b"first");
    assert_eq!(fs::read(d.path().join(second.unwrap())).unwrap(), b"second");
}

/// Names that differ only in case are one name on a case-insensitive filesystem: the batch
/// compares them case-folded, on every filesystem.
#[test]
fn the_batch_check_folds_case() {
    let d = tempfile::tempdir().unwrap();
    let mut s = DirSink::new(d.path(), Collision::Overwrite);
    receive(&mut s, &FileMeta::file("Notes.TXT", None), b"one", true);
    // Remove it: the name is free again, but it belongs to the batch.
    fs::remove_file(d.path().join("Notes.TXT")).unwrap();
    fs::write(d.path().join("notes.txt"), b"USER").unwrap();
    let got = receive(&mut s, &FileMeta::file("notes.txt", None), b"two", true);
    assert_eq!(got.as_deref(), Some("notes (1).txt"));
    assert_eq!(fs::read(d.path().join("notes.txt")).unwrap(), b"USER");
}

/// Prefix maps `.x` onto `_x`, which is an ordinary name a user may already have: nothing the
/// user saw is replaced under Overwrite.
#[test]
fn overwrite_never_replaces_a_file_through_the_hidden_name_prefix() {
    let d = tempfile::tempdir().unwrap();
    fs::write(d.path().join("_.profile"), b"USER").unwrap();
    let mut s = DirSink::new(d.path(), Collision::Overwrite).hidden_names(HiddenNames::Prefix);
    let got = receive(&mut s, &FileMeta::file(".profile", None), b"REMOTE", true);
    assert_eq!(fs::read(d.path().join("_.profile")).unwrap(), b"USER");
    let got = got.unwrap();
    assert_ne!(got, "_.profile");
    assert_eq!(fs::read(d.path().join(got)).unwrap(), b"REMOTE");
}
