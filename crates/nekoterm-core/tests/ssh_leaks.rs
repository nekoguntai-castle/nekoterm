#![cfg(feature = "ssh")]
//! Resource use across many connect/disconnect cycles. This file holds a single test on purpose:
//! file descriptors, threads and tasks are process-wide, so another test running at the same time
//! would distort the counts.

mod common;
use common::*;
use nekoterm_core::ssh::*;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn count(dir: &str) -> usize {
    std::fs::read_dir(dir).map_or(0, |d| d.count())
}

struct Snapshot {
    fds: usize,
    threads: usize,
    tasks: usize,
}

fn snapshot() -> Snapshot {
    Snapshot {
        fds: count("/proc/self/fd"),
        threads: count("/proc/self/task"),
        tasks: tokio::runtime::Handle::current()
            .metrics()
            .num_alive_tasks(),
    }
}

/// One full life of a connection: login, a shell with a command, a forward carrying traffic,
/// a stalled forward client, then everything dropped (no explicit disconnect).
async fn one_cycle(fx: &Fx) {
    let o = key_opts(fx, fx.modern(), "id_ed25519");
    let conn = Arc::new(
        connect(&o.opts, &Arc::new(Script::new().accepting()))
            .await
            .expect("connect"),
    );
    let (s, rx) = conn
        .open_shell_owned(&conn.shell_defaults())
        .await
        .expect("shell");
    let mut sh = Sh {
        s,
        rx,
        buf: String::new(),
        end: None,
    };
    assert_eq!(sh.run("echo cycle").await.trim(), "cycle");
    let id = conn
        .add_forward(ForwardSpec::Local {
            bind_host: None,
            bind_port: 0,
            dest_host: "127.0.0.1".into(),
            dest_port: 8080,
        })
        .await
        .expect("-L");
    let port = conn
        .forwards()
        .iter()
        .find(|f| f.id == id)
        .unwrap()
        .bound_port;
    let mut t = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("forward");
    t.write_all(b"GET / HTTP/1.0\r\n\r\n").await.unwrap();
    let mut out = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), t.read_to_end(&mut out)).await;
    assert!(String::from_utf8_lossy(&out).contains("hello from the fixture web server"));
    // A client that connects and goes silent is still open when the connection is dropped.
    let _idle = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("idle client");
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(sh);
    drop(conn);
}

#[tokio::test(flavor = "multi_thread")]
async fn fifty_connect_disconnect_cycles_leave_no_tasks_threads_or_descriptors_behind() {
    let fx = fx!();
    for _ in 0..3 {
        one_cycle(fx).await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    let before = snapshot();
    for _ in 0..50 {
        one_cycle(fx).await;
    }
    // Let teardown finish (channel closes, task aborts, socket close).
    let mut after = snapshot();
    for _ in 0..50 {
        if after.fds <= before.fds + 4 && after.tasks <= before.tasks + 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        after = snapshot();
    }
    eprintln!(
        "after 50 cycles: fds {} -> {}, threads {} -> {}, alive tasks {} -> {}",
        before.fds, after.fds, before.threads, after.threads, before.tasks, after.tasks
    );
    assert!(
        after.fds <= before.fds + 4,
        "file descriptors leaked: {} -> {}",
        before.fds,
        after.fds
    );
    assert!(
        after.tasks <= before.tasks + 4,
        "tasks leaked: {} -> {}",
        before.tasks,
        after.tasks
    );
    assert!(
        after.threads <= before.threads + 4,
        "threads leaked: {} -> {}",
        before.threads,
        after.threads
    );
}
