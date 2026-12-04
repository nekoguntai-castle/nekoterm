//! Regression tests for the second independent review of the SFTP engine (items 1 to 11 of
//! its brief and the implicit-state findings). Scripted in-memory server, no docker. Each test
//! names the item it guards.

use super::common;
use common::scripted_sftp::*;
use nekoterm_core::ssh::sftp::*;
use std::path::Path;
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
fn spec(src: &Path, dst: &Path, o: TransferOptions) -> TransferSpec {
    TransferSpec {
        source: Location::Local(src.into()),
        destination: Location::Local(dst.into()),
        options: o,
        priority: 0,
    }
}
async fn next(ev: &QueueEvents) -> QueueEvent {
    tokio::time::timeout(Duration::from_secs(30), ev.recv())
        .await
        .expect("event")
}
fn ls(d: &Path) -> Vec<String> {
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
fn partials(d: &Path) -> Vec<String> {
    ls(d)
        .into_iter()
        .filter(|n| n.ends_with(".nekopart"))
        .collect()
}
fn ident(dest: &[u8], src: &[u8], size: Option<u64>, mtime: Option<u32>, server: &str) -> String {
    use sha1::{Digest, Sha1};
    let mut h = Sha1::new();
    for part in [dest, src, server.as_bytes()] {
        h.update((part.len() as u64).to_be_bytes());
        h.update(part);
    }
    h.update(size.map_or([0xff; 9], |s| {
        let mut b = [0u8; 9];
        b[1..].copy_from_slice(&s.to_be_bytes());
        b
    }));
    h.update(mtime.map_or([0xff; 5], |m| {
        let mut b = [0u8; 5];
        b[1..].copy_from_slice(&m.to_be_bytes());
        b
    }));
    h.finalize()
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect()
}
async fn wait_paused(ev: &QueueEvents) {
    loop {
        if let QueueEvent::State {
            state: TransferState::Paused,
            ..
        } = next(ev).await
        {
            return;
        }
    }
}

// ---- item 1 ------------------------------------------------------------------------------------

/// Item 1: a file completed after a pause/resume in a tree is not deleted by a later cancel (a
/// stale ledger entry from the paused attempt must not name the final file).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn item1_a_completed_file_is_never_removed_by_a_later_cancel() {
    let d = tempfile::tempdir().unwrap();
    let (src, dst) = (d.path().join("src"), d.path().join("dst"));
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("a"), pat(1_500_000, 1)).unwrap();
    std::fs::write(src.join("b"), pat(6_000_000, 2)).unwrap();
    let q = TransferQueue::new(QueueConfig::default()).unwrap();
    let ev = q.events();
    let mut o = opts();
    o.tree_concurrency = 1;
    o.rate_limit = Some(1_000_000);
    let id = q.enqueue(spec(&src, &dst, o)).unwrap();
    let mut first: Option<String> = None;
    loop {
        match next(&ev).await {
            QueueEvent::File {
                event: FileEvent::Started { path },
                ..
            } if first.is_none() => first = Some(path.to_string()),
            QueueEvent::Progress { progress, .. }
                if first.is_some() && progress.bytes_done > 200_000 =>
            {
                break;
            }
            _ => {}
        }
    }
    q.pause(id);
    wait_paused(&ev).await;
    q.resume(id);
    let first = first.unwrap();
    let mut done_first = false;
    loop {
        match next(&ev).await {
            QueueEvent::File {
                event: FileEvent::Completed { path, .. },
                ..
            } if path.to_string() == first => done_first = true,
            QueueEvent::Progress { progress, .. }
                if done_first && progress.bytes_done > 1_800_000 =>
            {
                break;
            }
            QueueEvent::State { state, .. } if state.is_terminal() => {
                panic!("ended early {state:?}")
            }
            _ => {}
        }
    }
    assert!(
        dst.join(&first).exists(),
        "the first file must exist before the cancel"
    );
    q.cancel(id);
    assert_eq!(q.wait(id).await, Some(TransferState::Cancelled));
    q.wait_cleaned(id).await;
    assert!(
        dst.join(&first).exists(),
        "the completed file {first:?} was deleted by the cancel clean-up: {:?}",
        ls(&dst)
    );
    assert_eq!(
        std::fs::read(dst.join(&first)).unwrap(),
        pat(
            if first == "a" { 1_500_000 } else { 6_000_000 },
            if first == "a" { 1 } else { 2 }
        )
    );
}

// ---- item 2 ------------------------------------------------------------------------------------

struct Reconnect {
    mem: Mem,
    n: AtomicUsize,
}
impl ClientProvider for Reconnect {
    fn client(&self) -> futures_util::future::BoxFuture<'_, Result<SftpClient, SftpError>> {
        Box::pin(async move {
            let k = self.n.fetch_add(1, Ordering::SeqCst);
            let counter = Arc::new(AtomicUsize::new(0));
            let (c, _h) = serve(&self.mem, ServerCfg::default(), move |r: &Req| {
                if k == 0 && r.ty == READ && counter.fetch_add(1, Ordering::SeqCst) == 8 {
                    Hook::Kill
                } else {
                    Hook::Pass
                }
            })
            .await;
            Ok(c)
        })
    }
}

fn fast_retry() -> QueueConfig {
    QueueConfig {
        max_total: 2,
        retry: RetryPolicy {
            max_attempts: 4,
            base_delay: Duration::from_millis(50),
            max_delay: Duration::from_millis(100),
        },
        ..QueueConfig::default()
    }
}

/// Item 2: a retry does not take its own temporary file for the user's: a download, with
/// and a conflict policy of Skip, Overwrite or Ask, killed mid-file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn item2_a_retry_continues_its_own_temporary_file_instead_of_asking_or_skipping() {
    for policy in [
        ConflictPolicy::Skip,
        ConflictPolicy::Overwrite,
        ConflictPolicy::Ask,
    ] {
        let mem = Mem::new();
        let data = pat(4_000_000, 7);
        mem.file("/f", data.clone(), 0o644, 5);
        let q = TransferQueue::new(fast_retry()).unwrap();
        let ep = q.add_endpoint(
            Arc::new(Reconnect {
                mem: mem.clone(),
                n: AtomicUsize::new(0),
            }),
            2,
        );
        let ev = q.events();
        let d = tempfile::tempdir().unwrap();
        let mut o = opts();
        o.conflict = policy;
        o.chunk_size = 32 * 1024;
        let id = q
            .enqueue(TransferSpec {
                source: Location::Remote(ep, "/f".into()),
                destination: Location::Local(d.path().join("f")),
                options: o,
                priority: 0,
            })
            .unwrap();
        let mut asked = 0;
        let st = loop {
            match tokio::time::timeout(Duration::from_secs(30), ev.recv())
                .await
                .expect("event")
            {
                QueueEvent::Conflict { request, .. } => {
                    asked += 1;
                    request.answer(ConflictDecision {
                        action: ConflictAction::Skip,
                        apply_to_all: false,
                    });
                }
                QueueEvent::State { state, .. } if state.is_terminal() => break state,
                _ => {}
            }
        };
        let got = std::fs::read(d.path().join("f")).unwrap_or_default();
        assert_eq!(
            asked, 0,
            "{policy:?}: the user was asked about our own partial file"
        );
        assert!(
            st == TransferState::Completed && got == data,
            "{policy:?}: {st:?} len {} of {} ({:?})",
            got.len(),
            data.len(),
            q.result(id)
        );
        assert!(partials(d.path()).is_empty());
    }
}

// ---- item 3 ------------------------------------------------------------------------------------

/// Item 3: cancel a paused tree upload (temps removed one by one over a slow link), then
/// enqueue the same transfer at once: the new run must not resume temps being deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn item3_a_new_run_after_a_cancel_is_ordered_after_the_cleanup() {
    for via_requeue in [false, true] {
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("src");
        std::fs::create_dir(&src).unwrap();
        for i in 0..8u8 {
            std::fs::write(src.join(format!("f{i}")), pat(1_000_000, i)).unwrap();
        }
        let mem = Mem::new();
        mem.dir("/up");
        let (c, _h) = serve(
            &mem,
            ServerCfg {
                latency: Duration::from_millis(100),
                posix_rename: true,
                ..ServerCfg::default()
            },
            pass_all,
        )
        .await;
        let q = TransferQueue::new(QueueConfig::default()).unwrap();
        let ep = q.add_endpoint(Arc::new(FixedClient(c)), 4);
        let ev = q.events();
        let mk = |rate: Option<u64>| {
            let mut o = opts();
            o.tree_concurrency = 8;
            o.rate_limit = rate;
            TransferSpec {
                source: Location::Local(src.clone()),
                destination: Location::Remote(ep, "/up".into()),
                options: o,
                priority: 0,
            }
        };
        let id = q.enqueue(mk(Some(400_000))).unwrap();
        loop {
            if let QueueEvent::Progress { progress, .. } = next(&ev).await
                && progress.bytes_done > 2_000_000
            {
                break;
            }
        }
        q.pause(id);
        wait_paused(&ev).await;
        q.cancel(id);
        let id2 = if via_requeue {
            q.requeue(id).unwrap()
        } else {
            q.enqueue(mk(None)).unwrap()
        };
        let st = tokio::time::timeout(Duration::from_secs(60), q.wait(id2))
            .await
            .unwrap();
        assert_eq!(
            st,
            Some(TransferState::Completed),
            "via_requeue={via_requeue}: {:?}",
            q.result(id2)
        );
        for i in 0..8u8 {
            assert_eq!(
                mem.read(&format!("/up/f{i}")),
                Some(pat(1_000_000, i)),
                "via_requeue={via_requeue} f{i}"
            );
        }
        assert!(
            mem.list("/up").iter().all(|n| !n.ends_with(".nekopart")),
            "{:?}",
            mem.list("/up")
        );
    }
}

// ---- item 4 ------------------------------------------------------------------------------------

/// Item 4: transferring again a Completed transfer whose destination was deleted copies again.
#[tokio::test(flavor = "multi_thread")]
async fn item4_requeue_of_a_completed_transfer_whose_destination_is_gone_copies_again() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = (d.path().join("a"), d.path().join("b"));
    std::fs::write(&a, pat(100_000, 3)).unwrap();
    let q = TransferQueue::new(QueueConfig::default()).unwrap();
    let id = q.enqueue(spec(&a, &b, opts())).unwrap();
    assert_eq!(q.wait(id).await, Some(TransferState::Completed));
    std::fs::remove_file(&b).unwrap();
    let id2 = q.requeue(id).unwrap();
    assert_eq!(q.wait(id2).await, Some(TransferState::Completed));
    assert_eq!(
        std::fs::read(&b).unwrap(),
        pat(100_000, 3),
        "requeue reported Completed but the destination is missing"
    );
}

/// Item 4: a tree resumed after a pause copies a finished file again if it was deleted meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn item4_a_resumed_tree_notices_a_finished_file_that_was_deleted() {
    let d = tempfile::tempdir().unwrap();
    let (src, dst) = (d.path().join("src"), d.path().join("dst"));
    std::fs::create_dir(&src).unwrap();
    for i in 0..4 {
        std::fs::write(src.join(format!("f{i}")), pat(600_000, i)).unwrap();
    }
    let q = TransferQueue::new(QueueConfig::default()).unwrap();
    let ev = q.events();
    let mut o = opts();
    o.tree_concurrency = 1;
    o.rate_limit = Some(1_200_000);
    let id = q.enqueue(spec(&src, &dst, o)).unwrap();
    let first = loop {
        if let QueueEvent::File {
            event: FileEvent::Completed { path, .. },
            ..
        } = next(&ev).await
        {
            break path.to_string();
        }
    };
    q.pause(id);
    wait_paused(&ev).await;
    std::fs::remove_file(dst.join(&first)).unwrap();
    q.resume(id);
    assert_eq!(q.wait(id).await, Some(TransferState::Completed));
    for i in 0..4 {
        assert_eq!(
            std::fs::read(dst.join(format!("f{i}"))).unwrap(),
            pat(600_000, i),
            "f{i}"
        );
    }
}

// ---- item 5 ------------------------------------------------------------------------------------

/// Item 5: cancel while the engine waits for the server outside the pump (here FSETSTAT) is
/// prompt, and so is `shutdown`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn item5_cancel_outside_the_pump_does_not_wait_for_the_server() {
    let d = tempfile::tempdir().unwrap();
    let a = d.path().join("a");
    std::fs::write(&a, pat(100_000, 1)).unwrap();
    let mem = Mem::new();
    mem.dir("/up");
    let so = SftpOptions {
        request_timeout: Duration::from_secs(20),
        ..SftpOptions::default()
    };
    let (c, _h) = serve_with(
        &mem,
        ServerCfg::default(),
        |r: &Req| {
            if r.ty == FSETSTAT {
                Hook::Silence
            } else {
                Hook::Pass
            }
        },
        so,
    )
    .await
    .unwrap();
    let q = TransferQueue::new(QueueConfig::default()).unwrap();
    let ep = q.add_endpoint(Arc::new(FixedClient(c)), 4);
    let id = q
        .enqueue(TransferSpec {
            source: Location::Local(a),
            destination: Location::Remote(ep, "/up/a".into()),
            options: opts(),
            priority: 0,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let t = std::time::Instant::now();
    q.cancel(id);
    assert_eq!(q.wait(id).await, Some(TransferState::Cancelled));
    assert!(
        t.elapsed() < Duration::from_secs(2),
        "cancel took {:?}",
        t.elapsed()
    );
    assert!(q.shutdown(Duration::from_secs(2)).await);
}

/// Item 5: the same for a destination directory that cannot be made (MKDIR never answered).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn item5_cancel_while_the_destination_root_is_being_made_is_prompt() {
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("src");
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("a"), b"x").unwrap();
    let mem = Mem::new();
    mem.dir("/up");
    let so = SftpOptions {
        request_timeout: Duration::from_secs(20),
        ..SftpOptions::default()
    };
    let (c, _h) = serve_with(
        &mem,
        ServerCfg::default(),
        |r: &Req| {
            if r.ty == MKDIR {
                Hook::Silence
            } else {
                Hook::Pass
            }
        },
        so,
    )
    .await
    .unwrap();
    let q = TransferQueue::new(QueueConfig::default()).unwrap();
    let ep = q.add_endpoint(Arc::new(FixedClient(c)), 4);
    let id = q
        .enqueue(TransferSpec {
            source: Location::Local(src),
            destination: Location::Remote(ep, "/up/new/deeper".into()),
            options: opts(),
            priority: 0,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let t = std::time::Instant::now();
    q.cancel(id);
    assert_eq!(q.wait(id).await, Some(TransferState::Cancelled));
    assert!(
        t.elapsed() < Duration::from_secs(2),
        "cancel took {:?}",
        t.elapsed()
    );
    assert!(q.shutdown(Duration::from_secs(2)).await);
}

// ---- item 6 ------------------------------------------------------------------------------------

/// Item 6: the report of a tree is cumulative over its attempts and files finished in an
/// earlier attempt are not announced again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn item6_the_tree_report_is_cumulative_and_finished_files_are_not_reannounced() {
    let d = tempfile::tempdir().unwrap();
    let (src, dst) = (d.path().join("src"), d.path().join("dst"));
    std::fs::create_dir(&src).unwrap();
    for i in 0..12 {
        std::fs::write(src.join(format!("f{i:02}")), pat(150_000, i)).unwrap();
    }
    let q = TransferQueue::new(QueueConfig::default()).unwrap();
    let ev = q.events();
    let mut o = opts();
    o.tree_concurrency = 1;
    o.rate_limit = Some(1_500_000);
    let id = q.enqueue(spec(&src, &dst, o)).unwrap();
    let mut completed = 0;
    let mut skipped_events = 0;
    let mut completed_events = 0;
    loop {
        if let QueueEvent::File {
            event: FileEvent::Completed { .. },
            ..
        } = next(&ev).await
        {
            completed += 1;
            completed_events += 1;
            if completed == 5 {
                break;
            }
        }
    }
    q.pause(id);
    wait_paused(&ev).await;
    q.resume(id);
    loop {
        match next(&ev).await {
            QueueEvent::File {
                event: FileEvent::Completed { .. },
                ..
            } => completed_events += 1,
            QueueEvent::File {
                event: FileEvent::Skipped { .. },
                ..
            } => skipped_events += 1,
            QueueEvent::State { state, .. } if state.is_terminal() => break,
            _ => {}
        }
    }
    let Some(TransferResult::Tree { report, .. }) = q.result(id) else {
        panic!("{:?}", q.result(id))
    };
    assert_eq!(report.files_completed, 12, "{report:?}");
    assert_eq!(report.files_skipped, 0, "{report:?}");
    assert_eq!(report.bytes, 12 * 150_000);
    assert_eq!(
        skipped_events, 0,
        "files finished earlier were announced again"
    );
    assert_eq!(completed_events, 12);
}

/// Item 6 (review 5 changed it): an "apply to all" answer is about the attempt it was given in, so a pause
/// and resume asks again (the files may have changed since the user looked); the second answer then covers the rest.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn item6_an_apply_to_all_answer_does_not_survive_a_pause() {
    let d = tempfile::tempdir().unwrap();
    let (src, dst) = (d.path().join("src"), d.path().join("dst"));
    std::fs::create_dir(&src).unwrap();
    std::fs::create_dir(&dst).unwrap();
    for i in 0..8 {
        std::fs::write(src.join(format!("f{i}")), pat(300_000, i)).unwrap();
        std::fs::write(dst.join(format!("f{i}")), b"old").unwrap();
    }
    let q = TransferQueue::new(QueueConfig::default()).unwrap();
    let ev = q.events();
    let mut o = opts();
    o.conflict = ConflictPolicy::Ask;
    o.tree_concurrency = 1;
    o.rate_limit = Some(900_000);
    let id = q.enqueue(spec(&src, &dst, o)).unwrap();
    let (mut asked, mut paused_once) = (0, false);
    loop {
        match next(&ev).await {
            QueueEvent::Conflict { request, .. } => {
                asked += 1;
                request.answer(ConflictDecision {
                    action: ConflictAction::Overwrite,
                    apply_to_all: true,
                });
            }
            QueueEvent::File {
                event: FileEvent::Completed { .. },
                ..
            } if !paused_once => {
                paused_once = true;
                q.pause(id);
                wait_paused(&ev).await;
                q.resume(id);
            }
            QueueEvent::State { state, .. } if state.is_terminal() => break,
            _ => {}
        }
    }
    assert_eq!(
        asked, 2,
        "a sticky answer must be asked again after a pause"
    );
    for i in 0..8 {
        assert_eq!(
            std::fs::read(dst.join(format!("f{i}"))).unwrap(),
            pat(300_000, i)
        );
    }
}

// ---- item 7 ------------------------------------------------------------------------------------

/// Item 7: a hard link planted at our temporary name is not written through.
#[tokio::test(flavor = "multi_thread")]
async fn item7_a_hard_link_at_the_temporary_name_is_not_written_through() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let victim = tmp.path().join("victim");
    let prefix = pat(200_000, 5);
    std::fs::write(&victim, &prefix).unwrap();
    std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut data = prefix.clone();
    data.extend_from_slice(b"\nATTACKER PAYLOAD\n");
    let mem = Mem::new();
    mem.file("/x", data.clone(), 0o644, 9);
    let (c, _h) = serve(&mem, ServerCfg::default(), pass_all).await;
    let dst = tmp.path().join("dst");
    std::fs::create_dir(&dst).unwrap();
    let id = ident(b"x", b"/x", Some(data.len() as u64), Some(9), "stream");
    std::fs::hard_link(&victim, dst.join(format!(".x.{id}.nekopart"))).unwrap();
    let r = run_transfer(
        &Place::Remote(c, "/x".into()),
        &Place::Local(dst.join("x")),
        opts(),
        ControlToken::new(),
        |_| {},
    )
    .await;
    assert!(r.is_ok(), "{r:?}");
    assert_eq!(
        std::fs::read(&victim).unwrap(),
        prefix,
        "the victim was written through a hard link at the temporary name"
    );
    assert_eq!(
        std::fs::metadata(&victim).unwrap().permissions().mode() & 0o7777,
        0o600
    );
    assert_eq!(std::fs::read(dst.join("x")).unwrap(), data);
}

// ---- item 8 ------------------------------------------------------------------------------------

/// Item 8: a server that announces 1 MiB reads but answers 1 or 2 KiB at a time is slow, not broken.
#[tokio::test(flavor = "multi_thread")]
async fn item8_small_but_steady_replies_are_not_a_protocol_error() {
    for (lim, reply, chunk) in [
        (None, 1024usize, None),
        (Some((1u64 << 20, 1u64 << 20, 0u64)), 2048, None),
        (Some((1u64 << 20, 1u64 << 20, 0u64)), 1024, Some(1u32 << 20)),
    ] {
        let mem = Mem::new();
        let data = pat(2_000_000, 4);
        mem.file("/f", data.clone(), 0o644, 1);
        let (c, _h) = serve(
            &mem,
            ServerCfg {
                limits: lim,
                read_reply_max: Some(reply),
                ..ServerCfg::default()
            },
            pass_all,
        )
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let mut o = opts();
        if let Some(ch) = chunk {
            o.chunk_size = ch;
        }
        let r = run_transfer(
            &Place::Remote(c, "/f".into()),
            &Place::Local(tmp.path().join("f")),
            o,
            ControlToken::new(),
            |_| {},
        )
        .await;
        assert!(r.is_ok(), "limits={lim:?} reply={reply}: {r:?}");
        assert_eq!(std::fs::read(tmp.path().join("f")).unwrap(), data);
    }
}

/// Item 8: and a one-byte flood is still refused.
#[tokio::test(flavor = "multi_thread")]
async fn item8_a_one_byte_flood_is_still_refused() {
    let mem = Mem::new();
    mem.file("/f", pat(2_000_000, 4), 0o644, 1);
    let (c, _h) = serve(
        &mem,
        ServerCfg {
            read_reply_max: Some(1),
            ..ServerCfg::default()
        },
        pass_all,
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let r = tokio::time::timeout(
        Duration::from_secs(30),
        run_transfer(
            &Place::Remote(c, "/f".into()),
            &Place::Local(tmp.path().join("f")),
            opts(),
            ControlToken::new(),
            |_| {},
        ),
    )
    .await
    .expect("hung");
    assert!(matches!(r, Err(SftpError::Protocol(_))), "{r:?}");
}

// ---- item 10 -----------------------------------------------------------------------------------

/// Item 10: only the exact `.NAME.<16 hex>[-N].nekopart` form is ours.
#[test]
fn item10_is_partial_name_matches_only_the_exact_form() {
    assert!(is_partial_name(b".x.0123456789abcdef.nekopart"));
    assert!(is_partial_name(
        b".report.final.pdf.0123456789abcdef.nekopart"
    ));
    assert!(is_partial_name(b".x.0123456789abcdef-3.nekopart"));
    assert!(!is_partial_name(b".foo.nekopart"), "a user's file");
    assert!(
        !is_partial_name(b".x.0123456789abcde.nekopart"),
        "15 digits"
    );
    assert!(!is_partial_name(b".x.0123456789abcdeg.nekopart"), "not hex");
    assert!(
        !is_partial_name(b".x.0123456789ABCDEF.nekopart"),
        "upper case"
    );
    assert!(
        !is_partial_name(b"x.0123456789abcdef.nekopart"),
        "no leading dot"
    );
    assert!(!is_partial_name(b"..0123456789abcdef.nekopart"), "no name");
    assert!(!is_partial_name(b".x.0123456789abcdef-.nekopart"));
    assert!(!is_partial_name(b".x.0123456789abcdef-a.nekopart"));
    assert!(!is_partial_name(b"x.nekopart"));
}

// ---- item 11 -----------------------------------------------------------------------------------

/// Item 11: a slow answer to one kind of request is not "stuck" because requests of another
/// kind, sent later, were answered meanwhile.
///
/// The test used to be flaky (about 1 run in 8 under load) because it did not say which request
/// came first: the slow `lstat` was spawned and the `open` for the reads issued right after. Both
/// are lookups, one class of requests, and the watchdog compares requests of one class with each
/// other: when the spawned task happened to send its `lstat` *before* the `open`, an older
/// unanswered lookup with a later answered one is exactly what it must call stuck, and it failed
/// the session at 600 ms. Now the file is opened first, so the only requests sent after the parked
/// `lstat` are reads, and the other half of the rule (same class: stuck) has a test of its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn item11_a_slow_metadata_answer_among_fast_reads_does_not_fail_the_session() {
    let mem = Mem::new();
    mem.file("/f", vec![7u8; 100_000], 0o644, 0);
    mem.file("/g", vec![1u8; 10], 0o644, 0);
    let o = SftpOptions {
        stuck_request_timeout: Duration::from_millis(600),
        request_timeout: Duration::from_secs(60),
        ..SftpOptions::default()
    };
    let parked = Arc::new(AtomicBool::new(false));
    let p2 = parked.clone();
    let (c, h) = serve_with(
        &mem,
        ServerCfg::default(),
        move |r: &Req| {
            if r.ty == LSTAT && r.path.as_deref() == Some("/g") && !p2.swap(true, Ordering::SeqCst)
            {
                Hook::Park("slow".into())
            } else {
                Hook::Pass
            }
        },
        o,
    )
    .await
    .unwrap();
    let f = c.open_read("/f").await.unwrap();
    let slow = {
        let c = c.clone();
        tokio::spawn(async move { c.try_lstat("/g").await })
    };
    // The lstat is on the server's side (parked) before the first read is sent.
    for _ in 0..500 {
        if h.is_parked("slow") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        h.is_parked("slow"),
        "the slow request never reached the server"
    );
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_millis(1800) {
        f.read_at(0, 1000)
            .await
            .expect("a read failed: the session was failed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    h.release("slow");
    assert!(slow.await.unwrap().is_ok(), "the slow request failed");
    assert!(c.error().is_none(), "{:?}", c.error());
}

/// The other half of item 11: a lookup left unanswered while a *later lookup of the same class* was
/// answered is stuck, and the session fails (so a server that answers everything but one request is noticed).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn item11_a_lookup_overtaken_by_a_later_lookup_fails_the_session() {
    let mem = Mem::new();
    mem.file("/f", vec![7u8; 1000], 0o644, 0);
    mem.file("/g", vec![1u8; 10], 0o644, 0);
    let o = SftpOptions {
        stuck_request_timeout: Duration::from_millis(400),
        request_timeout: Duration::from_secs(60),
        ..SftpOptions::default()
    };
    let parked = Arc::new(AtomicBool::new(false));
    let p2 = parked.clone();
    let (c, h) = serve_with(
        &mem,
        ServerCfg::default(),
        move |r: &Req| {
            if r.ty == LSTAT && r.path.as_deref() == Some("/g") && !p2.swap(true, Ordering::SeqCst)
            {
                Hook::Park("slow".into())
            } else {
                Hook::Pass
            }
        },
        o,
    )
    .await
    .unwrap();
    let slow = {
        let c = c.clone();
        tokio::spawn(async move { c.try_lstat("/g").await })
    };
    for _ in 0..500 {
        if h.is_parked("slow") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(h.is_parked("slow"));
    // Later lookups keep being answered; the parked one is older than the bound.
    let start = std::time::Instant::now();
    let mut failed = false;
    while start.elapsed() < Duration::from_secs(5) {
        if c.try_lstat("/f").await.is_err() {
            failed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    h.release("slow");
    assert!(
        failed || c.error().is_some(),
        "an older unanswered lookup with later answered ones was not noticed"
    );
    let _ = slow.await;
}

// ---- implicit state ------------------------------------------------------------------------------

/// A question left open when the transfer pauses is withdrawn with an event.
///
/// (This test and the next one used to be one, with a 700 ms `conflict_timeout` for both halves. The
/// first half has nothing to do with a timeout, but it raced one: when the test thread was slow to
/// call `pause` after the question appeared, the question timed out first and the reason was
/// `TimedOut`, not `Withdrawn`. The timeout is an hour here, so only the pause can close the
/// question, and the `Paused` state may come before or after the event.)
///
/// The consumer keeps the request, as one that shows a dialog does. (A request dropped without an
/// answer is an answer: Skip. The first version matched `Conflict { .. }` and so dropped it at
/// once; when that beat the pause to the transfer, the file was skipped and the transfer
/// completed, and the test waited for a `Paused` that never came: the flake of about 1 run in 20.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unanswered_question_is_withdrawn_on_pause() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = (d.path().join("a"), d.path().join("b"));
    std::fs::write(&a, b"new").unwrap();
    std::fs::write(&b, b"old").unwrap();
    let q = TransferQueue::new(QueueConfig {
        conflict_timeout: Duration::from_secs(3600),
        ..QueueConfig::default()
    })
    .unwrap();
    let ev = q.events();
    let mut o = opts();
    o.conflict = ConflictPolicy::Ask;
    let id = q.enqueue(spec(&a, &b, o)).unwrap();
    let (mut seen_q, mut withdrawn, mut paused) = (false, false, false);
    let mut held = Vec::new();
    while !(withdrawn && paused) {
        match next(&ev).await {
            QueueEvent::Conflict { request, .. } => {
                held.push(request);
                seen_q = true;
                q.pause(id);
            }
            QueueEvent::ConflictClosed { reason, .. } if seen_q => {
                assert_eq!(reason, ConflictClosed::Withdrawn);
                withdrawn = true;
            }
            QueueEvent::State {
                state: TransferState::Paused,
                ..
            } => paused = true,
            _ => {}
        }
    }
    // The question comes again when the transfer is resumed.
    q.resume(id);
    let mut kept = Vec::new();
    loop {
        if let QueueEvent::Conflict { request, .. } = next(&ev).await {
            kept.push(request);
            break;
        }
    }
    q.cancel(id);
    assert_eq!(q.wait(id).await, Some(TransferState::Cancelled));
    assert_eq!(std::fs::read(&b).unwrap(), b"old");
}

/// A consumer that never answers does not hold the slot for ever (the queue's `conflict_timeout`):
/// the question times out and the transfer stops to wait for an answer. It is never a skip
/// (owner decision 2 of the implicit-state audit), and the destination is untouched.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unanswered_question_times_out_to_waiting_for_an_answer() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = (d.path().join("a"), d.path().join("b"));
    std::fs::write(&a, b"new").unwrap();
    std::fs::write(&b, b"old").unwrap();
    let q = TransferQueue::new(QueueConfig {
        conflict_timeout: Duration::from_millis(700),
        ..QueueConfig::default()
    })
    .unwrap();
    let ev = q.events();
    let mut o = opts();
    o.conflict = ConflictPolicy::Ask;
    let _id = q.enqueue(spec(&a, &b, o)).unwrap();
    let mut kept = Vec::new();
    let mut timed_out = false;
    let st = loop {
        match next(&ev).await {
            // A consumer that shows a dialog keeps the request, and never answers.
            QueueEvent::Conflict { request, .. } => kept.push(request),
            QueueEvent::ConflictClosed {
                reason: ConflictClosed::TimedOut,
                ..
            } => timed_out = true,
            QueueEvent::State { state, .. }
                if state.is_terminal()
                    || matches!(state, TransferState::WaitingForAnswer { .. }) =>
            {
                break state;
            }
            _ => {}
        }
    };
    assert!(timed_out, "no timeout event");
    assert!(
        matches!(st, TransferState::WaitingForAnswer { .. }),
        "expected WaitingForAnswer, got {st:?}"
    );
    assert_eq!(std::fs::read(&b).unwrap(), b"old");
}

/// The queue's other consumers learn that somebody else answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_question_answered_by_one_consumer_is_closed_for_the_others() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = (d.path().join("a"), d.path().join("b"));
    std::fs::write(&a, b"new").unwrap();
    std::fs::write(&b, b"old").unwrap();
    let q = TransferQueue::new(QueueConfig::default()).unwrap();
    let (e1, e2) = (q.events(), q.events());
    let mut o = opts();
    o.conflict = ConflictPolicy::Ask;
    let id = q.enqueue(spec(&a, &b, o)).unwrap();
    loop {
        if let QueueEvent::Conflict { request, .. } = next(&e1).await {
            request.answer(ConflictDecision {
                action: ConflictAction::Overwrite,
                apply_to_all: false,
            });
            break;
        }
    }
    let mut closed = false;
    loop {
        match next(&e2).await {
            QueueEvent::ConflictClosed {
                reason: ConflictClosed::Answered(d),
                ..
            } => {
                assert_eq!(d.action, ConflictAction::Overwrite);
                closed = true;
            }
            QueueEvent::State { state, .. } if state.is_terminal() => break,
            _ => {}
        }
    }
    assert!(closed);
    assert_eq!(q.wait(id).await, Some(TransferState::Completed));
    assert_eq!(std::fs::read(&b).unwrap(), b"new");
}

/// A runtime that has shut down never runs the transfer's task: the entry must not stay
/// Running with its slots held.
#[test]
fn a_task_that_never_runs_does_not_leave_the_entry_running() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let q = {
        let _g = rt.enter();
        TransferQueue::new(QueueConfig::default()).unwrap()
    };
    drop(rt);
    let d = tempfile::tempdir().unwrap();
    let (a, b) = (d.path().join("a"), d.path().join("b"));
    std::fs::write(&a, b"x").unwrap();
    let id = q.enqueue(spec(&a, &b, opts())).unwrap();
    let st = q.state(id).unwrap();
    assert!(st.is_terminal(), "left {st:?} with its slots held");
    assert!(q.transfers().iter().all(|t| t.state.is_terminal()));
}

// ---- GUI API ---------------------------------------------------------------------------------------

/// File events carry the path relative to the transfer root, in full, and the name written.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn file_events_carry_the_relative_path_and_the_name_written() {
    let d = tempfile::tempdir().unwrap();
    let (src, dst) = (d.path().join("src"), d.path().join("dst"));
    let long = "n".repeat(200);
    std::fs::create_dir_all(src.join("sub").join("deeper")).unwrap();
    std::fs::write(src.join("sub").join("deeper").join(&long), b"abc").unwrap();
    std::fs::write(src.join("top"), b"abc").unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let e2 = events.clone();
    let hooks = TransferHooks {
        on_file: Some(Arc::new(move |e| e2.lock().unwrap().push(e))),
        ..TransferHooks::default()
    };
    run_transfer_with(
        &Place::Local(src),
        &Place::Local(dst),
        opts(),
        ControlToken::new(),
        hooks,
    )
    .await
    .unwrap();
    let ev = events.lock().unwrap();
    let paths: Vec<String> = ev
        .iter()
        .filter_map(|e| {
            if let FileEvent::Completed { path, .. } = e {
                Some(path.to_string())
            } else {
                None
            }
        })
        .collect();
    assert!(paths.contains(&"top".to_string()), "{paths:?}");
    assert!(paths.contains(&format!("sub/deeper/{long}")), "{paths:?}");
    let dests: Vec<String> = ev
        .iter()
        .filter_map(|e| {
            if let FileEvent::Completed { destination, .. } = e {
                Some(destination.to_string())
            } else {
                None
            }
        })
        .collect();
    assert!(dests.iter().any(|d| d.ends_with("/top")), "{dests:?}");
}

/// Skipping one file of a running tree.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_file_of_a_running_tree_can_be_skipped() {
    let d = tempfile::tempdir().unwrap();
    let (src, dst) = (d.path().join("src"), d.path().join("dst"));
    std::fs::create_dir(&src).unwrap();
    for i in 0..4 {
        std::fs::write(src.join(format!("f{i}")), pat(500_000, i)).unwrap();
    }
    let q = TransferQueue::new(QueueConfig::default()).unwrap();
    let ev = q.events();
    let mut o = opts();
    o.tree_concurrency = 1;
    o.rate_limit = Some(1_000_000);
    let id = q.enqueue(spec(&src, &dst, o)).unwrap();
    // f1 is skipped before it starts, f2 while it runs.
    assert!(q.skip_file(id, "f1"));
    let mut skipped: Vec<String> = Vec::new();
    loop {
        match next(&ev).await {
            QueueEvent::File {
                event: FileEvent::Started { path },
                ..
            } if path.to_string() == "f2" => {
                tokio::time::sleep(Duration::from_millis(100)).await;
                assert!(q.skip_file(id, "f2"));
            }
            QueueEvent::File {
                event: FileEvent::Skipped { path, reason },
                ..
            } => {
                assert_eq!(reason, SkipReason::UserSkipped);
                skipped.push(path.to_string());
            }
            QueueEvent::State { state, .. } if state.is_terminal() => break,
            _ => {}
        }
    }
    assert_eq!(q.wait(id).await, Some(TransferState::Completed));
    skipped.sort();
    assert_eq!(skipped, ["f1", "f2"]);
    assert_eq!(std::fs::read(dst.join("f0")).unwrap(), pat(500_000, 0));
    assert_eq!(std::fs::read(dst.join("f3")).unwrap(), pat(500_000, 3));
    assert!(
        !dst.join("f1").exists() && !dst.join("f2").exists(),
        "{:?}",
        ls(&dst)
    );
}

/// `find_orphans` lists exactly our temporary names and deletes nothing.
#[tokio::test(flavor = "multi_thread")]
async fn find_orphans_lists_only_the_exact_form_and_deletes_nothing() {
    let d = tempfile::tempdir().unwrap();
    for n in [
        ".a.0123456789abcdef.nekopart",
        ".b.0123456789abcdef-2.nekopart",
        ".mine.nekopart",
        "plain",
        ".hidden",
    ] {
        std::fs::write(d.path().join(n), b"12345").unwrap();
    }
    let found = find_orphans(&Place::Local(d.path().into())).await.unwrap();
    let mut names: Vec<String> = found.iter().map(|o| o.name.to_string()).collect();
    names.sort();
    assert_eq!(
        names,
        [
            ".a.0123456789abcdef.nekopart",
            ".b.0123456789abcdef-2.nekopart"
        ]
    );
    assert!(found.iter().all(|o| o.size == Some(5)));
    assert_eq!(ls(d.path()).len(), 5, "find_orphans deleted something");
}

/// `max_total_bytes` refuses a transfer that announces more than the cap.
#[tokio::test(flavor = "multi_thread")]
async fn max_total_bytes_refuses_a_transfer_over_the_cap() {
    let d = tempfile::tempdir().unwrap();
    let (src, dst) = (d.path().join("src"), d.path().join("dst"));
    std::fs::create_dir(&src).unwrap();
    for i in 0..4 {
        std::fs::write(src.join(format!("f{i}")), pat(100_000, i)).unwrap();
    }
    let mut o = opts();
    o.max_total_bytes = Some(250_000);
    let r = run_transfer(
        &Place::Local(src.clone()),
        &Place::Local(dst),
        o.clone(),
        ControlToken::new(),
        |_| {},
    )
    .await;
    assert!(
        matches!(r, Err(SftpError::Limit(_)))
            || matches!(&r, Ok(TransferResult::Tree { report, .. }) if report.failures_total > 0),
        "{r:?}"
    );
    let one = d.path().join("one");
    std::fs::write(&one, pat(300_000, 1)).unwrap();
    let r = run_transfer(
        &Place::Local(one),
        &Place::Local(d.path().join("out")),
        o,
        ControlToken::new(),
        |_| {},
    )
    .await;
    assert!(matches!(r, Err(SftpError::Limit(_))), "{r:?}");
    assert!(!d.path().join("out").exists());
}
