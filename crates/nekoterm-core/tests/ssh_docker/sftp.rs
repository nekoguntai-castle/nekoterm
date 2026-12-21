//! SFTP client, transfers and queue against the real OpenSSH fixture.

use super::common;
use common::*;
use futures_util::future::BoxFuture;
use nekoterm_core::ssh::sftp::*;
use nekoterm_core::ssh::*;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

async fn conn_on(fx: &Fx, port: u16) -> Arc<SshConnection> {
    let o = key_opts(fx, port, "id_ed25519");
    Arc::new(
        connect(&o.opts, &Arc::new(Script::new().accepting()))
            .await
            .expect("connect"),
    )
}

async fn sftp(fx: &Fx) -> (Arc<SshConnection>, SftpClient) {
    let c = conn_on(fx, fx.modern()).await;
    let s = SftpClient::open(&c, SftpOptions::default())
        .await
        .expect("sftp subsystem");
    (c, s)
}

fn nonce() -> u64 {
    static N: AtomicU64 = AtomicU64::new(0);
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64
        ^ (N.fetch_add(1, Ordering::SeqCst) << 48)
}

/// A fresh directory name under the test user's home on the server.
fn rdir(name: &str) -> String {
    format!("/home/tester/{name}-{:x}", nonce())
}

fn sha_file(p: &Path) -> String {
    use std::io::Read;
    let mut h = Sha256::new();
    let mut f = std::fs::File::open(p).unwrap();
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
    fx.exec(&fx.bastion, &format!("sha256sum '{p}' | cut -d' ' -f1"))
        .trim()
        .to_string()
}

fn pattern(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| ((i as u32).wrapping_mul(2654435761) >> 13) as u8 ^ seed)
        .collect()
}

/// Partial files of our transfers in a local directory.
fn lpartials(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| is_partial_name(e.file_name().to_string_lossy().as_bytes()))
        .map(|e| e.path())
        .collect()
}

/// Partial files of our transfers in a remote directory (full paths).
async fn rpartials(s: &SftpClient, dir: &str) -> Vec<String> {
    s.list_dir(dir)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| is_partial_name(e.name.as_bytes()))
        .map(|e| format!("{dir}/{}", String::from_utf8_lossy(e.name.as_bytes())))
        .collect()
}

#[cfg(unix)]
fn mode_of(p: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(std::fs::metadata(p).ok()?.permissions().mode() & 0o777)
}
#[cfg(not(unix))]
fn mode_of(_: &Path) -> Option<u32> {
    None
}
#[cfg(unix)]
fn set_mode(p: &Path, m: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
}
#[cfg(not(unix))]
fn set_mode(_: &Path, _: u32) {}
#[cfg(unix)]
fn symlink(target: &Path, link: &Path) {
    std::os::unix::fs::symlink(target, link).unwrap();
}
#[cfg(not(unix))]
fn symlink(target: &Path, link: &Path) {
    // Windows needs a privilege for this; the tests that plant links only run where docker does.
    std::os::windows::fs::symlink_dir(target, link).unwrap();
}

fn opts() -> TransferOptions {
    TransferOptions {
        name_rules: LocalNameRules::UNIX,
        ..TransferOptions::default()
    }
}

async fn run(src: &Place, dst: &Place, o: TransferOptions) -> Result<TransferResult, SftpError> {
    run_transfer(src, dst, o, ControlToken::new(), |_| {}).await
}

fn remote(c: &SftpClient, p: &str) -> Place {
    Place::Remote(c.clone(), RemotePath::from(p))
}

fn local(p: &Path) -> Place {
    Place::Local(p.to_path_buf())
}

#[tokio::test(flavor = "multi_thread")]
async fn operations_end_to_end() {
    let fx = fx!();
    let (_c, s) = sftp(fx).await;
    let ext = s.extensions();
    assert!(
        ext.posix_rename && ext.statvfs && ext.fsync && ext.limits,
        "{ext:?}"
    );
    let lim = s.limits();
    assert!(
        lim.from_server && lim.read_len >= 32 * 1024 && lim.write_len >= 32 * 1024,
        "{lim:?}"
    );
    assert_eq!(s.home().await.unwrap().as_bytes(), b"/home/tester");
    assert_eq!(
        s.realpath("/home/tester/../tester/.")
            .await
            .unwrap()
            .as_bytes(),
        b"/home/tester"
    );

    let d = rdir("ops");
    s.mkdir_all(format!("{d}/a/b/c"), Some(0o755))
        .await
        .unwrap();
    s.mkdir_all(format!("{d}/a/b/c"), None).await.unwrap(); // again: fine
    assert!(s.stat(format!("{d}/a/b/c")).await.unwrap().is_dir());

    // File: write in pieces, a sparse hole, read ranges back.
    let f = format!("{d}/f");
    let h = s
        .open_file(
            &f[..],
            OpenFlags::READ
                .or(OpenFlags::WRITE)
                .or(OpenFlags::CREATE)
                .or(OpenFlags::TRUNCATE),
            &Attrs {
                permissions: Some(0o600),
                ..Attrs::default()
            },
        )
        .await
        .unwrap();
    let data = pattern(300_000, 1);
    h.write_all_at(0, &data).await.unwrap();
    h.write_at(400_000, b"tail").await.unwrap();
    h.fsync().await.unwrap();
    assert_eq!(h.fstat().await.unwrap().size, Some(400_004));
    assert_eq!(&h.read_at(1000, 10).await.unwrap()[..], &data[1000..1010]);
    assert_eq!(&h.read_at(400_000, 100).await.unwrap()[..], b"tail");
    assert!(
        h.read_at(500_000, 10).await.unwrap().is_empty(),
        "EOF is an empty read"
    );
    assert!(
        h.write_at(0, &vec![0u8; s.limits().write_len as usize + 1])
            .await
            .is_err()
    );
    h.close().await.unwrap();
    h.close().await.unwrap(); // idempotent

    // Attributes.
    s.chmod(&f[..], 0o640).await.unwrap();
    assert_eq!(s.stat(&f[..]).await.unwrap().mode(), Some(0o640));
    s.set_times(&f[..], 1_000_000_000, 1_100_000_000)
        .await
        .unwrap();
    let a = s.stat(&f[..]).await.unwrap();
    assert_eq!(
        (a.atime, a.mtime),
        (Some(1_000_000_000), Some(1_100_000_000))
    );
    s.truncate(&f[..], 10).await.unwrap();
    assert_eq!(s.stat(&f[..]).await.unwrap().size, Some(10));
    s.chown(&f[..], a.uid.unwrap(), a.gid.unwrap())
        .await
        .unwrap();
    assert!(
        s.chown(&f[..], 0, 0)
            .await
            .unwrap_err()
            .is_permission_denied()
    );

    // Links, resolved lazily.
    s.symlink("f", format!("{d}/l")).await.unwrap();
    s.symlink("nowhere", format!("{d}/dangling")).await.unwrap();
    assert_eq!(s.readlink(format!("{d}/l")).await.unwrap().as_bytes(), b"f");
    assert!(s.lstat(format!("{d}/l")).await.unwrap().is_symlink());
    assert!(s.stat(format!("{d}/l")).await.unwrap().is_file());
    let lt = s.link_target(format!("{d}/l")).await.unwrap();
    assert_eq!(lt.target.as_bytes(), b"f");
    assert!(lt.resolved.unwrap().is_file());
    assert!(
        s.link_target(format!("{d}/dangling"))
            .await
            .unwrap()
            .resolved
            .is_none()
    );
    assert!(s.try_stat(format!("{d}/dangling")).await.unwrap().is_none());
    assert!(
        s.try_lstat(format!("{d}/dangling"))
            .await
            .unwrap()
            .is_some()
    );

    // Rename: refuses an existing target unless told otherwise.
    let g = format!("{d}/g");
    s.open_file(
        &g[..],
        OpenFlags::WRITE.or(OpenFlags::CREATE),
        &Attrs::default(),
    )
    .await
    .unwrap()
    .close()
    .await
    .unwrap();
    assert!(matches!(
        s.rename(&f[..], &g[..], false).await,
        Err(SftpError::Exists { .. })
    ));
    s.rename(&f[..], &g[..], true).await.unwrap();
    assert_eq!(s.stat(&g[..]).await.unwrap().size, Some(10));
    assert!(s.try_stat(&f[..]).await.unwrap().is_none());
    assert!(
        s.rename(format!("{d}/a"), &g[..], true).await.is_err(),
        "a directory cannot replace a file"
    );

    // statvfs.
    let v = s.statvfs(&d[..]).await.unwrap();
    assert!(v.bytes_avail() > 1 << 20 && v.name_max >= 100, "{v:?}");

    // Errors carry the server's status and message as untrusted text.
    let e = s.stat(format!("{d}/missing")).await.unwrap_err();
    assert!(e.is_no_such_file(), "{e}");
    let e = s.remove_dir(format!("{d}/a")).await.unwrap_err();
    assert!(
        matches!(e, SftpError::Status { .. }),
        "non-empty directory: {e}"
    );
    assert!(
        s.open_read("/etc/shadow")
            .await
            .unwrap_err()
            .is_permission_denied()
    );

    // Recursive removal: a link inside the tree is removed, what it points at is not.
    let outside = rdir("outside");
    s.mkdir(&outside[..], None).await.unwrap();
    s.open_file(
        format!("{outside}/keep"),
        OpenFlags::WRITE.or(OpenFlags::CREATE),
        &Attrs::default(),
    )
    .await
    .unwrap()
    .close()
    .await
    .unwrap();
    s.symlink(&outside[..], format!("{d}/a/b/escape"))
        .await
        .unwrap();
    let rep = remove_all(&s, &d[..], 4).await.unwrap();
    assert!(rep.failures.is_empty(), "{rep:?}");
    assert!(rep.files >= 4 && rep.dirs == 4, "{rep:?}");
    assert!(s.try_stat(&d[..]).await.unwrap().is_none());
    assert!(
        s.try_stat(format!("{outside}/keep"))
            .await
            .unwrap()
            .is_some(),
        "remove_all followed a link"
    );
    remove_all(&s, &outside[..], 4).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn several_sessions_and_a_shell_share_one_connection() {
    let fx = fx!();
    let c = conn_on(fx, fx.modern()).await;
    let a = SftpClient::open(&c, SftpOptions::default()).await.unwrap();
    let b = SftpClient::open(&c, SftpOptions::default()).await.unwrap();
    let mut sh = shell(&c).await;
    let d = rdir("share");
    a.mkdir(&d[..], None).await.unwrap();
    assert!(b.stat(&d[..]).await.unwrap().is_dir());
    assert_eq!(
        sh.run(&format!("test -d {d} && echo yes")).await.trim(),
        "yes"
    );
    drop(a);
    assert!(
        b.stat(&d[..]).await.is_ok(),
        "closing one session must not touch the other"
    );
    assert_eq!(sh.run("echo alive").await.trim(), "alive");
    b.remove_dir(&d[..]).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn ten_thousand_entry_directory_streams_in_batches() {
    let fx = fx!();
    let (_c, s) = sftp(fx).await;
    let d = rdir("big");
    fx.exec(&fx.bastion, &format!("mkdir -p {d} && cd {d} && seq 1 10000 | xargs touch && ln -s 1 link && mkdir sub && chown -R tester {d}"));
    let t = Instant::now();
    let mut rd = s.read_dir(&d[..]).await.unwrap();
    let mut n = 0usize;
    let mut batches = 0usize;
    let mut names = std::collections::HashSet::new();
    while let Some(b) = rd.next_batch().await.unwrap() {
        assert!(b.len() <= 5000);
        batches += 1;
        for e in b {
            n += 1;
            assert!(names.insert(e.name.as_bytes().to_vec()), "duplicate");
            if e.name.as_bytes() == b"link" {
                assert!(e.attrs.is_symlink());
            }
            if e.name.as_bytes() == b"sub" {
                assert!(e.attrs.is_dir());
            }
        }
    }
    let dt = t.elapsed();
    eprintln!("listing 10002 entries: {n} entries in {batches} batches, {dt:?}");
    assert_eq!(n, 10_002);
    assert!(batches > 1, "must be streamed");
    assert!(!names.contains(b".".as_slice()) && !names.contains(b"..".as_slice()));
    // Cutting the listing short works, too.
    let o = SftpOptions {
        max_dir_entries: 500,
        ..SftpOptions::default()
    };
    let c2 = conn_on(fx, fx.modern()).await;
    let s2 = SftpClient::open(&c2, o).await.unwrap();
    assert!(matches!(
        s2.list_dir(&d[..]).await,
        Err(SftpError::Limit(_))
    ));
    let rep = remove_all(&s, &d[..], 16).await.unwrap();
    assert_eq!(rep.files, 10_001);
}

#[tokio::test(flavor = "multi_thread")]
async fn upload_and_download_preserve_content_mtime_and_mode() {
    let fx = fx!();
    let (_c, s) = sftp(fx).await;
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src.bin");
    std::fs::write(&src, pattern(5_000_000 + 17, 3)).unwrap();
    set_mode(&src, 0o750);
    let t = std::fs::File::options().write(true).open(&src).unwrap();
    t.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_500_000_000))
        .unwrap();
    drop(t);
    let d = rdir("updown");
    s.mkdir(&d[..], None).await.unwrap();
    let up = format!("{d}/up.bin");
    let snaps = Arc::new(Mutex::new(Vec::<ProgressSnapshot>::new()));
    let sn = snaps.clone();
    let r = run_transfer(
        &local(&src),
        &remote(&s, &up),
        opts(),
        ControlToken::new(),
        move |p| sn.lock().unwrap().push(p),
    )
    .await
    .unwrap();
    match r {
        TransferResult::File(FileOutcome::Completed {
            bytes,
            resumed_from,
            ..
        }) => assert_eq!((bytes, resumed_from), (5_000_017, 0)),
        o => panic!("{o:?}"),
    }
    assert_eq!(rsha(fx, &up), sha_file(&src));
    let a = s.stat(&up[..]).await.unwrap();
    assert_eq!(a.mtime, Some(1_500_000_000));
    assert_eq!(a.mode(), Some(0o750));
    assert!(rpartials(&s, &d).await.is_empty(), "temp file left behind");
    let snaps = snaps.lock().unwrap().clone();
    assert!(!snaps.is_empty() && snaps.last().unwrap().bytes_done == 5_000_017);
    assert_eq!(snaps.last().unwrap().bytes_total, Some(5_000_017));
    assert!(
        snaps.windows(2).all(|w| w[0].bytes_done <= w[1].bytes_done),
        "progress went backwards"
    );

    let down = tmp.path().join("down.bin");
    run(&remote(&s, &up), &local(&down), opts()).await.unwrap();
    assert_eq!(sha_file(&down), sha_file(&src));
    let m = std::fs::metadata(&down).unwrap();
    assert_eq!(
        m.modified().unwrap(),
        std::time::UNIX_EPOCH + Duration::from_secs(1_500_000_000)
    );
    if cfg!(unix) {
        assert_eq!(mode_of(&down), Some(0o750));
    }
    assert!(lpartials(tmp.path()).is_empty());

    // Without preserving: plain 0644 locally, mtime is "now".
    let plain = tmp.path().join("plain.bin");
    let mut o = opts();
    o.preserve_mtime = false;
    o.preserve_permissions = false;
    run(&remote(&s, &up), &local(&plain), o).await.unwrap();
    assert_ne!(
        std::fs::metadata(&plain).unwrap().modified().unwrap(),
        std::time::UNIX_EPOCH + Duration::from_secs(1_500_000_000)
    );
    #[cfg(unix)]
    {
        // Without a mode to copy a new file gets what any new file gets: 0666 under the umask.
        let probe = tmp.path().join("probe");
        {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o666)
                .open(&probe)
                .unwrap();
        }
        assert_eq!(mode_of(&plain), mode_of(&probe));
    }
    // Empty file, and a file of exactly one chunk.
    for n in [0usize, 255 * 1024, 255 * 1024 + 1] {
        let f = tmp.path().join(format!("e{n}"));
        std::fs::write(&f, pattern(n, 9)).unwrap();
        let r = format!("{d}/e{n}");
        run(&local(&f), &remote(&s, &r), opts()).await.unwrap();
        assert_eq!(s.stat(&r[..]).await.unwrap().size, Some(n as u64));
        let back = tmp.path().join(format!("b{n}"));
        run(&remote(&s, &r), &local(&back), opts()).await.unwrap();
        assert_eq!(std::fs::read(&back).unwrap(), std::fs::read(&f).unwrap());
    }
    remove_all(&s, &d[..], 4).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn downloaded_file_is_private_until_it_is_complete() {
    let fx = fx!();
    let (_c, s) = sftp(fx).await;
    let tmp = tempfile::tempdir().unwrap();
    let d = rdir("priv");
    s.mkdir(&d[..], None).await.unwrap();
    let up = format!("{d}/f");
    let f = tmp.path().join("f");
    std::fs::write(&f, pattern(2_000_000, 4)).unwrap();
    run(&local(&f), &remote(&s, &up), opts()).await.unwrap();
    let dst = tmp.path().join("out");
    let mut o = opts();
    o.rate_limit = Some(1_000_000);
    let ctl = ControlToken::new();
    let (a, b, c2) = (remote(&s, &up), local(&dst), ctl.clone());
    let task = tokio::spawn(async move { run_transfer(&a, &b, o, c2, |_| {}).await });
    let mut part = PathBuf::new();
    for _ in 0..100 {
        if let Some(p) = lpartials(tmp.path()).pop() {
            part = p;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(part.exists(), "no partial file appeared");
    if cfg!(unix) {
        assert_eq!(
            mode_of(&part),
            Some(0o600),
            "in-progress file must be private"
        );
    }
    assert!(!dst.exists(), "the final name appears only when complete");
    ctl.cancel();
    assert!(task.await.unwrap().unwrap().is_cancelled());
    assert!(!part.exists(), "cancel left the temp file");
    assert!(!dst.exists());
    remove_all(&s, &d[..], 4).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_mid_file_leaves_no_temp_file_either_side() {
    let fx = fx!();
    let (_c, s) = sftp(fx).await;
    let tmp = tempfile::tempdir().unwrap();
    let d = rdir("cancel");
    s.mkdir(&d[..], None).await.unwrap();
    let f = tmp.path().join("big");
    std::fs::write(&f, pattern(6_000_000, 5)).unwrap();
    // Upload.
    let mut o = opts();
    o.rate_limit = Some(2_000_000);
    let ctl = ControlToken::new();
    let up = format!("{d}/up");
    let (a, b, c2) = (local(&f), remote(&s, &up), ctl.clone());
    let task = tokio::spawn(async move { run_transfer(&a, &b, o, c2, |_| {}).await });
    for _ in 0..200 {
        if let Some(p) = rpartials(&s, &d).await.pop()
            // (A listed name can be gone again at once: the case probe has the temporary-file form.)
            && s.stat(&p[..])
                .await
                .is_ok_and(|a| a.size.unwrap_or(0) > 0)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    ctl.cancel();
    assert!(task.await.unwrap().unwrap().is_cancelled());
    assert!(
        rpartials(&s, &d).await.is_empty(),
        "remote temp file left behind"
    );
    assert!(s.try_stat(&up[..]).await.unwrap().is_none());
    remove_all(&s, &d[..], 4).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn pause_resume_and_resume_check_rejects_a_changed_source() {
    let fx = fx!();
    let (_c, s) = sftp(fx).await;
    let tmp = tempfile::tempdir().unwrap();
    let d = rdir("pause");
    s.mkdir(&d[..], None).await.unwrap();
    let f = tmp.path().join("f");
    let data = pattern(4_000_000, 6);
    std::fs::write(&f, &data).unwrap();
    let up = format!("{d}/f");
    let mut o = opts();
    o.rate_limit = Some(2_000_000);
    // One ledger for all the attempts: only the ledger that made a temporary file continues it.
    let temps = TempFiles::new();
    let hooks = || TransferHooks {
        temps: temps.clone(),
        ..TransferHooks::default()
    };
    let ctl = ControlToken::new();
    let (a, b, c2, o2, h2) = (local(&f), remote(&s, &up), ctl.clone(), o.clone(), hooks());
    let t = tokio::spawn(async move { run_transfer_with(&a, &b, o2, c2, h2).await });
    tokio::time::sleep(Duration::from_millis(700)).await;
    ctl.pause();
    let r = t.await.unwrap().unwrap();
    assert!(r.is_paused(), "{r:?}");
    let part = s
        .stat(&rpartials(&s, &d).await.pop().expect("a partial")[..])
        .await
        .unwrap()
        .size
        .unwrap();
    assert!(part > 0 && part < 4_000_000, "{part}");
    assert!(s.try_stat(&up[..]).await.unwrap().is_none());
    // Continue.
    o.rate_limit = None;
    let r = run_transfer_with(
        &local(&f),
        &remote(&s, &up),
        o.clone(),
        ControlToken::new(),
        hooks(),
    )
    .await
    .unwrap();
    match r {
        TransferResult::File(FileOutcome::Completed { resumed_from, .. }) => {
            assert_eq!(resumed_from, part)
        }
        o => panic!("{o:?}"),
    }
    assert_eq!(rsha(fx, &up), sha_file(&f));

    // A partial of a different source (same name and size, other modification time) is not
    // continued: the temporary name carries the source's identity.
    let up2 = format!("{d}/g");
    let mut slow = o.clone();
    slow.rate_limit = Some(2_000_000);
    let ctl2 = ControlToken::new();
    let (a2, b2, c3, o3, h3) = (
        local(&f),
        remote(&s, &up2),
        ctl2.clone(),
        slow.clone(),
        hooks(),
    );
    let t2 = tokio::spawn(async move { run_transfer_with(&a2, &b2, o3, c3, h3).await });
    tokio::time::sleep(Duration::from_millis(700)).await;
    ctl2.pause();
    assert!(t2.await.unwrap().unwrap().is_paused());
    let fh = std::fs::OpenOptions::new().write(true).open(&f).unwrap();
    fh.set_modified(std::time::SystemTime::now() + Duration::from_secs(3600))
        .unwrap();
    drop(fh);
    let r = run_transfer_with(
        &local(&f),
        &remote(&s, &up2),
        o.clone(),
        ControlToken::new(),
        hooks(),
    )
    .await
    .unwrap();
    match r {
        TransferResult::File(FileOutcome::Completed { resumed_from, .. }) => {
            assert_eq!(resumed_from, 0, "must not resume over a different source")
        }
        o => panic!("{o:?}"),
    }
    assert_eq!(rsha(fx, &up2), sha_file(&f));
    remove_all(&s, &d[..], 4).await.unwrap();
}

struct Ask {
    asked: AtomicUsize,
    answer: ConflictDecision,
}
impl ConflictResolver for Ask {
    fn resolve<'a>(&'a self, _c: &'a Conflict) -> BoxFuture<'a, ConflictDecision> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move { self.answer })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn conflict_policies() {
    let fx = fx!();
    let (_c, s) = sftp(fx).await;
    let tmp = tempfile::tempdir().unwrap();
    let d = rdir("conflict");
    s.mkdir(&d[..], None).await.unwrap();
    let src = tmp.path().join("new.txt");
    std::fs::write(&src, b"NEW CONTENT").unwrap();
    let dst = format!("{d}/f.txt");
    let put_old = || async {
        let h = s
            .open_file(
                &dst[..],
                OpenFlags::WRITE
                    .or(OpenFlags::CREATE)
                    .or(OpenFlags::TRUNCATE),
                &Attrs::default(),
            )
            .await
            .unwrap();
        h.write_all_at(0, b"old").await.unwrap();
        h.close().await.unwrap();
    };
    let cat = |p: String| fx.exec(&fx.bastion, &format!("cat '{p}'"));
    let mut o = opts();

    put_old().await;
    o.conflict = ConflictPolicy::Skip;
    assert!(matches!(
        run(&local(&src), &remote(&s, &dst), o.clone())
            .await
            .unwrap(),
        TransferResult::File(FileOutcome::Skipped(SkipReason::Existing))
    ));
    assert_eq!(cat(dst.clone()), "old");

    o.conflict = ConflictPolicy::Overwrite;
    run(&local(&src), &remote(&s, &dst), o.clone())
        .await
        .unwrap();
    assert_eq!(cat(dst.clone()), "NEW CONTENT");

    put_old().await;
    o.conflict = ConflictPolicy::Rename;
    let r = run(&local(&src), &remote(&s, &dst), o.clone())
        .await
        .unwrap();
    assert!(
        matches!(&r, TransferResult::File(FileOutcome::Completed { destination, .. }) if destination.as_str().ends_with("f (1).txt")),
        "{r:?}"
    );
    assert_eq!(cat(dst.clone()), "old");
    assert_eq!(cat(format!("{d}/f (1).txt")), "NEW CONTENT");

    // Ask: the callback decides; apply_to_all stops further questions inside a tree.
    let tree = tmp.path().join("tree");
    std::fs::create_dir(&tree).unwrap();
    for i in 0..4 {
        std::fs::write(tree.join(format!("n{i}")), format!("new{i}")).unwrap();
    }
    let t = format!("{d}/tree");
    s.mkdir(&t[..], None).await.unwrap();
    for i in 0..4 {
        let h = s
            .open_file(
                format!("{t}/n{i}"),
                OpenFlags::WRITE.or(OpenFlags::CREATE),
                &Attrs::default(),
            )
            .await
            .unwrap();
        h.write_all_at(0, b"old").await.unwrap();
        h.close().await.unwrap();
    }
    let ask = Arc::new(Ask {
        asked: AtomicUsize::new(0),
        answer: ConflictDecision {
            action: ConflictAction::Skip,
            apply_to_all: true,
        },
    });
    o.conflict = ConflictPolicy::Ask;
    o.resolver = Some(ask.clone());
    o.tree_concurrency = 1;
    let r = run(&local(&tree), &remote(&s, &t), o.clone())
        .await
        .unwrap();
    assert!(
        matches!(&r, TransferResult::Tree { report, .. } if report.files_skipped == 4 && report.files_completed == 0),
        "{r:?}"
    );
    assert_eq!(
        ask.asked.load(Ordering::SeqCst),
        1,
        "apply_to_all must stop the questions"
    );
    assert_eq!(cat(format!("{t}/n2")), "old");
    let ask2 = Arc::new(Ask {
        asked: AtomicUsize::new(0),
        answer: ConflictDecision {
            action: ConflictAction::Overwrite,
            apply_to_all: false,
        },
    });
    o.resolver = Some(ask2.clone());
    run(&local(&tree), &remote(&s, &t), o.clone())
        .await
        .unwrap();
    assert_eq!(ask2.asked.load(Ordering::SeqCst), 4);
    assert_eq!(cat(format!("{t}/n2")), "new2");
    // Ask but cancel.
    let ask3 = Arc::new(Ask {
        asked: AtomicUsize::new(0),
        answer: ConflictDecision {
            action: ConflictAction::Cancel,
            apply_to_all: false,
        },
    });
    o.resolver = Some(ask3);
    let r = run(&local(&src), &remote(&s, &dst), o.clone())
        .await
        .unwrap();
    assert!(r.is_cancelled());
    remove_all(&s, &d[..], 4).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn trees_both_ways_with_symlink_loops_and_policies() {
    let fx = fx!();
    let (_c, s) = sftp(fx).await;
    let tmp = tempfile::tempdir().unwrap();
    let d = rdir("tree");
    // Remote tree: files, nested dirs, a loop (up -> ..), an absolute link, a dangling link.
    fx.exec(
        &fx.bastion,
        &format!(
            "mkdir -p {d}/src/a/b {d}/src/empty && cd {d}/src && echo one > one.txt && echo two > a/two.txt && echo three > a/b/three.txt \
             && ln -s .. a/b/up && ln -s . self && ln -s /etc/passwd abs && ln -s nowhere dangling && ln -s a alias && chown -R tester {d}"
        ),
    );
    let tr = format!("{d}/src");
    let mut o = opts();

    // Skip (default): plain tree only.
    let out = tmp.path().join("skip");
    let r = run(&remote(&s, &tr), &local(&out), o.clone())
        .await
        .unwrap();
    match &r {
        TransferResult::Tree {
            report,
            stopped: None,
        } => {
            assert_eq!(report.files_completed, 3, "{report:?}");
            assert!(report.failures.is_empty());
            assert_eq!(report.dirs_created, 3);
        }
        o => panic!("{o:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(out.join("a/b/three.txt")).unwrap(),
        "three\n"
    );
    assert!(out.join("empty").is_dir());
    assert!(std::fs::symlink_metadata(out.join("self")).is_err());

    // CopyLink: links are recreated, never followed.
    let out = tmp.path().join("copy");
    o.symlinks = SymlinkPolicy::CopyLink;
    let r = run(&remote(&s, &tr), &local(&out), o.clone())
        .await
        .unwrap();
    assert!(
        matches!(&r, TransferResult::Tree { report, .. } if report.links_created == 5 && report.files_completed == 3),
        "{r:?}"
    );
    assert_eq!(
        std::fs::read_link(out.join("abs")).unwrap(),
        PathBuf::from("/etc/passwd")
    );
    assert_eq!(
        std::fs::read_link(out.join("a/b/up")).unwrap(),
        PathBuf::from("..")
    );
    assert_eq!(
        std::fs::read_link(out.join("dangling")).unwrap(),
        PathBuf::from("nowhere")
    );

    // Follow: the loops are cut and reported, files are not duplicated without bound.
    let out = tmp.path().join("follow");
    o.symlinks = SymlinkPolicy::Follow;
    let t = Instant::now();
    let r = run(&remote(&s, &tr), &local(&out), o.clone())
        .await
        .unwrap();
    assert!(
        t.elapsed() < Duration::from_secs(30),
        "loop detection too slow"
    );
    match &r {
        TransferResult::Tree { report, .. } => {
            assert!(
                report.warnings.iter().any(|w| w.as_str().contains("loop")),
                "{report:?}"
            );
            assert!(
                report
                    .warnings
                    .iter()
                    .any(|w| w.as_str().contains("dangling")),
                "{report:?}"
            );
            assert!(
                report.files_completed >= 4 && report.files_completed < 50,
                "{report:?}"
            );
        }
        o => panic!("{o:?}"),
    }
    assert!(
        out.join("alias/two.txt").is_file(),
        "link to a directory was not followed"
    );

    // Upload the local tree (with local links) back; links are not followed by default.
    let up = format!("{d}/up");
    let mut o2 = opts();
    o2.symlinks = SymlinkPolicy::Skip;
    run(
        &local(&tmp.path().join("copy")),
        &remote(&s, &up),
        o2.clone(),
    )
    .await
    .unwrap();
    assert_eq!(
        s.stat(format!("{up}/a/b/three.txt")).await.unwrap().size,
        Some(6)
    );
    assert!(s.try_lstat(format!("{up}/self")).await.unwrap().is_none());
    let up2 = format!("{d}/up2");
    o2.symlinks = SymlinkPolicy::CopyLink;
    run(&local(&tmp.path().join("copy")), &remote(&s, &up2), o2)
        .await
        .unwrap();
    assert_eq!(
        s.readlink(format!("{up2}/abs")).await.unwrap().as_bytes(),
        b"/etc/passwd"
    );
    assert!(s.lstat(format!("{up2}/a/b/up")).await.unwrap().is_symlink());
    remove_all(&s, &d[..], 4).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn hostile_names_on_a_real_server_cannot_escape_the_destination() {
    let fx = fx!();
    let (_c, s) = sftp(fx).await;
    let tmp = tempfile::tempdir().unwrap();
    let d = rdir("evil");
    // Names a real server can legitimately hold: control characters, bidi override, leading dash,
    // a name that differs only by case, backslashes, a long name.
    let script = format!(
        "mkdir -p {d}/src && cd {d}/src && touch -- 'a\u{202e}gpj.exe' 'new\nline' -rf 'File' 'file' 'back\\\\slash..\\\\x' CON NUL.txt 'trail.' 'sp ace ' \
         && mkdir sub && touch sub/inner && chown -R tester {d}"
    );
    fx.exec(&fx.bastion, &script);
    // A local symlink planted in the destination must not redirect the download.
    let out = tmp.path().join("out");
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&out).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    symlink(&outside, &out.join("sub"));
    symlink(&outside.join("target"), &out.join("f1"));
    let mut o = opts();
    o.name_rules = LocalNameRules::UNIX;
    let r = run(&remote(&s, &format!("{d}/src")), &local(&out), o.clone())
        .await
        .unwrap();
    let TransferResult::Tree { report, .. } = &r else {
        panic!("{r:?}")
    };
    // `sub` is a symlink in the destination: refused, nothing written through it.
    assert!(
        report.failures.iter().any(|(n, _)| n.as_str() == "sub"),
        "{report:?}"
    );
    assert_eq!(
        std::fs::read_dir(&outside).unwrap().count(),
        0,
        "a file was written through a symlink"
    );
    for e in std::fs::read_dir(&out).unwrap() {
        let n = e.unwrap().file_name().to_string_lossy().to_string();
        assert!(!n.contains('\u{202e}') && !n.contains('\n'), "{n:?}");
    }
    assert!(
        out.join("file").exists() && out.join("File").exists(),
        "case-sensitive local FS keeps both"
    );

    // The same tree with Windows rules: reserved names and collisions are fixed up.
    let out_w = tmp.path().join("outw");
    o.name_rules = LocalNameRules::WINDOWS;
    let r = run(&remote(&s, &format!("{d}/src")), &local(&out_w), o)
        .await
        .unwrap();
    let TransferResult::Tree { report, .. } = &r else {
        panic!("{r:?}")
    };
    let names: Vec<String> = std::fs::read_dir(&out_w)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    assert!(
        !names
            .iter()
            .any(|n| n == "CON" || n == "NUL.txt" || n.ends_with('.') || n.ends_with(' ')),
        "{names:?}"
    );
    assert!(
        names
            .iter()
            .any(|n| n.starts_with("file") && n.contains("(2)"))
            || names
                .iter()
                .any(|n| n.starts_with("File") && n.contains("(2)")),
        "{names:?}"
    );
    assert!(!report.renamed.is_empty());
    remove_all(&s, &d[..], 4).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn permission_and_quota_errors_are_structured() {
    let fx = fx!();
    let (_c, s) = sftp(fx).await;
    let tmp = tempfile::tempdir().unwrap();
    let f = tmp.path().join("f");
    std::fs::write(&f, pattern(100_000, 1)).unwrap();
    // /srv is root's: no temp file, no direct write either.
    let e = run(&local(&f), &remote(&s, "/srv/denied"), opts())
        .await
        .unwrap_err();
    assert!(e.is_permission_denied(), "{e}");
    assert!(!e.is_transient());
    // Reading a file we may not read.
    fx.exec(
        &fx.bastion,
        "echo secret > /srv/rootonly && chmod 600 /srv/rootonly",
    );
    let e = run(
        &remote(&s, "/srv/rootonly"),
        &local(&tmp.path().join("x")),
        opts(),
    )
    .await
    .unwrap_err();
    assert!(e.is_permission_denied(), "{e}");
    assert!(!tmp.path().join("x").exists() && lpartials(tmp.path()).is_empty());
    fx.exec(&fx.bastion, "rm -f /srv/rootonly");

    // Quota: /quota is a 2 MB tmpfs.
    let big = tmp.path().join("big");
    std::fs::write(&big, pattern(6_000_000, 2)).unwrap();
    let mut o = opts();
    o.keep_partial_on_failure = false;
    let e = run(&local(&big), &remote(&s, "/quota/big"), o.clone())
        .await
        .unwrap_err();
    // The server refused the write and `statvfs` showed the disk full: a structured error with the
    // destination path, not the bare generic status.
    assert!(
        matches!(&e, SftpError::ServerFull { path } if path == "/quota/big"),
        "{e:?}"
    );
    assert_eq!(e.no_space(), Some(NoSpace::ServerFull));
    assert!(!e.is_transient(), "a full disk is not transient: {e}");
    assert!(s.try_stat("/quota/big").await.unwrap().is_none());
    assert!(
        rpartials(&s, "/quota").await.is_empty(),
        "partial kept although told not to"
    );
    // Default: the partial stays so a later attempt can continue.
    let e = run(&local(&big), &remote(&s, "/quota/big2"), opts())
        .await
        .unwrap_err();
    assert!(matches!(e, SftpError::ServerFull { .. }), "{e:?}");
    let kept = rpartials(&s, "/quota").await;
    assert_eq!(kept.len(), 1, "{kept:?}");
    s.remove_file(&kept[0][..]).await.unwrap();
    // Local disk errors (destination directory is a file).
    std::fs::write(tmp.path().join("afile"), b"x").unwrap();
    let e = run(&local(&f), &local(&tmp.path().join("afile/inside")), opts())
        .await
        .unwrap_err();
    assert!(matches!(e, SftpError::Local { .. }), "{e}");
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_to_remote_copy_between_two_connections() {
    let fx = fx!();
    let (_c1, a) = sftp(fx).await;
    let (_c2, b) = sftp(fx).await;
    let tmp = tempfile::tempdir().unwrap();
    let d = rdir("r2r");
    a.mkdir(&d[..], None).await.unwrap();
    let f = tmp.path().join("f");
    std::fs::write(&f, pattern(3_000_001, 8)).unwrap();
    run(&local(&f), &remote(&a, &format!("{d}/one")), opts())
        .await
        .unwrap();
    let r = run(
        &remote(&a, &format!("{d}/one")),
        &remote(&b, &format!("{d}/two")),
        opts(),
    )
    .await
    .unwrap();
    assert!(matches!(
        r,
        TransferResult::File(FileOutcome::Completed {
            bytes: 3_000_001,
            ..
        })
    ));
    assert_eq!(rsha(fx, &format!("{d}/two")), sha_file(&f));
    // A whole tree.
    fx.exec(&fx.bastion, &format!("mkdir -p {d}/t/x/y && echo hi > {d}/t/x/y/z && echo yo > {d}/t/w && chown -R tester {d}"));
    let r = run(
        &remote(&a, &format!("{d}/t")),
        &remote(&b, &format!("{d}/t2")),
        opts(),
    )
    .await
    .unwrap();
    assert!(
        matches!(&r, TransferResult::Tree { report, .. } if report.files_completed == 2 && report.failures.is_empty()),
        "{r:?}"
    );
    assert_eq!(fx.exec(&fx.bastion, &format!("cat {d}/t2/x/y/z")), "hi\n");
    remove_all(&a, &d[..], 4).await.unwrap();
}

/// A TCP forwarder that can be cut: the "killed connection".
struct CutProxy {
    port: u16,
    cut: Arc<tokio::sync::Notify>,
}

async fn cut_proxy(to: u16) -> CutProxy {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let cut = Arc::new(tokio::sync::Notify::new());
    let c2 = cut.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut a, _)) = l.accept().await else {
                return;
            };
            let cut = c2.clone();
            tokio::spawn(async move {
                let Ok(mut b) = tokio::net::TcpStream::connect(("127.0.0.1", to)).await else {
                    return;
                };
                tokio::select! {
                    _ = tokio::io::copy_bidirectional(&mut a, &mut b) => {}
                    () = cut.notified() => {}
                }
            });
        }
    });
    CutProxy { port, cut }
}

#[tokio::test(flavor = "multi_thread")]
async fn killed_connection_mid_upload_then_resume_completes_with_the_right_bytes() {
    let fx = fx!();
    let proxy = cut_proxy(fx.modern()).await;
    let conn = conn_on(fx, proxy.port).await;
    let s = SftpClient::open(&conn, SftpOptions::default())
        .await
        .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let f = tmp.path().join("big");
    std::fs::write(&f, pattern(30_000_000, 11)).unwrap();
    let d = rdir("killed");
    s.mkdir(&d[..], None).await.unwrap();
    let dst = format!("{d}/big");
    let mut o = opts();
    o.rate_limit = Some(10_000_000);
    let seen = Arc::new(AtomicU64::new(0));
    let (sn, cut) = (seen.clone(), proxy.cut.clone());
    // The ledger outlives the connection: the retry continues the temporary file it made.
    let temps = TempFiles::new();
    let hooks = TransferHooks {
        on_progress: Box::new(move |p| {
            sn.store(p.bytes_done, Ordering::SeqCst);
            if p.bytes_done > 8_000_000 {
                cut.notify_waiters();
            }
        }),
        temps: temps.clone(),
        ..TransferHooks::default()
    };
    let r = run_transfer_with(
        &local(&f),
        &remote(&s, &dst),
        o.clone(),
        ControlToken::new(),
        hooks,
    )
    .await;
    let e = r.unwrap_err();
    assert!(
        e.is_transient(),
        "a killed connection must be a transient error, got {e}"
    );
    assert!(seen.load(Ordering::SeqCst) > 8_000_000);
    // A new connection (the proxy is still listening), the partial file is there.
    let conn2 = conn_on(fx, proxy.port).await;
    let s2 = SftpClient::open(&conn2, SftpOptions::default())
        .await
        .unwrap();
    let part = s2
        .stat(&rpartials(&s2, &d).await.pop().expect("a partial")[..])
        .await
        .unwrap()
        .size
        .unwrap();
    assert!(part > 1_000_000 && part < 30_000_000, "{part}");
    o.rate_limit = None;
    let r = run_transfer_with(
        &local(&f),
        &remote(&s2, &dst),
        o,
        ControlToken::new(),
        TransferHooks {
            temps: temps.clone(),
            ..TransferHooks::default()
        },
    )
    .await
    .unwrap();
    match r {
        TransferResult::File(FileOutcome::Completed {
            resumed_from,
            bytes,
            ..
        }) => {
            // The resume starts at the acknowledged end, which a killed connection can leave below the
            // size of the temporary file (writes that reached the server but were never answered).
            assert!(
                resumed_from > 1_000_000 && resumed_from <= part,
                "resumed from {resumed_from}, temporary file {part}"
            );
            assert_eq!(bytes, 30_000_000);
        }
        o => panic!("{o:?}"),
    }
    assert_eq!(rsha(fx, &dst), sha_file(&f));
    remove_all(&s2, &d[..], 4).await.unwrap();
}

/// Reconnects through the proxy when the session died.
struct Reconnect {
    fx: &'static Fx,
    port: u16,
    cur: tokio::sync::Mutex<Option<(Arc<SshConnection>, SftpClient)>>,
    made: AtomicUsize,
}

impl ClientProvider for Reconnect {
    fn client(&self) -> BoxFuture<'_, Result<SftpClient, SftpError>> {
        Box::pin(async move {
            let mut g = self.cur.lock().await;
            if let Some((_, c)) = g.as_ref()
                && !c.is_closed()
            {
                return Ok(c.clone());
            }
            let conn = conn_on(self.fx, self.port).await;
            let c = SftpClient::open(&conn, SftpOptions::default()).await?;
            self.made.fetch_add(1, Ordering::SeqCst);
            *g = Some((conn, c.clone()));
            Ok(c)
        })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn queue_retries_a_killed_connection_and_resumes() {
    let fx = fx!();
    let proxy = cut_proxy(fx.modern()).await;
    let prov = Arc::new(Reconnect {
        fx,
        port: proxy.port,
        cur: tokio::sync::Mutex::new(None),
        made: AtomicUsize::new(0),
    });
    let q = TransferQueue::new(QueueConfig {
        max_total: 2,
        retry: RetryPolicy {
            max_attempts: 3,
            base_delay: Duration::from_millis(200),
            max_delay: Duration::from_secs(1),
        },
        ..QueueConfig::default()
    })
    .unwrap();
    let ep = q.add_endpoint(prov.clone(), 2);
    let ev = q.events();
    let tmp = tempfile::tempdir().unwrap();
    let f = tmp.path().join("big");
    std::fs::write(&f, pattern(24_000_000, 12)).unwrap();
    let d = rdir("qretry");
    let c0 = prov.client().await.unwrap();
    c0.mkdir(&d[..], None).await.unwrap();
    let dst = format!("{d}/big");
    let mut o = opts();
    o.rate_limit = Some(8_000_000);
    let id = q
        .enqueue(TransferSpec {
            source: Location::Local(f.clone()),
            destination: Location::Remote(ep, RemotePath::from(&dst[..])),
            options: o,
            priority: 0,
        })
        .unwrap();
    let mut cut_done = false;
    let mut retries = 0;
    let mut states = Vec::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(60), ev.recv())
            .await
            .expect("event")
        {
            QueueEvent::Progress { progress, .. }
                if !cut_done && progress.bytes_done > 6_000_000 =>
            {
                cut_done = true;
                proxy.cut.notify_waiters();
            }
            QueueEvent::Retrying { .. } => retries += 1,
            QueueEvent::State { state, .. } => {
                let t = state.is_terminal();
                states.push(state);
                if t {
                    break;
                }
            }
            _ => {}
        }
    }
    assert_eq!(states.last(), Some(&TransferState::Completed), "{states:?}");
    assert_eq!(retries, 1);
    assert_eq!(
        prov.made.load(Ordering::SeqCst),
        2,
        "the provider must have reconnected"
    );
    match q.result(id) {
        Some(TransferResult::File(FileOutcome::Completed { resumed_from, .. })) => {
            assert!(resumed_from > 0, "retry restarted from zero")
        }
        r => panic!("{r:?}"),
    }
    assert_eq!(rsha(fx, &dst), sha_file(&f));
    let c = prov.client().await.unwrap();
    remove_all(&c, &d[..], 4).await.unwrap();
}

/// Regression: depth 1 once ended a download after the first chunk (found by the benchmark).
#[tokio::test(flavor = "multi_thread")]
async fn every_pipeline_depth_and_chunk_size_moves_all_the_bytes() {
    let fx = fx!();
    let (_c, s) = sftp(fx).await;
    let tmp = tempfile::tempdir().unwrap();
    let d = rdir("depth");
    s.mkdir(&d[..], None).await.unwrap();
    let f = tmp.path().join("f");
    std::fs::write(&f, pattern(1_300_001, 21)).unwrap();
    let want = sha_file(&f);
    for (depth, chunk) in [
        (1usize, 1024u32),
        (1, 65536),
        (2, 4096),
        (3, 100_000),
        (16, 255 * 1024),
        (64, 1024),
    ] {
        let mut o = opts();
        o.pipeline_depth = depth;
        o.chunk_size = chunk;
        let r = format!("{d}/f-{depth}-{chunk}");
        run(&local(&f), &remote(&s, &r), o.clone()).await.unwrap();
        assert_eq!(rsha(fx, &r), want, "upload depth {depth} chunk {chunk}");
        let back = tmp.path().join(format!("b-{depth}-{chunk}"));
        run(&remote(&s, &r), &local(&back), o).await.unwrap();
        assert_eq!(
            sha_file(&back),
            want,
            "download depth {depth} chunk {chunk}"
        );
    }
    remove_all(&s, &d[..], 4).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn queue_limits_concurrency_per_endpoint() {
    let fx = fx!();
    let (_c, s) = sftp(fx).await;
    let q = TransferQueue::new(QueueConfig {
        max_total: 8,
        ..QueueConfig::default()
    })
    .unwrap();
    let ep = q.add_endpoint(Arc::new(FixedClient(s.clone())), 2);
    let ev = q.events();
    let tmp = tempfile::tempdir().unwrap();
    let d = rdir("qconc");
    s.mkdir(&d[..], None).await.unwrap();
    let mut ids = Vec::new();
    for i in 0..6 {
        let f = tmp.path().join(format!("f{i}"));
        std::fs::write(&f, pattern(600_000, i)).unwrap();
        let mut o = opts();
        o.rate_limit = Some(1_200_000);
        ids.push(
            q.enqueue(TransferSpec {
                source: Location::Local(f),
                destination: Location::Remote(ep, RemotePath::from(format!("{d}/f{i}"))),
                options: o,
                priority: 0,
            })
            .unwrap(),
        );
    }
    let (mut running, mut max_running, mut done) = (0usize, 0usize, 0usize);
    while done < 6 {
        if let QueueEvent::State { state, .. } =
            tokio::time::timeout(Duration::from_secs(60), ev.recv())
                .await
                .unwrap()
        {
            match state {
                TransferState::Running => {
                    running += 1;
                    max_running = max_running.max(running);
                }
                s if s.is_terminal() => {
                    running -= 1;
                    done += 1;
                    assert_eq!(s, TransferState::Completed);
                }
                _ => {}
            }
        }
    }
    assert_eq!(max_running, 2, "endpoint limit is 2");
    remove_all(&s, &d[..], 4).await.unwrap();
}

/// Review 2, item 9: the identity of a session opened on a connection includes the host key's
/// fingerprint (partial files are only continued against the same server key); a caller's own
/// identity is kept as given.
#[tokio::test(flavor = "multi_thread")]
async fn item9_the_session_identity_includes_the_host_key_fingerprint() {
    let fx = fx!();
    let c = conn_on(fx, fx.modern()).await;
    let fp = c
        .host_key_fingerprint()
        .expect("a fingerprint after an accepted host key")
        .to_string();
    assert!(fp.starts_with("SHA256:"), "{fp}");
    let s = SftpClient::open(&c, SftpOptions::default()).await.unwrap();
    assert_eq!(s.identity(), format!("{} {fp}", c.peer()));
    let own = SftpClient::open(
        &c,
        SftpOptions {
            identity: Some("mine".into()),
            ..SftpOptions::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(own.identity(), "mine");
}
