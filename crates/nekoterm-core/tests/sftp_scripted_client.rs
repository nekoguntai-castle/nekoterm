#![cfg(feature = "ssh")]
//! Protocol-client regressions against the scripted in-memory SFTP server (no docker).

mod common;
use common::scripted_sftp::*;
use nekoterm_core::ssh::sftp::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

fn opts() -> SftpOptions {
    SftpOptions::default()
}

/// Listing: batches made only of refused names must not be endless progress.
#[tokio::test]
async fn a_listing_of_only_refused_names_ends() {
    for kind in ["slash", "nul", "dup-dot"] {
        let mem = Mem::new();
        mem.dir("/d");
        let n = Arc::new(AtomicUsize::new(0));
        let n2 = n.clone();
        let (c, srv) = serve_with(
            &mem,
            ServerCfg::default(),
            move |r: &Req| {
                if r.ty != READDIR {
                    return Hook::Pass;
                }
                let i = n2.fetch_add(1, Ordering::Relaxed);
                let name: Vec<u8> = match kind {
                    "slash" => format!("a/b{i}").into_bytes(),
                    "nul" => format!("a\0b{i}").into_bytes(),
                    _ => b".".to_vec(),
                };
                Hook::Reply(vec![names(r.id, &[(&name, 0o100_644, Some(1))])])
            },
            SftpOptions {
                max_rejected_names: 200,
                ..opts()
            },
        )
        .await
        .unwrap();
        let start = Instant::now();
        let r = tokio::time::timeout(Duration::from_secs(10), c.list_dir("/d")).await;
        let r = r.unwrap_or_else(|_| {
            panic!(
                "{kind}: the listing never ended ({} READDIRs)",
                srv.count(READDIR)
            )
        });
        assert!(matches!(r, Err(SftpError::Protocol(_))), "{kind}: {r:?}");
        assert!(
            srv.count(READDIR) <= 500,
            "{kind}: {} READDIRs",
            srv.count(READDIR)
        );
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}

/// `.` and `..` in an otherwise empty batch are progress the first time, and a legit listing
/// that starts with them still works.
#[tokio::test]
async fn dot_entries_in_small_batches_are_fine() {
    let mem = Mem::new();
    mem.file("/d/a", b"x".to_vec(), 0o644, 0);
    mem.file("/d/b", b"x".to_vec(), 0o644, 0);
    let (c, _srv) = serve(
        &mem,
        ServerCfg {
            dot_entries: true,
            readdir_batch: 2,
            ..ServerCfg::default()
        },
        pass_all,
    )
    .await;
    let mut n: Vec<String> = c
        .list_dir("/d")
        .await
        .unwrap()
        .iter()
        .map(|e| e.name.display().to_string())
        .collect();
    n.sort();
    assert_eq!(n, ["a", "b"]);
}

/// A server that answers every request but one: the one request fails the session instead of
/// waiting forever (the silence watchdog sees a live session).
#[tokio::test]
async fn a_request_the_server_never_answers_times_out_while_others_are_answered() {
    let mem = Mem::new();
    mem.file("/f", vec![7u8; 100_000], 0o644, 0);
    let o = SftpOptions {
        stuck_request_timeout: Duration::from_millis(800),
        request_timeout: Duration::from_secs(60),
        ..opts()
    };
    let (c, _srv) = serve_with(
        &mem,
        ServerCfg::default(),
        |r: &Req| {
            if r.is_read_of("/f") && r.offset == 0 {
                Hook::Silence
            } else {
                Hook::Pass
            }
        },
        o,
    )
    .await
    .unwrap();
    let f = Arc::new(c.open_read("/f").await.unwrap());
    let stuck = {
        let f2 = f.clone();
        tokio::spawn(async move { f2.read_at(0, 1000).await })
    };
    // Traffic keeps flowing on other offsets.
    let start = Instant::now();
    while !stuck.is_finished() && start.elapsed() < Duration::from_secs(10) {
        let _ = f.read_at(5_000, 100).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let r = tokio::time::timeout(Duration::from_secs(1), stuck)
        .await
        .expect("the stuck read must end")
        .unwrap();
    assert!(matches!(r, Err(SftpError::Timeout { .. })), "{r:?}");
    assert!(
        start.elapsed() < Duration::from_secs(8),
        "took {:?}",
        start.elapsed()
    );
    assert!(c.is_closed());
}

/// Slow but answering is not stuck.
#[tokio::test]
async fn a_slow_server_that_answers_everything_is_not_cut_off() {
    let mem = Mem::new();
    mem.file("/f", vec![1u8; 10_000], 0o644, 0);
    let o = SftpOptions {
        stuck_request_timeout: Duration::from_millis(1000),
        request_timeout: Duration::from_millis(1500),
        ..opts()
    };
    let (c, _srv) = serve_with(
        &mem,
        ServerCfg {
            latency: Duration::from_millis(400),
            ..ServerCfg::default()
        },
        pass_all,
        o,
    )
    .await
    .unwrap();
    let f = Arc::new(c.open_read("/f").await.unwrap());
    let mut tasks = Vec::new();
    for i in 0..8u64 {
        let f2 = f.clone();
        tasks.push(tokio::spawn(
            async move { f2.read_at(i * 1000, 1000).await },
        ));
    }
    for t in tasks {
        assert_eq!(t.await.unwrap().unwrap().len(), 1000);
    }
    assert!(!c.is_closed());
}

#[tokio::test]
async fn closing_the_session_is_session_closed_not_cancelled() {
    let mem = Mem::new();
    mem.file("/f", b"x".to_vec(), 0o644, 0);
    let (c, srv) = serve(&mem, ServerCfg::default(), |r: &Req| {
        if r.ty == LSTAT {
            Hook::Park("p".into())
        } else {
            Hook::Pass
        }
    })
    .await;
    let c2 = c.clone();
    let pending = tokio::spawn(async move { c2.lstat("/f").await });
    while !srv.is_parked("p") {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    c.close();
    let e = pending.await.unwrap().unwrap_err();
    assert_eq!(e, SftpError::SessionClosed);
    assert!(!e.is_transient());
    assert_eq!(c.stat("/f").await.unwrap_err(), SftpError::SessionClosed);
    assert_eq!(c.error(), Some(SftpError::SessionClosed));
}

/// The server's handle limit is honoured by waiting, not by provoking its refusal.
#[tokio::test]
async fn open_handles_never_exceed_the_servers_limit() {
    let mem = Mem::new();
    for i in 0..10 {
        mem.file(&format!("/f{i}"), vec![1u8; 100], 0o644, 0);
    }
    let cfg = ServerCfg {
        handle_limit: Some(3),
        limits: Some((262_144, 261_120, 3)),
        ..ServerCfg::default()
    };
    let (c, srv) = serve(&mem, cfg, pass_all).await;
    assert_eq!(c.limits().max_handles, Some(3));
    let mut tasks = Vec::new();
    for i in 0..10 {
        let c = c.clone();
        tasks.push(tokio::spawn(async move {
            let f = c.open_read(format!("/f{i}")).await?;
            let d = f.read_at(0, 100).await?;
            tokio::time::sleep(Duration::from_millis(30)).await;
            f.close().await?;
            Ok::<usize, SftpError>(d.len())
        }));
    }
    for t in tasks {
        assert_eq!(t.await.unwrap().unwrap(), 100);
    }
    assert!(srv.max_open_handles() <= 3, "{}", srv.max_open_handles());
    assert_eq!(srv.open_handles(), 0);
    // Directory handles share the budget.
    let mut rd = c.read_dir("/").await.unwrap();
    while rd.next_batch().await.unwrap().is_some() {}
    rd.close().await;
}

#[tokio::test]
async fn the_client_names_its_server() {
    let mem = Mem::new();
    let (c, _s) = serve(&mem, ServerCfg::default(), pass_all).await;
    assert_eq!(c.identity(), "stream");
    let (c, _s) = serve_with(
        &mem,
        ServerCfg::default(),
        pass_all,
        SftpOptions {
            identity: Some("host:22".into()),
            ..opts()
        },
    )
    .await
    .unwrap();
    assert_eq!(c.identity(), "host:22");
}
