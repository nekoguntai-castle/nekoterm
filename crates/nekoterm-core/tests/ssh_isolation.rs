#![cfg(feature = "ssh")]
//! Per-channel backpressure and teardown against the docker fixture: a stalled consumer must stop
//! only its own remote sender, never other channels, keystrokes, keepalives or channel opens.

mod common;
use bytes::Bytes;
use common::*;
use nekoterm_core::ssh::*;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

async fn key_conn(fx: &Fx) -> SshConnection {
    let o = key_opts(fx, fx.modern(), "id_ed25519");
    connect(&o.opts, &Arc::new(Script::new().accepting()))
        .await
        .expect("connect")
}

/// A channel that produces output forever and is never read until the test says so.
async fn endless_shell(
    c: &SshConnection,
) -> (ShellSession, tokio::sync::mpsc::Receiver<ShellEvent>) {
    let mut o = c.shell_defaults();
    o.pty = false;
    o.command = Some("yes".into());
    c.open_shell(&o).await.expect("open stalled shell")
}

async fn within<T>(secs: u64, what: &str, f: impl std::future::Future<Output = T>) -> T {
    match tokio::time::timeout(Duration::from_secs(secs), f).await {
        Ok(v) => v,
        Err(_) => {
            panic!("{what} did not finish within {secs}s: one stalled channel froze the connection")
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn one_stalled_shell_does_not_freeze_the_others_or_the_connection() {
    let fx = fx!();
    let c = key_conn(fx).await;
    let mut live = shell(&c).await;
    assert_eq!(live.run("echo before").await.trim(), "before");

    let (stalled, mut stalled_rx) = endless_shell(&c).await;
    let rss0 = rss_kb();
    // Far more than the 4 MiB window arrives in this time; the consumer reads nothing.
    tokio::time::sleep(Duration::from_secs(2)).await;

    // Everything else on the same connection still works while that channel is stalled.
    within(
        5,
        "a keystroke round trip on another shell",
        live.run("echo while-stalled-$((6*7))"),
    )
    .await;
    assert!(live.buf.contains("while-stalled-42"));
    within(5, "opening a new shell", async {
        let mut third = shell(&c).await;
        assert_eq!(third.run("echo third").await.trim(), "third");
    })
    .await;
    within(5, "a keepalive", c.ping()).await.expect("ping");
    stalled.resize(100, 30);
    assert!(
        stalled.try_write(Bytes::from_static(b"x")),
        "input stays writable"
    );
    let growth = rss_kb().saturating_sub(rss0);
    assert!(
        growth < 32 * 1024,
        "memory grew by {growth} kB while one channel was stalled: the window must close"
    );

    // Now read a bit: data flows again for that channel, and closing it ends it cleanly.
    let mut got = 0usize;
    while got < 8 << 20 {
        match tokio::time::timeout(Duration::from_secs(5), stalled_rx.recv()).await {
            Ok(Some(ShellEvent::Data(d))) => got += d.len(),
            other => panic!("stalled channel did not resume: {other:?} after {got} bytes"),
        }
    }
    stalled.close();
    let end = within(5, "the end event", async {
        loop {
            match stalled_rx.recv().await {
                Some(ShellEvent::End(e)) => return e,
                Some(_) => {}
                None => panic!("channel closed without an end event"),
            }
        }
    })
    .await;
    assert_eq!(end, ShellEnd::ClosedLocally);
    assert_eq!(live.run("echo after").await.trim(), "after");
}

#[tokio::test(flavor = "multi_thread")]
async fn stalled_local_forward_consumer_does_not_freeze_a_live_shell() {
    let fx = fx!();
    let c = key_conn(fx).await;
    let id = c
        .add_forward(ForwardSpec::Local {
            bind_host: None,
            bind_port: 0,
            dest_host: "127.0.0.1".into(),
            dest_port: 9001,
        })
        .await
        .expect("-L to the flood source");
    let port = c.forwards().iter().find(|f| f.id == id).unwrap().bound_port;
    let mut live = shell(&c).await;
    live.run("true").await;
    let rss0 = rss_kb();
    // A local process connects to the forwarded port and then never reads.
    let mut stuck = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect to the forward");
    stuck.write_all(b"go").await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    for i in 0..5 {
        within(
            5,
            "a shell command while the forward consumer is stalled",
            live.run(&format!("echo live-{i}")),
        )
        .await;
    }
    within(5, "a keepalive", c.ping()).await.expect("ping");
    let growth = rss_kb().saturating_sub(rss0);
    assert!(
        growth < 32 * 1024,
        "memory grew by {growth} kB behind a stalled forward consumer"
    );
    let info = c.forwards().into_iter().find(|f| f.id == id).unwrap();
    assert_eq!(info.active_connections, 1);
    // The stalled forward resumes when its consumer reads.
    let mut buf = vec![0u8; 1 << 20];
    let mut n = 0;
    while n < (8 << 20) {
        n += within(10, "reading the stalled forward", stuck.read(&mut buf))
            .await
            .expect("read");
    }
    drop(stuck);
    for _ in 0..40 {
        if c.forwards()[0].active_connections == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the forward connection was not torn down after the local client left");
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_a_shell_whose_remote_window_is_full_still_closes_the_channel() {
    let fx = fx!();
    let c = Arc::new(key_conn(fx).await);
    let (s, mut rx) = c
        .open_shell_owned(&c.shell_defaults())
        .await
        .expect("shell");
    // A foreground process that never reads its terminal: our input piles up, the window fills.
    assert!(
        s.write(Bytes::from_static(b"stty -echo; exec sleep 600.707\r"))
            .await
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    let alive = |fx: &Fx| {
        fx.exec(
            &fx.bastion,
            "pgrep -f '[s]leep 600.707' >/dev/null && echo alive",
        )
        .contains("alive")
    };
    assert!(alive(fx), "the remote process should be running");
    let tx = s.input_tx.clone();
    let flood = tokio::spawn(async move {
        let chunk = Bytes::from(vec![b'x'; 64 * 1024]);
        loop {
            if tx.send(chunk.clone()).await.is_err() {
                return;
            }
        }
    });
    // Let the queue and the window fill, so the writer is parked waiting for remote window.
    tokio::time::sleep(Duration::from_secs(2)).await;
    // Keep reading output so only the *input* side is stuck.
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let t0 = Instant::now();
    s.close();
    let mut gone = false;
    for _ in 0..60 {
        if !alive(fx) {
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    flood.abort();
    assert!(
        gone,
        "close() was stuck behind blocked input: the remote process is still alive after {:?}",
        t0.elapsed()
    );
    drop(s);
    drop(c);
    drain.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn input_reaches_the_server_while_the_reader_is_stalled() {
    let fx = fx!();
    let c = key_conn(fx).await;
    let mut sh = shell(&c).await;
    sh.run("rm -f /tmp/nekoterm-input-marker; true").await;
    // An endless producer and nobody reading: the output window fills and stays full.
    sh.send("yes | head -c 200000000\r").await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    sh.s.resize(90, 20);
    // Interrupt it and run a command, all without reading a single byte of output.
    assert!(sh.s.try_write(Bytes::from_static(b"\x03")));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(sh.s.try_write(Bytes::from_static(
        b"echo reached-the-server > /tmp/nekoterm-input-marker\r"
    )));
    let mut seen = false;
    for _ in 0..40 {
        if fx
            .exec(&fx.bastion, "cat /tmp/nekoterm-input-marker 2>/dev/null")
            .contains("reached-the-server")
        {
            seen = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(
        seen,
        "the keystrokes never arrived at the server while the output reader was stalled"
    );
    // Drain so the shell can finish; it must still answer.
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(3) {
        if !matches!(
            tokio::time::timeout(Duration::from_millis(300), sh.rx.recv()).await,
            Ok(Some(ShellEvent::Data(_)))
        ) {
            break;
        }
    }
    sh.buf.clear();
    assert_eq!(sh.run("echo still-here").await.trim(), "still-here");
}
