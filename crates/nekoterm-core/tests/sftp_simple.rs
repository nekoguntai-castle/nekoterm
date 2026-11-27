#![cfg(all(feature = "ssh", unix))]
//! Regression tests of the simplification pass (the SFTP engine writes only temporary files and
//! publishes them by rename; there is no in-place mode and no `Resume` policy). Each test names
//! the bug it guards; the doc comment says what happened before. Scripted in-memory server.

mod common;
use common::scripted_sftp::*;
use nekoterm_core::ssh::sftp::*;
use std::time::Duration;

fn opts() -> TransferOptions {
    TransferOptions {
        name_rules: LocalNameRules::UNIX,
        progress_interval: Duration::from_millis(10),
        ..TransferOptions::default()
    }
}
fn pat(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| {
            (i as u8)
                .wrapping_mul(31)
                .wrapping_add(seed)
                .wrapping_add((i >> 8) as u8)
        })
        .collect()
}
fn hooks(temps: &TempFiles) -> TransferHooks {
    TransferHooks {
        temps: temps.clone(),
        ..TransferHooks::default()
    }
}
fn hidden(mem: &Mem, dir: &str) -> Vec<String> {
    mem.list(dir)
        .into_iter()
        .filter(|n| n.ends_with(".nekopart"))
        .collect()
}

/// "Keep both", the publishing rename ran on the server and its answer was lost with the
/// connection, then the transfer was cancelled (its clean-up runs) and continued. Before: the clean-up
/// dropped the ledger entry because the temporary file was gone, the next attempt found its own copy
/// at `x (1)` as a conflict with `x`'s answer unknown, and copied again as `x (2)`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cleanup_after_a_lost_publish_answer_keeps_the_file_as_finished() {
    let mem = Mem::new();
    mem.dir("/up");
    mem.file("/up/x", b"USER X".to_vec(), 0o644, 5);
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("x");
    let data = pat(100_000, 3);
    std::fs::write(&src, &data).unwrap();
    let mut o = opts();
    o.conflict = ConflictPolicy::Rename;
    // The rename that publishes `x (1)` is carried out and its answer is withheld.
    let publish = |r: &Req| {
        if r.ty == RENAME && r.path2.as_deref() == Some("/up/x (1)") {
            Hook::Park("lost".into())
        } else {
            Hook::Pass
        }
    };
    let (c1, h1) = serve(
        &mem,
        ServerCfg {
            posix_rename: true,
            ..ServerCfg::default()
        },
        publish,
    )
    .await;
    let temps = TempFiles::new();
    let (s2, o2, t2) = (src.clone(), o.clone(), hooks(&temps));
    let c1b = c1.clone();
    let run1 = tokio::spawn(async move {
        run_transfer_with(
            &Place::Local(s2),
            &Place::Remote(c1b, "/up/x".into()),
            o2,
            ControlToken::new(),
            t2,
        )
        .await
    });
    for _ in 0..200 {
        if h1.is_parked("lost") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(h1.is_parked("lost"), "the publishing rename never came");
    h1.kill();
    assert!(
        run1.await.unwrap().is_err(),
        "the first run should have lost its connection"
    );
    assert_eq!(
        mem.read("/up/x (1)").as_deref(),
        Some(&data[..]),
        "the server did publish"
    );
    // The cancel's clean-up, through a fresh session.
    let (c2, _h2) = serve(
        &mem,
        ServerCfg {
            posix_rename: true,
            ..ServerCfg::default()
        },
        pass_all,
    )
    .await;
    let cr = temps
        .remove_all_with(Duration::from_secs(5), std::slice::from_ref(&c2))
        .await;
    assert_eq!(cr.failed, 0, "{cr:?}");
    // Continued: the finished copy is recognised, nothing is copied again.
    let r = run_transfer_with(
        &Place::Local(src),
        &Place::Remote(c2, "/up/x".into()),
        o,
        ControlToken::new(),
        hooks(&temps),
    )
    .await
    .unwrap();
    assert!(
        matches!(
            r,
            TransferResult::File(FileOutcome::Skipped(SkipReason::FinishedEarlier))
                | TransferResult::File(FileOutcome::Completed { .. })
        ),
        "{r:?}"
    );
    assert_eq!(mem.read("/up/x").as_deref(), Some(&b"USER X"[..]));
    let mut names = mem.list("/up");
    names.sort();
    assert_eq!(names, ["x", "x (1)"], "a second copy was made: {names:?}");
}

// ---- resuming our own temporary file -------------------------------------------------------------

/// A hidden temporary file in a local directory (the only one there).
fn local_temp(dir: &std::path::Path) -> std::path::PathBuf {
    let v: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| is_partial_name(n.as_encoded_bytes()))
        })
        .collect();
    assert_eq!(v.len(), 1, "expected one temporary file in {dir:?}: {v:?}");
    v[0].clone()
}

/// Run a slow local copy until it is paused (about 0.6 s in), leaving the temporary file and the ledger entry.
async fn pause_a_slow_copy(src: &std::path::Path, dst: &std::path::Path, temps: &TempFiles) {
    let ctl = ControlToken::new();
    let o = TransferOptions {
        rate_limit: Some(1_000_000),
        ..opts()
    };
    let (s2, d2, c2, t2) = (
        src.to_path_buf(),
        dst.to_path_buf(),
        ctl.clone(),
        hooks(temps),
    );
    let run = tokio::spawn(async move {
        run_transfer_with(&Place::Local(s2), &Place::Local(d2), o, c2, t2).await
    });
    tokio::time::sleep(Duration::from_millis(600)).await;
    ctl.pause();
    let r = run.await.unwrap().unwrap();
    assert!(
        matches!(r, TransferResult::File(FileOutcome::Paused)),
        "{r:?}"
    );
}

fn resumed_from(r: &TransferResult) -> u64 {
    match r {
        TransferResult::File(FileOutcome::Completed { resumed_from, .. }) => *resumed_from,
        other => panic!("{other:?}"),
    }
}

/// Control: a paused copy is continued by the next attempt of the same ledger (and the result is right).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paused_copy_is_continued_from_its_own_temporary_file() {
    let d = tempfile::tempdir().unwrap();
    let (src, dst) = (d.path().join("src"), d.path().join("out").join("x"));
    std::fs::create_dir(d.path().join("out")).unwrap();
    let data = pat(3_000_000, 1);
    std::fs::write(&src, &data).unwrap();
    let temps = TempFiles::new();
    pause_a_slow_copy(&src, &dst, &temps).await;
    let r = run_transfer_with(
        &Place::Local(src),
        &Place::Local(dst.clone()),
        opts(),
        ControlToken::new(),
        hooks(&temps),
    )
    .await
    .unwrap();
    assert!(resumed_from(&r) > 0, "{r:?}");
    assert_eq!(std::fs::read(&dst).unwrap(), data);
}

/// A temporary file left by an earlier run (or another ledger) is not continued, even though its name is
/// the one this copy would use and its content is a true prefix: only the ledger that made it may continue it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_temporary_file_of_another_ledger_is_not_continued() {
    let d = tempfile::tempdir().unwrap();
    let (src, dst) = (d.path().join("src"), d.path().join("out").join("x"));
    std::fs::create_dir(d.path().join("out")).unwrap();
    let data = pat(3_000_000, 2);
    std::fs::write(&src, &data).unwrap();
    pause_a_slow_copy(&src, &dst, &TempFiles::new()).await;
    // A second program run: a new ledger.
    let r = run_transfer_with(
        &Place::Local(src.clone()),
        &Place::Local(dst.clone()),
        opts(),
        ControlToken::new(),
        hooks(&TempFiles::new()),
    )
    .await
    .unwrap();
    assert_eq!(resumed_from(&r), 0, "{r:?}");
    assert_eq!(std::fs::read(&dst).unwrap(), data);
    // Same on a server.
    let mem = Mem::new();
    mem.dir("/up");
    let (c, _h) = serve(
        &mem,
        ServerCfg {
            posix_rename: true,
            ..ServerCfg::default()
        },
        pass_all,
    )
    .await;
    let ctl = ControlToken::new();
    let o = TransferOptions {
        rate_limit: Some(1_000_000),
        ..opts()
    };
    let (s2, c2, k2, t2) = (
        src.clone(),
        c.clone(),
        ctl.clone(),
        hooks(&TempFiles::new()),
    );
    let run = tokio::spawn(async move {
        run_transfer_with(
            &Place::Local(s2),
            &Place::Remote(c2, "/up/x".into()),
            o,
            k2,
            t2,
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(600)).await;
    ctl.pause();
    assert!(matches!(
        run.await.unwrap().unwrap(),
        TransferResult::File(FileOutcome::Paused)
    ));
    assert_eq!(hidden(&mem, "/up").len(), 1);
    let r = run_transfer_with(
        &Place::Local(src),
        &Place::Remote(c, "/up/x".into()),
        opts(),
        ControlToken::new(),
        hooks(&TempFiles::new()),
    )
    .await
    .unwrap();
    assert_eq!(resumed_from(&r), 0, "{r:?}");
    assert_eq!(mem.read("/up/x").as_deref(), Some(&data[..]));
}

/// The tail of the temporary file is compared with the source: a temporary file somebody changed while
/// the copy was paused (same inode, same length) is started again, never continued into a corrupt file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_temporary_file_with_a_changed_tail_is_started_again() {
    use std::io::{Seek, SeekFrom, Write};
    let d = tempfile::tempdir().unwrap();
    let (src, out) = (d.path().join("src"), d.path().join("out"));
    std::fs::create_dir(&out).unwrap();
    let data = pat(3_000_000, 3);
    std::fs::write(&src, &data).unwrap();
    let temps = TempFiles::new();
    pause_a_slow_copy(&src, &out.join("x"), &temps).await;
    let t = local_temp(&out);
    let len = std::fs::metadata(&t).unwrap().len();
    assert!(len > 0 && len < data.len() as u64);
    let mut f = std::fs::OpenOptions::new().write(true).open(&t).unwrap();
    f.seek(SeekFrom::Start(len - 100)).unwrap();
    f.write_all(&[0xEE; 100]).unwrap();
    drop(f);
    let r = run_transfer_with(
        &Place::Local(src.clone()),
        &Place::Local(out.join("x")),
        opts(),
        ControlToken::new(),
        hooks(&temps),
    )
    .await
    .unwrap();
    assert_eq!(resumed_from(&r), 0, "{r:?}");
    assert_eq!(std::fs::read(out.join("x")).unwrap(), data);
}

/// Identity: another file (another inode) with the right size and the right tail but a different
/// beginning was put at the temporary name. Before the identity was recorded from the open handle (and
/// checked), the size and a tail sample were all that said "ours", and the copy went on into it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replaced_temporary_file_with_the_right_tail_is_not_continued() {
    let d = tempfile::tempdir().unwrap();
    let (src, out) = (d.path().join("src"), d.path().join("out"));
    std::fs::create_dir(&out).unwrap();
    let data = pat(3_000_000, 4);
    std::fs::write(&src, &data).unwrap();
    let temps = TempFiles::new();
    pause_a_slow_copy(&src, &out.join("x"), &temps).await;
    let t = local_temp(&out);
    let mut bytes = std::fs::read(&t).unwrap();
    assert!(bytes.len() > 1000);
    for b in bytes.iter_mut().take(500) {
        *b ^= 0xFF;
    }
    let other = out.join("swap");
    std::fs::write(&other, &bytes).unwrap();
    std::fs::rename(&other, &t).unwrap();
    let r = run_transfer_with(
        &Place::Local(src),
        &Place::Local(out.join("x")),
        opts(),
        ControlToken::new(),
        hooks(&temps),
    )
    .await
    .unwrap();
    assert_eq!(resumed_from(&r), 0, "{r:?}");
    assert_eq!(std::fs::read(out.join("x")).unwrap(), data);
}

/// Answers Overwrite the first time it is asked and Skip afterwards, counting the questions.
struct OverwriteOnce(std::sync::atomic::AtomicUsize);
impl ConflictResolver for OverwriteOnce {
    fn resolve<'a>(
        &'a self,
        _c: &'a Conflict,
    ) -> futures_util::future::BoxFuture<'a, ConflictDecision> {
        let n = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move {
            ConflictDecision {
                action: if n == 0 {
                    ConflictAction::Overwrite
                } else {
                    ConflictAction::Skip
                },
                apply_to_all: false,
            }
        })
    }
}

/// "Overwrite" was the answer about the file that was there. While the copy is written, the user
/// puts another file at the name (on the server). The publishing rename must not replace it: the
/// answer was about the old file. It becomes a new conflict, which is asked again (and answered
/// Skip), and the user's newer file stays. Guards `remote_publish`'s look at the target.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_remote_file_that_changed_since_the_answer_is_not_replaced() {
    let mem = Mem::new();
    mem.dir("/up");
    mem.file("/up/x", b"USER OLD".to_vec(), 0o644, 5);
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("x");
    let data = pat(100_000, 9);
    std::fs::write(&src, &data).unwrap();
    // The user's change lands when the temporary file is closed, just before the publish.
    let m2 = mem.clone();
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hook = move |r: &Req| {
        let ours = r.path.as_deref().is_some_and(|p| p.ends_with(".nekopart"));
        if r.ty == CLOSE && ours && !done.swap(true, std::sync::atomic::Ordering::SeqCst) {
            m2.file("/up/x", b"USER NEWER, LONGER".to_vec(), 0o644, 99);
        }
        Hook::Pass
    };
    let (c, _h) = serve(
        &mem,
        ServerCfg {
            posix_rename: true,
            ..ServerCfg::default()
        },
        hook,
    )
    .await;
    let resolver = std::sync::Arc::new(OverwriteOnce(std::sync::atomic::AtomicUsize::new(0)));
    let mut o = opts();
    o.conflict = ConflictPolicy::Ask;
    o.resolver = Some(resolver.clone());
    let r = run_transfer(
        &Place::Local(src),
        &Place::Remote(c, "/up/x".into()),
        o,
        ControlToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    assert!(
        matches!(r, TransferResult::File(FileOutcome::Skipped(_))),
        "{r:?}"
    );
    assert_eq!(
        resolver.0.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "the changed file is a new conflict"
    );
    assert_eq!(
        mem.read("/up/x").as_deref(),
        Some(&b"USER NEWER, LONGER"[..]),
        "the user's newer file was replaced without an answer about it"
    );
    assert!(hidden(&mem, "/up").is_empty(), "{:?}", mem.list("/up"));
}

/// Never answers; remembers that it was asked.
struct Hang(std::sync::Arc<std::sync::atomic::AtomicBool>);
impl ConflictResolver for Hang {
    fn resolve<'a>(
        &'a self,
        _c: &'a Conflict,
    ) -> futures_util::future::BoxFuture<'a, ConflictDecision> {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        Box::pin(std::future::pending())
    }
}

/// A file of a tree is paused part-way (its temporary file stays), the user puts a file at its
/// name, the tree is resumed and asks what to do, and the user skips that file while the question
/// is open. Before: the skip ended the file at the question, the partial file of the first attempt was
/// left behind (hidden, never removed) although the tree completed (seed 2740 of the randomised test).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn skipping_a_file_at_its_question_removes_the_partial_file_of_an_earlier_attempt() {
    let d = tempfile::tempdir().unwrap();
    let (src, dst) = (d.path().join("src"), d.path().join("dst"));
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&dst).unwrap();
    std::fs::write(src.join("a"), pat(3_000_000, 6)).unwrap();
    let temps = TempFiles::new();
    let files = FileControl::default();
    let mk = || TransferHooks {
        temps: temps.clone(),
        files: files.clone(),
        ..TransferHooks::default()
    };
    // First attempt: paused about 0.6 s in, with a partial file.
    let ctl = ControlToken::new();
    let o1 = TransferOptions {
        rate_limit: Some(1_000_000),
        ..opts()
    };
    let (s, t, c, h) = (src.clone(), dst.clone(), ctl.clone(), mk());
    let run = tokio::spawn(async move {
        run_transfer_with(&Place::Local(s), &Place::Local(t), o1, c, h).await
    });
    tokio::time::sleep(Duration::from_millis(600)).await;
    ctl.pause();
    run.await.unwrap().unwrap();
    assert_eq!(
        std::fs::read_dir(&dst)
            .unwrap()
            .filter(|e| is_partial_name(e.as_ref().unwrap().file_name().as_encoded_bytes()))
            .count(),
        1,
        "the first attempt left no partial file"
    );
    // The user puts a file at the name; the second attempt asks, and the user skips the file.
    std::fs::write(dst.join("a"), b"THE USER'S").unwrap();
    let asked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let o2 = TransferOptions {
        conflict: ConflictPolicy::Ask,
        resolver: Some(std::sync::Arc::new(Hang(asked.clone()))),
        ..opts()
    };
    let (s, t, h) = (src.clone(), dst.clone(), mk());
    let second = tokio::spawn(async move {
        run_transfer_with(
            &Place::Local(s),
            &Place::Local(t),
            o2,
            ControlToken::new(),
            h,
        )
        .await
    });
    for _ in 0..500 {
        if asked.load(std::sync::atomic::Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        asked.load(std::sync::atomic::Ordering::SeqCst),
        "never asked"
    );
    files.skip("a");
    let r = tokio::time::timeout(Duration::from_secs(10), second)
        .await
        .expect("the skip did not end the tree")
        .unwrap()
        .unwrap();
    assert!(matches!(r, TransferResult::Tree { .. }), "{r:?}");
    let mut left: Vec<String> = std::fs::read_dir(&dst)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    left.sort();
    assert_eq!(left, ["a"], "a partial file was left behind");
    assert_eq!(std::fs::read(dst.join("a")).unwrap(), b"THE USER'S");
}
