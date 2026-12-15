//! More `DirSink` regressions from the second review: names changed by sanitising, `Collision::Ask`,
//! the no-replace fallback where hard links fail, cleanup that only touches what the sink created,
//! leftover temporary files.

use nekoterm_core::inband::*;
use std::fs;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

fn names(d: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(d)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

fn receive(s: &mut DirSink, meta: &FileMeta, data: &[u8]) -> Option<String> {
    match s.open(meta).unwrap() {
        SinkOpen::Skip => None,
        SinkOpen::Fresh => {
            s.write(data).unwrap();
            s.finish(true).unwrap()
        }
    }
}

fn changed(name: &str) -> FileMeta {
    FileMeta {
        name_changed: true,
        ..FileMeta::file(name, None)
    }
}

#[test]
fn overwrite_never_replaces_a_name_that_sanitising_changed() {
    let d = tempfile::tempdir().unwrap();
    fs::write(d.path().join("passwd"), b"USER").unwrap();
    // The remote announced `../../etc/passwd`: the sink only sees the leaf.
    let mut s = DirSink::new(d.path(), Collision::Overwrite);
    let got = receive(&mut s, &changed("passwd"), b"REMOTE").unwrap();
    assert_eq!(fs::read(d.path().join("passwd")).unwrap(), b"USER");
    assert_eq!(got, "passwd (1)");
    assert_eq!(fs::read(d.path().join(&got)).unwrap(), b"REMOTE");
    // A name the remote announced as it is may still be replaced, by explicit choice.
    let mut s = DirSink::new(d.path(), Collision::Overwrite);
    let got = receive(&mut s, &FileMeta::file("passwd", None), b"NEW").unwrap();
    assert_eq!(got, "passwd");
    assert_eq!(fs::read(d.path().join("passwd")).unwrap(), b"NEW");
}

#[test]
fn a_name_that_appears_during_an_overwrite_transfer_is_not_replaced() {
    let d = tempfile::tempdir().unwrap();
    let mut s = DirSink::new(d.path(), Collision::Overwrite);
    assert_eq!(
        s.open(&FileMeta::file("late", None)).unwrap(),
        SinkOpen::Fresh
    );
    s.write(b"remote").unwrap();
    fs::write(d.path().join("late"), b"USER").unwrap();
    let got = s.finish(true).unwrap().unwrap();
    assert_eq!(fs::read(d.path().join("late")).unwrap(), b"USER");
    assert_eq!(fs::read(d.path().join(got)).unwrap(), b"remote");
}

// ----- Collision::Ask --------------------------------------------------------------------------------------

fn asking(d: &Path, answer: Option<AskAnswer>) -> (DirSink, mpsc::Receiver<(String, Option<u64>)>) {
    let (tx, rx) = mpsc::channel();
    // A question nobody answers stays open (the UI holds it), it does not vanish.
    let open = std::sync::Mutex::new(Vec::new());
    let s = DirSink::new(d, Collision::Ask).on_ask(
        move |req: AskRequest| {
            let _ = tx.send((req.name.clone(), req.size));
            match answer {
                Some(a) => {
                    req.answer(a);
                }
                None => open.lock().unwrap().push(req),
            }
        },
        Duration::from_millis(300),
    );
    (s, rx)
}

#[test]
fn ask_asks_only_when_the_name_exists_and_follows_the_answer() {
    for answer in [AskAnswer::Overwrite, AskAnswer::Rename, AskAnswer::Skip] {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("f.txt"), b"OLD").unwrap();
        let (mut s, asked) = asking(d.path(), Some(answer));
        // Even a name that sanitising changed: under Ask the user sees it and decides.
        let mut meta = FileMeta::file("f.txt", Some(3));
        meta.name_changed = true;
        let got = receive(&mut s, &meta, b"NEW");
        let (name, size) = asked.try_recv().expect("the user was asked");
        assert_eq!((name.as_str(), size), ("f.txt", Some(3)));
        let kept = fs::read(d.path().join("f.txt")).unwrap();
        match answer {
            AskAnswer::Overwrite => {
                assert_eq!(got.as_deref(), Some("f.txt"));
                assert_eq!(kept, b"NEW");
            }
            AskAnswer::Rename => {
                assert_eq!(got.as_deref(), Some("f (1).txt"));
                assert_eq!(kept, b"OLD");
                assert_eq!(fs::read(d.path().join("f (1).txt")).unwrap(), b"NEW");
            }
            AskAnswer::Skip => {
                assert_eq!(got, None);
                assert_eq!(kept, b"OLD");
            }
        }
        // A free name is not asked about.
        let got = receive(&mut s, &FileMeta::file("free.txt", None), b"x");
        assert_eq!(got.as_deref(), Some("free.txt"));
        assert!(asked.try_recv().is_err());
    }
}

#[test]
fn ask_without_an_answer_or_without_a_handler_skips_the_file() {
    let d = tempfile::tempdir().unwrap();
    fs::write(d.path().join("f"), b"OLD").unwrap();
    let (mut s, asked) = asking(d.path(), None);
    let t = std::time::Instant::now();
    assert_eq!(s.open(&FileMeta::file("f", None)).unwrap(), SinkOpen::Skip);
    assert!(asked.try_recv().is_ok());
    assert!(t.elapsed() >= Duration::from_millis(250) && t.elapsed() < Duration::from_secs(3));
    let mut s = DirSink::new(d.path(), Collision::Ask);
    assert_eq!(s.open(&FileMeta::file("f", None)).unwrap(), SinkOpen::Skip);
    assert_eq!(fs::read(d.path().join("f")).unwrap(), b"OLD");
    assert_eq!(names(d.path()), ["f"]);
}

#[test]
fn ask_never_overwrites_a_file_of_the_same_batch_and_caps_the_name_it_shows() {
    let d = tempfile::tempdir().unwrap();
    let (mut s, asked) = asking(d.path(), Some(AskAnswer::Overwrite));
    receive(&mut s, &FileMeta::file("a.txt", None), b"one");
    let got = receive(&mut s, &FileMeta::file("a.txt", None), b"two").unwrap();
    assert_eq!(got, "a (1).txt");
    assert_eq!(fs::read(d.path().join("a.txt")).unwrap(), b"one");
    let (name, _) = asked.try_recv().unwrap();
    assert_eq!(name, "a.txt");
    let long = "x".repeat(200);
    fs::write(d.path().join(&long), b"o").unwrap();
    let _ = receive(&mut s, &FileMeta::file(long.clone(), None), b"n");
    let (shown, _) = asked.try_recv().unwrap();
    assert!(shown.chars().count() <= 201, "{}", shown.len());
}

// ----- the no-replace fallback ------------------------------------------------------------------------------

#[test]
fn where_hard_links_fail_the_no_replace_rename_publishes_and_never_replaces() {
    for coll in [Collision::Skip, Collision::Rename, Collision::Overwrite] {
        let d = tempfile::tempdir().unwrap();
        let mut s = DirSink::new(d.path(), coll).force_no_hard_links(true);
        // Plain publish.
        let got = receive(&mut s, &FileMeta::file("a.bin", None), b"data").unwrap();
        assert_eq!(got, "a.bin");
        assert_eq!(fs::read(d.path().join("a.bin")).unwrap(), b"data");
        assert_eq!(names(d.path()), ["a.bin"], "{coll:?}: no temp file left");
        // The name appears in the gap between open and finish.
        assert_eq!(
            s.open(&FileMeta::file("gap.bin", None)).unwrap(),
            SinkOpen::Fresh
        );
        s.write(b"remote").unwrap();
        fs::write(d.path().join("gap.bin"), b"USER").unwrap();
        let r = s.finish(true);
        assert_eq!(
            fs::read(d.path().join("gap.bin")).unwrap(),
            b"USER",
            "{coll:?}"
        );
        match coll {
            Collision::Rename | Collision::Overwrite => {
                let n = r.unwrap().unwrap();
                assert_eq!(n, "gap (1).bin", "{coll:?}");
                assert_eq!(fs::read(d.path().join(n)).unwrap(), b"remote");
            }
            _ => assert!(r.is_err(), "{coll:?}"),
        }
        assert!(
            list_leftover_temp_files(d.path()).unwrap().is_empty(),
            "{coll:?}"
        );
    }
}

// ----- cleanup -------------------------------------------------------------------------------------------------

/// The temporary file is removed only while it is still the file we created.
#[test]
fn a_cut_transfer_leaves_a_file_that_took_the_temporary_name_alone() {
    let d = tempfile::tempdir().unwrap();
    let mut s = DirSink::new(d.path(), Collision::Rename);
    assert_eq!(s.open(&FileMeta::file("f", None)).unwrap(), SinkOpen::Fresh);
    s.write(b"partial").unwrap();
    let tmp = list_leftover_temp_files(d.path()).unwrap().remove(0);
    fs::remove_file(&tmp).unwrap();
    fs::write(&tmp, b"SOMEONE ELSE").unwrap();
    s.finish(false).unwrap();
    assert_eq!(fs::read(&tmp).unwrap(), b"SOMEONE ELSE");
    // Dropping a sink with a file open behaves the same.
    let mut s = DirSink::new(d.path(), Collision::Rename);
    s.open(&FileMeta::file("g", None)).unwrap();
    let others: Vec<_> = list_leftover_temp_files(d.path())
        .unwrap()
        .into_iter()
        .filter(|p| *p != tmp)
        .collect();
    assert_eq!(others.len(), 1);
    fs::remove_file(&others[0]).unwrap();
    fs::write(&others[0], b"ALSO NOT OURS").unwrap();
    drop(s);
    assert_eq!(fs::read(&others[0]).unwrap(), b"ALSO NOT OURS");
}

#[test]
fn a_failed_tree_removes_the_empty_directories_it_created_and_a_finished_one_keeps_them() {
    for complete in [false, true] {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir(d.path().join("keep")).unwrap();
        let mut s = DirSink::new(d.path(), Collision::Rename).allow_directories(true);
        s.make_dir(&["top".into()]).unwrap();
        s.make_dir(&["top".into(), "empty".into()]).unwrap();
        let m = FileMeta {
            name: "f".into(),
            dir: vec!["top".into(), "full".into()],
            ..FileMeta::default()
        };
        assert_eq!(s.open(&m).unwrap(), SinkOpen::Fresh);
        s.write(b"x").unwrap();
        s.finish(true).unwrap();
        s.transfer_over(complete);
        if complete {
            assert!(d.path().join("top/empty").is_dir());
        } else {
            // The directory that holds a file stays, the empty one goes.
            assert!(!d.path().join("top/empty").exists());
            assert!(d.path().join("top/full/f").is_file());
        }
        assert!(d.path().join("keep").is_dir());
    }
    // Nothing but empty directories: all of them go.
    let d = tempfile::tempdir().unwrap();
    let mut s = DirSink::new(d.path(), Collision::Rename).allow_directories(true);
    s.make_dir(&["a".into()]).unwrap();
    s.make_dir(&["a".into(), "b".into()]).unwrap();
    s.transfer_over(false);
    assert!(names(d.path()).is_empty());
}

#[test]
fn leftover_temporary_files_are_listed_and_never_deleted() {
    let d = tempfile::tempdir().unwrap();
    let mut s = DirSink::new(d.path(), Collision::Rename);
    s.open(&FileMeta::file("f", None)).unwrap();
    fs::write(d.path().join("user.part"), b"mine").unwrap();
    fs::write(d.path().join(".nekoterm-recv-notours.txt"), b"mine").unwrap();
    let listed = list_leftover_temp_files(d.path()).unwrap();
    assert_eq!(listed.len(), 1);
    assert!(is_temp_name(
        &listed[0].file_name().unwrap().to_string_lossy()
    ));
    std::mem::forget(s);
    assert!(listed[0].exists(), "listing deletes nothing");
    assert_eq!(list_leftover_temp_files(d.path()).unwrap(), listed);
}

/// D-4: a question nobody answered is not asked again for the rest of the batch; each question
/// holds the driver for the whole timeout, so N colliding files would hold it N times.
#[test]
fn ask_after_an_unanswered_question_does_not_wait_again() {
    let d = tempfile::tempdir().unwrap();
    for n in ["a", "b", "c"] {
        fs::write(d.path().join(n), b"OLD").unwrap();
    }
    let (mut s, asked) = asking(d.path(), None);
    assert_eq!(s.open(&FileMeta::file("a", None)).unwrap(), SinkOpen::Skip);
    assert!(asked.try_recv().is_ok());
    let t = std::time::Instant::now();
    assert_eq!(s.open(&FileMeta::file("b", None)).unwrap(), SinkOpen::Skip);
    assert_eq!(s.open(&FileMeta::file("c", None)).unwrap(), SinkOpen::Skip);
    assert!(
        t.elapsed() < Duration::from_millis(150),
        "waited again: {:?}",
        t.elapsed()
    );
    assert!(asked.try_recv().is_err(), "asked again");
}

/// Make `p` look as if it was last written an hour ago (old enough to be a leftover).
fn age(p: &Path) {
    let old = std::time::SystemTime::now() - Duration::from_secs(3600);
    fs::OpenOptions::new()
        .write(true)
        .open(p)
        .unwrap()
        .set_modified(old)
        .unwrap();
}

#[test]
fn leftover_temporary_files_are_removed_only_when_they_are_ours() {
    let d = tempfile::tempdir().unwrap();
    let ours = d.path().join(".nekoterm-recv-00ff.part");
    fs::write(&ours, b"cut off").unwrap();
    age(&ours);
    fs::write(d.path().join("user.part"), b"mine").unwrap();
    // A directory with a temporary name is not a file of ours.
    fs::create_dir(d.path().join(".nekoterm-recv-dir.part")).unwrap();
    let other = tempfile::tempdir().unwrap();
    let elsewhere = other.path().join(".nekoterm-recv-x.part");
    fs::write(&elsewhere, b"not in this folder").unwrap();
    age(&elsewhere);
    let mut list = list_removable_leftovers(d.path()).unwrap();
    assert_eq!(list, vec![ours.clone()]);
    list.push(d.path().join("user.part"));
    list.push(d.path().join(".nekoterm-recv-dir.part"));
    list.push(elsewhere.clone());
    let r = remove_leftover_temp_files(d.path(), &list);
    assert_eq!(
        r,
        LeftoverRemoval {
            removed: 1,
            gone: 0,
            kept: 3
        }
    );
    assert!(list_removable_leftovers(d.path()).unwrap().is_empty());
    assert!(d.path().join("user.part").exists());
    assert!(d.path().join(".nekoterm-recv-dir.part").is_dir());
    assert!(elsewhere.exists());
    // Gone already is not an error: it is counted apart from the files that were kept.
    assert_eq!(
        remove_leftover_temp_files(d.path(), &list[..1]),
        LeftoverRemoval {
            removed: 0,
            gone: 1,
            kept: 0
        }
    );
}

/// A transfer still running (here or in another pane or window of this process) writes a
/// temporary file that looks exactly like a leftover: it must be neither offered nor removed.
#[test]
fn a_live_temporary_file_is_neither_listed_nor_removed() {
    let d = tempfile::tempdir().unwrap();
    let mut s = DirSink::new(d.path(), Collision::Rename);
    assert_eq!(s.open(&FileMeta::file("f", None)).unwrap(), SinkOpen::Fresh);
    s.write(b"partial").unwrap();
    let tmp = list_leftover_temp_files(d.path()).unwrap().remove(0);
    let name = tmp.file_name().unwrap().to_string_lossy().into_owned();
    age(&tmp);
    assert!(is_live_temp_name(&name));
    assert!(list_removable_leftovers(d.path()).unwrap().is_empty());
    let r = remove_leftover_temp_files(d.path(), std::slice::from_ref(&tmp));
    assert_eq!(
        r,
        LeftoverRemoval {
            removed: 0,
            gone: 0,
            kept: 1
        }
    );
    assert!(tmp.exists(), "the running transfer's file is still there");
    // A second sink in the same folder (another pane) does not make it removable either.
    let mut s2 = DirSink::new(d.path(), Collision::Rename);
    s2.open(&FileMeta::file("g", None)).unwrap();
    assert!(list_removable_leftovers(d.path()).unwrap().is_empty());
    // Once the transfers end, the registration ends with them.
    s.finish(true).unwrap();
    assert!(!is_live_temp_name(&name));
    drop(s2);
    assert_eq!(fs::read(d.path().join("f")).unwrap(), b"partial");
}

/// Another process may be receiving into a file this process knows nothing about: a temporary
/// file written to in the last ten minutes is left alone, and is checked again at removal time.
#[test]
fn a_recent_temporary_file_is_skipped_until_it_is_old_enough() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join(".nekoterm-recv-abcd.part");
    fs::write(&p, b"another process is writing").unwrap();
    assert!(list_removable_leftovers(d.path()).unwrap().is_empty());
    assert_eq!(
        list_leftover_temp_files(d.path()).unwrap(),
        vec![p.clone()],
        "the plain list still shows every temporary name"
    );
    // A list read when it was old, a write since: removal checks again.
    assert_eq!(
        remove_leftover_temp_files(d.path(), std::slice::from_ref(&p)),
        LeftoverRemoval {
            removed: 0,
            gone: 0,
            kept: 1
        }
    );
    assert!(p.exists());
    age(&p);
    assert_eq!(list_removable_leftovers(d.path()).unwrap(), vec![p.clone()]);
    // The pure rule.
    let now = std::time::SystemTime::now();
    assert!(!old_enough_for_leftover(None, now));
    assert!(!old_enough_for_leftover(
        Some(now + Duration::from_secs(60)),
        now
    ));
    assert!(!old_enough_for_leftover(
        Some(now - LEFTOVER_MIN_AGE + Duration::from_secs(1)),
        now
    ));
    assert!(old_enough_for_leftover(Some(now - LEFTOVER_MIN_AGE), now));
}
