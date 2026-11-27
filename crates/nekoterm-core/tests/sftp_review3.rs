#![cfg(all(feature = "ssh", unix))]
//! Regression tests for the third independent review of the SFTP engine (items F1 to F4 and the
//! ledger and cancel list of its brief). Scripted in-memory server, no docker. Each test names the
//! item it guards; the doc comment says what it did before the fix.

mod common;
use common::scripted_sftp::*;
use nekoterm_core::ssh::sftp::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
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
fn ls(d: &std::path::Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(d)
        .map(|r| {
            r.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}
/// A server that refuses to create hidden temporary names (a web root the user cannot create in).
fn deny_hidden(r: &Req) -> Hook {
    if r.ty == OPEN && r.path.as_deref().is_some_and(|p| p.ends_with(".nekopart")) {
        return Hook::Reply(vec![status(r.id, FX_PERMISSION_DENIED)]);
    }
    Hook::Pass
}
fn hooks(temps: &TempFiles) -> TransferHooks {
    TransferHooks {
        temps: temps.clone(),
        ..TransferHooks::default()
    }
}

// ---- F1: the in-place fallback ------------------------------------------------------------------

/// F1. Default options, the server refuses the temporary name, the destination exists. Before: the
/// file was truncated in place and marked removable, so a cancel deleted the user's original. Now
/// the file fails with `AtomicUnavailable` and the original is never touched (nothing is written).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn f1_fallback_over_an_existing_file_fails_instead_of_truncating_it() {
    let mem = Mem::new();
    mem.file("/up/x", b"USER ORIGINAL".to_vec(), 0o644, 5);
    let (c, _h) = serve(
        &mem,
        ServerCfg {
            posix_rename: true,
            ..ServerCfg::default()
        },
        deny_hidden,
    )
    .await;
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("x");
    std::fs::write(&src, pat(2_000_000, 1)).unwrap();
    let temps = TempFiles::new();
    let r = run_transfer_with(
        &Place::Local(src),
        &Place::Remote(c, "/up/x".into()),
        opts(),
        ControlToken::new(),
        hooks(&temps),
    )
    .await;
    assert!(
        matches!(r, Err(SftpError::AtomicUnavailable { .. })),
        "{r:?}"
    );
    assert_eq!(mem.read("/up/x").as_deref(), Some(&b"USER ORIGINAL"[..]));
    assert_eq!(
        temps.live_count(),
        0,
        "nothing of ours exists, so nothing is left to remove"
    );
    let cr = temps.remove_all(Duration::from_secs(5)).await;
    assert_eq!((cr.removed, cr.failed), (0, 0));
    assert_eq!(mem.read("/up/x").as_deref(), Some(&b"USER ORIGINAL"[..]));
}

/// F1 (connection lost mid-file). Before: a 160 KiB partial where the original was. Now: failed at
/// once, original intact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn f1_fallback_then_connection_loss_leaves_the_original() {
    let mem = Mem::new();
    mem.file("/up/x", b"USER ORIGINAL".to_vec(), 0o644, 5);
    let n = Arc::new(AtomicUsize::new(0));
    let n2 = n.clone();
    let (c, _h) = serve(
        &mem,
        ServerCfg {
            posix_rename: true,
            ..ServerCfg::default()
        },
        move |r: &Req| {
            if r.ty == WRITE && n2.fetch_add(1, Ordering::SeqCst) == 5 {
                return Hook::Kill;
            }
            deny_hidden(r)
        },
    )
    .await;
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("x");
    std::fs::write(&src, pat(4_000_000, 1)).unwrap();
    let r = run_transfer(
        &Place::Local(src),
        &Place::Remote(c, "/up/x".into()),
        opts(),
        ControlToken::new(),
        |_| {},
    )
    .await;
    assert!(r.is_err());
    assert_eq!(mem.read("/up/x").as_deref(), Some(&b"USER ORIGINAL"[..]));
}

/// F1 (nothing at the destination). There is no in-place fallback any more, so a new name fails the
/// same way: no file is created, no temporary is left.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn f1_a_new_name_fails_too_and_nothing_is_created() {
    let mem = Mem::new();
    mem.dir("/up");
    let (c, _h) = serve(
        &mem,
        ServerCfg {
            posix_rename: true,
            ..ServerCfg::default()
        },
        deny_hidden,
    )
    .await;
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("x");
    std::fs::write(&src, pat(300_000, 3)).unwrap();
    let temps = TempFiles::new();
    let r = run_transfer_with(
        &Place::Local(src),
        &Place::Remote(c, "/up/new".into()),
        opts(),
        ControlToken::new(),
        hooks(&temps),
    )
    .await;
    assert!(
        matches!(r, Err(SftpError::AtomicUnavailable { .. })),
        "{r:?}"
    );
    assert!(
        mem.all().iter().all(|p| p == "/" || p == "/up"),
        "something was created: {:?}",
        mem.all()
    );
    assert_eq!(temps.live_count(), 0);
}

/// The same locally: a directory that does not let us create a file beside the destination (a
/// read-only directory) fails the file with `AtomicUnavailable`; the user's file is untouched.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_local_directory_that_refuses_a_temporary_fails_the_file_and_leaves_the_original() {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    let dst = d.path().join("out");
    std::fs::create_dir(&dst).unwrap();
    std::fs::write(dst.join("x"), b"USER ORIGINAL").unwrap();
    let src = d.path().join("x");
    std::fs::write(&src, pat(100_000, 3)).unwrap();
    std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o555)).unwrap();
    // (A process that ignores directory permissions, such as root, cannot run this.)
    if std::fs::File::create(dst.join("probe")).is_ok() {
        std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }
    let r = run_transfer(
        &Place::Local(src),
        &Place::Local(dst.join("x")),
        opts(),
        ControlToken::new(),
        |_| {},
    )
    .await;
    std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        matches!(r, Err(SftpError::AtomicUnavailable { .. })),
        "{r:?}"
    );
    assert_eq!(std::fs::read(dst.join("x")).unwrap(), b"USER ORIGINAL");
    assert_eq!(ls(&dst), ["x"]);
}

// ---- F2: Finished is keyed by what was written --------------------------------------------------

/// F2. "Keep both", a tree paused and resumed. Before: the files finished before the pause were
/// compared with the user's file at the requested name and copied again as `f2 (2)`, `f2 (3)`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn f2_rename_tree_resume_does_not_copy_finished_files_again() {
    let d = tempfile::tempdir().unwrap();
    let (src, dst) = (d.path().join("src"), d.path().join("dst"));
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&dst).unwrap();
    for i in 0..4u8 {
        std::fs::write(src.join(format!("f{i}")), pat(400_000, i)).unwrap();
        std::fs::write(dst.join(format!("f{i}")), b"USER").unwrap();
    }
    let mut o = opts();
    o.conflict = ConflictPolicy::Rename;
    o.tree_concurrency = 1;
    o.rate_limit = Some(1_000_000);
    let temps = TempFiles::new();
    let completed = Arc::new(AtomicUsize::new(0));
    let ctl = ControlToken::new();
    let mk = |temps: &TempFiles, completed: &Arc<AtomicUsize>| {
        let c = completed.clone();
        TransferHooks {
            temps: temps.clone(),
            on_file: Some(Arc::new(move |e| {
                if matches!(e, FileEvent::Completed { .. }) {
                    c.fetch_add(1, Ordering::SeqCst);
                }
            })),
            ..TransferHooks::default()
        }
    };
    let (s2, d2, o2, c2, h) = (
        src.clone(),
        dst.clone(),
        o.clone(),
        ctl.clone(),
        mk(&temps, &completed),
    );
    let t = tokio::spawn(async move {
        run_transfer_with(&Place::Local(s2), &Place::Local(d2), o2, c2, h).await
    });
    while completed.load(Ordering::SeqCst) < 2 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    ctl.pause();
    let _ = t.await.unwrap();
    let r2 = run_transfer_with(
        &Place::Local(src),
        &Place::Local(dst.clone()),
        o,
        ControlToken::new(),
        mk(&temps, &completed),
    )
    .await
    .unwrap();
    let TransferResult::Tree { report, .. } = r2 else {
        panic!()
    };
    assert!(report.failures.is_empty(), "{report:?}");
    assert_eq!(
        ls(&dst).iter().filter(|n| n.contains(" (")).count(),
        4,
        "every file is copied once: {:?}",
        ls(&dst)
    );
    assert_eq!(report.files_completed, 4, "{report:?}");
    for i in 0..4u8 {
        assert_eq!(std::fs::read(dst.join(format!("f{i}"))).unwrap(), b"USER");
        assert_eq!(
            std::fs::read(dst.join(format!("f{i} (1)"))).unwrap(),
            pat(400_000, i)
        );
    }
}

// ---- F3: a decision is about a file ---------------------------------------------------------------

/// F3 (keep both). The name `x (1)` was chosen and remembered; during the pause the user creates
/// `x (1)`. Before: the resumed attempt renamed over it. Now: the user's file stays and the copy
/// goes to the next free name.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn f3_a_remembered_keep_both_name_is_free_or_another_is_chosen() {
    let d = tempfile::tempdir().unwrap();
    let (src, dst) = (d.path().join("x"), d.path().join("out"));
    std::fs::create_dir_all(&dst).unwrap();
    let data = pat(3_000_000, 7);
    std::fs::write(&src, &data).unwrap();
    std::fs::write(dst.join("x"), b"USER X").unwrap();
    let mut o = opts();
    o.conflict = ConflictPolicy::Rename;
    o.rate_limit = Some(1_000_000);
    let temps = TempFiles::new();
    let ctl = ControlToken::new();
    let (s2, d2, o2, c2, h) = (
        src.clone(),
        dst.join("x"),
        o.clone(),
        ctl.clone(),
        hooks(&temps),
    );
    let t = tokio::spawn(async move {
        run_transfer_with(&Place::Local(s2), &Place::Local(d2), o2, c2, h).await
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    ctl.pause();
    let r1 = t.await.unwrap().unwrap();
    assert!(r1.is_paused(), "{r1:?}");
    std::fs::write(dst.join("x (1)"), b"USER MADE THIS DURING THE PAUSE").unwrap();
    let r2 = run_transfer_with(
        &Place::Local(src),
        &Place::Local(dst.join("x")),
        o,
        ControlToken::new(),
        hooks(&temps),
    )
    .await
    .unwrap();
    assert!(
        matches!(r2, TransferResult::File(FileOutcome::Completed { .. })),
        "{r2:?}"
    );
    assert_eq!(
        std::fs::read(dst.join("x (1)")).unwrap(),
        b"USER MADE THIS DURING THE PAUSE"
    );
    assert_eq!(std::fs::read(dst.join("x (2)")).unwrap(), data);
    assert_eq!(std::fs::read(dst.join("x")).unwrap(), b"USER X");
    assert!(
        ls(&dst).iter().all(|n| !n.ends_with(".nekopart")),
        "{:?}",
        ls(&dst)
    );
}

struct Answer(ConflictAction, Arc<AtomicUsize>);
impl ConflictResolver for Answer {
    fn resolve<'a>(
        &'a self,
        _c: &'a Conflict,
    ) -> futures_util::future::BoxFuture<'a, ConflictDecision> {
        self.1.fetch_add(1, Ordering::SeqCst);
        let a = self.0;
        Box::pin(async move {
            ConflictDecision {
                action: a,
                apply_to_all: false,
            }
        })
    }
}

/// F3 (overwrite). "Overwrite" was the answer about file A; during the pause a different file B
/// is there. Before: B was replaced without a question. Now: asked again about B.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn f3_an_overwrite_answer_is_not_reused_for_another_file() {
    let d = tempfile::tempdir().unwrap();
    let (src, dst) = (d.path().join("x"), d.path().join("out"));
    std::fs::create_dir_all(&dst).unwrap();
    std::fs::write(&src, pat(3_000_000, 7)).unwrap();
    std::fs::write(dst.join("x"), b"OLD A").unwrap();
    let asked = Arc::new(AtomicUsize::new(0));
    let mut o = opts();
    o.conflict = ConflictPolicy::Ask;
    o.resolver = Some(Arc::new(Answer(ConflictAction::Overwrite, asked.clone())));
    o.rate_limit = Some(1_000_000);
    let temps = TempFiles::new();
    let ctl = ControlToken::new();
    let (s2, d2, o2, c2, h) = (
        src.clone(),
        dst.join("x"),
        o.clone(),
        ctl.clone(),
        hooks(&temps),
    );
    let t = tokio::spawn(async move {
        run_transfer_with(&Place::Local(s2), &Place::Local(d2), o2, c2, h).await
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    ctl.pause();
    let _ = t.await.unwrap();
    // The same answer is reused while the file is the one it was about (no second question) ...
    let ctl2 = ControlToken::new();
    let (s3, d3, o3, c3, h3) = (
        src.clone(),
        dst.join("x"),
        o.clone(),
        ctl2.clone(),
        hooks(&temps),
    );
    let t2 = tokio::spawn(async move {
        run_transfer_with(&Place::Local(s3), &Place::Local(d3), o3, c3, h3).await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    ctl2.pause();
    let _ = t2.await.unwrap();
    assert_eq!(asked.load(Ordering::SeqCst), 1, "same file: one question");
    // ... and not when another file is there.
    std::fs::write(dst.join("x"), b"IMPORTANT B, different size").unwrap();
    let r = run_transfer_with(
        &Place::Local(src),
        &Place::Local(dst.join("x")),
        o,
        ControlToken::new(),
        hooks(&temps),
    )
    .await
    .unwrap();
    assert!(
        matches!(r, TransferResult::File(FileOutcome::Completed { .. })),
        "{r:?}"
    );
    assert_eq!(
        asked.load(Ordering::SeqCst),
        2,
        "B was replaced without asking"
    );
}

/// F3 (skip). A "skip" is about a file too: the user replaces it during the pause, and the next
/// attempt asks again instead of reporting it as finished.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn f3_a_skip_answer_is_about_the_file_that_was_kept() {
    let d = tempfile::tempdir().unwrap();
    let (src, dst) = (d.path().join("src"), d.path().join("dst"));
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&dst).unwrap();
    std::fs::write(src.join("a"), pat(1000, 1)).unwrap();
    std::fs::write(src.join("b"), pat(3_000_000, 2)).unwrap();
    std::fs::write(dst.join("a"), b"KEPT").unwrap();
    let asked = Arc::new(AtomicUsize::new(0));
    let mut o = opts();
    o.conflict = ConflictPolicy::Ask;
    o.resolver = Some(Arc::new(Answer(ConflictAction::Skip, asked.clone())));
    o.tree_concurrency = 4;
    o.rate_limit = Some(1_000_000);
    let temps = TempFiles::new();
    let ctl = ControlToken::new();
    let (s2, d2, o2, c2, h) = (
        src.clone(),
        dst.clone(),
        o.clone(),
        ctl.clone(),
        hooks(&temps),
    );
    let t = tokio::spawn(async move {
        run_transfer_with(&Place::Local(s2), &Place::Local(d2), o2, c2, h).await
    });
    while asked.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    ctl.pause();
    let _ = t.await.unwrap();
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    std::fs::write(dst.join("a"), b"A DIFFERENT FILE").unwrap();
    let _ = run_transfer_with(
        &Place::Local(src),
        &Place::Local(dst.clone()),
        o,
        ControlToken::new(),
        hooks(&temps),
    )
    .await
    .unwrap();
    assert_eq!(
        asked.load(Ordering::SeqCst),
        2,
        "the kept file was replaced by another: ask again"
    );
    assert_eq!(std::fs::read(dst.join("a")).unwrap(), b"A DIFFERENT FILE");
}

// ---- F4: a remote Finished is looked at again --------------------------------------------------

/// F4. A tree paused after `a` finished; during the pause `a` is replaced on the server by another
/// file of the same size. Before: skipped as finished (size only). Now: size and the modification
/// time the server reported are compared, so `a` is copied again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn f4_a_different_remote_file_of_the_same_size_is_not_finished() {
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
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("a"), pat(1000, 1)).unwrap();
    std::fs::write(src.join("b"), pat(3_000_000, 2)).unwrap();
    let mut o = opts();
    o.tree_concurrency = 1;
    o.rate_limit = Some(1_000_000);
    let temps = TempFiles::new();
    let ctl = ControlToken::new();
    let (s2, c2, o2, k2, h) = (
        src.clone(),
        c.clone(),
        o.clone(),
        ctl.clone(),
        hooks(&temps),
    );
    let t = tokio::spawn(async move {
        run_transfer_with(
            &Place::Local(s2),
            &Place::Remote(c2, "/up".into()),
            o2,
            k2,
            h,
        )
        .await
    });
    while !mem.exists("/up/a") {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    ctl.pause();
    let _ = t.await.unwrap();
    mem.file("/up/a", vec![b'Z'; 1000], 0o644, 99);
    let r = run_transfer_with(
        &Place::Local(src),
        &Place::Remote(c, "/up".into()),
        o,
        ControlToken::new(),
        hooks(&temps),
    )
    .await
    .unwrap();
    assert!(
        matches!(r, TransferResult::Tree { stopped: None, .. }),
        "{r:?}"
    );
    assert_eq!(
        mem.read("/up/a").unwrap(),
        pat(1000, 1),
        "a different file of the same size was taken for the finished copy"
    );
}

// ---- ledger: ownership is a recorded fact --------------------------------------------------------

/// Ledger, `begin_temp` over an entry of another source. The source changes between attempts, so
/// the name of the temporary file changes. Before: the old temporary file was leaked for ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_temp_file_of_an_earlier_source_version_is_not_leaked() {
    let d = tempfile::tempdir().unwrap();
    let (src, dst) = (d.path().join("x"), d.path().join("out"));
    std::fs::create_dir_all(&dst).unwrap();
    std::fs::write(&src, pat(3_000_000, 1)).unwrap();
    let mut o = opts();
    o.rate_limit = Some(1_000_000);
    let temps = TempFiles::new();
    let ctl = ControlToken::new();
    let (s2, d2, o2, c2, h) = (
        src.clone(),
        dst.join("x"),
        o.clone(),
        ctl.clone(),
        hooks(&temps),
    );
    let t = tokio::spawn(async move {
        run_transfer_with(&Place::Local(s2), &Place::Local(d2), o2, c2, h).await
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    ctl.pause();
    let _ = t.await.unwrap();
    assert_eq!(
        ls(&dst).len(),
        1,
        "a partial file of the first version: {:?}",
        ls(&dst)
    );
    // The source is a different file now (another modification time, another size).
    std::fs::write(&src, pat(2_000_000, 2)).unwrap();
    let r = run_transfer_with(
        &Place::Local(src),
        &Place::Local(dst.join("x")),
        TransferOptions {
            rate_limit: None,
            ..o
        },
        ControlToken::new(),
        hooks(&temps),
    )
    .await
    .unwrap();
    assert!(
        matches!(r, TransferResult::File(FileOutcome::Completed { .. })),
        "{r:?}"
    );
    assert_eq!(ls(&dst), ["x"], "the old temporary file is still there");
}

// ---- remote rename without posix-rename ----------------------------------------------------------

/// A server without `posix-rename` cannot replace a file atomically. Replacing one there is refused before
/// anything is written: that file fails with `ReplaceUnavailable`, the original is untouched, no hidden file is
/// made, and the other files of the tree (new names, Skip, keep both) go on. (Before: the original was moved
/// aside to a hidden backup name for the length of two renames, and a lost connection or a cancel in between left
/// it there, or put it back over a file made meanwhile.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_without_posix_rename_refuses_to_replace_and_touches_nothing() {
    let mem = Mem::new();
    mem.dir("/up");
    mem.file("/up/x", b"USER ORIGINAL".to_vec(), 0o644, 5);
    let (c, _h) = serve(
        &mem,
        ServerCfg {
            posix_rename: false,
            ..ServerCfg::default()
        },
        pass_all,
    )
    .await;
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("x"), pat(300_000, 1)).unwrap();
    std::fs::write(src.join("y"), pat(1000, 2)).unwrap();
    // A single file.
    let r = run_transfer(
        &Place::Local(src.join("x")),
        &Place::Remote(c.clone(), "/up/x".into()),
        opts(),
        ControlToken::new(),
        |_| {},
    )
    .await;
    assert!(
        matches!(r, Err(SftpError::ReplaceUnavailable { .. })),
        "{r:?}"
    );
    assert!(!r.unwrap_err().is_transient(), "retrying cannot help");
    assert_eq!(mem.read("/up/x").as_deref(), Some(&b"USER ORIGINAL"[..]));
    assert!(
        mem.all().iter().all(|p| !p.ends_with(".nekopart")),
        "{:?}",
        mem.all()
    );
    // A tree: the file that exists fails, the new one is copied.
    let r = run_transfer(
        &Place::Local(src.clone()),
        &Place::Remote(c.clone(), "/up".into()),
        opts(),
        ControlToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    let TransferResult::Tree { report, .. } = r else {
        panic!()
    };
    assert_eq!(
        (report.files_completed, report.failures_total),
        (1, 1),
        "{report:?}"
    );
    assert_eq!(mem.read("/up/y").as_deref(), Some(&pat(1000, 2)[..]));
    assert_eq!(mem.read("/up/x").as_deref(), Some(&b"USER ORIGINAL"[..]));
    // Skip and keep both work on such a server.
    for (policy, want_copy) in [
        (ConflictPolicy::Skip, false),
        (ConflictPolicy::Rename, true),
    ] {
        let o = TransferOptions {
            conflict: policy,
            ..opts()
        };
        let r = run_transfer(
            &Place::Local(src.join("x")),
            &Place::Remote(c.clone(), "/up/x".into()),
            o,
            ControlToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        assert!(matches!(r, TransferResult::File(_)), "{r:?}");
        assert_eq!(mem.exists("/up/x (1)"), want_copy, "{policy:?}");
        assert_eq!(mem.read("/up/x").as_deref(), Some(&b"USER ORIGINAL"[..]));
    }
    assert!(
        mem.all().iter().all(|p| !p.ends_with(".nekopart")),
        "{:?}",
        mem.all()
    );
}

// ---- tree: a reserved generated name yields to a real source name --------------------------------

/// Tree, "keep both" to a remote destination. `free_name` reserves `x (1)` for the renamed copy of
/// `x` while the listing is still streaming; a source file literally named `x (1)` listed later
/// was refused as a collision. Now both are copied (the later publisher picks another name, since
/// publishing never replaces).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_source_file_named_like_a_generated_copy_name_is_not_refused() {
    let mem = Mem::new();
    mem.file("/src/x", b"SOURCE X".to_vec(), 0o644, 1_700_000_000);
    mem.file("/src/x (1)", b"SOURCE X ONE".to_vec(), 0o644, 1_700_000_000);
    mem.file("/dst/x", b"USER X".to_vec(), 0o644, 5);
    let (a, _ha) = serve(
        &mem,
        ServerCfg {
            posix_rename: true,
            readdir_batch: 1,
            ..ServerCfg::default()
        },
        pass_all,
    )
    .await;
    let (b, _hb) = serve(
        &mem,
        ServerCfg {
            posix_rename: true,
            ..ServerCfg::default()
        },
        pass_all,
    )
    .await;
    let mut o = opts();
    o.conflict = ConflictPolicy::Rename;
    o.tree_concurrency = 1;
    let r = run_transfer(
        &Place::Remote(a, "/src".into()),
        &Place::Remote(b, "/dst".into()),
        o,
        ControlToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    let TransferResult::Tree { report, .. } = r else {
        panic!()
    };
    assert!(report.failures.is_empty(), "{report:?}");
    assert_eq!(mem.read("/dst/x").as_deref(), Some(&b"USER X"[..]));
    let copies: Vec<Vec<u8>> = mem
        .list("/dst")
        .into_iter()
        .filter(|n| n != "x")
        .filter_map(|n| mem.read(&format!("/dst/{n}")))
        .collect();
    assert!(
        copies.contains(&b"SOURCE X".to_vec()) && copies.contains(&b"SOURCE X ONE".to_vec()),
        "{:?}",
        mem.list("/dst")
    );
}

// ---- overlap check ---------------------------------------------------------------------------------

/// Queue, the overlap check compares the file system's own idea of a name: on this (case-sensitive)
/// file system `Out` and `out` are two directories and do not overlap; a path through a link to
/// the other does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overlap_check_follows_what_the_file_system_says() {
    let d = tempfile::tempdir().unwrap();
    for n in ["Out", "out", "real"] {
        std::fs::create_dir_all(d.path().join(n)).unwrap();
    }
    std::os::unix::fs::symlink(d.path().join("real"), d.path().join("link")).unwrap();
    let src = d.path().join("srcfile");
    std::fs::write(&src, b"x").unwrap();
    let q = TransferQueue::new(QueueConfig::default()).unwrap();
    let mk = |dst: std::path::PathBuf| TransferSpec {
        source: Location::Local(src.clone()),
        destination: Location::Local(dst),
        options: TransferOptions {
            rate_limit: Some(10),
            ..opts()
        },
        priority: 0,
    };
    let a = q.enqueue(mk(d.path().join("Out/f"))).unwrap();
    // A different directory (case-sensitive file system): accepted.
    let b = q.enqueue(mk(d.path().join("out/f"))).unwrap();
    // The same directory by another path (a link): refused.
    assert!(q.enqueue(mk(d.path().join("link/f"))).is_ok());
    assert!(
        q.enqueue(mk(d.path().join("real/f"))).is_err(),
        "the same place through a link"
    );
    q.cancel(a);
    q.cancel(b);
}

#[allow(dead_code)]
fn _unused(_: Mutex<()>) {}
