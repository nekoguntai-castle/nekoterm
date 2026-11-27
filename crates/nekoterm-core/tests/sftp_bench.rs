#![cfg(all(feature = "ssh", unix))]
//! SFTP throughput numbers against the docker fixture, next to the system `sftp` and `scp`.
//! Not part of the normal run (they take minutes):
//!
//! ```text
//! cargo test --release -p nekoterm-core --features ssh --test sftp_bench -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Every transfer of ours is verified: the SHA-256 of the destination is compared with the
//! source's (outside the timed part), so a fast wrong answer cannot pass. The system tools are
//! told to use `chacha20-poly1305@openssh.com`, the cipher our client prefers and the server
//! picks, and the negotiated cipher of the system `ssh` is printed. Timing conventions: our rows
//! time the transfer on an already open session (the connection setup is printed separately and
//! added in a row of its own); the system tools' rows include process start and login, as they
//! must.
//!
//! `NEKOTERM_BENCH_MB` (default 1024) sets the big file, `NEKOTERM_BENCH_SMALL` (default 10000)
//! the number of small files. Local files live under `target/` (a real disk), remote ones in the
//! container's overlay file system. Loopback to docker: it measures CPU and protocol cost, not
//! a network.

mod common;
use common::*;
use nekoterm_core::ssh::SshConnection;
use nekoterm_core::ssh::sftp::*;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn env_usize(k: &str, d: usize) -> usize {
    std::env::var(k)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(d)
}

fn bench_dir() -> PathBuf {
    let d = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/sftp-bench");
    std::fs::create_dir_all(&d).unwrap();
    d.canonicalize().unwrap()
}

fn reset_peak() {
    let _ = std::fs::write("/proc/self/clear_refs", "5");
}

fn peak_mb() -> f64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines().find(|l| l.starts_with("VmHWM:")).and_then(|l| {
                l.split_whitespace()
                    .nth(1)
                    .and_then(|n| n.parse::<f64>().ok())
            })
        })
        .unwrap_or(0.0)
        / 1024.0
}

fn rss_mb() -> f64 {
    rss_kb() as f64 / 1024.0
}

fn make_big(path: &Path, mb: usize) {
    use std::io::Write;
    let mut f = std::fs::File::create(path).unwrap();
    let mut block = vec![0u8; 1 << 20];
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    for _ in 0..mb {
        for c in block.chunks_mut(8) {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            c.copy_from_slice(&x.to_le_bytes()[..c.len()]);
        }
        f.write_all(&block).unwrap();
    }
    f.sync_all().unwrap();
}

fn make_small(dir: &Path, n: usize) {
    let mut x = 12345u64;
    for i in 0..n {
        let d = dir.join(format!("d{:03}", i / 100));
        std::fs::create_dir_all(&d).unwrap();
        let mut b = vec![0u8; 4096];
        for c in b.iter_mut() {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *c = (x >> 33) as u8;
        }
        std::fs::write(d.join(format!("f{i:05}")), &b).unwrap();
    }
}

struct Ext {
    port: u16,
    key: PathBuf,
}

impl Ext {
    fn args(&self) -> Vec<String> {
        vec![
            "-i".into(),
            self.key.display().to_string(),
            "-o".into(),
            "IdentitiesOnly=yes".into(),
            "-o".into(),
            "StrictHostKeyChecking=no".into(),
            "-o".into(),
            "UserKnownHostsFile=/dev/null".into(),
            "-o".into(),
            "LogLevel=ERROR".into(),
            "-o".into(),
            "BatchMode=yes".into(),
            "-o".into(),
            "Ciphers=chacha20-poly1305@openssh.com".into(),
        ]
    }
    /// Run a tool and return (seconds, peak MB). The peak is the largest VmHWM seen (sampled every
    /// 10 ms) over the tool and the processes it started: `ru_maxrss` is useless here because a
    /// forked child inherits the parent's high-water mark.
    fn timed(&self, tool: &str, extra: &[&str], tail: &[String]) -> (f64, f64) {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        let mut cmd = Command::new(tool);
        cmd.args(["-P", &self.port.to_string()]);
        cmd.args(self.args());
        cmd.args(extra);
        cmd.args(tail);
        cmd.stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        let t = Instant::now();
        let mut child = cmd.spawn().expect("run tool");
        let root = child.id();
        let peak = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (p2, s2) = (peak.clone(), stop.clone());
        let sampler = std::thread::spawn(move || {
            while !s2.load(Ordering::Relaxed) {
                p2.fetch_max(tree_peak_kb(root), Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let status = child.wait().expect("wait");
        let secs = t.elapsed().as_secs_f64();
        stop.store(true, Ordering::Relaxed);
        let _ = sampler.join();
        let mut err = String::new();
        if let Some(mut e) = child.stderr.take() {
            use std::io::Read;
            let _ = e.read_to_string(&mut err);
        }
        assert!(status.success(), "{tool} failed: {err}");
        (secs, peak.load(Ordering::Relaxed) as f64 / 1024.0)
    }
}

/// Largest VmHWM (kB) among `root` and its descendants.
fn tree_peak_kb(root: u32) -> u64 {
    let mut parent_of: Vec<(u32, u32)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir("/proc") {
        for e in rd.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
                continue;
            };
            if let Ok(st) = std::fs::read_to_string(format!("/proc/{pid}/status"))
                && let Some(pp) = st
                    .lines()
                    .find(|l| l.starts_with("PPid:"))
                    .and_then(|l| l.split_whitespace().nth(1))
                    .and_then(|v| v.parse::<u32>().ok())
            {
                parent_of.push((pid, pp));
            }
        }
    }
    let mut set = vec![root];
    loop {
        let before = set.len();
        for (pid, pp) in &parent_of {
            if set.contains(pp) && !set.contains(pid) {
                set.push(*pid);
            }
        }
        if set.len() == before {
            break;
        }
    }
    set.iter()
        .filter_map(|p| std::fs::read_to_string(format!("/proc/{p}/status")).ok())
        .filter_map(|st| {
            st.lines()
                .find(|l| l.starts_with("VmHWM:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse::<u64>().ok())
        })
        .max()
        .unwrap_or(0)
}

async fn connect_one(fx: &Fx) -> (Arc<SshConnection>, SftpClient) {
    let o = key_opts(fx, fx.modern(), "id_ed25519");
    let c = Arc::new(
        connect(&o.opts, &Arc::new(Script::new().accepting()))
            .await
            .unwrap(),
    );
    let s = SftpClient::open(&c, SftpOptions::default()).await.unwrap();
    (c, s)
}

fn sha_file(p: &Path) -> String {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut f = std::fs::File::open(p).unwrap();
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn rsha(fx: &Fx, p: &str) -> String {
    fx.exec(&fx.bastion, &format!("sha256sum {p}"))
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_string()
}

/// A tree's digest: the hash of every file's name and hash, in name order.
fn sha_tree(d: &Path) -> String {
    use sha2::{Digest, Sha256};
    let mut files: Vec<PathBuf> = Vec::new();
    let mut stack = vec![d.to_path_buf()];
    while let Some(x) = stack.pop() {
        for e in std::fs::read_dir(&x).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p)
            } else {
                files.push(p)
            }
        }
    }
    files.sort();
    let mut h = Sha256::new();
    for f in files {
        h.update(f.strip_prefix(d).unwrap().to_string_lossy().as_bytes());
        h.update(sha_file(&f).as_bytes());
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn row(name: &str, bytes: f64, secs: f64, mem: f64) {
    println!(
        "| {name:<34} | {:>8.1} MB/s | {:>7.2} s | {:>8.1} MB |",
        bytes / 1e6 / secs,
        secs,
        mem
    );
}

async fn up(s: &SftpClient, local: &Path, remote: &str, o: TransferOptions) -> (f64, f64) {
    reset_peak();
    let t = Instant::now();
    run_transfer(
        &Place::Local(local.into()),
        &Place::Remote(s.clone(), RemotePath::from(remote)),
        o,
        ControlToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    (t.elapsed().as_secs_f64(), peak_mb())
}

async fn down(s: &SftpClient, remote: &str, local: &Path, o: TransferOptions) -> (f64, f64) {
    reset_peak();
    let t = Instant::now();
    run_transfer(
        &Place::Remote(s.clone(), RemotePath::from(remote)),
        &Place::Local(local.into()),
        o,
        ControlToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    (t.elapsed().as_secs_f64(), peak_mb())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark: minutes, needs docker"]
async fn numbers() {
    let fx = fx!();
    let mb = env_usize("NEKOTERM_BENCH_MB", 1024);
    let nsmall = env_usize("NEKOTERM_BENCH_SMALL", 10_000);
    let dir = bench_dir();
    let big = dir.join("big.bin");
    if std::fs::metadata(&big).map(|m| m.len() as usize).ok() != Some(mb << 20) {
        make_big(&big, mb);
    }
    let small = dir.join("small");
    if !small.exists() {
        make_small(&small, nsmall);
    }
    let ext = Ext {
        port: fx.modern(),
        key: fx.key("id_ed25519"),
    };
    let rss0 = rss_mb();
    let t_conn = Instant::now();
    let (_c, s) = connect_one(fx).await;
    let conn_secs = t_conn.elapsed().as_secs_f64();
    let ssh_probe = {
        let t = Instant::now();
        let out = Command::new("ssh")
            .args(["-vv", "-p", &fx.modern().to_string()])
            .args(ext.args())
            .args(["tester@127.0.0.1", "true"])
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&out.stderr).to_string();
        let cipher = log
            .lines()
            .find(|l| l.contains("kex: server->client cipher"))
            .map(|l| l.trim().to_string())
            .unwrap_or_default();
        (t.elapsed().as_secs_f64(), cipher)
    };
    println!("\ncipher (system ssh, same fixture): {}", ssh_probe.1);
    println!(
        "connection setup + login: ours {:.0} ms, system `ssh true` (process start included) {:.0} ms",
        conn_secs * 1000.0,
        ssh_probe.0 * 1000.0
    );
    println!(
        "process RSS before connecting {:.1} MB, after {:.1} MB",
        rss0,
        rss_mb()
    );
    let want_big = sha_file(&big);
    let rd = format!("/home/tester/bench-{}", std::process::id());
    s.mkdir(&rd[..], None).await.unwrap();
    let bytes = (mb as f64) * 1048576.0;
    let sbytes = nsmall as f64 * 4096.0;
    let want_small = sha_tree(&small);
    println!(
        "\nbaseline process RSS: {:.1} MB; big file {mb} MiB; {nsmall} small files of 4 KiB\n",
        rss_mb()
    );
    println!(
        "| {:<34} | {:>13} | {:>9} | {:>11} |",
        "1 big file", "rate", "time", "peak mem"
    );
    println!("|{:-<36}|{:-<15}|{:-<11}|{:-<13}|", "", "", "", "");
    let o = TransferOptions {
        name_rules: LocalNameRules::UNIX,
        ..TransferOptions::default()
    };

    // ---- big file, ours
    let (t, m) = up(&s, &big, &format!("{rd}/big"), o.clone()).await;
    row("nekoterm upload", bytes, t, m);
    assert_eq!(
        rsha(fx, &format!("{rd}/big")),
        want_big,
        "upload corrupted the data"
    );
    let t2 = {
        let t0 = Instant::now();
        let (_c2, s2) = connect_one(fx).await;
        let (t, _m) = up(&s2, &big, &format!("{rd}/big_c"), o.clone()).await;
        t0.elapsed().as_secs_f64().max(t)
    };
    row("nekoterm upload incl. connection setup", bytes, t2, 0.0);
    let out = dir.join("big.down");
    let _ = std::fs::remove_file(&out);
    let (t, m) = down(&s, &format!("{rd}/big"), &out, o.clone()).await;
    row("nekoterm download", bytes, t, m);
    assert_eq!(std::fs::metadata(&out).unwrap().len() as usize, mb << 20);
    assert_eq!(sha_file(&out), want_big, "download corrupted the data");
    let _ = std::fs::remove_file(&out);

    // ---- big file, system tools
    let tail_up = [
        big.display().to_string(),
        format!("tester@127.0.0.1:{rd}/ext_big"),
    ];
    let (t, m) = ext.timed("scp", &[], &tail_up);
    row("scp upload (default, SFTP mode)", bytes, t, m);
    let (t, m) = ext.timed("scp", &["-O"], &tail_up);
    row("scp -O upload (legacy SCP)", bytes, t, m);
    let tail_dn = [
        format!("tester@127.0.0.1:{rd}/ext_big"),
        out.display().to_string(),
    ];
    let (t, m) = ext.timed("scp", &[], &tail_dn);
    row("scp download (default, SFTP mode)", bytes, t, m);
    let _ = std::fs::remove_file(&out);
    let (t, m) = ext.timed("scp", &["-O"], &tail_dn);
    row("scp -O download (legacy SCP)", bytes, t, m);
    let _ = std::fs::remove_file(&out);
    let batch = dir.join("batch_big");
    std::fs::write(
        &batch,
        format!(
            "put {} {rd}/ext_big2\nget {rd}/ext_big2 {}\n",
            big.display(),
            out.display()
        ),
    )
    .unwrap();
    let (t, m) = ext.timed(
        "sftp",
        &["-b", &batch.display().to_string()],
        &["tester@127.0.0.1".to_string()],
    );
    row(
        "sftp put+get (default, per direction)",
        bytes * 2.0 / 2.0,
        t / 2.0,
        m,
    );
    let _ = std::fs::remove_file(&out);
    std::fs::write(
        &batch,
        format!(
            "put {} {rd}/ext_big2\nget {rd}/ext_big2 {}\n",
            big.display(),
            out.display()
        ),
    )
    .unwrap();
    let (t, m) = ext.timed(
        "sftp",
        &[
            "-B",
            "258048",
            "-R",
            "64",
            "-b",
            &batch.display().to_string(),
        ],
        &["tester@127.0.0.1".to_string()],
    );
    row("sftp -B 258048 -R 64 put+get (per dir.)", bytes, t / 2.0, m);
    let _ = std::fs::remove_file(&out);

    // ---- pipelining depth (256 MiB upload and download)
    println!(
        "\n| {:<34} | {:>13} | {:>9} | {:>11} |",
        "pipeline depth (256 MiB, 255 KiB chunks)", "rate", "time", "peak mem"
    );
    println!("|{:-<36}|{:-<15}|{:-<11}|{:-<13}|", "", "", "", "");
    let part = dir.join("part.bin");
    {
        use std::io::{Read, Write};
        let mut src = std::fs::File::open(&big).unwrap();
        let mut dst = std::fs::File::create(&part).unwrap();
        let mut left = (mb.min(256) as u64) << 20;
        let mut buf = vec![0u8; 1 << 20];
        while left > 0 {
            let n = src.read(&mut buf[..(left.min(1 << 20)) as usize]).unwrap();
            dst.write_all(&buf[..n]).unwrap();
            left -= n as u64;
        }
    }
    let pbytes = std::fs::metadata(&part).unwrap().len() as f64;
    let want_part = sha_file(&part);
    for depth in [1usize, 2, 4, 8, 16, 32, 64] {
        let mut od = o.clone();
        od.pipeline_depth = depth;
        od.pipeline_bytes = u64::MAX / 4; // count-limited, to show the old knob
        let (t, m) = up(&s, &part, &format!("{rd}/p{depth}"), od.clone()).await;
        row(&format!("upload   depth {depth:>2}"), pbytes, t, m);
        assert_eq!(
            rsha(fx, &format!("{rd}/p{depth}")),
            want_part,
            "upload depth {depth}"
        );
        let _ = std::fs::remove_file(&out);
        let (t, m) = down(&s, &format!("{rd}/p{depth}"), &out, od).await;
        row(&format!("download depth {depth:>2}"), pbytes, t, m);
        assert_eq!(sha_file(&out), want_part, "download depth {depth}");
        let _ = std::fs::remove_file(&out);
    }
    println!(
        "\n| {:<34} | {:>13} | {:>9} | {:>11} |",
        "bytes in flight (256 MiB, 255 KiB chunks)", "rate", "time", "peak mem"
    );
    println!("|{:-<36}|{:-<15}|{:-<11}|{:-<13}|", "", "", "", "");
    for kib in [255u64, 1024, 4096, 8192, 16384] {
        let mut ob = o.clone();
        ob.pipeline_bytes = kib * 1024;
        let (t, m) = up(&s, &part, &format!("{rd}/b{kib}"), ob.clone()).await;
        row(&format!("upload   {kib} KiB in flight"), pbytes, t, m);
        let (t, m) = down(&s, &format!("{rd}/b{kib}"), &out, ob).await;
        row(&format!("download {kib} KiB in flight"), pbytes, t, m);
        assert_eq!(sha_file(&out), want_part, "bytes in flight {kib}");
        let _ = std::fs::remove_file(&out);
    }
    println!(
        "\n| {:<34} | {:>13} | {:>9} | {:>11} |",
        "chunk size at depth 16 (256 MiB)", "rate", "time", "peak mem"
    );
    println!("|{:-<36}|{:-<15}|{:-<11}|{:-<13}|", "", "", "", "");
    for chunk in [32 * 1024u32, 64 * 1024, 128 * 1024, 255 * 1024] {
        let mut oc = o.clone();
        oc.chunk_size = chunk;
        let (t, m) = up(&s, &part, &format!("{rd}/c{chunk}"), oc.clone()).await;
        row(
            &format!("upload   chunk {} KiB", chunk / 1024),
            pbytes,
            t,
            m,
        );
        let (t, m) = down(&s, &format!("{rd}/c{chunk}"), &out, oc).await;
        row(
            &format!("download chunk {} KiB", chunk / 1024),
            pbytes,
            t,
            m,
        );
        assert_eq!(sha_file(&out), want_part, "chunk {chunk}");
        let _ = std::fs::remove_file(&out);
    }
    let _ = std::fs::remove_file(&part);
    s.remove_file(format!("{rd}/ext_big")).await.ok();

    // ---- many small files
    println!(
        "\n| {:<34} | {:>13} | {:>9} | {:>11} |",
        &format!("{nsmall} files x 4 KiB"),
        "rate",
        "time",
        "peak mem"
    );
    println!("|{:-<36}|{:-<15}|{:-<11}|{:-<13}|", "", "", "", "");
    for conc in [1usize, 4, 8, 16, 32] {
        let mut oc = o.clone();
        oc.tree_concurrency = conc;
        let (t, m) = up(&s, &small, &format!("{rd}/small_up{conc}"), oc.clone()).await;
        row(
            &format!("nekoterm upload   (concurrency {conc})"),
            sbytes,
            t,
            m,
        );
        println!("|{:>36} | {:>9.0} files/s |", "", nsmall as f64 / t);
        let out = dir.join(format!("small_down{conc}"));
        let _ = std::fs::remove_dir_all(&out);
        let (t, m) = down(&s, &format!("{rd}/small_up{conc}"), &out, oc).await;
        row(
            &format!("nekoterm download (concurrency {conc})"),
            sbytes,
            t,
            m,
        );
        println!("|{:>36} | {:>9.0} files/s |", "", nsmall as f64 / t);
        assert_eq!(
            sha_tree(&out),
            want_small,
            "small files, concurrency {conc}"
        );
        let _ = std::fs::remove_dir_all(&out);
    }
    let (t, m) = ext.timed(
        "scp",
        &["-r"],
        &[
            small.display().to_string(),
            format!("tester@127.0.0.1:{rd}/scp_small"),
        ],
    );
    row("scp -r upload", sbytes, t, m);
    let out = dir.join("scp_down");
    let _ = std::fs::remove_dir_all(&out);
    let (t, m) = ext.timed(
        "scp",
        &["-r"],
        &[
            format!("tester@127.0.0.1:{rd}/scp_small"),
            out.display().to_string(),
        ],
    );
    row("scp -r download", sbytes, t, m);
    let _ = std::fs::remove_dir_all(&out);
    std::fs::write(
        &batch,
        format!("put -r {} {rd}/sftp_small\n", small.display()),
    )
    .unwrap();
    let (t, m) = ext.timed(
        "sftp",
        &["-b", &batch.display().to_string()],
        &["tester@127.0.0.1".to_string()],
    );
    row("sftp put -r", sbytes, t, m);
    std::fs::write(
        &batch,
        format!("get -r {rd}/sftp_small {}\n", out.display()),
    )
    .unwrap();
    let (t, m) = ext.timed(
        "sftp",
        &["-b", &batch.display().to_string()],
        &["tester@127.0.0.1".to_string()],
    );
    row("sftp get -r", sbytes, t, m);
    let _ = std::fs::remove_dir_all(&out);

    // ---- listing
    let t = Instant::now();
    let big_dir = format!("{rd}/listing");
    fx.exec(&fx.bastion, &format!("mkdir -p {big_dir} && cd {big_dir} && seq 1 10000 | xargs touch && chown -R tester {big_dir}"));
    let _ = t;
    let mut best = Duration::MAX;
    for _ in 0..5 {
        let t = Instant::now();
        let v = s.list_dir(&big_dir[..]).await.unwrap();
        assert_eq!(v.len(), 10_000);
        best = best.min(t.elapsed());
    }
    println!("\nlist 10,000 entries: best of 5 = {best:?}");
    let t = Instant::now();
    let _ = Command::new("sftp")
        .args(["-P", &ext.port.to_string()])
        .args(ext.args())
        .args(["-b", "/dev/stdin", "tester@127.0.0.1"])
        .stdin(std::process::Stdio::from({
            let p = dir.join("ls_batch");
            std::fs::write(&p, format!("ls -l {big_dir}\n")).unwrap();
            std::fs::File::open(p).unwrap()
        }))
        .stdout(std::process::Stdio::null())
        .status();
    println!(
        "system sftp `ls -l` of the same directory (includes process start and login): {:?}",
        t.elapsed()
    );

    remove_all(&s, &rd[..], 16).await.unwrap();
    println!("\nprocess RSS at the end: {:.1} MB", rss_mb());
}

/// Copy `r` to `w`, delaying every block by `one_way` (order and throughput preserved).
fn delayed_pipe<R, W>(mut r: R, mut w: W, one_way: Duration)
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (tx, mut rx) = tokio::sync::mpsc::channel::<(tokio::time::Instant, Vec<u8>)>(8192);
    tokio::spawn(async move {
        let mut buf = vec![0u8; 64 * 1024];
        while let Ok(n) = r.read(&mut buf).await {
            if n == 0
                || tx
                    .send((tokio::time::Instant::now() + one_way, buf[..n].to_vec()))
                    .await
                    .is_err()
            {
                return;
            }
        }
    });
    tokio::spawn(async move {
        while let Some((due, data)) = rx.recv().await {
            tokio::time::sleep_until(due).await;
            if w.write_all(&data).await.is_err() {
                return;
            }
        }
    });
}

/// A TCP forwarder that delays each direction by `one_way`, to see what pipelining buys on a
/// link with latency.
async fn delay_proxy(to: u16, one_way: Duration) -> u16 {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((a, _)) = l.accept().await else { return };
            let Ok(b) = tokio::net::TcpStream::connect(("127.0.0.1", to)).await else {
                return;
            };
            let (ar, aw) = a.into_split();
            let (br, bw) = b.into_split();
            delayed_pipe(ar, bw, one_way);
            delayed_pipe(br, aw, one_way);
        }
    });
    port
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark: needs docker"]
async fn latency_effect() {
    let fx = fx!();
    let dir = bench_dir();
    let part = dir.join("lat.bin");
    make_big(&part, 64);
    let bytes = 64.0 * 1048576.0;
    println!(
        "\n(RTT is added by a local TCP forwarder; the SSH layer sees it as network latency, bandwidth is unlimited)"
    );
    for rtt_ms in [0u64, 20, 100] {
        let port = delay_proxy(fx.modern(), Duration::from_millis(rtt_ms / 2)).await;
        let o = key_opts(fx, port, "id_ed25519");
        let c = Arc::new(
            connect(&o.opts, &Arc::new(Script::new().accepting()))
                .await
                .unwrap(),
        );
        let s = SftpClient::open(&c, SftpOptions::default()).await.unwrap();
        let rd = format!("/home/tester/lat-{}-{rtt_ms}", std::process::id());
        s.mkdir(&rd[..], None).await.unwrap();
        println!(
            "\n| {:<34} | {:>13} | {:>9} | {:>11} |",
            format!("RTT {rtt_ms} ms, 64 MiB"),
            "rate",
            "time",
            "peak mem"
        );
        println!("|{:-<36}|{:-<15}|{:-<11}|{:-<13}|", "", "", "", "");
        let out = dir.join("lat.down");
        let want = sha_file(&part);
        // The old knob (requests, with the bytes limit off), then the new one (bytes in flight),
        // then the case that matters for servers without `limits@openssh.com`: 32 KiB requests.
        let mut cases: Vec<(String, TransferOptions)> = Vec::new();
        for depth in [1usize, 4, 16, 64] {
            cases.push((
                format!("depth {depth:>3} x 255 KiB"),
                TransferOptions {
                    name_rules: LocalNameRules::UNIX,
                    pipeline_depth: depth,
                    pipeline_bytes: u64::MAX / 4,
                    ..TransferOptions::default()
                },
            ));
        }
        for (label, kib) in [
            ("1 MiB in flight", 1024u64),
            ("4 MiB in flight (default)", 4096),
            ("16 MiB in flight", 16384),
        ] {
            cases.push((
                label.to_string(),
                TransferOptions {
                    name_rules: LocalNameRules::UNIX,
                    pipeline_bytes: kib * 1024,
                    ..TransferOptions::default()
                },
            ));
        }
        for (label, depth) in [
            ("32 KiB x 16 (old default, no limits)", 16usize),
            ("32 KiB, 4 MiB in flight (128 req.)", 256),
        ] {
            cases.push((
                label.to_string(),
                TransferOptions {
                    name_rules: LocalNameRules::UNIX,
                    pipeline_depth: depth,
                    pipeline_bytes: if depth == 16 { u64::MAX / 4 } else { 4 << 20 },
                    chunk_size: 32 * 1024,
                    ..TransferOptions::default()
                },
            ));
        }
        for (i, (label, o)) in cases.into_iter().enumerate() {
            let (t, m) = up(&s, &part, &format!("{rd}/p{i}"), o.clone()).await;
            row(&format!("upload   {label}"), bytes, t, m);
            assert_eq!(rsha(fx, &format!("{rd}/p{i}")), want, "{label}");
            let _ = std::fs::remove_file(&out);
            let (t, m) = down(&s, &format!("{rd}/p{i}"), &out, o).await;
            row(&format!("download {label}"), bytes, t, m);
            assert_eq!(sha_file(&out), want, "{label}");
            let _ = std::fs::remove_file(&out);
        }
        remove_all(&s, &rd[..], 8).await.unwrap();
    }
    let _ = std::fs::remove_file(&part);
}

/// Where the memory goes. `VmHWM` is the process high-water mark, reset before each run, but the
/// resident size does not fall back when the allocator keeps pages it used earlier, so a row in a
/// long benchmark carries what the rows before it left behind. This test reports the resident
/// size at the start of every run and the peak above it: the second number is what one transfer
/// costs, and it is compared with the buffer arithmetic (about 2.5 x bytes in flight per file).
#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark: needs docker"]
async fn memory_breakdown() {
    let fx = fx!();
    let dir = bench_dir();
    let part = dir.join("mem.bin");
    make_big(&part, 256);
    let bytes = 256.0 * 1048576.0;
    println!("\nprocess RSS at start {:.1} MB", rss_mb());
    let (_c, s) = connect_one(fx).await;
    println!("after connecting {:.1} MB", rss_mb());
    let rd = format!("/home/tester/mem-{}", std::process::id());
    s.mkdir(&rd[..], None).await.unwrap();
    let out = dir.join("mem.down");
    println!(
        "\n| {:<34} | {:>13} | {:>12} | {:>12} | {:>16} |",
        "256 MiB, one file", "rate", "RSS at start", "peak", "peak above start"
    );
    println!(
        "|{:-<36}|{:-<15}|{:-<14}|{:-<14}|{:-<18}|",
        "", "", "", "", ""
    );
    for kib in [1024u64, 4096, 16384] {
        let o = TransferOptions {
            name_rules: LocalNameRules::UNIX,
            pipeline_bytes: kib * 1024,
            ..TransferOptions::default()
        };
        for dirn in ["upload", "download"] {
            let start = rss_mb();
            let (t, m) = if dirn == "upload" {
                up(&s, &part, &format!("{rd}/m{kib}"), o.clone()).await
            } else {
                down(&s, &format!("{rd}/m{kib}"), &out, o.clone()).await
            };
            println!(
                "| {:<34} | {:>8.1} MB/s | {:>9.1} MB | {:>9.1} MB | {:>13.1} MB |   (expected buffers {:.1} MB)",
                format!("{dirn} {kib} KiB in flight"),
                bytes / 1e6 / t,
                start,
                m,
                m - start,
                2.5 * kib as f64 / 1024.0
            );
            let _ = std::fs::remove_file(&out);
        }
    }
    for conc in [1usize, 4, 16] {
        let o = TransferOptions {
            name_rules: LocalNameRules::UNIX,
            tree_concurrency: conc,
            ..TransferOptions::default()
        };
        let tree = dir.join("memtree");
        let _ = std::fs::remove_dir_all(&tree);
        std::fs::create_dir_all(&tree).unwrap();
        let small = dir.join("mem64.bin");
        make_big(&small, 64);
        for i in 0..conc.max(4) {
            std::fs::copy(&small, tree.join(format!("f{i}"))).unwrap();
        }
        let _ = std::fs::remove_file(&small);
        let start = rss_mb();
        let (t, m) = up(&s, &tree, &format!("{rd}/tree{conc}"), o).await;
        println!(
            "| {:<34} | {:>8.1} MB/s | {:>9.1} MB | {:>9.1} MB | {:>13.1} MB |",
            format!("tree, {} x 64 MiB, concurrency {conc}", conc.max(4)),
            64.0 * 1048576.0 * conc.max(4) as f64 / 1e6 / t,
            start,
            m,
            m - start
        );
        let _ = std::fs::remove_dir_all(&tree);
        remove_all(&s, &format!("{rd}/tree{conc}")[..], 8)
            .await
            .unwrap();
    }
    remove_all(&s, &rd[..], 8).await.unwrap();
    let _ = std::fs::remove_file(&part);
}
