//! Regression tests for pipelined source `fstat` checks during SFTP downloads (no docker).

use super::common;
use common::scripted_sftp::*;
use nekoterm_core::ssh::sftp::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn dl_opts() -> TransferOptions {
    TransferOptions {
        progress_interval: Duration::from_millis(10),
        ..TransferOptions::default()
    }
}

fn pattern(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| (i.wrapping_mul(31).wrapping_add(i >> 8) as u8).wrapping_add(seed))
        .collect()
}

fn count_partials(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|e| is_partial_name(e.file_name().to_string_lossy().as_bytes()))
        .count()
}

async fn wait_until(cond: impl Fn() -> bool, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Small remote download (`size <= chunk_size`): open-time `fstat` #1 is sent on the wire ahead
/// of `FXP_READ(0)` in the same round-trip (while `fstat` #1 is still unanswered), and `pump`
/// reuses chunk 0 without issuing a duplicate read at offset 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn small_download_pipelines_open_fstat_with_first_read_and_avoids_duplicate_read() {
    let mem = Mem::new();
    let payload = pattern(4096, 1);
    mem.file("/src/small", payload.clone(), 0o644, 1_000);

    let log: Arc<Mutex<Vec<(u8, u64)>>> = Arc::new(Mutex::new(Vec::new()));
    let log2 = log.clone();
    let fstats = Arc::new(AtomicUsize::new(0));
    let fstats2 = fstats.clone();

    let (c, srv) = serve(&mem, ServerCfg::default(), move |r: &Req| {
        if r.path.as_deref() == Some("/src/small") {
            log2.lock().unwrap().push((r.ty, r.offset));
        }
        if r.ty == FSTAT
            && r.path.as_deref() == Some("/src/small")
            && fstats2.fetch_add(1, Ordering::SeqCst) == 0
        {
            return Hook::Park("fstat1".into());
        }
        Hook::Pass
    })
    .await;

    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("small");
    let dst2 = dst.clone();
    let task = tokio::spawn(async move {
        run_transfer(
            &Place::Remote(c, "/src/small".into()),
            &Place::Local(dst2),
            dl_opts(),
            ControlToken::new(),
            |_| {},
        )
        .await
    });

    // Wait until FSTAT #1 is parked AND READ(0) has already arrived behind it.
    wait_until(
        || srv.is_parked("fstat1") && srv.reads_for("/src/small") == 1,
        "READ(0) pipelined while FSTAT #1 is parked",
    )
    .await;

    // Verify wire ordering: FSTAT #1 arrived before READ(0).
    {
        let seq = log.lock().unwrap();
        let fstat_pos = seq
            .iter()
            .position(|&(ty, _)| ty == FSTAT)
            .expect("missing FSTAT #1");
        let read_pos = seq
            .iter()
            .position(|&(ty, off)| ty == READ && off == 0)
            .expect("missing READ(0)");
        assert!(
            fstat_pos < read_pos,
            "FSTAT #1 must precede READ(0) on the wire: {seq:?}"
        );
    }

    srv.release("fstat1");

    let res = task.await.unwrap().unwrap();
    assert!(
        matches!(
            res,
            TransferResult::File(FileOutcome::Completed {
                bytes: 4096,
                resumed_from: 0,
                ..
            })
        ),
        "{res:?}"
    );
    assert_eq!(std::fs::read(&dst).unwrap(), payload);
    assert_eq!(
        srv.reads_for("/src/small"),
        1,
        "chunk 0 must not be read twice"
    );
    assert_eq!(
        srv.count_for(FSTAT, "/src/small"),
        2,
        "expected exactly open + end FSTAT"
    );
    assert_eq!(count_partials(tmp.path()), 0);
}

/// Multi-chunk remote download: `fstat` #1 pipelines with `READ(0)`, and `fstat` #2 pipelines
/// behind the final `FXP_READ` while that final read is still in flight.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_chunk_download_pipelines_end_fstat_with_last_read() {
    let mem = Mem::new();
    let payload = pattern(100_000, 7);
    mem.file("/src/multi", payload.clone(), 0o644, 2_000);

    let log: Arc<Mutex<Vec<(u8, u64)>>> = Arc::new(Mutex::new(Vec::new()));
    let log2 = log.clone();
    let fstats = Arc::new(AtomicUsize::new(0));
    let fstats2 = fstats.clone();

    let (c, srv) = serve(&mem, ServerCfg::default(), move |r: &Req| {
        if r.path.as_deref() == Some("/src/multi") {
            log2.lock().unwrap().push((r.ty, r.offset));
        }
        if r.ty == FSTAT
            && r.path.as_deref() == Some("/src/multi")
            && fstats2.fetch_add(1, Ordering::SeqCst) == 0
        {
            return Hook::Park("fstat1".into());
        }
        // Default server read_len is 32 KiB, so chunks are at 0, 32768, 65536, 98304.
        if r.ty == READ && r.path.as_deref() == Some("/src/multi") && r.offset == 98_304 {
            return Hook::Park("last_read".into());
        }
        Hook::Pass
    })
    .await;

    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("multi");
    let dst2 = dst.clone();
    let task = tokio::spawn(async move {
        run_transfer(
            &Place::Remote(c, "/src/multi".into()),
            &Place::Local(dst2),
            dl_opts(),
            ControlToken::new(),
            |_| {},
        )
        .await
    });

    // Phase 1: FSTAT #1 pipelined with READ(0).
    wait_until(
        || srv.is_parked("fstat1") && srv.reads_for("/src/multi") == 1,
        "READ(0) pipelined with FSTAT #1",
    )
    .await;
    srv.release("fstat1");

    // Phase 2: FSTAT #2 pipelined behind the final READ(98304) while it is parked.
    wait_until(
        || srv.is_parked("last_read") && srv.count_for(FSTAT, "/src/multi") == 2,
        "FSTAT #2 pipelined while final READ is parked",
    )
    .await;

    {
        let seq = log.lock().unwrap();
        let last_read_pos = seq
            .iter()
            .rposition(|&(ty, off)| ty == READ && off == 98_304)
            .expect("missing final READ");
        let fstat2_pos = seq
            .iter()
            .rposition(|&(ty, _)| ty == FSTAT)
            .expect("missing FSTAT #2");
        assert!(
            last_read_pos < fstat2_pos,
            "final READ must precede FSTAT #2 on the wire: {seq:?}"
        );
    }

    srv.release("last_read");

    let res = task.await.unwrap().unwrap();
    assert!(
        matches!(
            res,
            TransferResult::File(FileOutcome::Completed {
                bytes: 100_000,
                resumed_from: 0,
                ..
            })
        ),
        "{res:?}"
    );
    assert_eq!(std::fs::read(&dst).unwrap(), payload);
    assert_eq!(
        srv.reads_for("/src/multi"),
        4,
        "expected exactly 4 chunk reads (no duplicate offset 0)"
    );
    assert_eq!(srv.count_for(FSTAT, "/src/multi"), 2);
    assert_eq!(count_partials(tmp.path()), 0);
}

/// If `source_moved` fires at open, the prefetched chunk 0 is discarded and the transfer replans
/// without creating or leaving behind a destination temp file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn source_moved_at_open_replans_without_leaving_temp_file() {
    // 1. Moves once: replans cleanly and downloads the new version.
    {
        let mem = Mem::new();
        let old = vec![b'A'; 4096];
        let new = vec![b'B'; 6144];
        mem.file("/src/x", old, 0o644, 1_000);
        let m2 = mem.clone();
        let new2 = new.clone();
        let once = Arc::new(AtomicBool::new(false));
        let (c, _srv) = serve(&mem, ServerCfg::default(), move |r: &Req| {
            if r.ty == OPEN
                && r.path.as_deref() == Some("/src/x")
                && !once.swap(true, Ordering::SeqCst)
            {
                m2.file("/src/x", new2.clone(), 0o644, 1_001);
            }
            Hook::Pass
        })
        .await;

        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("out");
        let res = run_transfer(
            &Place::Remote(c, "/src/x".into()),
            &Place::Local(dst.clone()),
            dl_opts(),
            ControlToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        assert!(
            matches!(
                res,
                TransferResult::File(FileOutcome::Completed { bytes: 6144, .. })
            ),
            "{res:?}"
        );
        assert_eq!(std::fs::read(&dst).unwrap(), new);
        assert_eq!(count_partials(tmp.path()), 0);
    }

    // 2. Moves on every open: fails with SourceChanged and NEVER creates a destination temp file.
    {
        let mem = Mem::new();
        mem.file("/src/y", vec![b'A'; 4096], 0o644, 1_000);
        let m2 = mem.clone();
        let ver = Arc::new(AtomicUsize::new(0));
        let (c, _srv) = serve(&mem, ServerCfg::default(), move |r: &Req| {
            if r.ty == OPEN && r.path.as_deref() == Some("/src/y") {
                let v = ver.fetch_add(1, Ordering::SeqCst) as u32 + 1;
                m2.file(
                    "/src/y",
                    vec![b'A' + (v as u8); 4096 + v as usize * 16],
                    0o644,
                    1_000 + v,
                );
            }
            Hook::Pass
        })
        .await;

        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("out");
        let err = run_transfer(
            &Place::Remote(c, "/src/y".into()),
            &Place::Local(dst.clone()),
            TransferOptions {
                // Even with keep_partial_on_failure=true, no temp file may have been created at all.
                keep_partial_on_failure: true,
                ..dl_opts()
            },
            ControlToken::new(),
            |_| {},
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, SftpError::SourceChanged { .. }),
            "expected SourceChanged, got {err:?}"
        );
        assert_eq!(
            std::fs::read_dir(tmp.path()).unwrap().count(),
            0,
            "destination directory must remain untouched when source_moved replans at open"
        );
    }
}

/// Source changes during or at the end of download are caught for both single-chunk (`size <= chunk`)
/// and multi-chunk (`size > chunk`) files, returning `SourceChanged` when changes keep happening
/// and succeeding with the new content when it changes once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn source_changed_caught_for_small_and_large_downloads() {
    for &(label, size, trigger_offset) in &[
        ("small_one_chunk", 4096usize, 0u64),
        ("large_multi_chunk", 160_000usize, 65_536u64),
    ] {
        for &always in &[false, true] {
            let mem = Mem::new();
            let old = vec![b'A'; size];
            let new = vec![b'B'; size];
            mem.file("/src/f", old.clone(), 0o644, 1_000);
            let m2 = mem.clone();
            let new2 = new.clone();
            let fired = Arc::new(AtomicBool::new(false));
            let ver = Arc::new(AtomicUsize::new(0));

            let (c, _srv) = serve(&mem, ServerCfg::default(), move |r: &Req| {
                if r.ty == READ
                    && r.path.as_deref() == Some("/src/f")
                    && r.offset >= trigger_offset
                    && (always || !fired.swap(true, Ordering::SeqCst))
                {
                    let v = ver.fetch_add(1, Ordering::SeqCst) as u32 + 1;
                    m2.file("/src/f", new2.clone(), 0o644, 1_000 + v);
                }
                Hook::Pass
            })
            .await;

            let tmp = tempfile::tempdir().unwrap();
            let dst = tmp.path().join("out");
            let res = run_transfer(
                &Place::Remote(c, "/src/f".into()),
                &Place::Local(dst.clone()),
                dl_opts(),
                ControlToken::new(),
                |_| {},
            )
            .await;

            assert_eq!(
                count_partials(tmp.path()),
                0,
                "{label} always={always}: leftover temp"
            );
            if always {
                assert!(
                    matches!(res, Err(SftpError::SourceChanged { .. })),
                    "{label} always=true: expected SourceChanged, got {res:?}"
                );
                assert!(!dst.exists(), "{label} always=true: published a file");
            } else {
                assert!(res.is_ok(), "{label} always=false: {res:?}");
                assert_eq!(
                    std::fs::read(&dst).unwrap(),
                    new,
                    "{label} always=false: expected new version"
                );
            }
        }
    }
}

/// Regression: if a chunk after the speculative end `fstat` returns a short read, the speculative
/// `fstat` is invalidated and a fresh `fstat` runs after the follow-up read, so a source mutation
/// before the follow-up read is still caught and never published as a mixed file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn short_read_invalidates_speculative_end_fstat() {
    let mem = Mem::new();
    let old = vec![b'A'; 65_536];
    let new = vec![b'B'; 65_536];
    mem.file("/src/short", old.clone(), 0o644, 1_000);

    let m2 = mem.clone();
    let new2 = new.clone();
    let mutated = Arc::new(AtomicBool::new(false));
    let short_once = Arc::new(AtomicBool::new(false));

    let (c, _srv) = serve(&mem, ServerCfg::default(), move |r: &Req| {
        if r.ty == READ && r.path.as_deref() == Some("/src/short") {
            // Chunk 1 at 32768 answers short (16 KiB instead of 32 KiB) once.
            if r.offset == 32_768 && !short_once.swap(true, Ordering::SeqCst) {
                return Hook::Reply(vec![data(r.id, &vec![b'A'; 16_384])]);
            }
            // On the follow-up read for the tail of chunk 1, mutate the source.
            if r.offset == 49_152 && !mutated.swap(true, Ordering::SeqCst) {
                m2.file("/src/short", new2.clone(), 0o644, 1_001);
            }
        }
        Hook::Pass
    })
    .await;

    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("short");
    let res = run_transfer(
        &Place::Remote(c, "/src/short".into()),
        &Place::Local(dst.clone()),
        dl_opts(),
        ControlToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    assert!(
        matches!(
            res,
            TransferResult::File(FileOutcome::Completed { bytes: 65_536, .. })
        ),
        "{res:?}"
    );
    assert_eq!(
        std::fs::read(&dst).unwrap(),
        new,
        "stale speculative fstat would have published a mixed A/B copy"
    );
}

/// Resuming a paused download (`start > 0`) skips the offset-0 prefetch entirely (the only
/// offset-0 read on the resumed attempt is the resume check's head comparison) and resumes
/// accurately from `start`, producing byte-exact output.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_discards_offset_zero_prefetch_and_completes_accurately() {
    let mem = Mem::new();
    let payload = pattern(512_000, 13);
    mem.file("/src/big", payload.clone(), 0o644, 3_000);

    let on_resume_attempt = Arc::new(AtomicBool::new(false));
    let on_resume2 = on_resume_attempt.clone();
    let resume_offset_zero_reads = Arc::new(AtomicUsize::new(0));
    let resume_zero2 = resume_offset_zero_reads.clone();
    let park_once = Arc::new(AtomicBool::new(false));

    let (c, srv) = serve(&mem, ServerCfg::default(), move |r: &Req| {
        if r.ty == READ && r.path.as_deref() == Some("/src/big") {
            // Pause attempt 1 deterministically after the first 4 chunks (128 KiB).
            if r.offset == 131_072 && !park_once.swap(true, Ordering::SeqCst) {
                return Hook::Park("pause_mid".into());
            }
            if r.offset == 0 && on_resume2.load(Ordering::SeqCst) {
                resume_zero2.fetch_add(1, Ordering::SeqCst);
            }
        }
        Hook::Pass
    })
    .await;

    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("big");
    let temps = TempFiles::new();

    // First attempt: pauses deterministically once >= 128 KiB has been written to the local
    // partial file while chunk 4 (offset 131072) is parked.
    let ctl = ControlToken::new();
    let first = tokio::spawn({
        let (c, dst, ctl, temps) = (c.clone(), dst.clone(), ctl.clone(), temps.clone());
        async move {
            run_transfer_with(
                &Place::Remote(c, "/src/big".into()),
                &Place::Local(dst),
                dl_opts(),
                ctl,
                TransferHooks {
                    temps,
                    ..TransferHooks::default()
                },
            )
            .await
        }
    });

    // Open the partial file handle directly (on Windows NTFS, DirEntry::metadata() can report
    // a stale cached size until flush/close, whereas File::metadata() queries the live stream).
    let partial_len = || -> u64 {
        std::fs::read_dir(tmp.path())
            .unwrap()
            .flatten()
            .find(|e| is_partial_name(e.file_name().to_string_lossy().as_bytes()))
            .and_then(|e| std::fs::File::open(e.path()).ok())
            .and_then(|f| f.metadata().ok())
            .map_or(0, |m| m.len())
    };
    wait_until(
        || srv.is_parked("pause_mid") && partial_len() >= 131_072,
        "partial file to reach >= 128 KiB while mid-file read is parked",
    )
    .await;
    ctl.pause();
    let r1 = first.await.unwrap().unwrap();
    assert!(
        matches!(r1, TransferResult::File(FileOutcome::Paused)),
        "{r1:?}"
    );
    srv.release("pause_mid");

    // Second attempt: resumes from start > 0 without issuing any offset-0 prefetch read.
    on_resume_attempt.store(true, Ordering::SeqCst);
    let r2 = run_transfer_with(
        &Place::Remote(c, "/src/big".into()),
        &Place::Local(dst.clone()),
        dl_opts(),
        ControlToken::new(),
        TransferHooks {
            temps,
            ..TransferHooks::default()
        },
    )
    .await
    .unwrap();

    match r2 {
        TransferResult::File(FileOutcome::Completed {
            bytes,
            resumed_from,
            ..
        }) => {
            assert_eq!(bytes, 512_000);
            assert!(
                resumed_from >= 98_304,
                "expected resume from >= 96 KiB, got {resumed_from}"
            );
        }
        other => panic!("expected Completed, got {other:?}"),
    }
    // The resume check reads the head of the source once (offset 0) to compare it with the
    // partial file; a prefetch of chunk 0 by the pipeline would be a second offset-0 read.
    assert_eq!(
        resume_offset_zero_reads.load(Ordering::SeqCst),
        1,
        "resumed attempt must read offset 0 only for the resume head check, never as a prefetch"
    );
    assert_eq!(std::fs::read(&dst).unwrap(), payload);
    assert_eq!(count_partials(tmp.path()), 0);
}

/// On `SizeMismatch`, `fstat` is called only once for the end check (never twice).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn size_mismatch_calls_end_fstat_only_once() {
    // 1. Lying server: announces 100 KiB on LSTAT and FSTAT, returns EOF at offset 0.
    {
        let mem = Mem::new();
        mem.file("/src/lie0", Vec::new(), 0o644, 1_000);
        let (c, srv) = serve(&mem, ServerCfg::default(), |r: &Req| {
            if matches!(r.ty, LSTAT | STAT | FSTAT) && r.path.as_deref() == Some("/src/lie0") {
                return Hook::Reply(vec![attrs(r.id, 0o100_644, Some(100_000))]);
            }
            Hook::Pass
        })
        .await;

        let tmp = tempfile::tempdir().unwrap();
        let err = run_transfer(
            &Place::Remote(c, "/src/lie0".into()),
            &Place::Local(tmp.path().join("out")),
            dl_opts(),
            ControlToken::new(),
            |_| {},
        )
        .await
        .unwrap_err();
        assert!(matches!(err, SftpError::SizeMismatch { .. }), "{err:?}");
        assert_eq!(
            srv.count_for(FSTAT, "/src/lie0"),
            2,
            "expected exactly 1 open + 1 end FSTAT on SizeMismatch"
        );
    }

    // 2. Lying server: announces 100 KiB, serves 32 KiB then EOF; still 1 open + 1 end FSTAT.
    {
        let mem = Mem::new();
        mem.file("/src/lie32k", vec![b'Z'; 32_768], 0o644, 1_000);
        let (c, srv) = serve(&mem, ServerCfg::default(), |r: &Req| {
            if matches!(r.ty, LSTAT | STAT | FSTAT) && r.path.as_deref() == Some("/src/lie32k") {
                return Hook::Reply(vec![attrs(r.id, 0o100_644, Some(100_000))]);
            }
            Hook::Pass
        })
        .await;

        let tmp = tempfile::tempdir().unwrap();
        let err = run_transfer(
            &Place::Remote(c, "/src/lie32k".into()),
            &Place::Local(tmp.path().join("out")),
            dl_opts(),
            ControlToken::new(),
            |_| {},
        )
        .await
        .unwrap_err();
        assert!(matches!(err, SftpError::SizeMismatch { .. }), "{err:?}");
        assert_eq!(
            srv.count_for(FSTAT, "/src/lie32k"),
            2,
            "expected exactly 1 open + 1 end FSTAT on mid-file SizeMismatch"
        );
    }

    // 3. Shrinking source: triggers SizeMismatch on pass 1, end FSTAT sees new size once,
    //    replans, and completes on pass 2 (total 4 FSTATs across 2 passes, not 5).
    {
        let mem = Mem::new();
        let shrunk = vec![b'S'; 32_768];
        mem.file("/src/shrink", vec![b'L'; 100_000], 0o644, 1_000);
        let m2 = mem.clone();
        let shrunk2 = shrunk.clone();
        let once = Arc::new(AtomicBool::new(false));
        let (c, srv) = serve(&mem, ServerCfg::default(), move |r: &Req| {
            if r.ty == READ
                && r.path.as_deref() == Some("/src/shrink")
                && r.offset == 32_768
                && !once.swap(true, Ordering::SeqCst)
            {
                m2.file("/src/shrink", shrunk2.clone(), 0o644, 1_001);
            }
            Hook::Pass
        })
        .await;

        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("out");
        let res = run_transfer(
            &Place::Remote(c, "/src/shrink".into()),
            &Place::Local(dst.clone()),
            dl_opts(),
            ControlToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        assert!(
            matches!(
                res,
                TransferResult::File(FileOutcome::Completed { bytes: 32_768, .. })
            ),
            "{res:?}"
        );
        assert_eq!(std::fs::read(&dst).unwrap(), shrunk);
        assert_eq!(
            srv.count_for(FSTAT, "/src/shrink"),
            4,
            "expected 2 FSTATs per pass (4 total, not duplicate end FSTAT on SizeMismatch)"
        );
    }
}

/// Zero-byte remote download does not send a speculative prefetch read alongside open-time
/// `fstat`, and completes cleanly with a 0-byte local file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zero_byte_remote_download_succeeds_without_prefetch_read() {
    let mem = Mem::new();
    mem.file("/src/empty", Vec::new(), 0o644, 1_234);

    let fstats = Arc::new(AtomicUsize::new(0));
    let fstats2 = fstats.clone();
    let (c, srv) = serve(&mem, ServerCfg::default(), move |r: &Req| {
        if r.ty == FSTAT
            && r.path.as_deref() == Some("/src/empty")
            && fstats2.fetch_add(1, Ordering::SeqCst) == 0
        {
            return Hook::Park("fstat1".into());
        }
        Hook::Pass
    })
    .await;

    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("empty");
    let dst2 = dst.clone();
    let task = tokio::spawn(async move {
        run_transfer(
            &Place::Remote(c, "/src/empty".into()),
            &Place::Local(dst2),
            dl_opts(),
            ControlToken::new(),
            |_| {},
        )
        .await
    });

    wait_until(|| srv.is_parked("fstat1"), "FSTAT #1 parked").await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        srv.reads_for("/src/empty"),
        0,
        "zero-byte file must not prefetch a read alongside open-time FSTAT"
    );
    srv.release("fstat1");

    let res = task.await.unwrap().unwrap();
    assert!(
        matches!(
            res,
            TransferResult::File(FileOutcome::Completed {
                bytes: 0,
                resumed_from: 0,
                ..
            })
        ),
        "{res:?}"
    );
    assert_eq!(std::fs::read(&dst).unwrap(), Vec::<u8>::new());
    assert_eq!(srv.count_for(FSTAT, "/src/empty"), 2);
    assert_eq!(count_partials(tmp.path()), 0);
}

/// Regression (Finding 1): if the server silences `READ(0)` while answering subsequent chunks,
/// `transfer_pass` must not block waiting on `READ(0)` so `pump` still pipelines chunks `1..depth`
/// and `stuck_request_timeout` trips promptly (matching `sftp_review::finding13`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn silenced_read_at_zero_trips_stuck_request_timeout() {
    let mem = Mem::new();
    mem.file("/src/stuck", pattern(256_000, 3), 0o644, 1_000);

    let (c, _srv) = serve_with(
        &mem,
        ServerCfg::default(),
        |r: &Req| {
            if r.ty == READ && r.path.as_deref() == Some("/src/stuck") && r.offset == 0 {
                Hook::Silence
            } else {
                Hook::Pass
            }
        },
        SftpOptions {
            stuck_request_timeout: Duration::from_millis(800),
            request_timeout: Duration::from_secs(30),
            ..SftpOptions::default()
        },
    )
    .await
    .unwrap();

    let tmp = tempfile::tempdir().unwrap();
    let started = Instant::now();
    let res = tokio::time::timeout(
        Duration::from_secs(5),
        run_transfer(
            &Place::Remote(c, "/src/stuck".into()),
            &Place::Local(tmp.path().join("out")),
            dl_opts(),
            ControlToken::new(),
            |_| {},
        ),
    )
    .await
    .expect("silenced READ(0) must trip stuck_request_timeout instead of hanging");

    assert!(
        matches!(res, Err(SftpError::Timeout { .. })),
        "expected Timeout, got {res:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "took {:?}",
        started.elapsed()
    );
}

/// Regression (Finding 1): when `FSTAT` #1 succeeds and `READ(0)` is parked, `ctl.pause()`
/// returns `Paused` promptly without ever releasing `READ(0)`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parked_read_at_zero_allows_immediate_pause() {
    let mem = Mem::new();
    mem.file("/src/pause0", pattern(65_536, 5), 0o644, 1_000);

    let (c, srv) = serve(&mem, ServerCfg::default(), |r: &Req| {
        if r.ty == READ && r.path.as_deref() == Some("/src/pause0") && r.offset == 0 {
            Hook::Park("read0".into())
        } else {
            Hook::Pass
        }
    })
    .await;

    let tmp = tempfile::tempdir().unwrap();
    let ctl = ControlToken::new();
    let ctl2 = ctl.clone();
    let dst = tmp.path().join("out");
    let task = tokio::spawn(async move {
        run_transfer(
            &Place::Remote(c, "/src/pause0".into()),
            &Place::Local(dst),
            dl_opts(),
            ctl2,
            |_| {},
        )
        .await
    });

    wait_until(|| srv.is_parked("read0"), "READ(0) parked").await;
    ctl.pause();

    let res = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("pause must not block on parked READ(0)")
        .unwrap()
        .unwrap();
    assert!(
        matches!(res, TransferResult::File(FileOutcome::Paused)),
        "expected Paused, got {res:?}"
    );
}

/// Regression (Finding 1): when `FSTAT` #1 reports `source_moved` while the first handle's
/// `READ(0)` is parked, `transfer_pass` drops the prefetched read and replans immediately without
/// ever releasing handle 1's `READ(0)`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parked_read_at_zero_does_not_block_source_moved_replan() {
    let mem = Mem::new();
    let old = vec![b'A'; 4096];
    let new = vec![b'B'; 8192];
    mem.file("/src/moved", old, 0o644, 1_000);

    let m2 = mem.clone();
    let new2 = new.clone();
    let open_count = Arc::new(AtomicUsize::new(0));
    let park_fstat1 = Arc::new(AtomicBool::new(false));
    let park_once = Arc::new(AtomicBool::new(false));

    let (c, srv) = serve(&mem, ServerCfg::default(), move |r: &Req| {
        if r.ty == OPEN
            && r.path.as_deref() == Some("/src/moved")
            && open_count.fetch_add(1, Ordering::SeqCst) == 0
        {
            m2.file("/src/moved", new2.clone(), 0o644, 1_001);
        }
        if r.ty == FSTAT
            && open_count.load(Ordering::SeqCst) == 1
            && !park_fstat1.swap(true, Ordering::SeqCst)
        {
            // Hold FSTAT #1 until handle 1's pipelined READ(0) is parked on the server so pass 1
            // always exercises dropping an in-flight parked READ(0) on replan.
            return Hook::Park("fstat1".into());
        }
        if r.ty == READ
            && r.path.as_deref() == Some("/src/moved")
            && r.offset == 0
            && open_count.load(Ordering::SeqCst) == 1
            && !park_once.swap(true, Ordering::SeqCst)
        {
            // Never released: pass 1 must replan immediately after FSTAT #1 sees the move.
            return Hook::Park("stale_read0".into());
        }
        Hook::Pass
    })
    .await;

    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("moved");
    let dst_task = dst.clone();
    let task = tokio::spawn(async move {
        run_transfer(
            &Place::Remote(c, "/src/moved".into()),
            &Place::Local(dst_task),
            dl_opts(),
            ControlToken::new(),
            |_| {},
        )
        .await
    });

    wait_until(
        || srv.is_parked("fstat1") && srv.is_parked("stale_read0"),
        "handle 1 FSTAT #1 and READ(0) parked",
    )
    .await;
    srv.release("fstat1");

    let res = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("source_moved replan must not block on handle 1's parked READ(0)")
        .unwrap()
        .unwrap();

    assert!(
        matches!(
            res,
            TransferResult::File(FileOutcome::Completed { bytes: 8192, .. })
        ),
        "{res:?}"
    );
    assert_eq!(std::fs::read(&dst).unwrap(), new);
    assert_eq!(count_partials(tmp.path()), 0);
}

/// Regression (Finding 3): if chunk 1 gets a short read before chunk 0 returns `EOF`, and chunk 1's
/// follow-up read also returns `EOF`, chunk 1's post-EOF buffer is never inserted into `done` and
/// the transfer ends cleanly with `SizeMismatch` (when `fstat` still claims the old size) or
/// replans cleanly (when `fstat` reflects the truncation).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_eof_short_read_slot_is_not_inserted_into_done() {
    let mem = Mem::new();
    // Backing file is empty so Hook::Park on READ(0) and READ(32868) parks FX_EOF replies,
    // while LSTAT/STAT/FSTAT claim 65536 bytes and READ(32768) replies short with 100 bytes.
    mem.file("/src/race", Vec::new(), 0o644, 1_000);

    let short_replied = Arc::new(AtomicBool::new(false));
    let short2 = short_replied.clone();
    let followup_seen = Arc::new(AtomicBool::new(false));
    let followup2 = followup_seen.clone();

    let (c, srv) = serve(&mem, ServerCfg::default(), move |r: &Req| {
        if r.path.as_deref() == Some("/src/race") && r.ty == READ {
            if r.offset == 0 {
                return Hook::Park("read0".into());
            }
            if r.offset == 32_768 && !short2.swap(true, Ordering::SeqCst) {
                return Hook::Reply(vec![data(r.id, &[b'Y'; 100])]);
            }
            if r.offset == 32_868 {
                followup2.store(true, Ordering::SeqCst);
                return Hook::Park("eof1".into());
            }
        }
        if matches!(r.ty, LSTAT | STAT | FSTAT) && r.path.as_deref() == Some("/src/race") {
            return Hook::Reply(vec![attrs(r.id, 0o100_644, Some(65_536))]);
        }
        Hook::Pass
    })
    .await;

    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("race");
    let task = tokio::spawn(async move {
        run_transfer(
            &Place::Remote(c, "/src/race".into()),
            &Place::Local(dst),
            dl_opts(),
            ControlToken::new(),
            |_| {},
        )
        .await
    });

    // Wait until chunk 0's EOF is parked AND chunk 1 received its 100-byte short read AND
    // chunk 1's follow-up EOF at 32868 is parked.
    wait_until(
        || {
            srv.is_parked("read0")
                && short_replied.load(Ordering::SeqCst)
                && followup_seen.load(Ordering::SeqCst)
                && srv.is_parked("eof1")
        },
        "chunk 0 EOF and chunk 1 follow-up EOF both parked",
    )
    .await;

    // Release chunk 0's EOF first (setting eof_at = Some(0)), then release chunk 1's follow-up EOF.
    srv.release("read0");
    tokio::time::sleep(Duration::from_millis(20)).await;
    srv.release("eof1");

    let err = task.await.unwrap().unwrap_err();
    assert!(
        matches!(
            err,
            SftpError::SizeMismatch {
                expected: 65_536,
                actual: 0,
                ..
            }
        ),
        "expected SizeMismatch(actual=0), got {err:?}"
    );
}

/// Regression (Finding 4): if a speculative end-time `FSTAT` #2 is parked on the server when a
/// short read arrives, dropping the dedicated `end_fstat` future invalidates it immediately and a
/// fresh `FSTAT` runs once all reads finish, so the transfer completes without ever releasing the
/// parked stale `FSTAT` #2.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parked_stale_speculative_end_fstat_does_not_block_after_short_read() {
    let mem = Mem::new();
    let payload = pattern(65_536, 9);
    mem.file("/src/short_park", payload.clone(), 0o644, 1_000);

    let fstat_count = Arc::new(AtomicUsize::new(0));
    let fstat2 = fstat_count.clone();
    let short_once = Arc::new(AtomicBool::new(false));
    let payload2 = payload.clone();

    let (c, srv) = serve(
        &mem,
        ServerCfg {
            // Small reply latency guarantees the server reads and parks speculative FSTAT #2
            // before the client receives the short reply for READ(32768).
            latency: Duration::from_millis(20),
            ..ServerCfg::default()
        },
        move |r: &Req| {
            if r.path.as_deref() == Some("/src/short_park") {
                if r.ty == FSTAT && fstat2.fetch_add(1, Ordering::SeqCst) == 1 {
                    // Park speculative FSTAT #2 forever (never released).
                    return Hook::Park("stale_fstat2".into());
                }
                if r.ty == READ && r.offset == 32_768 && !short_once.swap(true, Ordering::SeqCst) {
                    return Hook::Reply(vec![data(r.id, &payload2[32_768..49_152])]);
                }
            }
            Hook::Pass
        },
    )
    .await;

    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("short_park");
    let res = tokio::time::timeout(
        Duration::from_secs(5),
        run_transfer(
            &Place::Remote(c, "/src/short_park".into()),
            &Place::Local(dst.clone()),
            dl_opts(),
            ControlToken::new(),
            |_| {},
        ),
    )
    .await
    .expect("transfer must not wait on dropped stale FSTAT #2")
    .unwrap();

    assert!(
        matches!(
            res,
            TransferResult::File(FileOutcome::Completed { bytes: 65_536, .. })
        ),
        "{res:?}"
    );
    assert!(
        srv.is_parked("stale_fstat2"),
        "speculative FSTAT #2 should have been sent and remained parked"
    );
    assert_eq!(
        srv.count_for(FSTAT, "/src/short_park"),
        3,
        "expected open FSTAT #1, parked stale FSTAT #2, and fresh end FSTAT #3"
    );
    assert_eq!(std::fs::read(&dst).unwrap(), payload);
    assert_eq!(count_partials(tmp.path()), 0);
}

/// Regression: under tight `max_inflight` (`2`) AND when queued reads exceed the session writer
/// channel capacity (`depth = 128 > 64` for a 3 MiB file on a 32 KiB chunk server), the explicit
/// wire-enqueue barrier guarantees `FXP_FSTAT` #1 precedes `READ(0)`, `FXP_FSTAT` #2 strictly
/// follows the final `FXP_READ`, and a mutation on the final read is caught and replanned.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn end_fstat_never_overtakes_final_read_under_contention_or_deep_pipeline() {
    for &(label, file_size, max_inflight) in &[
        ("tight_max_inflight_2", 256 * 1024usize, 2usize),
        ("deep_pipeline_3mib", 3 * 1024 * 1024usize, 128usize),
    ] {
        let last_off = (file_size - 32_768) as u64;
        let old = vec![b'A'; file_size];
        let new = vec![b'B'; file_size];

        let mem = Mem::new();
        mem.file("/src/bar", old.clone(), 0o644, 1_000);

        let log: Arc<Mutex<Vec<(u8, u64)>>> = Arc::new(Mutex::new(Vec::new()));
        let log2 = log.clone();
        let mutated = Arc::new(AtomicBool::new(false));
        let m2 = mem.clone();
        let new2 = new.clone();

        let (c, _srv) = serve_with(
            &mem,
            ServerCfg::default(),
            move |r: &Req| {
                if r.path.as_deref() == Some("/src/bar") {
                    if matches!(r.ty, FSTAT | READ) {
                        log2.lock().unwrap().push((r.ty, r.offset));
                    }
                    // Mutate on the very last read of pass 1; if FSTAT #2 overtook this read
                    // on the wire, it would miss the change and publish a mixed A/B copy.
                    if r.ty == READ && r.offset == last_off && !mutated.swap(true, Ordering::SeqCst)
                    {
                        m2.file("/src/bar", new2.clone(), 0o644, 1_001);
                    }
                }
                Hook::Pass
            },
            SftpOptions {
                max_inflight,
                ..SftpOptions::default()
            },
        )
        .await
        .unwrap();

        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("bar");
        let res = run_transfer(
            &Place::Remote(c, "/src/bar".into()),
            &Place::Local(dst.clone()),
            dl_opts(),
            ControlToken::new(),
            |_| {},
        )
        .await
        .unwrap();

        assert!(
            matches!(
                res,
                TransferResult::File(FileOutcome::Completed { bytes, .. }) if bytes == file_size as u64
            ),
            "{label}: {res:?}"
        );
        assert_eq!(
            std::fs::read(&dst).unwrap(),
            new,
            "{label}: FSTAT #2 overtook the final read and missed the mutation"
        );
        assert_eq!(count_partials(tmp.path()), 0, "{label}: leftover temp");

        // Verify exact wire ordering on both passes: FSTAT #1 < READ(0) and final READ < FSTAT #2.
        let seq = log.lock().unwrap();
        let fstat_positions: Vec<usize> = seq
            .iter()
            .enumerate()
            .filter_map(|(i, &(ty, _))| (ty == FSTAT).then_some(i))
            .collect();
        assert_eq!(
            fstat_positions.len(),
            4,
            "{label}: expected 2 FSTATs per pass (4 total), got {fstat_positions:?}"
        );
        let read0_positions: Vec<usize> = seq
            .iter()
            .enumerate()
            .filter_map(|(i, &(ty, off))| (ty == READ && off == 0).then_some(i))
            .collect();
        let last_read_positions: Vec<usize> = seq
            .iter()
            .enumerate()
            .filter_map(|(i, &(ty, off))| (ty == READ && off == last_off).then_some(i))
            .collect();
        assert_eq!(read0_positions.len(), 2, "{label}: expected 2 READ(0)s");
        assert_eq!(
            last_read_positions.len(),
            2,
            "{label}: expected 2 final READs"
        );
        for pass in 0..2 {
            assert!(
                fstat_positions[pass * 2] < read0_positions[pass],
                "{label} pass {pass}: FSTAT #1 must precede READ(0)"
            );
            assert!(
                last_read_positions[pass] < fstat_positions[pass * 2 + 1],
                "{label} pass {pass}: final READ must precede FSTAT #2"
            );
        }
    }
}

/// Regression: `max_inflight == 1` must never deadlock on either a same-session remote-to-remote
/// copy (where Step 3/4 destination setup shares `SftpClient`'s semaphore) or a remote-to-local
/// download (where `READ(0)` consumes the transferred permit immediately after `FSTAT` #1 and
/// wire order remains `FSTAT #1 < READ(0)` and `last_read < FSTAT #2`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn max_inflight_one_remote_to_remote_and_download_do_not_deadlock() {
    // 1. Same-session Remote -> Remote with max_inflight = 1.
    {
        let mem = Mem::new();
        let payload = pattern(80_000, 19);
        mem.file("/src/r2r", payload.clone(), 0o644, 1_000);
        mem.dir("/dst");

        let (c, _srv) = serve_with(
            &mem,
            ServerCfg {
                posix_rename: true,
                ..ServerCfg::default()
            },
            pass_all,
            SftpOptions {
                max_inflight: 1,
                ..SftpOptions::default()
            },
        )
        .await
        .unwrap();

        let res = tokio::time::timeout(
            Duration::from_secs(5),
            run_transfer(
                &Place::Remote(c.clone(), "/src/r2r".into()),
                &Place::Remote(c, "/dst/r2r".into()),
                dl_opts(),
                ControlToken::new(),
                |_| {},
            ),
        )
        .await
        .expect("same-session remote-to-remote with max_inflight=1 must not deadlock")
        .unwrap();

        assert!(
            matches!(
                res,
                TransferResult::File(FileOutcome::Completed { bytes: 80_000, .. })
            ),
            "{res:?}"
        );
        assert_eq!(mem.read("/dst/r2r").as_deref(), Some(payload.as_slice()));
    }

    // 2. Remote -> Local download with max_inflight = 1 (byte-exact + strict wire order).
    {
        let mem = Mem::new();
        let payload = pattern(80_000, 23);
        mem.file("/src/dl1", payload.clone(), 0o644, 1_000);

        let log: Arc<Mutex<Vec<(u8, u64)>>> = Arc::new(Mutex::new(Vec::new()));
        let log2 = log.clone();

        let (c, _srv) = serve_with(
            &mem,
            ServerCfg::default(),
            move |r: &Req| {
                if r.path.as_deref() == Some("/src/dl1") && matches!(r.ty, FSTAT | READ) {
                    log2.lock().unwrap().push((r.ty, r.offset));
                }
                Hook::Pass
            },
            SftpOptions {
                max_inflight: 1,
                ..SftpOptions::default()
            },
        )
        .await
        .unwrap();

        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("dl1");
        let res = tokio::time::timeout(
            Duration::from_secs(5),
            run_transfer(
                &Place::Remote(c, "/src/dl1".into()),
                &Place::Local(dst.clone()),
                dl_opts(),
                ControlToken::new(),
                |_| {},
            ),
        )
        .await
        .expect("remote-to-local download with max_inflight=1 must not deadlock")
        .unwrap();

        assert!(
            matches!(
                res,
                TransferResult::File(FileOutcome::Completed { bytes: 80_000, .. })
            ),
            "{res:?}"
        );
        assert_eq!(std::fs::read(&dst).unwrap(), payload);
        assert_eq!(count_partials(tmp.path()), 0);

        // Chunks at 0, 32768, 65536 (last_off = 65536).
        let seq = log.lock().unwrap();
        let fstat1 = seq
            .iter()
            .position(|&(ty, _)| ty == FSTAT)
            .expect("FSTAT #1");
        let fstat2 = seq
            .iter()
            .rposition(|&(ty, _)| ty == FSTAT)
            .expect("FSTAT #2");
        let read0 = seq
            .iter()
            .position(|&(ty, off)| ty == READ && off == 0)
            .expect("READ(0)");
        let last_read = seq
            .iter()
            .rposition(|&(ty, off)| ty == READ && off == 65_536)
            .expect("final READ");
        assert!(fstat1 < read0, "FSTAT #1 must precede READ(0): {seq:?}");
        assert!(
            last_read < fstat2,
            "final READ must precede FSTAT #2: {seq:?}"
        );
    }
}
