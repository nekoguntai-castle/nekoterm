#![cfg(all(feature = "ssh", unix))]
//! Seventh review: a file swapped in at the remote temporary name is never removed or published (and its
//! retry goes under another name); the temporary file must be exactly as long as the source; the look at the
//! temporary name is the last thing before the rename, and ignores the modification time.
mod common;
use common::scripted_sftp::*;
use nekoterm_core::ssh::sftp::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

fn opts() -> TransferOptions {
    TransferOptions {
        name_rules: LocalNameRules::UNIX,
        progress_interval: Duration::from_millis(10),
        ..TransferOptions::default()
    }
}

fn posix() -> ServerCfg {
    ServerCfg {
        posix_rename: true,
        ..ServerCfg::default()
    }
}

fn body(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i % 251) as u8 + 1).collect()
}

/// Somebody's regular file swapped in at the remote temporary name after the last write: the look before the
/// publish refuses it, and neither the retry nor the clean-up (with or without `keep_partial_on_failure`)
/// removes it; the copy goes on under another name and is published.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r7_a_file_swapped_in_at_the_remote_temp_survives_every_retry() {
    for keep in [true, false] {
        for replace in [false, true] {
            let mem = Mem::new();
            mem.dir("/up");
            if replace {
                mem.file("/up/x", b"OLD".to_vec(), 0o644, 1_000);
            }
            let m2 = mem.clone();
            let once = Arc::new(AtomicBool::new(false));
            let swapped: Arc<std::sync::Mutex<Option<String>>> =
                Arc::new(std::sync::Mutex::new(None));
            let s2 = swapped.clone();
            let (c, _h) = serve(&mem, posix(), move |r: &Req| {
                let p = r.path.as_deref().unwrap_or("");
                if r.ty == LSTAT
                    && p.contains(".nekopart")
                    && m2.kind(p) == Some(Node::File)
                    && !once.swap(true, Ordering::SeqCst)
                {
                    m2.remove(p);
                    m2.file(p, b"SOMEBODY ELSE'S FILE".to_vec(), 0o644, 2_000);
                    *s2.lock().unwrap() = Some(p.to_string());
                }
                Hook::Pass
            })
            .await;
            let d = tempfile::tempdir().unwrap();
            let src = d.path().join("x");
            let data = body(50_000);
            std::fs::write(&src, &data).unwrap();
            let o = || TransferOptions {
                conflict: ConflictPolicy::Overwrite,
                keep_partial_on_failure: keep,
                ..opts()
            };
            let temps = TempFiles::new();
            let hooks = || TransferHooks {
                temps: temps.clone(),
                ..TransferHooks::default()
            };
            for round in 1..=2 {
                let r = run_transfer_with(
                    &Place::Local(src.clone()),
                    &Place::Remote(c.clone(), "/up/x".into()),
                    o(),
                    ControlToken::new(),
                    hooks(),
                )
                .await;
                let at = swapped.lock().unwrap().clone().expect("the swap happened");
                assert_eq!(
                    mem.read(&at).as_deref(),
                    Some(&b"SOMEBODY ELSE'S FILE"[..]),
                    "keep={keep} replace={replace} round {round}: the file that was not ours was removed ({r:?})"
                );
                assert_eq!(
                    mem.read("/up/x").unwrap_or_default(),
                    data,
                    "keep={keep} replace={replace} round {round}: {r:?}"
                );
            }
            let _ = temps.remove_all(Duration::from_secs(5)).await;
            let at = swapped.lock().unwrap().clone().unwrap();
            assert_eq!(
                mem.read(&at).as_deref(),
                Some(&b"SOMEBODY ELSE'S FILE"[..]),
                "keep={keep} replace={replace}: the clean-up removed it"
            );
        }
    }
}

/// What the check cannot see: a regular file of the same size put at the temporary name after our last write is
/// published as ours (the README says so).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r7_a_same_size_regular_file_swapped_in_is_published_known_gap() {
    let mem = Mem::new();
    mem.dir("/up");
    let m2 = mem.clone();
    let once = Arc::new(AtomicBool::new(false));
    let (c, _h) = serve(&mem, posix(), move |r: &Req| {
        let p = r.path.as_deref().unwrap_or("");
        if r.ty == LSTAT
            && p.contains(".nekopart")
            && m2.kind(p) == Some(Node::File)
            && !once.swap(true, Ordering::SeqCst)
        {
            let len = m2.read(p).map_or(0, |b| b.len());
            m2.remove(p);
            m2.file(p, vec![b'S'; len], 0o644, 2_000);
        }
        Hook::Pass
    })
    .await;
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("x");
    std::fs::write(&src, body(50_000)).unwrap();
    let r = run_transfer(
        &Place::Local(src),
        &Place::Remote(c, "/up/x".into()),
        opts(),
        ControlToken::new(),
        |_| {},
    )
    .await;
    assert!(r.is_ok(), "{r:?}");
    assert_eq!(
        mem.read("/up/x").unwrap_or_default(),
        vec![b'S'; 50_000],
        "documented gap: the swapped file of the same size is what is published"
    );
}

/// A server may set the modification time when the handle is closed: that must not stop the publish.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r7_a_changed_modification_time_of_the_temporary_file_does_not_stop_the_publish() {
    let mem = Mem::new();
    mem.dir("/up");
    let m2 = mem.clone();
    let once = Arc::new(AtomicBool::new(false));
    let (c, _h) = serve(&mem, posix(), move |r: &Req| {
        let p = r.path.as_deref().unwrap_or("");
        if r.ty == LSTAT
            && p.contains(".nekopart")
            && m2.kind(p) == Some(Node::File)
            && !once.swap(true, Ordering::SeqCst)
        {
            let data = m2.read(p).unwrap_or_default();
            m2.remove(p);
            m2.file(p, data, 0o600, 3_000_000);
        }
        Hook::Pass
    })
    .await;
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("x");
    let data = body(50_000);
    std::fs::write(&src, &data).unwrap();
    let r = run_transfer(
        &Place::Local(src),
        &Place::Remote(c, "/up/x".into()),
        opts(),
        ControlToken::new(),
        |_| {},
    )
    .await;
    assert!(r.is_ok(), "{r:?}");
    assert_eq!(mem.read("/up/x").unwrap_or_default(), data);
    assert!(
        mem.all().iter().all(|n| !n.ends_with(".nekopart")),
        "a second copy was made under another name: {:?}",
        mem.all()
    );
}

/// A temporary file that somebody extended between two attempts is not continued and not published with the
/// trailing junk; the copy is made again under another name, and the extended file is left alone.
/// The same for an extension between our last write and the publish.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r7_a_temporary_file_extended_by_a_third_party_is_never_published_with_junk() {
    for between_attempts in [true, false] {
        let mem = Mem::new();
        mem.dir("/up");
        let n = 2_000_000usize;
        let data = body(n);
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("x");
        std::fs::write(&src, &data).unwrap();
        let fail_once = Arc::new(AtomicBool::new(false));
        let ext_once = Arc::new(AtomicBool::new(false));
        let armed = Arc::new(AtomicBool::new(!between_attempts));
        let (m2, a2, f2, e2) = (
            mem.clone(),
            armed.clone(),
            fail_once.clone(),
            ext_once.clone(),
        );
        let (c, _h) = serve(&mem, posix(), move |r: &Req| {
            let p = r.path.as_deref().unwrap_or("");
            if between_attempts
                && r.ty == WRITE
                && r.offset == 5 * 32768
                && !f2.swap(true, Ordering::SeqCst)
            {
                return Hook::Reply(vec![status(r.id, FX_FAILURE)]);
            }
            if r.ty == LSTAT
                && p.contains(".nekopart")
                && a2.load(Ordering::SeqCst)
                && m2.kind(p) == Some(Node::File)
                && !e2.swap(true, Ordering::SeqCst)
            {
                let mut v = m2.read(p).unwrap_or_default();
                v.extend_from_slice(b"JUNK JUNK JUNK");
                m2.file(p, v, 0o600, 1);
            }
            Hook::Pass
        })
        .await;
        let temps = TempFiles::new();
        let hooks = || TransferHooks {
            temps: temps.clone(),
            ..TransferHooks::default()
        };
        let r1 = run_transfer_with(
            &Place::Local(src.clone()),
            &Place::Remote(c.clone(), "/up/x".into()),
            opts(),
            ControlToken::new(),
            hooks(),
        )
        .await;
        if between_attempts {
            // (The partial file the failed write left: a third party appends to it.)
            let partial: Vec<String> = mem
                .all()
                .into_iter()
                .filter(|p| p.ends_with(".nekopart"))
                .collect();
            assert_eq!(partial.len(), 1, "{r1:?} {:?}", mem.all());
            let mut v = mem.read(&partial[0]).unwrap();
            v.extend(vec![0xEEu8; n]);
            mem.file(&partial[0], v, 0o600, 1);
            armed.store(false, Ordering::SeqCst);
        }
        let r2 = run_transfer_with(
            &Place::Local(src.clone()),
            &Place::Remote(c, "/up/x".into()),
            opts(),
            ControlToken::new(),
            hooks(),
        )
        .await;
        let got = mem.read("/up/x").unwrap_or_default();
        assert!(
            got == data,
            "between_attempts={between_attempts}: published {} bytes (source {n}), first diff at {:?}; {r1:?} {r2:?}",
            got.len(),
            got.iter().zip(&data).position(|(a, b)| a != b)
        );
        // The extended file is somebody's: it is still there, longer than the source and not rewritten, after
        // the attempt and after the clean-up.
        let _ = temps.remove_all(Duration::from_secs(5)).await;
        let left: Vec<String> = mem
            .all()
            .into_iter()
            .filter(|p| p.ends_with(".nekopart") && !p.contains(".probe."))
            .collect();
        assert_eq!(
            left.len(),
            1,
            "between_attempts={between_attempts}: {:?}",
            mem.all()
        );
        let theirs = mem.read(&left[0]).unwrap_or_default();
        assert!(
            theirs.len() > n && theirs[n..].iter().any(|b| *b == 0xEE || *b == b'J'),
            "between_attempts={between_attempts}: the extended file was removed or rewritten ({} bytes)",
            theirs.len()
        );
    }
}

/// The look at the temporary name is the last request before the rename of a replace: the temporary name is
/// looked at first, then the target, then `posix-rename` goes out with nothing in between.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r7_the_look_at_the_temporary_name_comes_before_the_look_at_the_target() {
    let mem = Mem::new();
    mem.dir("/up");
    mem.file("/up/x", b"OLD".to_vec(), 0o644, 1_000);
    let seq: Arc<std::sync::Mutex<Vec<(u8, String)>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let s2 = seq.clone();
    let (c, _h) = serve(&mem, posix(), move |r: &Req| {
        let p = r.path.as_deref().unwrap_or("").to_string();
        let posix = r.ty == EXTENDED && r.path2.is_some();
        if (r.ty == LSTAT || r.ty == REALPATH || r.ty == RENAME || posix) && !p.contains(".probe.")
        {
            s2.lock().unwrap().push((if posix { 255 } else { r.ty }, p));
        }
        Hook::Pass
    })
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
    assert!(r.is_ok(), "{r:?}");
    let seq = seq.lock().unwrap().clone();
    let at = seq
        .iter()
        .position(|(t, _)| *t == 255)
        .expect("a posix-rename");
    let (before_ty, before_path) = &seq[at - 1];
    assert_eq!(
        (*before_ty, before_path.as_str()),
        (LSTAT, "/up/x"),
        "the request before posix-rename is the look at the target: {seq:?}"
    );
    let temp_look = seq[..at]
        .iter()
        .rposition(|(t, p)| *t == LSTAT && p.contains(".nekopart"))
        .expect("a look at the temporary name");
    assert!(
        temp_look < at - 1,
        "the temporary name is looked at before the target: {seq:?}"
    );
}
