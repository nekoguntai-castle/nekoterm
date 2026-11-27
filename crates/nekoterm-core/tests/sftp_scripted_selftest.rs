#![cfg(feature = "ssh")]
//! The scripted SFTP server works: the other scripted tests rely on it.

mod common;
use common::scripted_sftp::*;
use nekoterm_core::ssh::sftp::*;
use std::time::Duration;

#[tokio::test]
async fn list_read_write_rename_readlink() {
    let mem = Mem::new();
    mem.file("/d/a.txt", b"hello".to_vec(), 0o644, 100);
    mem.dir("/d/sub");
    mem.symlink("/d/l", "a.txt");
    let (c, srv) = serve(
        &mem,
        ServerCfg {
            readdir_batch: 2,
            ..ServerCfg::default()
        },
        pass_all,
    )
    .await;
    let mut names: Vec<String> = c
        .list_dir("/d")
        .await
        .unwrap()
        .iter()
        .map(|e| e.name.display().to_string())
        .collect();
    names.sort();
    assert_eq!(names, ["a.txt", "l", "sub"]);
    assert!(srv.count(READDIR) >= 2);
    let f = c.open_read("/d/a.txt").await.unwrap();
    assert_eq!(&f.read_at(0, 100).await.unwrap()[..], b"hello");
    assert!(f.read_at(5, 10).await.unwrap().is_empty());
    f.close().await.unwrap();
    assert_eq!(srv.open_handles(), 0);
    assert_eq!(srv.reads_for("/d/a.txt"), 2);
    let w = c
        .open_file(
            "/d/new.part",
            OpenFlags::WRITE
                .or(OpenFlags::CREATE)
                .or(OpenFlags::TRUNCATE),
            &Attrs::default(),
        )
        .await
        .unwrap();
    w.write_at(0, b"abc").await.unwrap();
    w.close().await.unwrap();
    c.rename("/d/new.part", "/d/new", false).await.unwrap();
    assert_eq!(mem.read("/d/new").unwrap(), b"abc");
    assert!(!mem.exists("/d/new.part"));
    assert_eq!(c.readlink("/d/l").await.unwrap().as_bytes(), b"a.txt");
    assert!(c.stat("/d/l").await.unwrap().is_file());
    assert!(c.lstat("/d/l").await.unwrap().is_symlink());
    c.mkdir("/d/m", Some(0o700)).await.unwrap();
    assert_eq!(mem.mode("/d/m"), Some(0o700));
}

#[tokio::test]
async fn park_release_and_kill() {
    let mem = Mem::new();
    mem.file("/f", b"x".to_vec(), 0o644, 0);
    let (c, srv) = serve(&mem, ServerCfg::default(), |r: &Req| {
        if r.ty == LSTAT {
            Hook::Park("l".into())
        } else {
            Hook::Pass
        }
    })
    .await;
    let c2 = c.clone();
    let t = tokio::spawn(async move { c2.lstat("/f").await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!t.is_finished());
    assert!(srv.is_parked("l"));
    srv.release("l");
    assert!(t.await.unwrap().is_ok());
    srv.kill();
    let r = tokio::time::timeout(Duration::from_secs(5), c.stat("/f"))
        .await
        .expect("no hang");
    assert!(matches!(r, Err(e) if e.is_transient()));
}
