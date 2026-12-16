#![cfg(feature = "ssh")]
//! Shell behaviour, loss detection, throughput and backpressure.

mod common;
use bytes::Bytes;
use common::*;
use nekoterm_core::ssh::*;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn key_conn(fx: &Fx, cols: u16, rows: u16) -> SshConnection {
    let mut o = key_opts(fx, fx.modern(), "id_ed25519");
    o.opts.cols = cols;
    o.opts.rows = rows;
    connect(&o.opts, &Arc::new(Script::new().accepting()))
        .await
        .expect("connect")
}

#[tokio::test(flavor = "multi_thread")]
async fn shell_echo_resize_utf8_exit_status() {
    let fx = fx!();
    let c = key_conn(fx, 100, 30).await;
    let mut sh = shell(&c).await;
    assert_eq!(sh.run("echo hello-$((6*7))").await.trim(), "hello-42");
    // The pty-req carried the real size.
    assert_eq!(sh.run("stty size").await.trim(), "30 100");
    sh.s.resize(132, 43);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(sh.run("stty size").await.trim(), "43 132");
    // UTF-8 survives both directions: 5 characters, 14 bytes.
    let out = sh
        .run("echo 'Ä\u{d6}日本🐈' > /tmp/u8 && wc -c < /tmp/u8 && cat /tmp/u8")
        .await;
    let lines: Vec<&str> = out.lines().map(str::trim).collect();
    assert_eq!(lines[0], "15", "{out:?}");
    assert_eq!(lines[1], "Ä\u{d6}日本🐈", "{out:?}");
    // TERM reached the server.
    assert_eq!(sh.run("echo $TERM").await.trim(), "xterm-256color");
    sh.send("exit 3\r").await;
    assert_eq!(sh.end(10).await, Some(ShellEnd::Exited(3)));
    // The connection outlives its shell.
    assert!(!c.is_closed());
    let mut sh2 = shell(&c).await;
    assert_eq!(sh2.run("echo again").await.trim(), "again");
}

#[tokio::test(flavor = "multi_thread")]
async fn exit_zero_signal_and_local_close_are_distinguished() {
    let fx = fx!();
    let c = key_conn(fx, 80, 24).await;
    let mut a = shell(&c).await;
    a.send("exit\r").await;
    let end = a.end(10).await.expect("end");
    assert_eq!(end, ShellEnd::Exited(0));
    assert!(end.is_clean());

    let mut b = shell(&c).await;
    b.send("kill -9 $$\r").await;
    let end = b.end(10).await.expect("end");
    assert!(
        matches!(&end, ShellEnd::Signaled(s) if s == "KILL"),
        "a signal death must not look like an exit code: {end:?}"
    );
    assert!(!end.is_clean());

    let mut d = shell(&c).await;
    d.run("true").await;
    d.s.close();
    assert_eq!(d.end(10).await, Some(ShellEnd::ClosedLocally));
}

#[tokio::test(flavor = "multi_thread")]
async fn two_shells_on_one_connection_and_startup_command() {
    let fx = fx!();
    let c = key_conn(fx, 80, 24).await;
    let mut a = shell(&c).await;
    let mut b = shell(&c).await;
    let ta = a.run("tty").await.trim().to_string();
    let tb = b.run("tty").await.trim().to_string();
    assert!(
        ta.starts_with("/dev/") && tb.starts_with("/dev/") && ta != tb,
        "{ta} {tb}"
    );
    a.send("echo only-in-a\r").await;
    assert!(a.expect("only-in-a", 5).await);
    assert!(!b.buf.contains("only-in-a"));

    let mut opts = c.shell_defaults();
    opts.command = Some("echo from-command; exit 5".into());
    let (_s, rx) = c.open_shell(&opts).await.expect("exec");
    let mut sh = Sh {
        s: _s,
        rx,
        buf: String::new(),
        end: None,
    };
    assert_eq!(sh.end(10).await, Some(ShellEnd::Exited(5)));
    assert!(sh.buf.contains("from-command"));
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_the_session_releases_the_remote_shell() {
    let fx = fx!();
    let c = Arc::new(key_conn(fx, 80, 24).await);
    let (s, rx) = c
        .open_shell_owned(&c.shell_defaults())
        .await
        .expect("shell");
    let mut sh = Sh {
        s,
        rx,
        buf: String::new(),
        end: None,
    };
    let out = sh.run("echo PID=$$").await;
    let pid: u32 = out.trim().trim_start_matches("PID=").parse().expect("pid");
    drop(sh);
    drop(c); // last user: the connection goes too
    let mut gone = false;
    for _ in 0..40 {
        let alive = fx.exec(
            &fx.bastion,
            &format!(
                "grep -q '^State:[[:space:]]*[^Z]' /proc/{pid}/status 2>/dev/null && echo alive"
            ),
        );
        if !alive.contains("alive") {
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(gone, "remote shell {pid} survived dropping the handle");
}

#[tokio::test(flavor = "multi_thread")]
async fn killed_server_session_is_lost_not_exited() {
    let fx = fx!();
    let c = key_conn(fx, 80, 24).await;
    let mut sh = shell(&c).await;
    let out = sh.run("echo SESS=$PPID").await;
    let pid: u32 = out
        .trim()
        .trim_start_matches("SESS=")
        .parse()
        .expect("ppid");
    let comm = fx.exec(
        &fx.bastion,
        &format!("cat /proc/{pid}/cmdline | tr '\\0' ' '"),
    );
    assert!(
        comm.contains("sshd"),
        "parent should be the sshd session process, got {comm:?}"
    );
    fx.exec(&fx.bastion, &format!("kill -9 {pid}"));
    let end = sh.end(15).await.expect("an end event");
    assert!(
        matches!(end, ShellEnd::Lost(_)),
        "expected Lost, got {end:?}"
    );
    assert!(!end.is_clean());
    assert!(
        tokio::time::timeout(Duration::from_secs(5), c.lost())
            .await
            .is_ok()
    );
    assert!(c.is_closed());
}

/// TCP relay that can be frozen: bytes are swallowed but the sockets stay open (a dead network path).
async fn freezable_relay(target: u16) -> (u16, Arc<std::sync::atomic::AtomicBool>) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let frozen = Arc::new(AtomicBool::new(false));
    let f = frozen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((c, _)) = l.accept().await else { return };
            let Ok(s) = tokio::net::TcpStream::connect(("127.0.0.1", target)).await else {
                continue;
            };
            let (f1, f2) = (f.clone(), f.clone());
            let (mut cr, mut cw) = c.into_split();
            let (mut sr, mut sw) = s.into_split();
            tokio::spawn(async move {
                let mut b = vec![0u8; 16384];
                while let Ok(n) = cr.read(&mut b).await {
                    if n == 0 {
                        break;
                    }
                    if !f1.load(Ordering::SeqCst) && sw.write_all(&b[..n]).await.is_err() {
                        break;
                    }
                }
            });
            tokio::spawn(async move {
                let mut b = vec![0u8; 16384];
                while let Ok(n) = sr.read(&mut b).await {
                    if n == 0 {
                        break;
                    }
                    if !f2.load(Ordering::SeqCst) && cw.write_all(&b[..n]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    (port, frozen)
}

#[tokio::test(flavor = "multi_thread")]
async fn keepalive_detects_a_dead_path() {
    let fx = fx!();
    let (port, frozen) = freezable_relay(fx.modern()).await;
    let mut o = key_opts(fx, port, "id_ed25519");
    o.opts.keepalive_interval_secs = Some(1);
    o.opts.keepalive_max = 2;
    let c = connect(&o.opts, &Arc::new(Script::new().accepting()))
        .await
        .expect("connect via relay");
    let mut sh = shell(&c).await;
    assert_eq!(sh.run("echo alive").await.trim(), "alive");
    frozen.store(true, std::sync::atomic::Ordering::SeqCst);
    let t0 = Instant::now();
    let end = sh.end(30).await.expect("end");
    eprintln!("keepalive: loss reported after {:?}: {end:?}", t0.elapsed());
    assert!(matches!(end, ShellEnd::Lost(_)), "{end:?}");
    assert!(t0.elapsed() < Duration::from_secs(15));
}

// ------------------------------------------------------------- throughput

const FLOOD: usize = 104_857_600;

struct FloodResult {
    sha: String,
    bytes: usize,
    secs: f64,
    peak_rss_growth_kb: u64,
}

async fn flood(c: &SshConnection, pty: bool, stall: Option<Duration>) -> FloodResult {
    let mut opts = c.shell_defaults();
    opts.pty = pty;
    opts.command = Some(if pty {
        "stty raw -echo; printf 'FL''OOD'; cat /srv/flood.bin; printf 'DO''NE'".into()
    } else {
        "cat /srv/flood.bin".into()
    });
    let (s, mut rx) = c.open_shell(&opts).await.expect("exec");
    let (skip, hold) = if pty { (5usize, 4usize) } else { (0, 0) };
    let mut hasher = Sha256::new();
    let mut tail: Vec<u8> = Vec::new();
    let mut seen_head = 0usize;
    let mut bytes = 0usize;
    let base_rss = rss_kb();
    let mut peak = base_rss;
    let mut stalled = stall.is_none();
    let t0 = Instant::now();
    while let Some(ev) = rx.recv().await {
        match ev {
            ShellEvent::Data(mut d) => {
                if seen_head < skip {
                    let take = (skip - seen_head).min(d.len());
                    assert_eq!(&d[..take], &b"FLOOD"[seen_head..seen_head + take]);
                    seen_head += take;
                    d = d.slice(take..);
                }
                tail.extend_from_slice(&d);
                if tail.len() > hold {
                    let n = tail.len() - hold;
                    hasher.update(&tail[..n]);
                    bytes += n;
                    tail.drain(..n);
                }
                if bytes % (4 << 20) < 70_000 {
                    peak = peak.max(rss_kb());
                }
                if !stalled && bytes > (1 << 20) {
                    // Stop reading for a while: the server must be throttled, not buffered.
                    tokio::time::sleep(stall.unwrap_or_default()).await;
                    peak = peak.max(rss_kb());
                    stalled = true;
                }
            }
            ShellEvent::EnvRefused(_) => {}
            ShellEvent::End(e) => {
                assert!(matches!(e, ShellEnd::Exited(0)), "flood ended with {e:?}");
                break;
            }
        }
    }
    if pty {
        assert_eq!(tail, b"DONE");
    }
    drop(s);
    FloodResult {
        sha: hex(&hasher.finalize()),
        bytes,
        secs: t0.elapsed().as_secs_f64(),
        peak_rss_growth_kb: peak.saturating_sub(base_rss),
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Time the system `ssh` client on the same command. No-pty: piped into sha256sum (like our
/// consumer, which hashes). pty: piped into wc -c (the raw-mode pty adds a few marker bytes).
fn system_ssh(fx: &Fx, pty: bool) -> (f64, usize, String) {
    let tmp = tempfile::tempdir().unwrap();
    let cmd = if pty {
        "stty raw -echo; cat /srv/flood.bin"
    } else {
        "cat /srv/flood.bin"
    };
    let sink = if pty {
        "wc -c"
    } else {
        "sha256sum | cut -d' ' -f1"
    };
    let script = format!(
        "ssh {} -F none -o UserKnownHostsFile={} -o StrictHostKeyChecking=no -o LogLevel=ERROR -o IdentitiesOnly=yes -o BatchMode=yes -i {} -p {} tester@127.0.0.1 '{cmd}' | {sink}",
        if pty { "-tt" } else { "-T" },
        tmp.path().join("kh").display(),
        fx.key("id_ed25519").display(),
        fx.modern(),
    );
    let t0 = Instant::now();
    let out = std::process::Command::new("bash")
        .arg("-c")
        .arg(&script)
        .output()
        .expect("ssh");
    let secs = t0.elapsed().as_secs_f64();
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let n = if pty {
        text.parse().unwrap_or(0)
    } else {
        FLOOD
    };
    (secs, n, text)
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

#[tokio::test(flavor = "multi_thread")]
async fn flood_100mb_intact_and_throughput_vs_system_ssh() {
    let fx = fx!();
    let want = fx.env.get("FLOOD_SHA256").cloned().unwrap();
    let c = key_conn(fx, 80, 24).await;
    let mut report = String::new();
    for pty in [false, true] {
        let mut ours = Vec::new();
        let mut cold = Vec::new();
        let mut theirs = Vec::new();
        let mut rss = 0;
        for _ in 0..3 {
            let r = flood(&c, pty, None).await;
            assert_eq!(r.bytes, FLOOD, "pty={pty}");
            assert_eq!(r.sha, want, "pty={pty}: sha256 mismatch");
            rss = rss.max(r.peak_rss_growth_kb);
            ours.push(r.secs);
        }
        // Cold: new TCP connection + handshake + auth + shell + flood, comparable to spawning `ssh`.
        for _ in 0..3 {
            let t0 = Instant::now();
            let c2 = key_conn(fx, 80, 24).await;
            let r = flood(&c2, pty, None).await;
            cold.push(t0.elapsed().as_secs_f64());
            assert_eq!(r.sha, want, "cold pty={pty}");
        }
        for _ in 0..3 {
            let (secs, n, sha) = system_ssh(fx, pty);
            assert!(
                (FLOOD..FLOOD + 64).contains(&n),
                "system ssh pty={pty} byte count {n}"
            );
            if !pty {
                assert_eq!(sha, want);
            }
            theirs.push(secs);
        }
        let (o, t, cd) = (median(ours), median(theirs), median(cold));
        let mb = FLOOD as f64 / 1048576.0;
        let line = format!(
            "THROUGHPUT pty={pty}: nekoterm warm connection {:.0} MB/s ({o:.2}s), nekoterm cold (connect+auth+flood) {:.0} MB/s ({cd:.2}s), system ssh (process start+connect+flood) {:.0} MB/s ({t:.2}s); client RSS growth during flood <= {} MB",
            mb / o,
            mb / cd,
            mb / t,
            rss / 1024
        );
        eprintln!("{line}");
        report.push_str(&line);
        report.push('\n');
        assert!(
            rss < 96 * 1024,
            "client memory grew by {rss} kB during a 100 MB flood"
        );
    }
    let _ = std::fs::write(fx.dir.join("throughput.txt"), report);
}

#[tokio::test(flavor = "multi_thread")]
async fn stalled_consumer_applies_backpressure_with_bounded_memory() {
    let fx = fx!();
    let want = fx.env.get("FLOOD_SHA256").cloned().unwrap();
    let c = key_conn(fx, 80, 24).await;
    let r = flood(&c, false, Some(Duration::from_secs(3))).await;
    eprintln!(
        "stalled flood: {:.1}s, RSS growth <= {} MB",
        r.secs,
        r.peak_rss_growth_kb / 1024
    );
    assert_eq!(r.sha, want);
    assert!(
        r.peak_rss_growth_kb < 64 * 1024,
        "RSS grew {} kB while the consumer was stalled",
        r.peak_rss_growth_kb
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn input_is_never_blocked_by_a_stalled_reader() {
    let fx = fx!();
    let c = key_conn(fx, 80, 24).await;
    let mut sh = shell(&c).await;
    sh.run("true").await;
    // Start an endless producer, do not read, and still be able to queue input and resize.
    sh.send("yes | head -c 50000000\r").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    sh.s.resize(90, 20);
    assert!(
        sh.s.try_write(Bytes::from_static(b"\x03")),
        "input queue must stay writable"
    );
    // Drain everything so the shell can finish, then it must still answer.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut got = 0usize;
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(3) {
        match tokio::time::timeout(Duration::from_millis(300), sh.rx.recv()).await {
            Ok(Some(ShellEvent::Data(d))) => got += d.len(),
            _ => break,
        }
    }
    assert!(got > 0);
    sh.buf.clear();
    assert_eq!(sh.run("echo still-here").await.trim(), "still-here");
}
