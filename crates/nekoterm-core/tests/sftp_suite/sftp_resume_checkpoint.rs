//! Cross-restart SFTP resume checkpoint tests (cross-platform: runs on Windows and Unix).
//!
//! Verifies that:
//! 1. A partial `.nekopart` created in queue 1 with a durable `resume_key` resumes from
//!    `acked > 0` in a fresh queue 2 seeded with its [`ResumeCheckpoint`], producing a byte-exact
//!    file (both download and upload).
//! 2. A mismatched `resume_key`, an extended partial file (`size > acked`), or a swapped/foreign
//!    file identity refuses the seeded checkpoint without corrupting or deleting the existing file,
//!    falling back cleanly to a fresh transfer (`resumed_from == 0`).

use super::common::scripted_sftp::*;
use nekoterm_core::ssh::sftp::*;
use std::sync::Arc;
use std::time::Duration;

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| {
            (i as u8)
                .wrapping_mul(37)
                .wrapping_add(seed)
                .wrapping_add((i >> 8) as u8)
        })
        .collect()
}

fn durable_key() -> Vec<u8> {
    vec![
        0x10, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54, 0x32,
        0x10,
    ]
}

fn base_opts(resume_key: Vec<u8>) -> TransferOptions {
    TransferOptions {
        chunk_size: 16 * 1024,
        pipeline_depth: 1,
        pipeline_bytes: 16 * 1024,
        progress_interval: Duration::from_millis(10),
        resume_key,
        ..TransferOptions::default()
    }
}

/// Start a download on a fresh queue, let a few chunks commit, then pause it and return the
/// persisted [`ResumeCheckpoint`] after queue 1 is dropped (simulating an app restart).
async fn run_paused_download(
    mem: &Mem,
    remote_path: &str,
    local_dst: &std::path::Path,
    resume_key: Vec<u8>,
) -> ResumeCheckpoint {
    let (client, _handle) = serve(
        mem,
        ServerCfg {
            posix_rename: true,
            ..ServerCfg::default()
        },
        |_| Hook::Pass,
    )
    .await;

    let q1 = TransferQueue::new(QueueConfig::default()).unwrap();
    let ep1 = q1.add_endpoint(Arc::new(FixedClient(client)), 1);
    let events = q1.events();
    let mut opts = base_opts(resume_key);
    opts.rate_limit = Some(64 * 1024);
    let id1 = q1
        .enqueue(TransferSpec {
            source: Location::Remote(ep1, remote_path.into()),
            destination: Location::Local(local_dst.to_path_buf()),
            options: opts,
            priority: 0,
        })
        .unwrap();

    // Wait until at least 2 chunks have been written and acknowledged, then pause.
    let mut paused = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(cp) = q1.checkpoint(id1)
            && cp.acked >= 32 * 1024
            && !paused
        {
            assert!(q1.pause(id1));
            paused = true;
        }
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!left.is_zero(), "timed out waiting for pause");
        if let Ok(ev) = tokio::time::timeout(Duration::from_millis(20), events.recv()).await
            && let QueueEvent::State {
                id,
                state: TransferState::Paused,
                ..
            } = ev
            && id == id1
        {
            break;
        }
    }

    let cp = q1.checkpoint(id1).expect("paused transfer has checkpoint");
    assert!(is_partial_name(&cp.partial_name));
    assert!(cp.acked > 0, "expected acked > 0, got {}", cp.acked);
    // Drop queue 1 completely to simulate process exit without calling cancel().
    drop(q1);
    cp
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sftp_resume_checkpoint_download_continues_across_fresh_queue() {
    let mem = Mem::new();
    mem.dir("/srv");
    let data = pattern(192 * 1024, 11);
    mem.file("/srv/archive.bin", data.clone(), 0o644, 1_700_000_000);

    let dir = tempfile::tempdir().unwrap();
    let dst = dir.path().join("archive.bin");
    let key = durable_key();

    let cp = run_paused_download(&mem, "/srv/archive.bin", &dst, key.clone()).await;
    assert!(
        cp.local_id.is_some(),
        "local download checkpoint should record local file identity"
    );

    // Fresh queue 2 with fresh TempFiles and the same durable resume_key + seeded checkpoint.
    let (c2, _h2) = serve(
        &mem,
        ServerCfg {
            posix_rename: true,
            ..ServerCfg::default()
        },
        |_| Hook::Pass,
    )
    .await;
    let q2 = TransferQueue::new(QueueConfig::default()).unwrap();
    let ep2 = q2.add_endpoint(Arc::new(FixedClient(c2)), 1);
    let mut opts = base_opts(key);
    opts.resume_checkpoint = Some(cp.clone());
    let id2 = q2
        .enqueue(TransferSpec {
            source: Location::Remote(ep2, "/srv/archive.bin".into()),
            destination: Location::Local(dst.clone()),
            options: opts,
            priority: 0,
        })
        .unwrap();

    let st = q2.wait(id2).await.unwrap();
    assert_eq!(st, TransferState::Completed);
    match q2.result(id2) {
        Some(TransferResult::File(FileOutcome::Completed {
            bytes,
            resumed_from,
            ..
        })) => {
            assert_eq!(bytes, data.len() as u64);
            assert_eq!(resumed_from, cp.acked);
            assert!(resumed_from > 0);
        }
        other => panic!("unexpected result: {other:?}"),
    }
    assert_eq!(std::fs::read(&dst).unwrap(), data);
    // Partial file was published and is gone; checkpoint is now None.
    assert!(q2.checkpoint(id2).is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sftp_resume_checkpoint_wrong_key_refuses_and_preserves_existing_partial() {
    let mem = Mem::new();
    mem.dir("/srv");
    let data = pattern(192 * 1024, 23);
    mem.file("/srv/file.bin", data.clone(), 0o644, 1_700_000_001);

    let dir = tempfile::tempdir().unwrap();
    let dst = dir.path().join("file.bin");
    let cp = run_paused_download(&mem, "/srv/file.bin", &dst, durable_key()).await;

    let part_path = dir
        .path()
        .join(String::from_utf8_lossy(&cp.partial_name).as_ref());
    let original_part_bytes = std::fs::read(&part_path).unwrap();

    // Fresh queue 2 with a DIFFERENT resume_key must refuse the seeded checkpoint.
    let wrong_key = vec![0x99u8; 16];
    let (c2, _h2) = serve(
        &mem,
        ServerCfg {
            posix_rename: true,
            ..ServerCfg::default()
        },
        |_| Hook::Pass,
    )
    .await;
    let q2 = TransferQueue::new(QueueConfig::default()).unwrap();
    let ep2 = q2.add_endpoint(Arc::new(FixedClient(c2)), 1);
    let mut opts = base_opts(wrong_key);
    opts.resume_checkpoint = Some(cp);
    let id2 = q2
        .enqueue(TransferSpec {
            source: Location::Remote(ep2, "/srv/file.bin".into()),
            destination: Location::Local(dst.clone()),
            options: opts,
            priority: 0,
        })
        .unwrap();

    assert_eq!(q2.wait(id2).await.unwrap(), TransferState::Completed);
    match q2.result(id2) {
        Some(TransferResult::File(FileOutcome::Completed {
            bytes,
            resumed_from,
            ..
        })) => {
            assert_eq!(bytes, data.len() as u64);
            assert_eq!(resumed_from, 0, "wrong key must not resume");
        }
        other => panic!("unexpected result: {other:?}"),
    }
    assert_eq!(std::fs::read(&dst).unwrap(), data);
    assert_eq!(
        std::fs::read(&part_path).unwrap(),
        original_part_bytes,
        "partial file created under a different key must not be modified or deleted"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sftp_resume_checkpoint_extended_or_swapped_file_refuses_safely() {
    let mem = Mem::new();
    mem.dir("/srv");
    let data = pattern(192 * 1024, 41);
    mem.file("/srv/safe.bin", data.clone(), 0o644, 1_700_000_002);

    // Case 1: partial file extended past `cp.acked` (still <= total).
    {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("safe.bin");
        let key = durable_key();
        let cp = run_paused_download(&mem, "/srv/safe.bin", &dst, key.clone()).await;

        let part_path = dir
            .path()
            .join(String::from_utf8_lossy(&cp.partial_name).as_ref());
        let mut tampered = std::fs::read(&part_path).unwrap();
        tampered.extend_from_slice(b"FOREIGN-APPEND");
        std::fs::write(&part_path, &tampered).unwrap();

        let (c2, _h2) = serve(
            &mem,
            ServerCfg {
                posix_rename: true,
                ..ServerCfg::default()
            },
            |_| Hook::Pass,
        )
        .await;
        let q2 = TransferQueue::new(QueueConfig::default()).unwrap();
        let ep2 = q2.add_endpoint(Arc::new(FixedClient(c2)), 1);
        let mut opts = base_opts(key);
        opts.resume_checkpoint = Some(cp);
        let id2 = q2
            .enqueue(TransferSpec {
                source: Location::Remote(ep2, "/srv/safe.bin".into()),
                destination: Location::Local(dst.clone()),
                options: opts,
                priority: 0,
            })
            .unwrap();

        assert_eq!(q2.wait(id2).await.unwrap(), TransferState::Completed);
        match q2.result(id2) {
            Some(TransferResult::File(FileOutcome::Completed {
                bytes,
                resumed_from,
                ..
            })) => {
                assert_eq!(bytes, data.len() as u64);
                assert_eq!(resumed_from, 0, "extended partial must be refused");
            }
            other => panic!("unexpected result: {other:?}"),
        }
        assert_eq!(std::fs::read(&dst).unwrap(), data);
        assert_eq!(
            std::fs::read(&part_path).unwrap(),
            tampered,
            "extended foreign partial must stay untouched"
        );
    }

    // Case 2: swapped file identity (`local_id` does not match the file on disk).
    {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("safe.bin");
        let key = durable_key();
        let mut cp = run_paused_download(&mem, "/srv/safe.bin", &dst, key.clone()).await;

        let part_path = dir
            .path()
            .join(String::from_utf8_lossy(&cp.partial_name).as_ref());
        let original_bytes = std::fs::read(&part_path).unwrap();
        let (dev, ino) = cp.local_id.expect("local_id recorded");
        cp.local_id = Some((dev, ino.wrapping_add(1)));

        let (c2, _h2) = serve(
            &mem,
            ServerCfg {
                posix_rename: true,
                ..ServerCfg::default()
            },
            |_| Hook::Pass,
        )
        .await;
        let q2 = TransferQueue::new(QueueConfig::default()).unwrap();
        let ep2 = q2.add_endpoint(Arc::new(FixedClient(c2)), 1);
        let mut opts = base_opts(key);
        opts.resume_checkpoint = Some(cp);
        let id2 = q2
            .enqueue(TransferSpec {
                source: Location::Remote(ep2, "/srv/safe.bin".into()),
                destination: Location::Local(dst.clone()),
                options: opts,
                priority: 0,
            })
            .unwrap();

        assert_eq!(q2.wait(id2).await.unwrap(), TransferState::Completed);
        match q2.result(id2) {
            Some(TransferResult::File(FileOutcome::Completed {
                bytes,
                resumed_from,
                ..
            })) => {
                assert_eq!(bytes, data.len() as u64);
                assert_eq!(resumed_from, 0, "swapped file identity must be refused");
            }
            other => panic!("unexpected result: {other:?}"),
        }
        assert_eq!(std::fs::read(&dst).unwrap(), data);
        assert_eq!(
            std::fs::read(&part_path).unwrap(),
            original_bytes,
            "swapped foreign partial must stay untouched"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sftp_resume_checkpoint_upload_continues_across_fresh_queue() {
    let mem = Mem::new();
    mem.dir("/up");
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("upload.bin");
    let data = pattern(192 * 1024, 59);
    std::fs::write(&src, &data).unwrap();
    let key = durable_key();

    let (c1, _h1) = serve(
        &mem,
        ServerCfg {
            posix_rename: true,
            ..ServerCfg::default()
        },
        |_| Hook::Pass,
    )
    .await;

    let q1 = TransferQueue::new(QueueConfig::default()).unwrap();
    let ep1 = q1.add_endpoint(Arc::new(FixedClient(c1)), 1);
    let events = q1.events();
    let mut opts1 = base_opts(key.clone());
    opts1.rate_limit = Some(64 * 1024);
    let id1 = q1
        .enqueue(TransferSpec {
            source: Location::Local(src.clone()),
            destination: Location::Remote(ep1, "/up/upload.bin".into()),
            options: opts1,
            priority: 0,
        })
        .unwrap();

    let mut paused = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(cp) = q1.checkpoint(id1)
            && cp.acked >= 32 * 1024
            && !paused
        {
            assert!(q1.pause(id1));
            paused = true;
        }
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!left.is_zero(), "timed out waiting for upload pause");
        if let Ok(ev) = tokio::time::timeout(Duration::from_millis(20), events.recv()).await
            && let QueueEvent::State {
                id,
                state: TransferState::Paused,
                ..
            } = ev
            && id == id1
        {
            break;
        }
    }

    let cp = q1.checkpoint(id1).expect("paused upload has checkpoint");
    assert!(cp.acked > 0);
    assert!(cp.local_id.is_none());
    drop(q1);

    let (c2, _h2) = serve(
        &mem,
        ServerCfg {
            posix_rename: true,
            ..ServerCfg::default()
        },
        |_| Hook::Pass,
    )
    .await;
    let q2 = TransferQueue::new(QueueConfig::default()).unwrap();
    let ep2 = q2.add_endpoint(Arc::new(FixedClient(c2)), 1);
    let mut opts = base_opts(key);
    opts.resume_checkpoint = Some(cp.clone());
    let id2 = q2
        .enqueue(TransferSpec {
            source: Location::Local(src),
            destination: Location::Remote(ep2, "/up/upload.bin".into()),
            options: opts,
            priority: 0,
        })
        .unwrap();

    assert_eq!(q2.wait(id2).await.unwrap(), TransferState::Completed);
    match q2.result(id2) {
        Some(TransferResult::File(FileOutcome::Completed {
            bytes,
            resumed_from,
            ..
        })) => {
            assert_eq!(bytes, data.len() as u64);
            assert_eq!(resumed_from, cp.acked);
            assert!(resumed_from > 0);
        }
        other => panic!("unexpected result: {other:?}"),
    }
    assert_eq!(mem.read("/up/upload.bin").unwrap(), data);
}
