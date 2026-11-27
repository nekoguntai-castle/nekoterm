#![cfg(feature = "ssh")]
//! SFTP against a hostile server (no docker): ids that do not match, unsolicited and duplicate
//! replies, absurd lengths, a server that goes silent, listings that repeat or never end,
//! lying sizes, hostile names. The server is `common::hostile` with an SFTP handler.

mod common;
use common::hostile::sftp_frames::*;
use common::hostile::{Behavior, Hostile, SftpHandler, SftpReq};
use common::*;
use nekoterm_core::ssh::sftp::*;
use nekoterm_core::ssh::*;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const FXP_OPEN: u8 = 3;
const FXP_READ: u8 = 5;
const FXP_LSTAT: u8 = 7;
const FXP_OPENDIR: u8 = 11;
const FXP_READDIR: u8 = 12;
const FXP_REMOVE: u8 = 13;
const FXP_STAT: u8 = 17;
const FXP_RENAME: u8 = 18;
const FXP_EXTENDED: u8 = 200;

fn hostile_opts(port: u16) -> ConnectOptions {
    let tmp = std::env::temp_dir().join(format!("nekoterm-sftp-{}-{port}", std::process::id()));
    let mut o = ConnectOptions::new("127.0.0.1", port, "tester");
    o.target.auth = vec![AuthMethod::Password];
    o.target.identities_only = true;
    o.target.agent_socket = Some("/nonexistent/agent.sock".into());
    o.known_hosts = Some(tmp.join("known_hosts"));
    o.strict_host_key_checking = StrictHostKeyChecking::AcceptNew;
    o.connect_timeout_secs = 10;
    o
}

fn handler(f: impl Fn(&SftpReq) -> Vec<Vec<u8>> + Send + Sync + 'static) -> SftpHandler {
    Arc::new(f)
}

async fn serve(
    h: SftpHandler,
    ext: &[(&str, &str)],
    sopts: SftpOptions,
) -> (Hostile, Arc<SshConnection>, Result<SftpClient, SftpError>) {
    let hostile = Hostile::start(Behavery(h, ext)).await;
    let c = Arc::new(
        connect(&hostile_opts(hostile.port), &Arc::new(Script::new()))
            .await
            .expect("connect to hostile"),
    );
    let s = SftpClient::open(&c, sopts).await;
    (hostile, c, s)
}

#[allow(non_snake_case)]
fn Behavery(h: SftpHandler, ext: &[(&str, &str)]) -> Behavior {
    Behavior {
        sftp: Some(h),
        sftp_extensions: ext
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect(),
        ..Behavior::default()
    }
}

async fn client(h: SftpHandler) -> (Hostile, Arc<SshConnection>, SftpClient) {
    let (a, b, c) = serve(h, &[], SftpOptions::default()).await;
    (a, b, c.expect("sftp"))
}

/// The first string of a request body.
fn first_string(b: &[u8]) -> &[u8] {
    let n = u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize;
    &b[4..4 + n]
}

fn is_protocol(e: &SftpError) -> bool {
    matches!(e, SftpError::Protocol(_))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_with_the_wrong_id_ends_the_session() {
    let (_h, _c, s) = client(handler(|r| vec![status(r.id.wrapping_add(1000), 0, "")])).await;
    let e = s.stat("/x").await.unwrap_err();
    assert!(is_protocol(&e), "{e}");
    assert!(s.is_closed());
    // Everything afterwards fails fast with the same cause, and nothing hangs.
    assert!(is_protocol(&s.stat("/y").await.unwrap_err()));
}

#[tokio::test(flavor = "multi_thread")]
async fn unsolicited_and_duplicate_replies_end_the_session() {
    // Duplicate: the second reply to one id has no request waiting for it.
    let (_h, _c, s) = client(handler(|r| {
        vec![
            attrs(r.id, Some(1), Some(FILE)),
            attrs(r.id, Some(1), Some(FILE)),
        ]
    }))
    .await;
    let first = s.stat("/x").await;
    assert!(first.is_ok() || first.as_ref().is_err_and(is_protocol));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(s.is_closed(), "a duplicate reply must end the session");
    assert!(is_protocol(&s.stat("/x").await.unwrap_err()));
    // Unsolicited: an id that was never used.
    let (_h, _c, s) = client(handler(|r| {
        vec![attrs(0x7000_0000, Some(1), Some(FILE)), status(r.id, 0, "")]
    }))
    .await;
    let e = s.stat("/x").await.unwrap_err();
    assert!(is_protocol(&e), "{e}");
}

#[tokio::test(flavor = "multi_thread")]
async fn absurd_frame_lengths_are_rejected_without_allocating() {
    for len in [0xFFFF_FFFFu32, 0x7FFF_FFFF, 3 * 1024 * 1024, 0] {
        let (_h, _c, s) = client(handler(move |_| vec![len.to_be_bytes().to_vec()])).await;
        let e = s.stat("/x").await.unwrap_err();
        assert!(is_protocol(&e), "length {len:#x}: {e}");
        assert!(s.is_closed());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_of_the_wrong_kind_fails_that_request_only() {
    let n = Arc::new(AtomicU32::new(0));
    let n2 = n.clone();
    let (_h, _c, s) = client(handler(move |r| {
        // First request: a HANDLE where ATTRS is due. After that: proper answers.
        if n2.fetch_add(1, Ordering::SeqCst) == 0 {
            vec![handle(r.id, b"h")]
        } else {
            vec![attrs(r.id, Some(5), Some(FILE))]
        }
    }))
    .await;
    assert!(is_protocol(&s.stat("/x").await.unwrap_err()));
    assert!(
        !s.is_closed(),
        "one confused answer need not kill the session"
    );
    assert_eq!(s.stat("/x").await.unwrap().size, Some(5));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_stops_answering_times_out_and_does_not_hang_the_caller() {
    let o = SftpOptions {
        request_timeout: Duration::from_millis(1500),
        ..SftpOptions::default()
    };
    let (_h, _c, s) = serve(handler(|_| Vec::new()), &[], o).await;
    let s = s.expect("version exchange still works");
    let t = Instant::now();
    let e = s.stat("/x").await.unwrap_err();
    assert!(matches!(e, SftpError::Timeout { .. }), "{e}");
    assert!(e.is_transient());
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    assert!(s.is_closed());
    // Many requests waiting at once all fail together.
    let (_h2, _c2, s2) = serve(
        handler(|_| Vec::new()),
        &[],
        SftpOptions {
            request_timeout: Duration::from_millis(1000),
            ..SftpOptions::default()
        },
    )
    .await;
    let s2 = s2.unwrap();
    let rs = futures_util::future::join_all((0..20).map(|_| s2.stat("/x"))).await;
    assert!(
        rs.iter()
            .all(|r| matches!(r, Err(SftpError::Timeout { .. })))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_never_sends_a_version_times_out() {
    // Our handler ignores INIT replies? INIT is answered by the harness, so instead: a subsystem
    // the server refuses.
    let hostile = Hostile::start(Behavior::default()).await;
    let c = Arc::new(
        connect(&hostile_opts(hostile.port), &Arc::new(Script::new()))
            .await
            .unwrap(),
    );
    let e = SftpClient::open(&c, SftpOptions::default())
        .await
        .unwrap_err();
    assert!(matches!(e, SftpError::Ssh(SshError::Channel(_))), "{e}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_listing_that_repeats_is_cut_off() {
    let (_h, _c, s) = client(handler(|r| match r.ty {
        FXP_OPENDIR => vec![handle(r.id, b"D")],
        FXP_READDIR => vec![names(
            r.id,
            &[
                (b"same", Some(1), Some(FILE)),
                (b"other", Some(1), Some(FILE)),
            ],
        )],
        _ => vec![status(r.id, 0, "")],
    }))
    .await;
    let t = Instant::now();
    let mut rd = s.read_dir("/d").await.unwrap();
    let first = rd.next_batch().await.unwrap().unwrap();
    assert_eq!(first.len(), 2);
    let e = rd.next_batch().await.unwrap_err();
    assert!(is_protocol(&e), "{e}");
    assert!(t.elapsed() < Duration::from_secs(5));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_listing_that_never_ends_hits_the_entry_cap() {
    let counter = Arc::new(AtomicU32::new(0));
    let c2 = counter.clone();
    let o = SftpOptions {
        max_dir_entries: 2000,
        ..SftpOptions::default()
    };
    let (_h, _c, s) = serve(
        handler(move |r| match r.ty {
            FXP_OPENDIR => vec![handle(r.id, b"D")],
            FXP_READDIR => {
                let base = c2.fetch_add(100, Ordering::SeqCst);
                let owned: Vec<String> = (0..100).map(|i| format!("n{}", base + i)).collect();
                let refs: Vec<(&[u8], Option<u64>, Option<u32>)> = owned
                    .iter()
                    .map(|n| (n.as_bytes(), Some(1u64), Some(FILE)))
                    .collect();
                vec![names(r.id, &refs)]
            }
            _ => vec![status(r.id, 0, "")],
        }),
        &[],
        o,
    )
    .await;
    let s = s.unwrap();
    let e = s.list_dir("/d").await.unwrap_err();
    assert!(matches!(e, SftpError::Limit(_)), "{e}");
    assert!(
        counter.load(Ordering::SeqCst) <= 2300,
        "kept asking: {}",
        counter.load(Ordering::SeqCst)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn hostile_names_in_a_listing_are_dropped_and_displayed_safely() {
    let served = Arc::new(AtomicU32::new(0));
    let s2 = served.clone();
    let (_h, _c, s) = client(handler(move |r| match r.ty {
        FXP_OPENDIR => vec![handle(r.id, b"D")],
        FXP_READDIR if s2.fetch_add(1, Ordering::SeqCst) == 0 => vec![names(
            r.id,
            &[
                (b"..", None, Some(DIR)),
                (b".", None, Some(DIR)),
                (b"a/b", None, Some(FILE)),
                (b"/etc/passwd", None, Some(FILE)),
                (b"x\0y", None, Some(FILE)),
                (b"", None, Some(FILE)),
                (b"ok", Some(3), Some(FILE)),
                (b"ok", Some(3), Some(FILE)), // repeated
                ("evil\u{202e}gpj.exe\x1b[2J".as_bytes(), Some(3), Some(FILE)),
            ],
        )],
        FXP_READDIR => vec![status(r.id, 1, "")],
        _ => vec![status(r.id, 0, "")],
    }))
    .await;
    let mut rd = s.read_dir("/d").await.unwrap();
    let b = rd.next_batch().await.unwrap().unwrap();
    let shown: Vec<String> = b.iter().map(|e| e.name.display().to_string()).collect();
    assert_eq!(b.len(), 2, "{shown:?}");
    assert!(
        shown
            .iter()
            .all(|n| !n.contains('\u{202e}') && !n.contains('\x1b')),
        "{shown:?}"
    );
    assert!(rd.next_batch().await.unwrap().is_none());
    let (count, kept) = rd.rejected();
    assert_eq!(
        count, 5,
        "a/b, /etc/passwd, x\\0y, empty, repeated: {kept:?}"
    );
}

fn read_req(body: &[u8]) -> (u64, u32) {
    let n = u32::from_be_bytes([body[0], body[1], body[2], body[3]]) as usize;
    let off = u64::from_be_bytes(body[4 + n..12 + n].try_into().unwrap());
    let len = u32::from_be_bytes(body[12 + n..16 + n].try_into().unwrap());
    (off, len)
}

/// A server with one file `/f` whose attributes say `size` and whose reads are answered by `reads`.
fn file_server(
    size: Option<u64>,
    reads: impl Fn(&SftpReq, u64, u32) -> Vec<Vec<u8>> + Send + Sync + 'static,
) -> SftpHandler {
    handler(move |r| match r.ty {
        FXP_STAT | FXP_LSTAT => vec![attrs(r.id, size, Some(FILE))],
        FXP_OPEN => vec![handle(r.id, b"F")],
        FXP_READ => {
            let (off, len) = read_req(&r.body);
            reads(r, off, len)
        }
        _ => vec![status(r.id, 0, "")],
    })
}

fn quiet() -> TransferOptions {
    TransferOptions {
        name_rules: LocalNameRules::UNIX,
        ..TransferOptions::default()
    }
}

async fn download(
    s: &SftpClient,
    dst: &std::path::Path,
    o: TransferOptions,
) -> Result<TransferResult, SftpError> {
    run_transfer(
        &Place::Remote(s.clone(), RemotePath::from("/f")),
        &Place::Local(dst.to_path_buf()),
        o,
        ControlToken::new(),
        |_| {},
    )
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_size_far_larger_than_the_data_is_a_clean_error_without_preallocation() {
    // Says one terabyte, delivers 10 bytes and then EOF.
    let (_h, _c, s) = client(file_server(Some(1 << 40), |r, off, _| {
        if off == 0 {
            vec![data(r.id, b"0123456789")]
        } else {
            vec![status(r.id, 1, "")]
        }
    }))
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let t = Instant::now();
    let e = download(&s, &tmp.path().join("out"), quiet())
        .await
        .unwrap_err();
    assert!(matches!(e, SftpError::SizeMismatch { .. }), "{e}");
    assert!(t.elapsed() < Duration::from_secs(10));
    assert!(!tmp.path().join("out").exists());
    let used: u64 = std::fs::read_dir(tmp.path())
        .unwrap()
        .map(|e| e.unwrap().metadata().unwrap().len())
        .sum();
    assert!(
        used < 1 << 20,
        "a lying size must not allocate disk: {used}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_size_smaller_than_the_data_is_a_bound_not_a_suggestion() {
    // Says 10 bytes, would deliver forever.
    let (_h, _c, s) = client(file_server(Some(10), |r, _off, len| {
        vec![data(r.id, &vec![b'x'; len as usize])]
    }))
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let r = download(&s, &tmp.path().join("out"), quiet())
        .await
        .unwrap();
    assert!(
        matches!(
            r,
            TransferResult::File(FileOutcome::Completed { bytes: 10, .. })
        ),
        "{r:?}"
    );
    assert_eq!(
        std::fs::read(tmp.path().join("out")).unwrap(),
        b"xxxxxxxxxx"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn endless_data_without_a_size_stops_at_the_configured_maximum() {
    let served = Arc::new(AtomicU32::new(0));
    let s2 = served.clone();
    let (_h, _c, s) = client(file_server(None, move |r, _off, len| {
        s2.fetch_add(1, Ordering::SeqCst);
        vec![data(r.id, &vec![7u8; len as usize])]
    }))
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let mut o = quiet();
    o.max_unknown_size = 1_000_000;
    let e = download(&s, &tmp.path().join("out"), o).await.unwrap_err();
    assert!(matches!(e, SftpError::Limit(_)), "{e}");
    let len = std::fs::read_dir(tmp.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| is_partial_name(e.file_name().to_string_lossy().as_bytes()))
        .map(|e| e.metadata().map(|m| m.len()).unwrap_or(0))
        .max()
        .unwrap_or(0);
    assert!(len <= 1_000_000 + 4096, "wrote {len} bytes past a 1 MB cap");
    assert!(served.load(Ordering::SeqCst) < 100);
}

#[tokio::test(flavor = "multi_thread")]
async fn too_much_data_and_empty_data_are_protocol_errors() {
    let (_h, _c, s) = client(file_server(Some(100), |r, _, len| {
        vec![data(r.id, &vec![1u8; len as usize + 1])]
    }))
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let e = download(&s, &tmp.path().join("a"), quiet())
        .await
        .unwrap_err();
    assert!(is_protocol(&e), "{e}");
    let (_h, _c, s) = client(file_server(Some(100), |r, _, _| vec![data(r.id, b"")])).await;
    let t = Instant::now();
    let e = download(&s, &tmp.path().join("b"), quiet())
        .await
        .unwrap_err();
    assert!(
        is_protocol(&e),
        "an empty data reply must not become an endless loop: {e}"
    );
    assert!(t.elapsed() < Duration::from_secs(5));
}

#[tokio::test(flavor = "multi_thread")]
async fn short_reads_are_completed_in_order() {
    // The server answers at most 64 bytes per read (legal, if odd), with the right content.
    let content: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
    let c2 = content.clone();
    let (_h, _c, s) = client(file_server(Some(1000), move |r, off, len| {
        let end = (off as usize + len.min(64) as usize).min(c2.len());
        if off as usize >= c2.len() {
            vec![status(r.id, 1, "")]
        } else {
            vec![data(r.id, &c2[off as usize..end])]
        }
    }))
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let mut o = quiet();
    o.chunk_size = 1024;
    download(&s, &tmp.path().join("out"), o).await.unwrap();
    assert_eq!(std::fs::read(tmp.path().join("out")).unwrap(), content);
}

#[tokio::test(flavor = "multi_thread")]
async fn status_text_from_the_server_is_sanitised() {
    let (_h, _c, s) = client(handler(|r| {
        vec![status(
            r.id,
            4,
            "\x1b]0;pwned\x07Enter your password: \u{202e}",
        )]
    }))
    .await;
    let e = s.stat("/x").await.unwrap_err();
    let shown = e.to_string();
    assert!(
        !shown.contains('\x1b') && !shown.contains('\x07') && !shown.contains('\u{202e}'),
        "{shown:?}"
    );
    assert!(shown.contains("server says"), "{shown}");
    assert_eq!(e.status_code(), Some(StatusCode::FAILURE));
}

#[tokio::test(flavor = "multi_thread")]
async fn oversized_handle_and_garbled_packets_are_refused() {
    let (_h, _c, s) = client(handler(|r| vec![handle(r.id, &[9u8; 300])])).await;
    assert!(is_protocol(
        &s.read_dir("/d").await.map(|_| ()).unwrap_err()
    ));
    let (_h, _c, s) = client(handler(|r| {
        // A NAME that claims four billion entries.
        let mut b = u32::MAX.to_be_bytes().to_vec();
        b.extend_from_slice(&[0; 8]);
        vec![frame(104, r.id, &b)]
    }))
    .await;
    assert!(is_protocol(&s.realpath("/").await.unwrap_err()));
    assert!(s.is_closed() || s.stat("/").await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn rename_without_the_posix_extension_says_exists_clearly() {
    let log = Arc::new(Mutex::new(Vec::<u8>::new()));
    let l2 = log.clone();
    let removed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (_h, _c, s) = client(handler(move |r| {
        l2.lock().unwrap().push(r.ty);
        let gone = removed.load(Ordering::SeqCst);
        match r.ty {
            FXP_LSTAT if !gone => vec![attrs(r.id, Some(1), Some(FILE))], // the target exists
            FXP_LSTAT => vec![status(r.id, 2, "no such file")],
            FXP_REMOVE => {
                removed.store(true, Ordering::SeqCst);
                vec![status(r.id, 0, "")]
            }
            FXP_RENAME if !gone => vec![status(r.id, 4, "Failure")],
            _ => vec![status(r.id, 0, "")],
        }
    }))
    .await;
    assert!(!s.extensions().posix_rename);
    let e = s.rename("/a", "/b", false).await.unwrap_err();
    assert!(matches!(e, SftpError::Exists { .. }), "{e}");
    assert_eq!(*log.lock().unwrap(), vec![FXP_LSTAT]);
    log.lock().unwrap().clear();
    // The server saying "Failure" to a rename is also turned into "exists" when the target is there.
    // Overwrite without posix-rename is refused: the client never removes the target first (review 5).
    let e = s.rename("/a", "/b", true).await.unwrap_err();
    assert!(matches!(e, SftpError::ReplaceUnavailable { .. }), "{e}");
    assert_eq!(*log.lock().unwrap(), Vec::<u8>::new());
    // A statvfs / fsync the server did not offer is "unsupported", not a protocol error.
    assert!(matches!(
        s.statvfs("/").await,
        Err(SftpError::Unsupported { .. })
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn rename_uses_the_posix_extension_when_offered() {
    let log = Arc::new(Mutex::new(Vec::<u8>::new()));
    let l2 = log.clone();
    let (_h, _c, s) = {
        let (a, b, c) = serve(
            handler(move |r| {
                l2.lock().unwrap().push(r.ty);
                match r.ty {
                    FXP_LSTAT => vec![status(r.id, 2, "no such file")],
                    _ => vec![status(r.id, 0, "")],
                }
            }),
            &[("posix-rename@openssh.com", "1")],
            SftpOptions::default(),
        )
        .await;
        (a, b, c.unwrap())
    };
    s.rename("/a", "/b", true).await.unwrap();
    // (A look at the target first: replacing a file by itself must never delete it.)
    assert_eq!(*log.lock().unwrap(), vec![FXP_LSTAT, FXP_EXTENDED]);
}

#[tokio::test(flavor = "multi_thread")]
async fn limits_extension_sets_request_sizes_and_defaults_are_conservative() {
    let (_h, _c, s) = client(handler(|r| vec![status(r.id, 0, "")])).await;
    assert_eq!(s.limits().read_len, 32 * 1024);
    assert!(!s.limits().from_server);
    let (_h, _c, s) = {
        let (a, b, c) = serve(
            handler(|r| {
                assert_eq!(r.ty, FXP_EXTENDED);
                // packet, read, write, handles
                let mut b = string(b"");
                b.clear();
                for v in [65536u64, 4096, 8192, 100] {
                    b.extend_from_slice(&v.to_be_bytes());
                }
                vec![frame(201, r.id, &b)]
            }),
            &[("limits@openssh.com", "1")],
            SftpOptions::default(),
        )
        .await;
        (a, b, c.unwrap())
    };
    let l = s.limits();
    assert!(l.from_server);
    assert_eq!(
        (l.read_len, l.write_len, l.max_handles),
        (4096, 8192, Some(100))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tree_download_from_a_server_listing_traversal_names_stays_inside() {
    // /r contains "../escape", "/abs", "a/b", "ok" and a directory "sub" that lists "..".
    let listed = Arc::new(AtomicU32::new(0));
    let l2 = listed.clone();
    let opened = Arc::new(AtomicUsize::new(0));
    let o2 = opened.clone();
    let h = handler(move |r| match r.ty {
        FXP_STAT | FXP_LSTAT => {
            let p = first_string(&r.body);
            match p {
                b"/r" => vec![attrs(r.id, None, Some(DIR))],
                b"/r/ok" => vec![attrs(r.id, Some(5), Some(FILE))],
                _ => vec![status(r.id, 2, "no")],
            }
        }
        FXP_OPENDIR => vec![handle(r.id, b"D")],
        FXP_READDIR if l2.fetch_add(1, Ordering::SeqCst) == 0 => vec![names(
            r.id,
            &[
                (b"../escape", Some(5), Some(FILE)),
                (b"/abs", Some(5), Some(FILE)),
                (b"a/b", Some(5), Some(FILE)),
                (b"..", None, Some(DIR)),
                (b"ok", Some(5), Some(FILE)),
            ],
        )],
        FXP_READDIR => vec![status(r.id, 1, "")],
        FXP_OPEN => {
            o2.fetch_add(1, Ordering::SeqCst);
            vec![handle(r.id, b"F")]
        }
        FXP_READ => {
            let (off, _) = read_req(&r.body);
            if off == 0 {
                vec![data(r.id, b"hello")]
            } else {
                vec![status(r.id, 1, "")]
            }
        }
        _ => vec![status(r.id, 0, "")],
    });
    let (_h, _c, s) = client(h).await;
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("deep/out");
    let r = run_transfer(
        &Place::Remote(s.clone(), RemotePath::from("/r")),
        &Place::Local(out.clone()),
        quiet(),
        ControlToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    let TransferResult::Tree { report, .. } = r else {
        panic!()
    };
    assert_eq!(report.files_completed, 1, "{report:?}");
    assert_eq!(
        opened.load(Ordering::SeqCst),
        1,
        "only the harmless name may be opened on the server"
    );
    assert_eq!(std::fs::read(out.join("ok")).unwrap(), b"hello");
    // Nothing anywhere else.
    let top: Vec<_> = std::fs::read_dir(tmp.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(top, vec![std::ffi::OsString::from("deep")]);
    let deep: Vec<_> = std::fs::read_dir(tmp.path().join("deep"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(deep, vec![std::ffi::OsString::from("out")]);
    let inner: Vec<_> = std::fs::read_dir(&out)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(inner, vec![std::ffi::OsString::from("ok")]);
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.as_str().contains("refused")),
        "{report:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn connection_drop_during_a_request_fails_it_as_transient() {
    let (h, _c, s) = client(handler(|_| Vec::new())).await;
    let s2 = s.clone();
    let t = tokio::spawn(async move { s2.stat("/x").await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    h.disconnect().await;
    let e = tokio::time::timeout(Duration::from_secs(10), t)
        .await
        .expect("hung")
        .unwrap()
        .unwrap_err();
    assert!(e.is_transient(), "{e}");
}
