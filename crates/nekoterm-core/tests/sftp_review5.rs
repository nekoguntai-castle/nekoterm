#![cfg(all(feature = "ssh", unix))]
//! Review 5 reproductions (scripted in-memory server, no docker).

mod common;
use common::scripted_sftp::*;
use nekoterm_core::ssh::sftp::*;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn opts() -> TransferOptions {
    TransferOptions {
        name_rules: LocalNameRules::UNIX,
        progress_interval: Duration::from_millis(10),
        ..TransferOptions::default()
    }
}

/// R5-1. Another account on the server replaces our (visible, predictable) remote temporary name
/// with a symlink to a file of the uploading user. The fresh open is CREATE|TRUNCATE without EXCL,
/// so the server follows the link: the user's file is truncated and overwritten, and the link is
/// then renamed to the final name. Reported as Completed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r5_1_symlink_at_remote_temp_name_is_written_through() {
    let mem = Mem::new();
    mem.dir("/up");
    mem.file("/home/u/precious", b"USER PRECIOUS DATA".to_vec(), 0o600, 7);
    let seen: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let s2 = seen.clone();
    let (c, _h) = serve(
        &mem,
        ServerCfg {
            posix_rename: true,
            ..ServerCfg::default()
        },
        move |r: &Req| {
            if r.ty == OPEN
                && let Some(p) = r.path.as_deref()
                && p.ends_with(".nekopart")
                && !p.contains("/.probe.")
            {
                let mut g = s2.lock().unwrap();
                if g.is_none() {
                    *g = Some(p.to_string());
                    // First attempt refused, so the name is learnt (anyone listing the directory sees it too).
                    return Hook::Reply(vec![status(r.id, FX_PERMISSION_DENIED)]);
                }
            }
            Hook::Pass
        },
    )
    .await;
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("x");
    std::fs::write(&src, vec![b'N'; 100_000]).unwrap();
    let r1 = run_transfer(
        &Place::Local(src.clone()),
        &Place::Remote(c.clone(), "/up/x".into()),
        opts(),
        ControlToken::new(),
        |_| {},
    )
    .await;
    assert!(r1.is_err(), "{r1:?}");
    let tmp = seen.lock().unwrap().clone().expect("temp name");
    // The other party plants a link at the predictable name.
    mem.symlink(&tmp, "/home/u/precious");
    let r2 = run_transfer(
        &Place::Local(src),
        &Place::Remote(c, "/up/x".into()),
        opts(),
        ControlToken::new(),
        |_| {},
    )
    .await;
    eprintln!("second run: {r2:?}; temp {tmp}");
    eprintln!(
        "/up/x kind {:?}, precious now {:?} bytes",
        mem.kind("/up/x"),
        mem.read("/home/u/precious").map(|v| v.len())
    );
    assert_eq!(
        mem.read("/home/u/precious").as_deref(),
        Some(&b"USER PRECIOUS DATA"[..]),
        "the user's file behind the planted link was written through"
    );
}

/// R5-2. CopyLink + Overwrite (the default conflict policy): a user's regular file at the name of
/// a link in the source tree is removed first, then the link is created. A server that refuses
/// symlinks leaves nothing: the user's file is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r5_2_copy_link_removes_the_users_file_before_the_link_exists() {
    let mem = Mem::new();
    mem.file("/up/tree/f", b"USER FILE".to_vec(), 0o644, 5);
    let (c, _h) = serve(
        &mem,
        ServerCfg {
            posix_rename: true,
            ..ServerCfg::default()
        },
        |r: &Req| {
            if r.ty == SYMLINK {
                return Hook::Reply(vec![status(r.id, FX_PERMISSION_DENIED)]);
            }
            Hook::Pass
        },
    )
    .await;
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("tree");
    std::fs::create_dir(&root).unwrap();
    std::os::unix::fs::symlink("elsewhere", root.join("f")).unwrap();
    let r = run_transfer(
        &Place::Local(root),
        &Place::Remote(c, "/up/tree".into()),
        TransferOptions {
            symlinks: SymlinkPolicy::CopyLink,
            ..opts()
        },
        ControlToken::new(),
        |_| {},
    )
    .await;
    eprintln!("result: {r:?}; remote: {:?}", mem.all());
    assert_eq!(
        mem.read("/up/tree/f").as_deref(),
        Some(&b"USER FILE"[..]),
        "the user's file was removed and nothing replaced it"
    );
}

/// R5-4. Public `SftpClient::rename(from, to, overwrite = true)` on a server without posix-rename
/// removes `to` first. When `to` names the same file as `from` (the same path written another way,
/// or a case-only rename on a case-insensitive server) the only copy is deleted and the rename fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r5_4_rename_overwrite_onto_itself_deletes_the_file() {
    let mem = Mem::new();
    mem.file("/d/report.txt", b"ONLY COPY".to_vec(), 0o644, 5);
    let (c, _h) = serve(&mem, ServerCfg::default(), pass_all).await;
    let r = c.rename("/d/report.txt", "/d/./report.txt", true).await;
    eprintln!(
        "rename: {r:?}; exists after: {}",
        mem.exists("/d/report.txt")
    );
    assert!(mem.exists("/d/report.txt"), "the only copy was deleted");
}

/// R5-3. The source is rewritten (same size, same mtime: a file being saved, a VM image in use)
/// while it is read. Nothing looks at the source again after the read: the destination is half
/// old, half new, and the transfer is Completed with the old modification time applied.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r5_3_a_source_changed_during_the_read_is_published_as_completed() {
    let mem = Mem::new();
    const N: usize = 2_000_000;
    mem.file("/src/x", vec![b'A'; N], 0o644, 1000);
    let m2 = mem.clone();
    let flipped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let f2 = flipped.clone();
    let (c, _h) = serve(
        &mem,
        ServerCfg {
            posix_rename: true,
            ..ServerCfg::default()
        },
        move |r: &Req| {
            if r.ty == READ
                && r.offset >= 1_000_000
                && !f2.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                m2.file("/src/x", vec![b'B'; N], 0o644, 1001);
            }
            Hook::Pass
        },
    )
    .await;
    let d = tempfile::tempdir().unwrap();
    let dst = d.path().join("x");
    let r = run_transfer(
        &Place::Remote(c, "/src/x".into()),
        &Place::Local(dst.clone()),
        opts(),
        ControlToken::new(),
        |_| {},
    )
    .await;
    let got = std::fs::read(&dst).unwrap_or_default();
    let (a, b) = (
        got.iter().filter(|x| **x == b'A').count(),
        got.iter().filter(|x| **x == b'B').count(),
    );
    eprintln!("result {r:?}; destination has {a} A and {b} B");
    assert!(
        r.is_err() || a == N || b == N,
        "a mixed copy was reported as success"
    );
}
