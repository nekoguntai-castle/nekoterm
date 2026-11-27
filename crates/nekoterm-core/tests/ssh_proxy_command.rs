#![cfg(all(feature = "ssh", unix))]
//! A failing ProxyCommand must report what it said (or how it exited), every time: its stdout
//! and stderr close almost together, and the handshake error used to win the race against the
//! task that copies stderr. No docker needed.

mod common;
use common::*;
use nekoterm_core::ssh::*;
use std::sync::Arc;

fn opts(cmd: &str) -> ConnectOptions {
    let mut o = ConnectOptions::new("127.0.0.1", 22, "tester");
    o.target.auth = vec![AuthMethod::Password];
    o.target.identities_only = true;
    o.target.agent_socket = Some("/nonexistent/agent.sock".into());
    o.known_hosts =
        Some(std::env::temp_dir().join(format!("nekoterm-proxy-kh-{}", std::process::id())));
    o.connect_timeout_secs = 10;
    o.proxy = Some(Proxy::Command {
        command: cmd.into(),
        name: None,
    });
    o
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failing_proxy_command_always_says_why() {
    // Many at once: scheduling pressure is what makes the old race show.
    for round in 0..25 {
        let mut set = tokio::task::JoinSet::new();
        for i in 0..16 {
            set.spawn(async move {
                (
                    i,
                    connect(
                        &opts("echo proxy says no >&2; exit 3"),
                        &Arc::new(Script::new()),
                    )
                    .await
                    .err(),
                )
            });
        }
        while let Some(r) = set.join_next().await {
            let (i, e) = r.expect("task");
            match e {
                Some(SshError::Proxy(m)) => {
                    assert!(m.contains("proxy says no"), "round {round} #{i}: {m}")
                }
                other => {
                    panic!("round {round} #{i}: expected a Proxy error carrying stderr: {other:?}")
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_silent_failing_proxy_command_reports_its_exit_status() {
    for i in 0..100 {
        match connect(&opts("exit 7"), &Arc::new(Script::new())).await {
            Err(SshError::Proxy(m)) => {
                assert!(m.contains("exited with status 7"), "iteration {i}: {m}")
            }
            other => panic!(
                "iteration {i}: expected a Proxy error with the status: {:?}",
                other.err()
            ),
        }
    }
}

/// How many live processes have `marker` on their command line. Read from `/proc`, so the test needs no
/// `pgrep` (a CI image may not have it); this process itself is not counted.
fn alive(marker: &str) -> usize {
    let me = std::process::id().to_string();
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return 0;
    };
    dir.flatten()
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.bytes().all(|b| b.is_ascii_digit()) && name != me.as_str()
        })
        .filter(|e| {
            std::fs::read(e.path().join("cmdline")).is_ok_and(|c| {
                let line = String::from_utf8_lossy(&c).replace('\0', " ");
                line.contains(marker)
            })
        })
        .count()
}

async fn until_gone(marker: &str, secs: u64) -> bool {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    while std::time::Instant::now() < end {
        if alive(marker) == 0 {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    alive(marker) == 0
}

/// A ProxyCommand that is a compound command runs its parts as grandchildren of the program;
/// dropping the connection attempt used to end only the shell and leave `sleep` running.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropping_the_connection_ends_the_whole_proxy_command_tree() {
    for (marker, cmd) in [
        ("sleep 61234", "sleep 61234; true"),
        ("sleep 61236", "(sleep 61236; true) & wait"),
        ("sleep 61237", "sh -c 'sleep 61237' | cat"),
    ] {
        let c = cmd.to_string();
        let h =
            tokio::spawn(async move { connect(&opts(&c), &Arc::new(Script::new())).await.err() });
        let start = std::time::Instant::now();
        while alive(marker) == 0 && start.elapsed() < std::time::Duration::from_secs(5) {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(alive(marker) >= 1, "{cmd}: the proxy never started");
        h.abort();
        let _ = h.await;
        assert!(
            until_gone(marker, 5).await,
            "{cmd}: `{marker}` survived the drop of the connection"
        );
    }
}

/// A proxy that ignores SIGTERM is killed after the grace period.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_proxy_command_that_ignores_sigterm_is_killed() {
    let cmd = "trap '' TERM; sleep 61238; true";
    let h = tokio::spawn(async move { connect(&opts(cmd), &Arc::new(Script::new())).await.err() });
    let start = std::time::Instant::now();
    while alive("sleep 61238") == 0 && start.elapsed() < std::time::Duration::from_secs(5) {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(alive("sleep 61238") >= 1);
    h.abort();
    let _ = h.await;
    assert!(
        until_gone("sleep 61238", 6).await,
        "a proxy ignoring SIGTERM survived"
    );
}

/// The runtime that owned the connection shut down with the proxy still running: the proxy is
/// ended and the leader is reaped (no zombie), though the task that reaps it is gone.
#[test]
fn a_runtime_that_shuts_down_leaves_neither_the_proxy_nor_a_zombie() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("pid");
    let cmd = format!("echo $$ > {}; exec sleep 61239", pidfile.display());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let c = cmd.clone();
    rt.spawn(async move { connect(&opts(&c), &Arc::new(Script::new())).await.err() });
    let start = std::time::Instant::now();
    let pid = loop {
        if let Ok(s) = std::fs::read_to_string(&pidfile)
            && let Ok(p) = s.trim().parse::<u32>()
        {
            break p;
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "the proxy never started"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    std::thread::sleep(std::time::Duration::from_millis(200));
    drop(rt);
    // /proc/<pid>/stat: gone, or at least not a zombie and not running our sleep.
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let state = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|s| {
                s.rsplit(')')
                    .next()
                    .and_then(|r| r.split_whitespace().next().map(str::to_string))
            });
        match state.as_deref() {
            None => break,
            Some(st) => assert!(
                std::time::Instant::now() < end,
                "the proxy (pid {pid}) is still there in state {st}"
            ),
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Open file descriptors of this process.
fn open_fds() -> usize {
    std::fs::read_dir("/proc/self/fd").map_or(0, |d| d.count())
}

/// Review 5: every proxied connection leaked one pidfd and one reactor registration (the tokio child was
/// `mem::forget`-ed). 200 connections, counting descriptors before and after.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn proxied_connections_leak_no_descriptors() {
    // (A first round makes the runtime's own descriptors exist.)
    for _ in 0..5 {
        let _ = connect(&opts("exit 7"), &Arc::new(Script::new())).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let before = open_fds();
    // Half end at once; half are a proxy that waits and is ended when the connection attempt gives up
    // (these run together, so the test takes a few seconds).
    let mut waiting = tokio::task::JoinSet::new();
    for i in 0..200 {
        if i % 2 == 0 {
            let _ = connect(&opts("exit 7"), &Arc::new(Script::new())).await;
        } else {
            let mut o = opts("exec sleep 30");
            o.connect_timeout_secs = 1;
            waiting.spawn(async move { connect(&o, &Arc::new(Script::new())).await.err() });
        }
    }
    while waiting.join_next().await.is_some() {}
    // The owner threads and the detached tasks finish a moment after the last connection ended.
    let mut after = open_fds();
    for _ in 0..50 {
        if after <= before + 4 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        after = open_fds();
    }
    assert!(
        after <= before + 4,
        "descriptors: {before} before, {after} after 200 proxied connections"
    );
}
