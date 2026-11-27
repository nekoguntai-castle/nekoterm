#![cfg(all(feature = "ssh", unix))]
//! The four numbers that matter when the transfer engine changes, in a form that can be run on two
//! builds one after the other (copy this file into the other checkout):
//!
//! ```text
//! cargo test --release -p nekoterm-core --features ssh --test sftp_bench_compare -- --ignored --nocapture
//! ```
//!
//! Prints `RESULT <name> <seconds>` lines: one big file (`NEKOTERM_BENCH_MB`, default 1024) up and
//! down, and a tree of `NEKOTERM_BENCH_SMALL` (default 10,000) files of 4 KiB in 100 directories up
//! and down at `tree_concurrency` 4 and 32. Every result is checked against the source's hash
//! (outside the timed part). Loopback to the docker fixture: it measures CPU and protocol cost.

mod common;
use common::*;
use nekoterm_core::ssh::SshConnection;
use nekoterm_core::ssh::sftp::*;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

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

fn rsha(fx: &Fx, p: &str) -> String {
    fx.exec(&fx.bastion, &format!("sha256sum {p}"))
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_string()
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

async fn timed(from: Place, to: Place, o: TransferOptions) -> f64 {
    let t = Instant::now();
    run_transfer(&from, &to, o, ControlToken::new(), |_| {})
        .await
        .unwrap();
    t.elapsed().as_secs_f64()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark: needs docker, about a minute"]
async fn compare() {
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
    let (_c, s) = connect_one(fx).await;
    let rd = format!("/home/tester/cmp-{}", std::process::id());
    s.mkdir(&rd[..], None).await.unwrap();
    let want_big = sha_file(&big);
    let want_small = sha_tree(&small);
    let o = TransferOptions {
        name_rules: LocalNameRules::UNIX,
        ..TransferOptions::default()
    };
    let remote = |p: &str| Place::Remote(s.clone(), RemotePath::from(p));

    let t = timed(
        Place::Local(big.clone()),
        remote(&format!("{rd}/big")),
        o.clone(),
    )
    .await;
    println!("RESULT big_up {t:.4}");
    assert_eq!(
        rsha(fx, &format!("{rd}/big")),
        want_big,
        "upload corrupted the data"
    );
    let out = dir.join("big.down");
    let _ = std::fs::remove_file(&out);
    let t = timed(
        remote(&format!("{rd}/big")),
        Place::Local(out.clone()),
        o.clone(),
    )
    .await;
    println!("RESULT big_down {t:.4}");
    assert_eq!(sha_file(&out), want_big, "download corrupted the data");
    let _ = std::fs::remove_file(&out);
    fx.exec(&fx.bastion, &format!("rm -f {rd}/big"));

    for conc in [4usize, 32] {
        let o = TransferOptions {
            tree_concurrency: conc,
            ..o.clone()
        };
        let rt = format!("{rd}/tree{conc}");
        let t = timed(Place::Local(small.clone()), remote(&rt), o.clone()).await;
        println!("RESULT small_up_c{conc} {t:.4}");
        let down_to = dir.join(format!("small.down{conc}"));
        let _ = std::fs::remove_dir_all(&down_to);
        let t = timed(remote(&rt), Place::Local(down_to.clone()), o.clone()).await;
        println!("RESULT small_down_c{conc} {t:.4}");
        assert_eq!(
            sha_tree(&down_to),
            want_small,
            "the tree came back different"
        );
        let _ = std::fs::remove_dir_all(&down_to);
        fx.exec(&fx.bastion, &format!("rm -rf {rt}"));
    }
    fx.exec(&fx.bastion, &format!("rm -rf {rd}"));
}
