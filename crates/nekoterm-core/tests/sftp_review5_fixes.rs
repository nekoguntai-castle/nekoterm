#![cfg(all(feature = "ssh", unix))]
//! Regression tests for the fifth independent review (fixes F1 to F6 and the list after them), next to
//! the four reproductions in `sftp_review5.rs`. Scripted in-memory server, no docker. Each test says what
//! went wrong before.

mod common;
use common::scripted_sftp::*;
use futures_util::future::BoxFuture;
use nekoterm_core::ssh::sftp::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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

fn hooks(temps: &TempFiles) -> TransferHooks {
    TransferHooks {
        temps: temps.clone(),
        ..TransferHooks::default()
    }
}

fn posix() -> ServerCfg {
    ServerCfg {
        posix_rename: true,
        ..ServerCfg::default()
    }
}

/// Our hidden temporary files in a directory of the scripted server (probe files excluded).
fn temps_in(mem: &Mem, dir: &str) -> Vec<String> {
    mem.list(dir)
        .into_iter()
        .filter(|n| n.ends_with(".nekopart") && !n.starts_with(".probe."))
        .collect()
}

// ---- F1: a link at the temporary name is never continued -------------------------------------------

/// F1 (resume). A pause or a lost connection leaves our partial file; before the next attempt another
/// account replaces the (visible, predictable) name with a link to a file of the user's whose start equals
/// the source. The resume opened the name for writing without refusing links (SFTP v3 cannot) and wrote
/// the rest of the source into the user's file. Now `lstat` must show a regular file, the open handle must
/// be that same file, and otherwise the name is removed (the link, not its target) and started again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn f1_a_link_planted_at_the_partial_file_is_not_continued() {
    let mem = Mem::new();
    mem.dir("/up");
    let n = 600_000;
    let data = pat(n, 3);
    let writes = Arc::new(AtomicUsize::new(0));
    let w2 = writes.clone();
    let (c1, _h1) = serve(&mem, posix(), move |r: &Req| {
        if r.ty == WRITE && w2.fetch_add(1, Ordering::SeqCst) == 6 {
            return Hook::Kill;
        }
        Hook::Pass
    })
    .await;
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("x");
    std::fs::write(&src, &data).unwrap();
    let temps = TempFiles::new();
    let r1 = run_transfer_with(
        &Place::Local(src.clone()),
        &Place::Remote(c1, "/up/x".into()),
        opts(),
        ControlToken::new(),
        hooks(&temps),
    )
    .await;
    assert!(r1.is_err(), "{r1:?}");
    let names = temps_in(&mem, "/up");
    assert_eq!(names.len(), 1, "{:?}", mem.all());
    let tmp = format!("/up/{}", names[0]);
    let have = mem.read(&tmp).map_or(0, |v| v.len());
    assert!(have > 0 && have < n, "no partial file ({have} bytes)");
    // The other account swaps in a link to a file whose content is the start of the source.
    mem.remove(&tmp);
    mem.file("/home/u/precious", data[..have].to_vec(), 0o600, 7);
    mem.symlink(&tmp, "/home/u/precious");
    let (c2, _h2) = serve(&mem, posix(), pass_all).await;
    let r2 = run_transfer_with(
        &Place::Local(src),
        &Place::Remote(c2, "/up/x".into()),
        opts(),
        ControlToken::new(),
        hooks(&temps),
    )
    .await;
    assert!(r2.is_ok(), "{r2:?}");
    assert_eq!(
        mem.read("/home/u/precious").as_deref(),
        Some(&data[..have]),
        "the user's file behind the link was written through"
    );
    assert_eq!(mem.read("/up/x").as_deref(), Some(&data[..]));
}

// ---- F2: a link never replaces anything ----------------------------------------------------------

/// F2. A symbolic link of the source tree whose name is taken at the destination (a file, a directory
/// or a link) is skipped under every conflict policy, reported as skipped, and nothing is removed. A free
/// name gets the link. Before, Overwrite removed the user's file first and a refused link left nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn f2_a_link_never_replaces_whatever_the_policy() {
    for policy in [
        ConflictPolicy::Overwrite,
        ConflictPolicy::Skip,
        ConflictPolicy::Rename,
        ConflictPolicy::Ask,
    ] {
        let mem = Mem::new();
        mem.file("/up/tree/f", b"USER FILE".to_vec(), 0o644, 5);
        mem.dir("/up/tree/dir");
        mem.symlink("/up/tree/l", "/somewhere");
        let (c, _h) = serve(&mem, posix(), pass_all).await;
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("tree");
        std::fs::create_dir(&root).unwrap();
        for n in ["f", "dir", "l", "fresh"] {
            std::os::unix::fs::symlink("elsewhere", root.join(n)).unwrap();
        }
        let events = Arc::new(Mutex::new(Vec::new()));
        let e2 = events.clone();
        let h = TransferHooks {
            on_file: Some(Arc::new(move |e| e2.lock().unwrap().push(e))),
            ..TransferHooks::default()
        };
        let r = run_transfer_with(
            &Place::Local(root),
            &Place::Remote(c, "/up/tree".into()),
            TransferOptions {
                symlinks: SymlinkPolicy::CopyLink,
                conflict: policy,
                ..opts()
            },
            ControlToken::new(),
            h,
        )
        .await
        .unwrap();
        let TransferResult::Tree { report, .. } = r else {
            panic!("not a tree")
        };
        assert_eq!(
            mem.read("/up/tree/f").as_deref(),
            Some(&b"USER FILE"[..]),
            "{policy:?}: the user's file was touched"
        );
        assert_eq!(mem.kind("/up/tree/dir"), Some(Node::Dir), "{policy:?}");
        assert_eq!(
            mem.readlink("/up/tree/l").as_deref(),
            Some("/somewhere"),
            "{policy:?}: an existing link was replaced"
        );
        assert_eq!(
            mem.readlink("/up/tree/fresh").as_deref(),
            Some("elsewhere"),
            "{policy:?}: a free name gets its link"
        );
        assert_eq!(report.links_created, 1, "{policy:?}: {report:?}");
        assert_eq!(report.files_skipped, 3, "{policy:?}: {report:?}");
        let skipped = events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    FileEvent::Skipped {
                        reason: SkipReason::LinkNameTaken,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(skipped, 3, "{policy:?}: a distinct skip reason per link");
    }
}

// ---- F3: no remove-then-rename anywhere in the client ---------------------------------------------

/// F3. `rename(from, to, true)` without `posix-rename` is refused and touches nothing; with it, a `to`
/// that is the same file as `from` (the path written another way, or through a linked directory) is
/// refused, and a rename that only changes the case of the last name is a plain rename.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn f3_rename_overwrite_never_removes_first_and_never_onto_itself() {
    let mem = Mem::new();
    mem.file("/d/report.txt", b"ONLY COPY".to_vec(), 0o644, 5);
    mem.file("/d/other.txt", b"OTHER".to_vec(), 0o644, 5);
    // No posix-rename: refused, nothing removed.
    let (c, h) = serve(&mem, ServerCfg::default(), pass_all).await;
    let e = c
        .rename("/d/report.txt", "/d/other.txt", true)
        .await
        .unwrap_err();
    assert!(matches!(e, SftpError::ReplaceUnavailable { .. }), "{e}");
    assert_eq!(mem.read("/d/other.txt").as_deref(), Some(&b"OTHER"[..]));
    assert_eq!(h.count(REMOVE), 0);
    // posix-rename: onto itself, three ways.
    mem.symlink("/d2", "/d");
    let (c, _h) = serve(&mem, posix(), pass_all).await;
    for to in ["/d/./report.txt", "/d2/report.txt", "/d//report.txt"] {
        let e = c.rename("/d/report.txt", to, true).await.unwrap_err();
        assert!(matches!(e, SftpError::Exists { .. }), "{to}: {e}");
        assert_eq!(
            mem.read("/d/report.txt").as_deref(),
            Some(&b"ONLY COPY"[..]),
            "{to}"
        );
    }
    // A different file is replaced atomically.
    c.rename("/d/other.txt", "/d/report.txt", true)
        .await
        .unwrap();
    assert_eq!(mem.read("/d/report.txt").as_deref(), Some(&b"OTHER"[..]));
    // Case only, on a server that folds case (here: the server says both names are one file).
    let mem = Mem::new();
    mem.file("/d/Report.txt", b"CASE".to_vec(), 0o644, 5);
    let (c, h) = serve(&mem, posix(), |r: &Req| {
        if r.ty == LSTAT && r.path.as_deref() == Some("/d/report.txt") {
            return Hook::Reply(vec![attrs(r.id, 0o100_644, Some(4))]);
        }
        if r.ty == REALPATH {
            return Hook::Reply(vec![names(r.id, &[(b"/d/Report.txt", 0, None)])]);
        }
        Hook::Pass
    })
    .await;
    c.rename("/d/Report.txt", "/d/report.txt", true)
        .await
        .unwrap();
    assert_eq!(mem.read("/d/report.txt").as_deref(), Some(&b"CASE"[..]));
    assert_eq!(h.count(RENAME), 1, "a plain rename, not posix-rename");
}

// ---- F5: a server whose rename replaces --------------------------------------------------------------

/// F5. The first publish probes the session (two temporary files of ours, one renamed onto the other)
/// and leaves nothing behind; on a server whose plain rename refuses, publishing is the plain rename.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn f5_the_probe_finds_out_what_rename_does_and_cleans_up() {
    for replaces in [false, true] {
        let mem = Mem::new();
        mem.dir("/up");
        let (c, _h) = serve(
            &mem,
            ServerCfg {
                rename_replaces: replaces,
                hardlink: true,
                ..ServerCfg::default()
            },
            pass_all,
        )
        .await;
        assert_eq!(c.rename_replaces(), None);
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("x");
        std::fs::write(&src, pat(50_000, 1)).unwrap();
        run_transfer(
            &Place::Local(src),
            &Place::Remote(c.clone(), "/up/x".into()),
            opts(),
            ControlToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(c.rename_replaces(), Some(replaces));
        assert_eq!(
            mem.list("/up"),
            ["x"],
            "replaces={replaces}: the probe left files"
        );
        assert_eq!(mem.read("/up/x").as_deref(), Some(&pat(50_000, 1)[..]));
    }
}

/// F5. On a server whose plain rename replaces, a file that appears at the final name while ours is
/// written is not replaced: publishing is `hardlink@openssh.com`, which fails, and the file is a new conflict
/// (here "skip"). Before, the plain rename replaced it. Without a hard link on such a server the file fails
/// with `NoReplaceUnavailable`, before anything is written, and the file at the name stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn f5_a_server_whose_rename_replaces_never_replaces_a_file_nobody_decided_about() {
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("x");
    std::fs::write(&src, pat(400_000, 2)).unwrap();
    for hardlink in [true, false] {
        let mem = Mem::new();
        mem.dir("/up");
        let (m2, flag) = (mem.clone(), Arc::new(AtomicBool::new(false)));
        let (c, _h) = serve(
            &mem,
            ServerCfg {
                rename_replaces: true,
                hardlink,
                ..ServerCfg::default()
            },
            move |r: &Req| {
                // The user's file appears while ours is being written.
                if r.ty == WRITE && !flag.swap(true, Ordering::SeqCst) {
                    m2.file("/up/x", b"USER".to_vec(), 0o644, 9);
                }
                Hook::Pass
            },
        )
        .await;
        let r = run_transfer(
            &Place::Local(src.clone()),
            &Place::Remote(c, "/up/x".into()),
            TransferOptions {
                conflict: ConflictPolicy::Skip,
                ..opts()
            },
            ControlToken::new(),
            |_| {},
        )
        .await;
        if hardlink {
            assert_eq!(
                mem.read("/up/x").as_deref(),
                Some(&b"USER"[..]),
                "replaced by a rename that replaces ({r:?})"
            );
            assert!(
                matches!(r, Ok(TransferResult::File(FileOutcome::Skipped(_)))),
                "{r:?}"
            );
        } else {
            // Refused before anything is written: nothing was created, so nothing could be replaced.
            assert!(
                matches!(r, Err(SftpError::NoReplaceUnavailable { .. })),
                "{r:?}"
            );
            assert_eq!(mem.read("/up/x"), None);
        }
        assert_eq!(
            temps_in(&mem, "/up"),
            Vec::<String>::new(),
            "hardlink={hardlink}: hidden files left"
        );
    }
}

// ---- F6: a source that changes while it is read ----------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum Change {
    Rewrite,
    Grow,
    Shrink,
}

const N: usize = 2_000_000;

fn changed_len(c: Change) -> usize {
    match c {
        Change::Rewrite => N,
        Change::Grow => N + 500_000,
        Change::Shrink => N - 700_000,
    }
}

fn set_local(p: &std::path::Path, bytes: &[u8], secs: u64) {
    std::fs::write(p, bytes).unwrap();
    let f = std::fs::OpenOptions::new().write(true).open(p).unwrap();
    f.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(secs))
        .unwrap();
}

/// The destination holds exactly one version of the source, never a mix, or is absent.
fn assert_one_version(got: &[u8], versions: &[Vec<u8>], what: &str) {
    assert!(
        got.is_empty() || versions.iter().any(|v| v == got),
        "{what}: a mixed or short copy was published ({} bytes)",
        got.len()
    );
}

/// F6. The source is rewritten, grown or shortened while it is read: nothing is published from it. Once:
/// the file is started again and ends as the new version; always: it fails with `SourceChanged` after two
/// new tries, and no copy and no hidden file is left. Both directions.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[allow(clippy::needless_late_init)]
async fn f6_a_source_that_changes_during_the_read_is_never_published_mixed() {
    for change in [Change::Rewrite, Change::Grow, Change::Shrink] {
        for always in [false, true] {
            for download in [true, false] {
                let what = format!("{change:?} always={always} download={download}");
                let old = vec![b'A'; N];
                let new = vec![b'B'; changed_len(change)];
                let d = tempfile::tempdir().unwrap();
                let ver = Arc::new(AtomicUsize::new(0));
                let fired = Arc::new(AtomicBool::new(false));
                let result;
                let got;
                let leftovers;
                if download {
                    let mem = Mem::new();
                    mem.file("/src/x", old.clone(), 0o644, 1000);
                    let (m2, v2, f2) = (mem.clone(), ver.clone(), fired.clone());
                    let new2 = new.clone();
                    let (c, _h) = serve(&mem, posix(), move |r: &Req| {
                        if r.ty == READ
                            && r.offset >= 1_000_000
                            && (always || !f2.swap(true, Ordering::SeqCst))
                        {
                            let v = v2.fetch_add(1, Ordering::SeqCst) as u32 + 1;
                            m2.file("/src/x", new2.clone(), 0o644, 1000 + v);
                        }
                        Hook::Pass
                    })
                    .await;
                    let dst = d.path().join("out");
                    result = run_transfer(
                        &Place::Remote(c, "/src/x".into()),
                        &Place::Local(dst.clone()),
                        opts(),
                        ControlToken::new(),
                        |_| {},
                    )
                    .await;
                    got = std::fs::read(&dst).unwrap_or_default();
                    leftovers =
                        std::fs::read_dir(d.path()).unwrap().count() - usize::from(dst.exists());
                } else {
                    let src = d.path().join("x");
                    set_local(&src, &old, 1000);
                    let mem = Mem::new();
                    mem.dir("/up");
                    let (s2, v2, f2) = (src.clone(), ver.clone(), fired.clone());
                    let new2 = new.clone();
                    let (c, _h) = serve(&mem, posix(), move |r: &Req| {
                        if r.ty == WRITE
                            && r.offset >= 1_000_000
                            && (always || !f2.swap(true, Ordering::SeqCst))
                        {
                            let v = v2.fetch_add(1, Ordering::SeqCst) as u64 + 1;
                            set_local(&s2, &new2, 1000 + v);
                        }
                        Hook::Pass
                    })
                    .await;
                    result = run_transfer(
                        &Place::Local(src),
                        &Place::Remote(c, "/up/out".into()),
                        opts(),
                        ControlToken::new(),
                        |_| {},
                    )
                    .await;
                    got = mem.read("/up/out").unwrap_or_default();
                    leftovers = temps_in(&mem, "/up").len();
                }
                assert_one_version(&got, &[old.clone(), new.clone()], &what);
                assert_eq!(leftovers, 0, "{what}: a hidden file was left");
                if always {
                    assert!(
                        matches!(result, Err(SftpError::SourceChanged { .. })),
                        "{what}: {result:?}"
                    );
                    assert!(got.is_empty(), "{what}: something was published");
                } else {
                    assert!(result.is_ok(), "{what}: {result:?}");
                    assert_eq!(got, new, "{what}: not the new version");
                }
            }
        }
    }
}

// ---- "apply to all" lasts one attempt --------------------------------------------------------------------

struct Fixed(ConflictDecision, Arc<AtomicUsize>);
impl ConflictResolver for Fixed {
    fn resolve<'a>(&'a self, _c: &'a Conflict) -> BoxFuture<'a, ConflictDecision> {
        self.1.fetch_add(1, Ordering::SeqCst);
        let d = self.0;
        Box::pin(async move { d })
    }
}

/// A sticky "overwrite all" was applied before any look at the destination and survived a requeue: files
/// the user changed after answering were replaced without a question. Now the answer is about the attempt it
/// was given in; the next attempt on the same ledger asks again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sticky_answer_does_not_cover_files_changed_after_it_was_given() {
    let d = tempfile::tempdir().unwrap();
    let (src, dst) = (d.path().join("src"), d.path().join("dst"));
    std::fs::create_dir(&src).unwrap();
    std::fs::create_dir(&dst).unwrap();
    for i in 0..3 {
        std::fs::write(src.join(format!("f{i}")), pat(5000, i)).unwrap();
        std::fs::write(dst.join(format!("f{i}")), b"old").unwrap();
    }
    let temps = TempFiles::new();
    let run = |action: ConflictAction, asked: Arc<AtomicUsize>| {
        let (s, t, h) = (src.clone(), dst.clone(), hooks(&temps));
        async move {
            run_transfer_with(
                &Place::Local(s),
                &Place::Local(t),
                TransferOptions {
                    conflict: ConflictPolicy::Ask,
                    resolver: Some(Arc::new(Fixed(
                        ConflictDecision {
                            action,
                            apply_to_all: true,
                        },
                        asked,
                    ))),
                    tree_concurrency: 1,
                    ..opts()
                },
                ControlToken::new(),
                h,
            )
            .await
        }
    };
    let asked = Arc::new(AtomicUsize::new(0));
    run(ConflictAction::Overwrite, asked.clone()).await.unwrap();
    assert_eq!(asked.load(Ordering::SeqCst), 1, "one answer for all three");
    for i in 0..3 {
        assert_eq!(
            std::fs::read(dst.join(format!("f{i}"))).unwrap(),
            pat(5000, i)
        );
    }
    // The user changes the files, then the same transfer is continued (a requeue shares the ledger).
    for i in 0..3 {
        std::fs::write(dst.join(format!("f{i}")), b"THE USER'S NEWER WORK").unwrap();
    }
    let asked = Arc::new(AtomicUsize::new(0));
    run(ConflictAction::Skip, asked.clone()).await.unwrap();
    assert!(
        asked.load(Ordering::SeqCst) >= 1,
        "the old answer was applied to files it was never about"
    );
    for i in 0..3 {
        assert_eq!(
            std::fs::read(dst.join(format!("f{i}"))).unwrap(),
            b"THE USER'S NEWER WORK"
        );
    }
}

// ---- a remote directory that folds case ---------------------------------------------------------------

/// `A` and `a` in one tree, uploaded to a directory that folds case: the second is a reported collision (it
/// used to be published over our own copy of the first). The directory is asked once (a probe file with a
/// lower-case name, looked up in upper case, removed again); on a directory that does not fold both arrive.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_case_folding_remote_directory_makes_a_and_a_a_reported_collision() {
    for folds in [true, false] {
        let mem = Mem::new();
        mem.dir("/up/t");
        let (c, _h) = serve(&mem, posix(), move |r: &Req| {
            if folds
                && r.ty == LSTAT
                && r.path
                    .as_deref()
                    .and_then(|p| p.rsplit('/').next())
                    .is_some_and(|n| n.starts_with(".NEKOCASE-"))
            {
                return Hook::Reply(vec![attrs(r.id, 0o100_600, Some(0))]);
            }
            Hook::Pass
        })
        .await;
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("t");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("A"), b"UPPER").unwrap();
        std::fs::write(root.join("a"), b"lower").unwrap();
        let r = run_transfer(
            &Place::Local(root),
            &Place::Remote(c, "/up/t".into()),
            opts(),
            ControlToken::new(),
            |_| {},
        )
        .await;
        let names = mem.list("/up/t");
        if folds {
            assert_eq!(names.len(), 1, "folds: {names:?} {r:?}");
            let n = &names[0];
            let want: &[u8] = if n == "A" { b"UPPER" } else { b"lower" };
            assert_eq!(mem.read(&format!("/up/t/{n}")).as_deref(), Some(want));
        } else {
            assert_eq!(names, ["A", "a"], "{r:?}");
            assert_eq!(mem.read("/up/t/A").as_deref(), Some(&b"UPPER"[..]));
            assert_eq!(mem.read("/up/t/a").as_deref(), Some(&b"lower"[..]));
        }
    }
}

/// A probe whose connection is lost between creating and removing its two files leaves them; the ledger knows
/// them, and the next probe of the same transfer (a new session) removes them. Before the probe files were
/// recorded there was nobody to.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn f5_a_probe_interrupted_by_a_lost_connection_is_cleaned_up_later() {
    let mem = Mem::new();
    mem.dir("/up");
    let (c1, _h1) = serve(&mem, posix(), |r: &Req| {
        if r.ty == RENAME && r.path.as_deref().is_some_and(|p| p.contains("/.probe.")) {
            return Hook::Kill;
        }
        Hook::Pass
    })
    .await;
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("x");
    std::fs::write(&src, pat(50_000, 1)).unwrap();
    let temps = TempFiles::new();
    let r1 = run_transfer_with(
        &Place::Local(src.clone()),
        &Place::Remote(c1, "/up/x".into()),
        opts(),
        ControlToken::new(),
        hooks(&temps),
    )
    .await;
    assert!(r1.is_err(), "{r1:?}");
    let probes = |m: &Mem| {
        m.list("/up")
            .into_iter()
            .filter(|n| n.starts_with(".probe."))
            .count()
    };
    assert_eq!(probes(&mem), 2, "{:?}", mem.all());
    // A new session, the same transfer: the next probe removes what the lost one left.
    let (c2, _h2) = serve(&mem, posix(), pass_all).await;
    run_transfer_with(
        &Place::Local(src),
        &Place::Remote(c2, "/up/x".into()),
        opts(),
        ControlToken::new(),
        hooks(&temps),
    )
    .await
    .unwrap();
    assert_eq!(probes(&mem), 0, "{:?}", mem.all());
    assert_eq!(mem.read("/up/x").as_deref(), Some(&pat(50_000, 1)[..]));
}

/// `rename(from, to, false)` looks at the target first, so it is a no-replace rename on a server whose own
/// rename replaces.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rename_without_overwrite_never_replaces_even_on_a_server_that_would() {
    let mem = Mem::new();
    mem.file("/d/a", b"A".to_vec(), 0o644, 5);
    mem.file("/d/b", b"B".to_vec(), 0o644, 5);
    let (c, _h) = serve(
        &mem,
        ServerCfg {
            rename_replaces: true,
            ..ServerCfg::default()
        },
        pass_all,
    )
    .await;
    let e = c.rename("/d/a", "/d/b", false).await.unwrap_err();
    assert!(matches!(e, SftpError::Exists { .. }), "{e}");
    assert_eq!(mem.read("/d/b").as_deref(), Some(&b"B"[..]));
    assert_eq!(mem.read("/d/a").as_deref(), Some(&b"A"[..]));
}

/// F6. The listing is stale: the source grew between the listing and the open. The handle says so, and the copy
/// is planned again with the handle's facts instead of publishing the first (old) number of bytes of the new file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn f6_a_source_changed_between_the_listing_and_the_open_is_planned_again() {
    let mem = Mem::new();
    let old = vec![b'A'; 300_000];
    let new = vec![b'B'; 450_000];
    mem.file("/src/x", old, 0o644, 1000);
    let (m2, once) = (mem.clone(), Arc::new(AtomicBool::new(false)));
    let new2 = new.clone();
    let (c, _h) = serve(&mem, posix(), move |r: &Req| {
        // The first open of the source for reading finds a newer file than the one listed.
        if r.ty == OPEN && r.path.as_deref() == Some("/src/x") && !once.swap(true, Ordering::SeqCst)
        {
            m2.file("/src/x", new2.clone(), 0o644, 1001);
        }
        Hook::Pass
    })
    .await;
    let d = tempfile::tempdir().unwrap();
    let dst = d.path().join("out");
    let r = run_transfer(
        &Place::Remote(c, "/src/x".into()),
        &Place::Local(dst.clone()),
        opts(),
        ControlToken::new(),
        |_| {},
    )
    .await;
    assert!(r.is_ok(), "{r:?}");
    assert_eq!(
        std::fs::read(&dst).unwrap(),
        new,
        "the old length of the new file"
    );
}

/// F1 (the guard on the open handle). The partial file is a regular file when `lstat` looks, and a link by the time
/// the open runs (SFTP v3 cannot refuse a link on open). The handle is the user's file, whose size and time are not
/// those `lstat` saw: not continued, and not written through.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn f1_a_link_swapped_in_between_the_look_and_the_open_is_not_written_through() {
    let mem = Mem::new();
    mem.dir("/up");
    let n = 600_000;
    let data = pat(n, 4);
    let writes = Arc::new(AtomicUsize::new(0));
    let w2 = writes.clone();
    let (c1, _h1) = serve(&mem, posix(), move |r: &Req| {
        if r.ty == WRITE && w2.fetch_add(1, Ordering::SeqCst) == 6 {
            return Hook::Kill;
        }
        Hook::Pass
    })
    .await;
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("x");
    std::fs::write(&src, &data).unwrap();
    let temps = TempFiles::new();
    let r1 = run_transfer_with(
        &Place::Local(src.clone()),
        &Place::Remote(c1, "/up/x".into()),
        opts(),
        ControlToken::new(),
        hooks(&temps),
    )
    .await;
    assert!(r1.is_err(), "{r1:?}");
    let names = temps_in(&mem, "/up");
    assert_eq!(names.len(), 1);
    let tmp = format!("/up/{}", names[0]);
    let have = mem.read(&tmp).map_or(0, |v| v.len());
    assert!(have > 0 && have < n);
    // (The user's file is longer than our partial file: a server compares size and time of the handle with what lstat saw.)
    let mut precious = data[..have].to_vec();
    precious.extend_from_slice(b" ... and the rest of the user's file");
    mem.file("/home/u/precious", precious.clone(), 0o600, 7);
    let (m2, t2, swapped) = (mem.clone(), tmp.clone(), Arc::new(AtomicBool::new(false)));
    let (c2, _h2) = serve(&mem, posix(), move |r: &Req| {
        // The open that continues the partial file (WRITE only: not the read of the tail check) finds a link where the file was.
        if r.ty == OPEN
            && r.path.as_deref() == Some(t2.as_str())
            && r.flags == 0x02
            && !swapped.swap(true, Ordering::SeqCst)
        {
            m2.remove(&t2);
            m2.symlink(&t2, "/home/u/precious");
        }
        Hook::Pass
    })
    .await;
    let r2 = run_transfer_with(
        &Place::Local(src),
        &Place::Remote(c2, "/up/x".into()),
        opts(),
        ControlToken::new(),
        hooks(&temps),
    )
    .await;
    assert!(r2.is_ok(), "{r2:?}");
    assert_eq!(
        mem.read("/home/u/precious").as_deref(),
        Some(&precious[..]),
        "the user's file was written through the link"
    );
    assert_eq!(mem.read("/up/x").as_deref(), Some(&data[..]));
}
