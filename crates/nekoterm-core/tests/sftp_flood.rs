#![cfg(all(feature = "ssh", unix))]
//! Finding 7 of the review: a server that answers every read with one byte must not multiply
//! requests or memory. This is the only test of its binary on purpose: it asserts on the
//! process's resident size, which any other test running in parallel would disturb.

mod common;
use common::scripted_sftp::*;
use nekoterm_core::ssh::sftp::*;
use std::time::Duration;

fn pat(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| {
            (i as u8)
                .wrapping_mul(31)
                .wrapping_add(seed)
                .wrapping_add((i >> 8) as u8)
        })
        .collect()
}

fn rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines().find_map(|l| {
                l.strip_prefix("VmRSS:").map(|v| {
                    v.trim()
                        .trim_end_matches("kB")
                        .trim()
                        .parse::<u64>()
                        .unwrap_or(0)
                })
            })
        })
        .unwrap_or(0)
}

fn opts() -> TransferOptions {
    TransferOptions {
        name_rules: LocalNameRules::UNIX,
        progress_interval: Duration::from_millis(10),
        ..TransferOptions::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn finding7_one_byte_replies_do_not_multiply_requests_or_memory() {
    let mem = Mem::new();
    mem.file("/f", pat(4_000_000, 3), 0o644, 5);
    let (c, h) = serve(
        &mem,
        ServerCfg {
            limits: Some((262_144, 261_120, 0)),
            ..ServerCfg::default()
        },
        |r: &Req| {
            if r.ty == READ {
                if r.offset == 0 {
                    return Hook::Silence; // the first request is never answered
                }
                return Hook::Reply(vec![data(r.id, b"x")]);
            }
            Hook::Pass
        },
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let before = rss_kb();
    let mut peak = before;
    let t = {
        let (src, dst) = (
            Place::Remote(c.clone(), "/f".into()),
            Place::Local(tmp.path().join("out")),
        );
        tokio::spawn(
            async move { run_transfer(&src, &dst, opts(), ControlToken::new(), |_| {}).await },
        )
    };
    let mut res = None;
    for _ in 0..200 {
        peak = peak.max(rss_kb());
        if t.is_finished() {
            res = Some(t.await.unwrap());
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let res = res.expect("the transfer neither failed nor finished (request flood)");
    assert!(matches!(res, Err(SftpError::Protocol(_))), "{res:?}");
    assert!(
        h.reads_for("/f") < 5_000,
        "{} READs for a 4 MB file",
        h.reads_for("/f")
    );
    assert!(
        peak.saturating_sub(before) < 64 * 1024,
        "memory grew by {} kB",
        peak.saturating_sub(before)
    );
}
