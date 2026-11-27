#![cfg(all(feature = "ssh", unix))]
//! Eighth review: a remote file is the ledger's only if the ledger records its name, it is a regular file and it is
//! no larger than what the engine itself writes to that name; a file at a recorded name that is not what the engine
//! wrote is disowned, and no removal path (the next attempt, a sweep, a clean-up) touches it. The temporary file is
//! compared with the bytes the engine wrote, not with the stat size of the source.
mod common;
use common::scripted_sftp::*;
use nekoterm_core::ssh::sftp::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

fn opts(rate: Option<u64>) -> TransferOptions {
    TransferOptions {
        name_rules: LocalNameRules::UNIX,
        progress_interval: Duration::from_millis(10),
        rate_limit: rate,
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

fn partials(mem: &Mem) -> Vec<String> {
    mem.all()
        .into_iter()
        .filter(|p| p.ends_with(".nekopart") && !p.contains(".probe."))
        .collect()
}

/// Somebody replaces our partial remote file with a LARGER file of their own between two attempts. The first
/// attempt ended with a write failure (the default keeps the partial file) or with a pause. The second must neither
/// continue it nor remove it (the next name is used, the old entry is not swept), and neither may the clean-up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r8_a_larger_foreign_file_at_our_temp_name_survives_the_next_attempt_and_the_cleanup() {
    for pause in [false, true] {
        let mem = Mem::new();
        mem.dir("/up");
        let n = 2_000_000usize;
        let data = body(n);
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("x");
        std::fs::write(&src, &data).unwrap();
        let failed = Arc::new(AtomicBool::new(false));
        let (c, _h) = serve(&mem, posix(), move |r: &Req| {
            if !pause
                && r.ty == WRITE
                && r.offset == 5 * 32768
                && !failed.swap(true, Ordering::SeqCst)
            {
                return Hook::Reply(vec![status(r.id, FX_FAILURE)]);
            }
            Hook::Pass
        })
        .await;
        let temps = TempFiles::new();
        let hooks = || TransferHooks {
            temps: temps.clone(),
            ..TransferHooks::default()
        };
        let place = || Place::Remote(c.clone(), "/up/x".into());
        let r1 = if pause {
            let ctl = ControlToken::new();
            let first = tokio::spawn({
                let (s, t, k, h) = (src.clone(), place(), ctl.clone(), hooks());
                async move { run_transfer_with(&Place::Local(s), &t, opts(Some(1_000_000)), k, h).await }
            });
            let end = std::time::Instant::now() + Duration::from_secs(20);
            while mem
                .read(partials(&mem).first().map_or("/none", |s| s.as_str()))
                .map_or(0, |v| v.len())
                < 300_000
            {
                assert!(std::time::Instant::now() < end, "no partial file");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            ctl.pause();
            first.await.unwrap()
        } else {
            run_transfer_with(
                &Place::Local(src.clone()),
                &place(),
                opts(None),
                ControlToken::new(),
                hooks(),
            )
            .await
        };
        let at = partials(&mem);
        assert_eq!(at.len(), 1, "pause={pause}: {r1:?} {:?}", mem.all());
        let foreign = vec![0xEEu8; n + 10];
        mem.remove(&at[0]);
        mem.file(&at[0], foreign.clone(), 0o600, 1);
        let r2 = run_transfer_with(
            &Place::Local(src.clone()),
            &place(),
            opts(None),
            ControlToken::new(),
            hooks(),
        )
        .await;
        assert!(
            mem.read("/up/x").unwrap_or_default() == data,
            "pause={pause}: {r2:?}"
        );
        assert!(
            mem.read(&at[0]).as_deref() == Some(&foreign[..]),
            "pause={pause}: the larger foreign file at our old temp name was removed or changed; {r2:?} {:?}",
            mem.all()
        );
        let _ = temps.remove_all(Duration::from_secs(5)).await;
        assert!(
            mem.read(&at[0]).as_deref() == Some(&foreign[..]),
            "pause={pause}: the clean-up removed it"
        );
    }
}

/// A file whose stat size is 0 (or unknown) but that has content (a file under `/proc`, a log): the pump reads to
/// the end, and the temporary file is compared with the bytes written, so the copy is published as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r8_a_source_that_reports_size_zero_but_has_content_is_published() {
    let mem = Mem::new();
    mem.dir("/src");
    mem.dir("/up");
    let data = body(80_000);
    mem.file("/src/x", data.clone(), 0o644, 1_000);
    let (c1, _h1) = serve(&mem, posix(), |r: &Req| {
        let p = r.path.as_deref().unwrap_or("");
        if matches!(r.ty, LSTAT | STAT | FSTAT) && p == "/src/x" {
            return Hook::Reply(vec![attrs(r.id, 0o100_644, Some(0))]);
        }
        Hook::Pass
    })
    .await;
    let (c2, _h2) = serve(&mem, posix(), common::scripted_sftp::pass_all).await;
    let r = run_transfer(
        &Place::Remote(c1, "/src/x".into()),
        &Place::Remote(c2, "/up/x".into()),
        opts(None),
        ControlToken::new(),
        |_| {},
    )
    .await;
    assert!(r.is_ok(), "{r:?}");
    assert!(mem.read("/up/x").unwrap_or_default() == data, "{r:?}");
    assert!(partials(&mem).is_empty(), "{:?}", mem.all());
}
