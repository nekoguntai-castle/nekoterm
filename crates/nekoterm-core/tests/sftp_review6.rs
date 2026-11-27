#![cfg(all(feature = "ssh", unix))]
//! Sixth review: resume after a failed or lost pipelined write, files at our temporary names, probe files.
mod common;
use common::scripted_sftp::*;
use nekoterm_core::ssh::sftp::*;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

fn opts() -> TransferOptions {
    TransferOptions {
        name_rules: LocalNameRules::UNIX,
        progress_interval: Duration::from_millis(10),
        ..TransferOptions::default()
    }
}

/// A directory where the account may create but not delete: the case probe leaves its file, and
/// `find_orphans` must list it (its name is of the `.NAME.<16 hex>.nekopart` form of our temporary names).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r6_case_probe_left_in_no_delete_dir_is_not_listed() {
    let mem = Mem::new();
    mem.dir("/up/t");
    let (c, _h) = serve(
        &mem,
        ServerCfg {
            posix_rename: true,
            ..ServerCfg::default()
        },
        |r: &Req| {
            if r.ty == REMOVE && r.path.as_deref().is_some_and(|p| p.contains(".probe.")) {
                return Hook::Reply(vec![status(r.id, FX_PERMISSION_DENIED)]);
            }
            Hook::Pass
        },
    )
    .await;
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("t");
    std::fs::create_dir_all(root.join("s1")).unwrap();
    std::fs::write(root.join("a"), b"x").unwrap();
    std::fs::write(root.join("s1/b"), b"y").unwrap();
    let r = run_transfer(
        &Place::Local(root),
        &Place::Remote(c.clone(), "/up/t".into()),
        opts(),
        ControlToken::new(),
        |_| {},
    )
    .await;
    eprintln!("result {r:?}");
    let left: Vec<String> = mem
        .all()
        .into_iter()
        .filter(|n| n.contains(".probe."))
        .collect();
    eprintln!("left: {left:?}");
    let orph = find_orphans_in_tree(&Place::Remote(c.clone(), "/up/t".into()), 3)
        .await
        .unwrap();
    eprintln!(
        "orphans: {:?}",
        orph.iter().map(|o| o.name.to_string()).collect::<Vec<_>>()
    );
    assert!(
        !left.is_empty(),
        "the removal was refused, so the probe files must be there"
    );
    let listed: Vec<String> = orph.iter().map(|o| o.name.to_string()).collect();
    for l in &left {
        let leaf = l.rsplit('/').next().unwrap_or(l);
        assert!(
            listed.iter().any(|n| n == leaf),
            "probe file {l} left and not listed: {listed:?}"
        );
    }
}

/// In-order server: one pipelined write fails (a momentary quota or I/O error), the later writes already in
/// flight succeed. The attempt fails and keeps its partial file (default); a retry/requeue resumes at its size.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r6_resume_after_a_failed_write_publishes_a_hole() {
    let mem = Mem::new();
    mem.dir("/up");
    let n = 2_000_000usize;
    let src_bytes: Vec<u8> = (0..n).map(|i| (i % 251) as u8 + 1).collect();
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("x");
    std::fs::write(&src, &src_bytes).unwrap();
    let once = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let o2 = once.clone();
    let (c1, _h1) = serve(
        &mem,
        ServerCfg {
            posix_rename: true,
            ..ServerCfg::default()
        },
        move |r: &Req| {
            if r.ty == WRITE && r.offset == 5 * 32768 && !o2.swap(true, Ordering::SeqCst) {
                return Hook::Reply(vec![status(r.id, FX_FAILURE)]);
            }
            Hook::Pass
        },
    )
    .await;
    let temps = TempFiles::new();
    let hooks = || TransferHooks {
        temps: temps.clone(),
        ..TransferHooks::default()
    };
    let r1 = run_transfer_with(
        &Place::Local(src.clone()),
        &Place::Remote(c1.clone(), "/up/x".into()),
        opts(),
        ControlToken::new(),
        hooks(),
    )
    .await;
    eprintln!("first: {r1:?}; files: {:?}", mem.all());
    let r2 = run_transfer_with(
        &Place::Local(src.clone()),
        &Place::Remote(c1, "/up/x".into()),
        opts(),
        ControlToken::new(),
        hooks(),
    )
    .await;
    eprintln!("second: {r2:?}");
    let got = mem.read("/up/x").unwrap_or_default();
    let bad = got.iter().zip(&src_bytes).position(|(a, b)| a != b);
    assert!(
        got == src_bytes,
        "published copy differs from the source (len {} vs {}, first diff at {bad:?})",
        got.len(),
        n
    );
}

/// A server that executes pipelined writes out of order (or drops one) and then loses the connection:
/// the partial file's size is the highest offset written, not the contiguous prefix. The resume after
/// the lost connection starts at that size; the tail check (last 64 KiB) matches; the hole is published.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r6_resume_after_lost_connection_publishes_a_hole() {
    let mem = Mem::new();
    mem.dir("/up");
    let n = 2_000_000usize;
    let src_bytes: Vec<u8> = (0..n).map(|i| (i % 251) as u8 + 1).collect();
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("x");
    std::fs::write(&src, &src_bytes).unwrap();
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let f2 = flag.clone();
    let (c1, _h1) = serve(
        &mem,
        ServerCfg {
            posix_rename: true,
            ..ServerCfg::default()
        },
        move |r: &Req| {
            if f2.load(Ordering::SeqCst) {
                return Hook::Kill;
            }
            if r.ty == WRITE && r.offset == 5 * 32768 {
                return Hook::Silence; // not executed (still queued in a worker when the connection died)
            }
            if r.ty == WRITE && r.offset == 20 * 32768 {
                f2.store(true, Ordering::SeqCst);
            }
            Hook::Pass
        },
    )
    .await;
    let temps = TempFiles::new();
    let hooks = || TransferHooks {
        temps: temps.clone(),
        ..TransferHooks::default()
    };
    let r1 = run_transfer_with(
        &Place::Local(src.clone()),
        &Place::Remote(c1, "/up/x".into()),
        opts(),
        ControlToken::new(),
        hooks(),
    )
    .await;
    eprintln!("first: {r1:?}; files: {:?}", mem.all());
    let (c2, _h2) = serve(
        &mem,
        ServerCfg {
            posix_rename: true,
            ..ServerCfg::default()
        },
        pass_all,
    )
    .await;
    let r2 = run_transfer_with(
        &Place::Local(src.clone()),
        &Place::Remote(c2, "/up/x".into()),
        opts(),
        ControlToken::new(),
        hooks(),
    )
    .await;
    eprintln!("second: {r2:?}");
    let got = mem.read("/up/x").unwrap_or_default();
    let bad = got.iter().zip(&src_bytes).position(|(a, b)| a != b);
    assert!(
        got == src_bytes,
        "published copy differs from the source (len {} vs {}, first diff at {bad:?})",
        got.len(),
        n
    );
}

/// A file at the name of our temporary file that the ledger does not record (here: it appears just before the
/// create, as after an application restart or when somebody plants it) is never removed or written through.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r6_a_file_at_our_remote_temporary_name_is_not_removed() {
    let mem = Mem::new();
    mem.dir("/up");
    let planted = Arc::new(std::sync::Mutex::new(None::<String>));
    let (m2, p2) = (mem.clone(), planted.clone());
    let (c, _h) = serve(
        &mem,
        ServerCfg {
            posix_rename: true,
            ..ServerCfg::default()
        },
        move |r: &Req| {
            let p = r.path.as_deref().unwrap_or("");
            if r.ty == OPEN && p.contains(".nekopart") && !p.contains(".probe.") {
                let mut g = p2.lock().unwrap();
                if g.is_none() {
                    m2.file(p, b"THE USER'S FILE".to_vec(), 0o600, 0);
                    *g = Some(p.to_string());
                }
            }
            Hook::Pass
        },
    )
    .await;
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("x");
    let body: Vec<u8> = (0..100_000usize).map(|i| (i % 251) as u8 + 1).collect();
    std::fs::write(&src, &body).unwrap();
    let r = run_transfer(
        &Place::Local(src),
        &Place::Remote(c, "/up/x".into()),
        opts(),
        ControlToken::new(),
        |_| {},
    )
    .await;
    assert!(r.is_ok(), "{r:?}");
    assert_eq!(mem.read("/up/x").unwrap_or_default(), body);
    let at = planted
        .lock()
        .unwrap()
        .clone()
        .expect("the hook did not run");
    assert_eq!(
        mem.read(&at).as_deref(),
        Some(&b"THE USER'S FILE"[..]),
        "the file at our temporary name was removed"
    );
}

/// The ledger is gone (an application restart): what an earlier run left is not continued (nothing says it is
/// ours, or how far it is good) and not removed; the copy is made again under another name.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r6_a_new_ledger_does_not_continue_or_remove_a_leftover() {
    let mem = Mem::new();
    mem.dir("/up");
    let n = 2_000_000usize;
    let src_bytes: Vec<u8> = (0..n).map(|i| (i % 251) as u8 + 1).collect();
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("x");
    std::fs::write(&src, &src_bytes).unwrap();
    let once = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let o2 = once.clone();
    let (c, _h) = serve(
        &mem,
        ServerCfg {
            posix_rename: true,
            ..ServerCfg::default()
        },
        move |r: &Req| {
            if r.ty == WRITE && r.offset == 5 * 32768 && !o2.swap(true, Ordering::SeqCst) {
                return Hook::Reply(vec![status(r.id, FX_FAILURE)]);
            }
            Hook::Pass
        },
    )
    .await;
    let r1 = run_transfer(
        &Place::Local(src.clone()),
        &Place::Remote(c.clone(), "/up/x".into()),
        opts(),
        ControlToken::new(),
        |_| {},
    )
    .await;
    eprintln!("first: {r1:?}");
    let left: Vec<String> = mem
        .all()
        .into_iter()
        .filter(|n| n.ends_with(".nekopart"))
        .collect();
    let before: Vec<(String, usize)> = left
        .iter()
        .map(|n| (n.clone(), mem.read(n).map_or(0, |b| b.len())))
        .collect();
    let r2 = run_transfer(
        &Place::Local(src),
        &Place::Remote(c, "/up/x".into()),
        opts(),
        ControlToken::new(),
        |_| {},
    )
    .await;
    assert!(r2.is_ok(), "{r2:?}");
    assert_eq!(mem.read("/up/x").unwrap_or_default(), src_bytes);
    for (name, len) in before {
        assert_eq!(
            mem.read(&name).map(|b| b.len()),
            Some(len),
            "the leftover {name} was touched"
        );
    }
}

/// A decided replace is the engine's own `lstat` of the target and one `posix-rename`: no second look at
/// the target and no `realpath` of the temporary name (those were three more round trips per file).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r6_a_replace_sends_posix_rename_without_further_lookups() {
    let mem = Mem::new();
    mem.dir("/up");
    mem.file("/up/x", b"OLD".to_vec(), 0o644, 1_000);
    let realpaths = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (rp, posix) = (
        realpaths.clone(),
        Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    );
    let px = posix.clone();
    let (c, _h) = serve(
        &mem,
        ServerCfg {
            posix_rename: true,
            ..ServerCfg::default()
        },
        move |r: &Req| {
            let p = r.path.as_deref().unwrap_or("");
            if r.ty == REALPATH && p.contains(".nekopart") {
                rp.fetch_add(1, Ordering::SeqCst);
            }
            if r.ty == EXTENDED && r.path2.is_some() {
                px.fetch_add(1, Ordering::SeqCst);
            }
            Hook::Pass
        },
    )
    .await;
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("x");
    let body = vec![5u8; 50_000];
    std::fs::write(&src, &body).unwrap();
    let o = TransferOptions {
        conflict: ConflictPolicy::Overwrite,
        ..opts()
    };
    let r = run_transfer(
        &Place::Local(src),
        &Place::Remote(c, "/up/x".into()),
        o,
        ControlToken::new(),
        |_| {},
    )
    .await;
    assert!(r.is_ok(), "{r:?}");
    assert_eq!(mem.read("/up/x").unwrap_or_default(), body);
    assert_eq!(
        realpaths.load(Ordering::SeqCst),
        0,
        "realpath of the temporary name before the rename"
    );
    assert_eq!(posix.load(Ordering::SeqCst), 1, "one posix-rename");
}

/// A link swapped in at the temporary name after the last write: the name is looked at before the rename
/// (type, size, time against what the handle said), and the file fails; nothing is published.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r6_a_link_swapped_in_at_the_remote_temporary_name_is_not_published() {
    for replace in [false, true] {
        let mem = Mem::new();
        mem.dir("/up");
        mem.file("/up/victim", b"VICTIM".to_vec(), 0o644, 1_000);
        if replace {
            mem.file("/up/x", b"OLD".to_vec(), 0o644, 1_000);
        }
        let m2 = mem.clone();
        let (c, _h) = serve(
            &mem,
            ServerCfg {
                posix_rename: true,
                ..ServerCfg::default()
            },
            move |r: &Req| {
                let p = r.path.as_deref().unwrap_or("");
                if r.ty == LSTAT && p.contains(".nekopart") && m2.kind(p) == Some(Node::File) {
                    m2.remove(p);
                    m2.symlink(p, "/up/victim");
                }
                Hook::Pass
            },
        )
        .await;
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("x");
        std::fs::write(&src, vec![5u8; 50_000]).unwrap();
        let o = TransferOptions {
            conflict: ConflictPolicy::Overwrite,
            ..opts()
        };
        let r = run_transfer(
            &Place::Local(src),
            &Place::Remote(c, "/up/x".into()),
            o,
            ControlToken::new(),
            |_| {},
        )
        .await;
        eprintln!("replace={replace}: {r:?}");
        assert_eq!(mem.read("/up/victim").as_deref(), Some(&b"VICTIM"[..]));
        assert_ne!(
            mem.kind("/up/x"),
            Some(Node::Link),
            "replace={replace}: the link was published"
        );
        if replace {
            assert_eq!(
                mem.read("/up/x").as_deref(),
                Some(&b"OLD"[..]),
                "the original was replaced by a swapped name"
            );
        } else {
            assert!(!mem.exists("/up/x"), "something was published");
        }
    }
}

/// The removal of a case probe file is refused once (a momentary error, not "no such file"): the probe is not
/// forgotten, so the next probe or the end of the transfer removes it. (Forgetting it left a hidden file nobody
/// would ever remove.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r6_a_case_probe_whose_removal_was_refused_once_is_removed_later() {
    let mem = Mem::new();
    mem.dir("/up/t");
    let denied = Arc::new(std::sync::Mutex::new((None::<String>, false)));
    let d2 = denied.clone();
    let (c, _h) = serve(
        &mem,
        ServerCfg {
            posix_rename: true,
            ..ServerCfg::default()
        },
        move |r: &Req| {
            let p = r.path.as_deref().unwrap_or("");
            let mut g = d2.lock().unwrap();
            // (The case probe looks up the upper-case spelling of its file; that names the probe.)
            if r.ty == LSTAT
                && p.rsplit('/')
                    .next()
                    .is_some_and(|n| n.starts_with(".PROBE."))
                && g.0.is_none()
            {
                let leaf = p.rsplit('/').next().unwrap_or("").to_lowercase();
                g.0 = Some(
                    p.rsplit_once('/')
                        .map_or(String::new(), |(d, _)| d.to_string())
                        + "/"
                        + &leaf,
                );
            }
            if r.ty == REMOVE && !g.1 && g.0.as_deref() == Some(p) {
                g.1 = true;
                return Hook::Reply(vec![status(r.id, FX_FAILURE)]);
            }
            Hook::Pass
        },
    )
    .await;
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("t");
    std::fs::create_dir_all(root.join("s1")).unwrap();
    std::fs::write(root.join("a"), b"x").unwrap();
    std::fs::write(root.join("s1/b"), b"y").unwrap();
    let r = run_transfer(
        &Place::Local(root),
        &Place::Remote(c, "/up/t".into()),
        opts(),
        ControlToken::new(),
        |_| {},
    )
    .await;
    assert!(r.is_ok(), "{r:?}");
    assert!(
        denied.lock().unwrap().1,
        "the removal was never refused: the test did not test anything"
    );
    let left: Vec<String> = mem
        .all()
        .into_iter()
        .filter(|n| n.contains(".probe."))
        .collect();
    assert!(left.is_empty(), "a probe file nobody will remove: {left:?}");
}
