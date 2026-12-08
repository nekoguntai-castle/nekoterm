//! Regression tests for the independent review of the SFTP engine: hostile servers (scripted,
//! in memory, no docker) and the state-machine corners of trees and the queue. Each test names
//! the finding it guards.

use super::common;
use common::scripted_sftp::*;
use futures_util::future::BoxFuture;
use nekoterm_core::ssh::sftp::*;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

// ---- helpers -----------------------------------------------------------------------------------

fn opts() -> TransferOptions {
    TransferOptions {
        name_rules: LocalNameRules::UNIX,
        progress_interval: Duration::from_millis(10),
        ..TransferOptions::default()
    }
}

fn remote(c: &SftpClient, p: &str) -> Place {
    Place::Remote(c.clone(), p.into())
}

fn local(p: &Path) -> Place {
    Place::Local(p.to_path_buf())
}

async fn run(src: &Place, dst: &Place, o: TransferOptions) -> Result<TransferResult, SftpError> {
    tokio::time::timeout(
        Duration::from_secs(60),
        run_transfer(src, dst, o, ControlToken::new(), |_| {}),
    )
    .await
    .expect("transfer hung")
}

fn partials(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    rd.filter_map(|e| e.ok())
        .filter(|e| is_partial_name(e.file_name().to_string_lossy().as_bytes()))
        .map(|e| e.path())
        .collect()
}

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

fn mode_of(p: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777
}

fn report(r: &TransferResult) -> &TreeReport {
    match r {
        TransferResult::Tree { report, .. } => report,
        o => panic!("not a tree result: {o:?}"),
    }
}

/// A handle that a hook can use before `serve` has returned it.
type Late = Arc<OnceLock<ServerHandle>>;

async fn wait_state(
    ev: &QueueEvents,
    id: TransferId,
    want: impl Fn(&TransferState) -> bool,
    secs: u64,
) -> TransferState {
    loop {
        match tokio::time::timeout(Duration::from_secs(secs), ev.recv()).await {
            Ok(QueueEvent::State { id: i, state, .. }) if i == id && want(&state) => return state,
            Ok(_) => {}
            Err(_) => panic!("timed out waiting for a state of {id:?}"),
        }
    }
}

fn spec_local(src: &Path, dst: &Path) -> TransferSpec {
    TransferSpec {
        source: Location::Local(src.into()),
        destination: Location::Local(dst.into()),
        options: opts(),
        priority: 0,
    }
}

// ---- finding 2: x and x.nekopart -------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn finding2_x_and_x_nekopart_in_one_tree_both_arrive() {
    for conc in [1usize, 4] {
        // A tree from a server, and a tree from the local disk.
        let mem = Mem::new();
        let tmp = tempfile::tempdir().unwrap();
        let lsrc = tmp.path().join("lsrc");
        std::fs::create_dir_all(&lsrc).unwrap();
        for i in 0..20 {
            let (real, other) = (
                format!("REAL-{i}").repeat(1000),
                format!("OTHER-{i}").repeat(1000),
            );
            mem.file(&format!("/src/n{i}"), real.clone(), 0o644, 5);
            mem.file(&format!("/src/n{i}.nekopart"), other.clone(), 0o644, 5);
            std::fs::write(lsrc.join(format!("n{i}")), &real).unwrap();
            std::fs::write(lsrc.join(format!("n{i}.nekopart")), &other).unwrap();
        }
        mem.file("/src/keep", b"from the server".to_vec(), 0o644, 5);
        std::fs::write(lsrc.join("keep"), b"from the server").unwrap();
        let (c, _h) = serve(
            &mem,
            ServerCfg {
                readdir_batch: 7,
                ..ServerCfg::default()
            },
            pass_all,
        )
        .await;
        for (name, src) in [("remote", remote(&c, "/src")), ("local", local(&lsrc))] {
            let dst = tmp.path().join(format!("dst-{name}-{conc}"));
            std::fs::create_dir_all(&dst).unwrap();
            // A file of the user's that happens to carry the old temporary name.
            std::fs::write(dst.join("keep.nekopart"), b"mine").unwrap();
            let mut o = opts();
            o.tree_concurrency = conc;
            let r = run(&src, &local(&dst), o).await.unwrap();
            assert_eq!(
                report(&r).failures_total,
                0,
                "{name}/{conc}: {:?}",
                report(&r).failures
            );
            for i in 0..20 {
                assert_eq!(
                    std::fs::read(dst.join(format!("n{i}"))).unwrap(),
                    format!("REAL-{i}").repeat(1000).into_bytes(),
                    "{name}/{conc} n{i}"
                );
                assert_eq!(
                    std::fs::read(dst.join(format!("n{i}.nekopart"))).unwrap(),
                    format!("OTHER-{i}").repeat(1000).into_bytes(),
                    "{name}/{conc} n{i}.nekopart"
                );
            }
            assert_eq!(std::fs::read(dst.join("keep")).unwrap(), b"from the server");
            assert_eq!(
                std::fs::read(dst.join("keep.nekopart")).unwrap(),
                b"mine",
                "a user's file was touched"
            );
            assert!(partials(&dst).is_empty(), "{:?}", partials(&dst));
        }
    }
}

/// A server that lists a name looking exactly like our temporary name for another file.
#[tokio::test(flavor = "multi_thread")]
async fn finding2_a_listed_name_equal_to_a_temporary_name_is_renamed_not_clobbered() {
    let mem = Mem::new();
    // First pass to learn the temporary name this source would get.
    mem.file("/src/doc", pat(400_000, 1), 0o644, 5);
    let tmp = tempfile::tempdir().unwrap();
    let (c, _h) = serve(
        &mem,
        ServerCfg {
            readdir_batch: 1,
            ..ServerCfg::default()
        },
        pass_all,
    )
    .await;
    let probe = tmp.path().join("probe");
    let mut o = opts();
    o.rate_limit = Some(200_000);
    let ctl = ControlToken::new();
    let (a, b, c2, o2) = (remote(&c, "/src"), local(&probe), ctl.clone(), o.clone());
    let t = tokio::spawn(async move { run_transfer(&a, &b, o2, c2, |_| {}).await });
    let mut temp_name = None;
    for _ in 0..200 {
        if let Some(p) = partials(&probe).pop() {
            temp_name = p.file_name().map(|n| n.to_string_lossy().into_owned());
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    ctl.cancel();
    let _ = t.await;
    let temp_name = temp_name.expect("a partial file appeared");
    // Now a source that has `doc` and, listed after it, a file of exactly that temporary name.
    let mem2 = Mem::new();
    mem2.file("/src/doc", pat(400_000, 1), 0o644, 5);
    mem2.file(&format!("/src/{temp_name}"), b"decoy".to_vec(), 0o644, 5);
    let (c2, _h2) = serve(
        &mem2,
        ServerCfg {
            readdir_batch: 1,
            ..ServerCfg::default()
        },
        pass_all,
    )
    .await;
    let dst = tmp.path().join("dst");
    let r = run(&remote(&c2, "/src"), &local(&dst), opts())
        .await
        .unwrap();
    assert_eq!(report(&r).failures_total, 0, "{:?}", report(&r).failures);
    assert_eq!(std::fs::read(dst.join("doc")).unwrap(), pat(400_000, 1));
    let decoys: Vec<_> = std::fs::read_dir(&dst)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| std::fs::read(e.path()).is_ok_and(|b| b == b"decoy"))
        .collect();
    assert_eq!(
        decoys.len(),
        1,
        "the decoy file must arrive once, under some name"
    );
}

// ---- finding 1: the CopyLink race --------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn finding1_copylink_race_cannot_chmod_a_victim_or_swap_in_a_link() {
    let tmp = tempfile::tempdir().unwrap();
    let victim = tmp.path().join("victim");
    std::fs::write(&victim, b"precious").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let mem = Mem::new();
    let big = pat(3_000_000, 7);
    mem.file("/src/x", big.clone(), 0o777, 100);
    mem.symlink("/src/x.nekopart", victim.to_str().unwrap());
    let late: Late = Arc::new(OnceLock::new());
    let l2 = late.clone();
    let readdirs = Arc::new(AtomicUsize::new(0));
    let rd = readdirs.clone();
    let (c, h) = serve(
        &mem,
        ServerCfg {
            readdir_batch: 1,
            latency: Duration::from_millis(3),
            ..ServerCfg::default()
        },
        move |r: &Req| {
            if r.ty == READDIR && rd.fetch_add(1, Ordering::SeqCst) == 1 {
                // The second listing (the symlink) is held back until the file is being read.
                return Hook::Park("late".into());
            }
            if r.is_read_of("/src/x")
                && let Some(h) = l2.get()
            {
                h.release("late");
            }
            Hook::Pass
        },
    )
    .await;
    late.set(h).ok();
    let dst = tmp.path().join("dst");
    let mut o = opts();
    o.symlinks = SymlinkPolicy::CopyLink;
    o.conflict = ConflictPolicy::Overwrite;
    o.exact_permissions = true;
    let r = run(&remote(&c, "/src"), &local(&dst), o).await.unwrap();
    assert_eq!(report(&r).failures_total, 0, "{:?}", report(&r).failures);
    assert_eq!(
        mode_of(&victim),
        0o600,
        "a file outside the destination was chmod-ed"
    );
    assert_eq!(std::fs::read(&victim).unwrap(), b"precious");
    assert!(
        std::fs::symlink_metadata(dst.join("x"))
            .unwrap()
            .file_type()
            .is_file(),
        "the downloaded file was replaced by a link"
    );
    assert_eq!(std::fs::read(dst.join("x")).unwrap(), big);
    assert!(
        std::fs::symlink_metadata(dst.join("x.nekopart"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(partials(&dst).is_empty());
}

// ---- finding 5: modes ---------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn finding5_applied_modes_follow_the_umask_and_drop_special_bits() {
    // The umask is process-wide and other tests (and the developer's shell) own it: read it and
    // expect what it gives instead of setting it.
    let um = nekoterm_core::platform::umask();
    let mem = Mem::new();
    mem.file("/src/d/f", b"data".to_vec(), 0o4777, 5);
    mem.file("/src/g", b"data".to_vec(), 0o2755, 5);
    mem.file("/src/t", b"data".to_vec(), 0o1777, 5);
    let (c, _h) = serve(&mem, ServerCfg::default(), pass_all).await;
    c.chmod("/src/d", 0o777).await.unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("masked");
    run(&remote(&c, "/src"), &local(&dst), opts())
        .await
        .unwrap();
    // Under a umask that takes no group or other write (000, for example) code that ignores
    // the umask gives the same modes, so the masked check proves nothing there.
    if um & 0o022 == 0 {
        assert!(
            std::env::var_os("CI").is_none(),
            "umask {um:03o} takes no group or other write; CI must run this check under a \
             umask that does (such as 022)"
        );
        eprintln!(
            "skip: umask {um:03o} takes no group or other write, so the masked-mode check \
             needs another umask (such as 022)"
        );
    } else {
        assert_eq!(mode_of(&dst.join("d")), 0o777 & !um, "directory");
        assert_eq!(mode_of(&dst.join("d/f")), 0o777 & !um, "setuid file");
        assert_eq!(mode_of(&dst.join("g")), 0o755 & !um);
        assert_eq!(mode_of(&dst.join("t")), 0o777 & !um);
    }
    // Opt in to the exact bits: still no setuid, setgid or sticky.
    let exact = tmp.path().join("exact");
    let mut o = opts();
    o.exact_permissions = true;
    run(&remote(&c, "/src"), &local(&exact), o).await.unwrap();
    assert_eq!(mode_of(&exact.join("d/f")), 0o777);
    assert_eq!(mode_of(&exact.join("g")), 0o755);
    assert_eq!(mode_of(&exact.join("t")), 0o777);
    // Sent to a server: group/other write is dropped unless asked for.
    let up = Mem::new();
    let (cu, _hu) = serve(&up, ServerCfg::default(), pass_all).await;
    let f = tmp.path().join("up");
    std::fs::write(&f, b"x").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o666)).unwrap();
    }
    run(&local(&f), &remote(&cu, "/up"), opts()).await.unwrap();
    assert_eq!(up.mode("/up"), Some(0o644));
    let mut o = opts();
    o.exact_permissions = true;
    run(&local(&f), &remote(&cu, "/up2"), o).await.unwrap();
    assert_eq!(up.mode("/up2"), Some(0o666));
}

// ---- finding 6: listings of nothing but invalid names ------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn finding6_a_tree_walk_ends_when_every_listed_name_is_invalid() {
    let mem = Mem::new();
    mem.dir("/src");
    let n = Arc::new(AtomicU32::new(0));
    let n2 = n.clone();
    let (c, h) = serve(&mem, ServerCfg::default(), move |r: &Req| {
        if r.ty == READDIR {
            let i = n2.fetch_add(1, Ordering::SeqCst);
            // A new invalid name every time: never a repeat, never a valid entry.
            let bad = format!("a/{i}");
            return Hook::Reply(vec![names(r.id, &[(bad.as_bytes(), 0o100644, Some(1))])]);
        }
        Hook::Pass
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let t0 = std::time::Instant::now();
    let r = tokio::time::timeout(
        Duration::from_secs(20),
        run_transfer(
            &remote(&c, "/src"),
            &local(&tmp.path().join("d")),
            opts(),
            ControlToken::new(),
            |_| {},
        ),
    )
    .await;
    assert!(
        r.is_ok(),
        "the walk never ended ({} READDIRs)",
        h.count(READDIR)
    );
    assert!(t0.elapsed() < Duration::from_secs(15));
    assert!(h.count(READDIR) < 100_000, "{} READDIRs", h.count(READDIR));
    match r.unwrap() {
        Ok(TransferResult::Tree { report, .. }) => assert!(report.failures_total > 0),
        Err(_) => {}
        other => panic!("{other:?}"),
    }
}

// ---- findings 3 and 4: trees that hang -----------------------------------------------------------------

fn big_tree(mem: &Mem, files: usize) {
    for i in 0..files {
        mem.file(&format!("/src/f{i:04}"), pat(2000, i as u8), 0o644, 5);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn finding3_fail_fast_in_a_tree_of_several_hundred_files_ends() {
    let mem = Mem::new();
    big_tree(&mem, 400);
    let (c, _h) = serve(
        &mem,
        ServerCfg {
            readdir_batch: 100,
            latency: Duration::from_millis(1),
            ..ServerCfg::default()
        },
        |r: &Req| {
            if r.ty == OPEN
                && r.path
                    .as_deref()
                    .is_some_and(|p| p.ends_with("f0007") || p.ends_with("f0107"))
            {
                return Hook::Reply(vec![status_msg(r.id, FX_PERMISSION_DENIED, "no")]);
            }
            Hook::Pass
        },
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let mut o = opts();
    o.fail_fast = true;
    let r = tokio::time::timeout(
        Duration::from_secs(20),
        run_transfer(
            &remote(&c, "/src"),
            &local(&tmp.path().join("d")),
            o,
            ControlToken::new(),
            |_| {},
        ),
    )
    .await;
    let r = r.expect("fail_fast tree hung");
    assert!(matches!(&r, Err(e) if e.is_permission_denied()), "{r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn finding3_losing_the_connection_in_a_big_tree_ends_with_a_transient_error() {
    let mem = Mem::new();
    big_tree(&mem, 500);
    let reads = Arc::new(AtomicUsize::new(0));
    let r2 = reads.clone();
    let (c, _h) = serve(
        &mem,
        ServerCfg {
            readdir_batch: 500,
            ..ServerCfg::default()
        },
        move |r: &Req| {
            if r.ty == READ && r2.fetch_add(1, Ordering::SeqCst) == 40 {
                return Hook::Kill;
            }
            Hook::Pass
        },
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let r = tokio::time::timeout(
        Duration::from_secs(20),
        run_transfer(
            &remote(&c, "/src"),
            &local(&tmp.path().join("d")),
            opts(),
            ControlToken::new(),
            |_| {},
        ),
    )
    .await;
    let r = r.expect("a tree hung after the connection was lost");
    assert!(matches!(&r, Err(e) if e.is_transient()), "{r:?}");
}

/// Finding 4: pause and resume in a storm, on a tree, through `run_transfer`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn finding4_flicker_on_a_tree_is_never_a_cancel_and_nothing_is_lost() {
    let mem = Mem::new();
    big_tree(&mem, 300);
    let (c, _h) = serve(
        &mem,
        ServerCfg {
            readdir_batch: 20,
            latency: Duration::from_millis(1),
            ..ServerCfg::default()
        },
        pass_all,
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("d");
    let temps = TempFiles::new();
    let mut rounds_run = 0;
    let mut cancelled = 0;
    loop {
        rounds_run += 1;
        assert!(rounds_run < 400, "never finished");
        let ctl = ControlToken::new();
        // The storm only blows in the first rounds; afterwards the run is left alone to finish.
        let storm = if rounds_run <= 3 { 300u32 } else { 0 };
        let flick = {
            let ctl = ctl.clone();
            tokio::spawn(async move {
                for i in 0..storm {
                    ctl.pause();
                    if i % 3 == 0 {
                        tokio::task::yield_now().await;
                    }
                    ctl.resume();
                    tokio::time::sleep(Duration::from_micros(200)).await;
                }
            })
        };
        let hooks = TransferHooks {
            temps: temps.clone(),
            ..TransferHooks::default()
        };
        let r = tokio::time::timeout(
            Duration::from_secs(60),
            run_transfer_with(&remote(&c, "/src"), &local(&dst), opts(), ctl, hooks),
        )
        .await
        .expect("hung")
        .unwrap();
        flick.await.unwrap();
        if r.is_cancelled() {
            cancelled += 1;
        }
        if !r.is_paused() {
            // Finished: every file is there.
            assert_eq!(report(&r).failures_total, 0);
            break;
        }
    }
    assert_eq!(
        cancelled, 0,
        "a pause/resume flicker ended a tree as Cancelled"
    );
    for i in 0..300 {
        assert_eq!(
            std::fs::read(dst.join(format!("f{i:04}"))).unwrap(),
            pat(2000, i as u8),
            "f{i:04}"
        );
    }
    assert!(partials(&dst).is_empty());
}

/// Finding 4 and the attempt counters, through the queue: hundreds of pause/resume rounds on a
/// tree; never a Cancelled state; then a transient failure still gets its retry.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn finding4_and_attempt_budget_pause_cycles_do_not_consume_retries_and_never_cancel() {
    let mem = Mem::new();
    big_tree(&mem, 200);
    let kill_after = Arc::new(AtomicUsize::new(usize::MAX));
    let killed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reads = Arc::new(AtomicUsize::new(0));
    let connections = Arc::new(AtomicU32::new(0));
    struct Prov {
        mem: Mem,
        kill_after: Arc<AtomicUsize>,
        killed: Arc<std::sync::atomic::AtomicBool>,
        reads: Arc<AtomicUsize>,
        connections: Arc<AtomicU32>,
        cur: Mutex<Option<SftpClient>>,
    }
    impl ClientProvider for Prov {
        fn client(&self) -> BoxFuture<'_, Result<SftpClient, SftpError>> {
            Box::pin(async move {
                if let Some(c) = self.cur.lock().unwrap().clone()
                    && !c.is_closed()
                {
                    return Ok(c);
                }
                self.connections.fetch_add(1, Ordering::SeqCst);
                let (ka, rd, killed) = (
                    self.kill_after.clone(),
                    self.reads.clone(),
                    self.killed.clone(),
                );
                let (c, _h) = serve(
                    &self.mem,
                    ServerCfg {
                        latency: Duration::from_millis(2),
                        ..ServerCfg::default()
                    },
                    move |r: &Req| {
                        if r.ty == READ
                            && rd.fetch_add(1, Ordering::SeqCst) >= ka.load(Ordering::SeqCst)
                            && !killed.swap(true, Ordering::SeqCst)
                        {
                            return Hook::Kill;
                        }
                        Hook::Pass
                    },
                )
                .await;
                *self.cur.lock().unwrap() = Some(c.clone());
                Ok(c)
            })
        }
    }
    let prov = Arc::new(Prov {
        mem: mem.clone(),
        kill_after: kill_after.clone(),
        killed: killed.clone(),
        reads: reads.clone(),
        connections: connections.clone(),
        cur: Mutex::new(None),
    });
    let q = TransferQueue::new(QueueConfig {
        max_total: 2,
        retry: RetryPolicy {
            max_attempts: 2,
            base_delay: Duration::from_millis(20),
            max_delay: Duration::from_millis(50),
        },
        ..QueueConfig::default()
    })
    .unwrap();
    let ep = q.add_endpoint(prov, 2);
    let ev = q.events();
    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("d");
    let mut o = opts();
    o.tree_concurrency = 2;
    let id = q
        .enqueue(TransferSpec {
            source: Location::Remote(ep, "/src".into()),
            destination: Location::Local(dst.clone()),
            options: o,
            priority: 0,
        })
        .unwrap();
    // Collect events on the side.
    let collector = tokio::spawn(async move {
        let mut states = Vec::new();
        let mut progress: Vec<(u32, u32)> = Vec::new(); // (latest running attempt, progress attempt)
        let mut running = 0u32;
        let mut retried = 0;
        loop {
            match tokio::time::timeout(Duration::from_secs(60), ev.recv()).await {
                Ok(QueueEvent::State {
                    id: i,
                    state,
                    attempt,
                }) if i == id => {
                    if state == TransferState::Running {
                        running = attempt;
                    }
                    let t = state.is_terminal();
                    states.push(state);
                    if t {
                        break;
                    }
                }
                Ok(QueueEvent::Progress { id: i, attempt, .. }) if i == id => {
                    progress.push((running, attempt))
                }
                Ok(QueueEvent::Retrying { .. }) => retried += 1,
                Ok(_) => {}
                Err(_) => break,
            }
        }
        (states, progress, retried)
    });
    // The storm: pause and resume, mixed with yields, 250 rounds.
    for i in 0..250u32 {
        q.pause(id);
        if i % 4 == 0 {
            tokio::task::yield_now().await;
        } else if i % 4 == 1 {
            tokio::time::sleep(Duration::from_micros(300)).await;
        }
        q.resume(id);
        tokio::time::sleep(Duration::from_micros(500)).await;
        if matches!(q.state(id), Some(s) if s.is_terminal()) {
            break;
        }
    }
    // Then the connection drops once: with 2 attempts allowed and about 250 pauses behind us,
    // the retry must still be there.
    if !matches!(q.state(id), Some(s) if s.is_terminal()) {
        kill_after.store(reads.load(Ordering::SeqCst) + 5, Ordering::SeqCst);
    }
    q.resume(id);
    let end = tokio::time::timeout(Duration::from_secs(90), q.wait(id))
        .await
        .expect("never finished")
        .unwrap();
    let (states, progress, retried) = collector.await.unwrap();
    assert_eq!(end, TransferState::Completed, "{end:?} after {states:?}");
    assert!(
        !states.contains(&TransferState::Cancelled),
        "a flicker cancelled the transfer"
    );
    for (running, att) in progress {
        assert!(
            att >= running || att == 0,
            "a Progress of attempt {att} arrived after attempt {running} was running"
        );
    }
    let _ = retried;
    for i in 0..200 {
        assert_eq!(
            std::fs::read(dst.join(format!("f{i:04}"))).unwrap(),
            pat(2000, i as u8),
            "f{i:04}"
        );
    }
    assert!(partials(&dst).is_empty());
}

// ---- finding 8: cancel is immediate -----------------------------------------------------------------------

struct Hanging {
    first: Mutex<Option<SftpClient>>,
    calls: AtomicUsize,
}
impl ClientProvider for Hanging {
    fn client(&self) -> BoxFuture<'_, Result<SftpClient, SftpError>> {
        Box::pin(async move {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0
                && let Some(c) = self.first.lock().unwrap().clone()
            {
                return Ok(c);
            }
            futures_util::future::pending::<()>().await;
            Err(SftpError::Cancelled)
        })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn finding8_cancel_of_a_paused_transfer_is_immediate_with_a_hanging_provider() {
    let mem = Mem::new();
    mem.file("/f", pat(3_000_000, 2), 0o644, 5);
    let (c, _h) = serve(
        &mem,
        ServerCfg {
            latency: Duration::from_millis(2),
            ..ServerCfg::default()
        },
        pass_all,
    )
    .await;
    let prov = Arc::new(Hanging {
        first: Mutex::new(Some(c)),
        calls: AtomicUsize::new(0),
    });
    let q = TransferQueue::new(QueueConfig::default()).unwrap();
    let ep = q.add_endpoint(prov.clone(), 1);
    let ev = q.events();
    let tmp = tempfile::tempdir().unwrap();
    let mut o = opts();
    o.rate_limit = Some(500_000);
    let id = q
        .enqueue(TransferSpec {
            source: Location::Remote(ep, "/f".into()),
            destination: Location::Local(tmp.path().join("out")),
            options: o,
            priority: 0,
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(q.pause(id));
    wait_state(&ev, id, |s| *s == TransferState::Paused, 20).await;
    assert!(!partials(tmp.path()).is_empty());
    // The provider would hang on a resume or on a clean-up that wants a client. Cancel must not wait.
    assert!(q.cancel(id));
    assert_eq!(
        q.state(id),
        Some(TransferState::Cancelled),
        "cancel did not take effect at once"
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), q.wait(id))
            .await
            .unwrap(),
        Some(TransferState::Cancelled)
    );
    assert!(!q.resume(id), "resume must refuse a cancelled transfer");
    // Exactly one terminal event.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut terminals = 0;
    while let Some(e) = ev.try_recv() {
        if matches!(e, QueueEvent::State { id: i, state, .. } if i == id && state.is_terminal()) {
            terminals += 1;
        }
    }
    assert_eq!(terminals, 1, "exactly one terminal event");
    // The local temp file is gone (removed by the background task).
    for _ in 0..50 {
        if partials(tmp.path()).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        partials(tmp.path()).is_empty(),
        "partial file left after cancel"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn implicit_state_pause_and_cancel_work_while_the_provider_is_hanging() {
    let prov = Arc::new(Hanging {
        first: Mutex::new(None),
        calls: AtomicUsize::new(1),
    });
    let q = TransferQueue::new(QueueConfig::default()).unwrap();
    let ep = q.add_endpoint(prov, 1);
    let ev = q.events();
    let tmp = tempfile::tempdir().unwrap();
    let id = q
        .enqueue(TransferSpec {
            source: Location::Remote(ep, "/f".into()),
            destination: Location::Local(tmp.path().join("out")),
            options: opts(),
            priority: 0,
        })
        .unwrap();
    wait_state(&ev, id, |s| *s == TransferState::Running, 5).await;
    assert!(q.pause(id));
    wait_state(&ev, id, |s| *s == TransferState::Paused, 5).await;
    assert!(q.resume(id));
    wait_state(&ev, id, |s| *s == TransferState::Running, 5).await;
    assert!(q.cancel(id));
    let end = tokio::time::timeout(Duration::from_secs(5), q.wait(id))
        .await
        .expect("a transfer stuck in the provider could not be cancelled");
    assert_eq!(end, Some(TransferState::Cancelled));
}

// ---- finding 9: Overwrite retry never skips ---------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn finding9_an_overwrite_retry_never_skips_a_different_file_of_the_same_size() {
    let new = pat(3_000_000, 5);
    let mut old = new.clone();
    for b in old.iter_mut().take(2_000_000) {
        *b = b.wrapping_add(1);
    }
    let mem = Mem::new();
    mem.file("/f", new.clone(), 0o644, 5);
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("out");
    std::fs::write(&out, &old).unwrap(); // same size, same tail, different head
    struct Flaky {
        mem: Mem,
        n: AtomicU32,
    }
    impl ClientProvider for Flaky {
        fn client(&self) -> BoxFuture<'_, Result<SftpClient, SftpError>> {
            Box::pin(async move {
                let first = self.n.fetch_add(1, Ordering::SeqCst) == 0;
                let reads = Arc::new(AtomicUsize::new(0));
                let (c, _h) = serve(
                    &self.mem,
                    ServerCfg {
                        latency: Duration::from_millis(1),
                        ..ServerCfg::default()
                    },
                    move |r: &Req| {
                        if first && r.ty == READ && reads.fetch_add(1, Ordering::SeqCst) == 6 {
                            return Hook::Kill;
                        }
                        Hook::Pass
                    },
                )
                .await;
                Ok(c)
            })
        }
    }
    let q = TransferQueue::new(QueueConfig {
        max_total: 1,
        retry: RetryPolicy {
            max_attempts: 3,
            base_delay: Duration::from_millis(20),
            max_delay: Duration::from_millis(50),
        },
        ..QueueConfig::default()
    })
    .unwrap();
    let ep = q.add_endpoint(
        Arc::new(Flaky {
            mem: mem.clone(),
            n: AtomicU32::new(0),
        }),
        1,
    );
    let mut o = opts();
    o.conflict = ConflictPolicy::Overwrite;
    let id = q
        .enqueue(TransferSpec {
            source: Location::Remote(ep, "/f".into()),
            destination: Location::Local(out.clone()),
            options: o,
            priority: 0,
        })
        .unwrap();
    let end = tokio::time::timeout(Duration::from_secs(30), q.wait(id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(end, TransferState::Completed);
    match q.result(id) {
        Some(TransferResult::File(FileOutcome::Completed { .. })) => {}
        other => panic!("the retry did not complete the copy (skipped?): {other:?}"),
    }
    assert_eq!(
        std::fs::read(&out).unwrap(),
        new,
        "the old file was left in place"
    );
}

// ---- finding 10: stale partial from a different source ------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn finding10_a_partial_of_a_different_source_is_not_continued() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src.bin");
    let data = pat(2_000_000, 9);
    std::fs::write(&src, &data).unwrap();
    let dst = tmp.path().join("dst.bin");
    // Pause a transfer part way (one ledger for all the attempts: only the ledger that made a temporary file continues it).
    let temps = TempFiles::new();
    let hooks = || TransferHooks {
        temps: temps.clone(),
        ..TransferHooks::default()
    };
    let mut o = opts();
    o.rate_limit = Some(800_000);
    let ctl = ControlToken::new();
    let (a, b, c2, o2, h2) = (local(&src), local(&dst), ctl.clone(), o.clone(), hooks());
    let t = tokio::spawn(async move { run_transfer_with(&a, &b, o2, c2, h2).await });
    tokio::time::sleep(Duration::from_millis(600)).await;
    ctl.pause();
    assert!(t.await.unwrap().unwrap().is_paused());
    assert_eq!(partials(tmp.path()).len(), 1);
    // The same source continues from the partial file...
    let mut fast = opts();
    fast.rate_limit = None;
    let r = run_transfer_with(
        &local(&src),
        &local(&dst),
        fast.clone(),
        ControlToken::new(),
        hooks(),
    )
    .await
    .unwrap();
    match r {
        TransferResult::File(FileOutcome::Completed { resumed_from, .. }) => {
            assert!(resumed_from > 0)
        }
        o => panic!("{o:?}"),
    }
    // ...a source with the same name, size and tail but another modification time does not.
    std::fs::remove_file(&dst).unwrap();
    let ctl = ControlToken::new();
    let (a, b, c2, o2, h2) = (local(&src), local(&dst), ctl.clone(), o.clone(), hooks());
    let t = tokio::spawn(async move { run_transfer_with(&a, &b, o2, c2, h2).await });
    tokio::time::sleep(Duration::from_millis(600)).await;
    ctl.pause();
    assert!(t.await.unwrap().unwrap().is_paused());
    let f = std::fs::OpenOptions::new().write(true).open(&src).unwrap();
    f.set_modified(std::time::SystemTime::now() + Duration::from_secs(7200))
        .unwrap();
    drop(f);
    let r = run_transfer_with(
        &local(&src),
        &local(&dst),
        fast,
        ControlToken::new(),
        hooks(),
    )
    .await
    .unwrap();
    match r {
        TransferResult::File(FileOutcome::Completed { resumed_from, .. }) => assert_eq!(
            resumed_from, 0,
            "continued a partial file of another source"
        ),
        o => panic!("{o:?}"),
    }
    assert_eq!(std::fs::read(&dst).unwrap(), data);
}

// ---- finding 11: names -----------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn finding11d_names_from_one_server_are_made_safe_for_another() {
    let a = Mem::new();
    a.file("/src/dir\\name", b"1".to_vec(), 0o644, 5);
    a.file("/src/c:file", b"2".to_vec(), 0o644, 5);
    a.file("/src/plain", b"3".to_vec(), 0o644, 5);
    let (ca, _ha) = serve(&a, ServerCfg::default(), pass_all).await;
    let b = Mem::new();
    let (cb, _hb) = serve(&b, ServerCfg::default(), pass_all).await;
    run(&remote(&ca, "/src"), &remote(&cb, "/dst"), opts())
        .await
        .unwrap();
    let mut got = b.list("/dst");
    got.sort();
    assert_eq!(got, ["c_file", "dir_name", "plain"], "default must be safe");
    let b2 = Mem::new();
    let (cb2, _hb2) = serve(&b2, ServerCfg::default(), pass_all).await;
    let mut o = opts();
    o.remote_to_remote_names = RemoteNames::Verbatim;
    run(&remote(&ca, "/src"), &remote(&cb2, "/dst"), o)
        .await
        .unwrap();
    let mut got = b2.list("/dst");
    got.sort();
    assert_eq!(got, ["c:file", "dir\\name", "plain"]);
}

// ---- finding 12: exactly our own temporary files go ------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn finding12_cancelling_a_paused_tree_removes_exactly_its_own_temps() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(src.join("sub")).unwrap();
    for i in 0..4 {
        std::fs::write(src.join(format!("a{i}")), pat(1_500_000, i)).unwrap();
        std::fs::write(
            src.join("sub").join(format!("b{i}")),
            pat(1_500_000, i + 10),
        )
        .unwrap();
    }
    let dst = tmp.path().join("dst");
    std::fs::create_dir_all(dst.join("sub")).unwrap();
    // User files that look like they could be ours.
    std::fs::write(dst.join("a1.nekopart"), b"user").unwrap();
    std::fs::write(dst.join("sub.nekopart"), b"user").unwrap();
    std::fs::write(dst.join("sub/b2.nekopart"), b"user").unwrap();
    let q = TransferQueue::new(QueueConfig::default()).unwrap();
    let ev = q.events();
    let mut s = spec_local(&src, &dst);
    s.options.rate_limit = Some(400_000);
    s.options.tree_concurrency = 4;
    let id = q.enqueue(s).unwrap();
    // Wait for partial files in both directories.
    for _ in 0..200 {
        if !partials(&dst).is_empty() && !partials(&dst.join("sub")).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(q.pause(id));
    wait_state(&ev, id, |s| *s == TransferState::Paused, 20).await;
    assert!(
        !partials(&dst).is_empty() || !partials(&dst.join("sub")).is_empty(),
        "no partial files to remove"
    );
    assert!(q.cancel(id));
    for _ in 0..100 {
        if partials(&dst).is_empty() && partials(&dst.join("sub")).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        partials(&dst).is_empty() && partials(&dst.join("sub")).is_empty(),
        "{:?} {:?}",
        partials(&dst),
        partials(&dst.join("sub"))
    );
    assert_eq!(std::fs::read(dst.join("a1.nekopart")).unwrap(), b"user");
    assert_eq!(std::fs::read(dst.join("sub.nekopart")).unwrap(), b"user");
    assert_eq!(std::fs::read(dst.join("sub/b2.nekopart")).unwrap(), b"user");
}

#[tokio::test(flavor = "multi_thread")]
async fn finding12_a_rename_conflict_does_not_leak_its_temp_when_cancelled() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("big");
    std::fs::write(&src, pat(3_000_000, 1)).unwrap();
    let dst = tmp.path().join("out");
    std::fs::write(&dst, b"existing").unwrap();
    let q = TransferQueue::new(QueueConfig::default()).unwrap();
    let ev = q.events();
    let mut s = spec_local(&src, &dst);
    s.options.conflict = ConflictPolicy::Rename;
    s.options.rate_limit = Some(1_000_000);
    let id = q.enqueue(s).unwrap();
    for _ in 0..200 {
        if !partials(tmp.path()).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(!partials(tmp.path()).is_empty());
    assert!(q.cancel(id));
    wait_state(&ev, id, TransferState::is_terminal, 20).await;
    for _ in 0..100 {
        if partials(tmp.path()).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(
        partials(tmp.path()).is_empty(),
        "{:?}",
        partials(tmp.path())
    );
    assert_eq!(std::fs::read(&dst).unwrap(), b"existing");
}

// ---- finding 13: per-request deadline (end to end) --------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn finding13_a_request_the_server_ignores_fails_the_transfer_not_hangs_it() {
    let mem = Mem::new();
    mem.file("/f", pat(2_000_000, 4), 0o644, 5);
    let opts_c = SftpOptions {
        stuck_request_timeout: Duration::from_millis(800),
        request_timeout: Duration::from_secs(30),
        ..SftpOptions::default()
    };
    let (c, _h) = serve_with(
        &mem,
        ServerCfg::default(),
        |r: &Req| {
            if r.ty == READ && r.offset == 0 {
                Hook::Silence
            } else {
                Hook::Pass
            }
        },
        opts_c,
    )
    .await
    .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let r = tokio::time::timeout(
        Duration::from_secs(20),
        run_transfer(
            &remote(&c, "/f"),
            &local(&tmp.path().join("o")),
            opts(),
            ControlToken::new(),
            |_| {},
        ),
    )
    .await;
    let r = r.expect("hung on a request the server never answers");
    assert!(matches!(&r, Err(e) if e.is_transient()), "{r:?}");
}

// ---- finding 14: durability errors are errors -------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn finding14_a_failed_fsync_or_setstat_fails_the_transfer() {
    let tmp = tempfile::tempdir().unwrap();
    let f = tmp.path().join("f");
    std::fs::write(&f, pat(10_000, 1)).unwrap();
    // fsync refused.
    let mem = Mem::new();
    let (c, _h) = serve(
        &mem,
        ServerCfg {
            fsync: true,
            ..ServerCfg::default()
        },
        |r: &Req| {
            if r.ty == EXTENDED && r.ext.as_deref() == Some("fsync@openssh.com") {
                return Hook::Reply(vec![status_msg(r.id, FX_FAILURE, "disk on fire")]);
            }
            Hook::Pass
        },
    )
    .await;
    let mut o = opts();
    o.fsync = true;
    let e = run(&local(&f), &remote(&c, "/up"), o).await.unwrap_err();
    assert!(e.to_string().contains("disk on fire"), "{e}");
    // fsetstat refused (and no path fallback possible for FAILURE): an error unless lenient.
    let mem = Mem::new();
    let (c, _h) = serve(&mem, ServerCfg::default(), |r: &Req| {
        if r.ty == FSETSTAT {
            return Hook::Reply(vec![status_msg(r.id, FX_PERMISSION_DENIED, "no setstat")]);
        }
        Hook::Pass
    })
    .await;
    let e = run(&local(&f), &remote(&c, "/up"), opts())
        .await
        .unwrap_err();
    assert!(e.is_permission_denied(), "{e}");
    let mut o = opts();
    o.lenient_attributes = true;
    run(&local(&f), &remote(&c, "/up2"), o).await.unwrap();
    assert_eq!(mem.read("/up2").unwrap(), pat(10_000, 1));
}

// ---- finding 15: same-file copies ------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn finding15_a_copy_onto_itself_is_refused_and_the_source_survives() {
    let mem = Mem::new();
    mem.file("/d/f", pat(50_000, 2), 0o644, 5);
    mem.symlink("/d/link", "f");
    let (c, _h) = serve(
        &mem,
        ServerCfg {
            posix_rename: true,
            ..ServerCfg::default()
        },
        pass_all,
    )
    .await;
    let o = opts();
    for dst in ["/d/f", "/d//f", "/d/./f", "/d/link", "/d/sub/../f"] {
        let e = run(&remote(&c, "/d/f"), &remote(&c, dst), o.clone())
            .await
            .unwrap_err();
        assert!(e.to_string().contains("same file"), "{dst}: {e}");
        assert_eq!(
            mem.read("/d/f").unwrap(),
            pat(50_000, 2),
            "{dst}: the source was truncated"
        );
    }
    // A tree into itself.
    let e = run(&remote(&c, "/d"), &remote(&c, "/d/inner"), opts())
        .await
        .unwrap_err();
    assert!(e.to_string().contains("same file"), "{e}");
    // Locally.
    let tmp = tempfile::tempdir().unwrap();
    let f = tmp.path().join("f");
    std::fs::write(&f, b"abc").unwrap();
    for dst in [f.clone(), tmp.path().join("./f"), tmp.path().join("x/../f")] {
        let e = run(&local(&f), &local(&dst), o.clone()).await.unwrap_err();
        assert!(e.to_string().contains("same file"), "{e}");
    }
    assert_eq!(std::fs::read(&f).unwrap(), b"abc");
}

#[tokio::test(flavor = "multi_thread")]
async fn finding15_the_queue_compares_destinations_after_normalising() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a");
    std::fs::write(&a, b"x").unwrap();
    let q = TransferQueue::new(QueueConfig {
        max_total: 1,
        ..QueueConfig::default()
    })
    .unwrap();
    let mut s = spec_local(&a, &tmp.path().join("out"));
    s.options.rate_limit = Some(1);
    let id = q.enqueue(s).unwrap();
    for other in [
        tmp.path().join("./out"),
        tmp.path().join("x/../out"),
        tmp.path().join("out/"),
    ] {
        assert!(
            matches!(
                q.enqueue(spec_local(&a, &other)),
                Err(SftpError::Conflict { .. })
            ),
            "{other:?}"
        );
    }
    // Nested: a tree into a directory that holds another transfer's destination.
    let tree = tmp.path().join("tree");
    std::fs::create_dir_all(&tree).unwrap();
    let mut s = spec_local(&tree, &tmp.path().join("nest"));
    s.options.rate_limit = Some(1);
    q.enqueue(s).unwrap();
    assert!(matches!(
        q.enqueue(spec_local(&a, &tmp.path().join("nest/inside"))),
        Err(SftpError::Conflict { .. })
    ));
    // Source equal to destination.
    assert!(matches!(
        q.enqueue(spec_local(&a, &a)),
        Err(SftpError::Conflict { .. })
    ));
    // Case: only where the file system folds it (not here).
    q.cancel(id);
}

// ---- finding 16: a link swapped in after the listing -----------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn finding16_a_local_source_that_became_a_link_is_not_followed_under_skip() {
    // The tree walk saw a regular file; by the time it is opened it is a link to a secret.
    let tmp = tempfile::tempdir().unwrap();
    let secret = tmp.path().join("secret");
    std::fs::write(&secret, b"TOP SECRET").unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("f"), b"ok").unwrap();
    // A hook-free way to interleave: a source Place that is a link is refused when it is a tree
    // child (nofollow), while the same path named directly is followed (the user asked for it).
    std::os::unix::fs::symlink(&secret, src.join("swapped")).unwrap();
    let dst = tmp.path().join("dst");
    let r = run(&local(&src), &local(&dst), opts()).await.unwrap();
    assert!(
        !dst.join("swapped").exists(),
        "a link was followed: {:?}",
        std::fs::read(dst.join("swapped"))
    );
    assert_eq!(report(&r).failures_total, 0);
    // Directly named: followed.
    let direct = tmp.path().join("direct");
    run(&local(&src.join("swapped")), &local(&direct), opts())
        .await
        .unwrap();
    assert_eq!(std::fs::read(&direct).unwrap(), b"TOP SECRET");
}

// ---- implicit state ---------------------------------------------------------------------------------------------------

struct Panicky;
impl ConflictResolver for Panicky {
    fn resolve<'a>(&'a self, _c: &'a Conflict) -> BoxFuture<'a, ConflictDecision> {
        panic!("resolver bug")
    }
}

struct PanickyProvider;
impl ClientProvider for PanickyProvider {
    fn client(&self) -> BoxFuture<'_, Result<SftpClient, SftpError>> {
        panic!("provider bug")
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn implicit_state_a_panicking_resolver_or_provider_fails_the_transfer_and_frees_the_slots() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a");
    std::fs::write(&a, b"new").unwrap();
    let out = tmp.path().join("out");
    std::fs::write(&out, b"old").unwrap();
    let q = TransferQueue::new(QueueConfig {
        max_total: 1,
        ..QueueConfig::default()
    })
    .unwrap();
    let ev = q.events();
    let mut s = spec_local(&a, &out);
    s.options.conflict = ConflictPolicy::Ask;
    s.options.resolver = Some(Arc::new(Panicky));
    let id = q.enqueue(s).unwrap();
    let st = wait_state(&ev, id, TransferState::is_terminal, 10).await;
    assert!(
        matches!(
            st,
            TransferState::Failed {
                error: SftpError::Internal(_)
            }
        ),
        "{st:?}"
    );
    // The single slot is free again.
    let ep = q.add_endpoint(Arc::new(PanickyProvider), 1);
    let id2 = q
        .enqueue(TransferSpec {
            source: Location::Remote(ep, "/f".into()),
            destination: Location::Local(tmp.path().join("o2")),
            options: opts(),
            priority: 0,
        })
        .unwrap();
    let st = wait_state(&ev, id2, TransferState::is_terminal, 10).await;
    assert!(
        matches!(
            st,
            TransferState::Failed {
                error: SftpError::Internal(_)
            }
        ),
        "{st:?}"
    );
    let id3 = q.enqueue(spec_local(&a, &tmp.path().join("o3"))).unwrap();
    let st = tokio::time::timeout(Duration::from_secs(10), q.wait(id3))
        .await
        .expect("slots leaked")
        .unwrap();
    assert_eq!(st, TransferState::Completed);
    // The panicking resolver also fails inside a tree without taking the other files down.
    let tree = tmp.path().join("tree");
    std::fs::create_dir_all(&tree).unwrap();
    std::fs::write(tree.join("x"), b"1").unwrap();
    let dst = tmp.path().join("treedst");
    std::fs::create_dir_all(&dst).unwrap();
    std::fs::write(dst.join("x"), b"0").unwrap();
    let mut o = opts();
    o.conflict = ConflictPolicy::Ask;
    o.resolver = Some(Arc::new(Panicky));
    let r = run(&local(&tree), &local(&dst), o).await.unwrap();
    assert_eq!(report(&r).failures_total, 1);
    assert!(matches!(report(&r).failures[0].1, SftpError::Internal(_)));
}

struct Counting {
    now: AtomicUsize,
    max: AtomicUsize,
    asked: AtomicUsize,
    all: bool,
}
impl ConflictResolver for Counting {
    fn resolve<'a>(&'a self, _c: &'a Conflict) -> BoxFuture<'a, ConflictDecision> {
        Box::pin(async move {
            let n = self.now.fetch_add(1, Ordering::SeqCst) + 1;
            self.max.fetch_max(n, Ordering::SeqCst);
            self.asked.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(50)).await;
            self.now.fetch_sub(1, Ordering::SeqCst);
            ConflictDecision {
                action: ConflictAction::Skip,
                apply_to_all: self.all,
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn implicit_state_conflict_questions_in_a_tree_are_asked_one_at_a_time() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&dst).unwrap();
    for i in 0..12 {
        std::fs::write(src.join(format!("f{i}")), b"new").unwrap();
        std::fs::write(dst.join(format!("f{i}")), b"old").unwrap();
    }
    for all in [false, true] {
        let r = Arc::new(Counting {
            now: AtomicUsize::new(0),
            max: AtomicUsize::new(0),
            asked: AtomicUsize::new(0),
            all,
        });
        let mut o = opts();
        o.conflict = ConflictPolicy::Ask;
        o.resolver = Some(r.clone());
        o.tree_concurrency = 4;
        run(&local(&src), &local(&dst), o).await.unwrap();
        assert_eq!(
            r.max.load(Ordering::SeqCst),
            1,
            "several dialogs at once (apply_to_all = {all})"
        );
        assert_eq!(r.asked.load(Ordering::SeqCst), if all { 1 } else { 12 });
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn queue_conflicts_arrive_as_events_with_an_answer_handle_and_every_consumer_sees_them() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&dst).unwrap();
    for i in 0..3 {
        std::fs::write(src.join(format!("f{i}")), format!("new{i}")).unwrap();
        std::fs::write(dst.join(format!("f{i}")), b"old").unwrap();
    }
    let q = TransferQueue::new(QueueConfig::default()).unwrap();
    let (e1, e2) = (q.events(), q.events());
    let mut s = spec_local(&src, &dst);
    s.options.conflict = ConflictPolicy::Ask;
    s.options.tree_concurrency = 1;
    let id = q.enqueue(s).unwrap();
    let mut answered = 0;
    let mut files_seen = [0usize; 2];
    let mut other_saw_conflict = 0;
    let mut done = false;
    while !done {
        tokio::select! {
            e = e1.recv() => match e {
                QueueEvent::Conflict { request, .. } => {
                    answered += 1;
                    // Overwrite the first, skip the rest.
                    request.answer(ConflictDecision { action: if answered == 1 { ConflictAction::Overwrite } else { ConflictAction::Skip }, apply_to_all: false });
                }
                QueueEvent::File { .. } => files_seen[0] += 1,
                QueueEvent::State { state, .. } if state.is_terminal() => done = true,
                _ => {}
            },
            e = e2.recv() => match e {
                QueueEvent::Conflict { .. } => other_saw_conflict += 1,
                QueueEvent::File { .. } => files_seen[1] += 1,
                _ => {}
            },
            _ = tokio::time::sleep(Duration::from_secs(20)) => panic!("timed out"),
        }
    }
    while let Some(e) = e2.try_recv() {
        match e {
            QueueEvent::Conflict { .. } => other_saw_conflict += 1,
            QueueEvent::File { .. } => files_seen[1] += 1,
            _ => {}
        }
    }
    assert_eq!(q.wait(id).await, Some(TransferState::Completed));
    assert_eq!(answered, 3);
    assert_eq!(
        other_saw_conflict, 3,
        "the second consumer saw the questions too"
    );
    assert!(
        files_seen[0] >= 6 && files_seen[0] == files_seen[1],
        "{files_seen:?}"
    );
    let mut got: Vec<String> = (0..3)
        .map(|i| String::from_utf8(std::fs::read(dst.join(format!("f{i}"))).unwrap()).unwrap())
        .collect();
    got.sort();
    assert_eq!(
        got.iter().filter(|s| s.starts_with("new")).count(),
        1,
        "{got:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn queue_pause_all_cancel_all_remove_endpoint_and_shutdown() {
    let tmp = tempfile::tempdir().unwrap();
    let q = TransferQueue::new(QueueConfig {
        max_total: 2,
        ..QueueConfig::default()
    })
    .unwrap();
    let ev = q.events();
    let mut ids = Vec::new();
    for i in 0..4 {
        let a = tmp.path().join(format!("a{i}"));
        std::fs::write(&a, pat(2_000_000, i)).unwrap();
        let mut s = spec_local(&a, &tmp.path().join(format!("o{i}")));
        s.options.rate_limit = Some(500_000);
        ids.push(q.enqueue(s).unwrap());
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    q.pause_all();
    for _ in 0..200 {
        if ids
            .iter()
            .all(|id| q.state(*id) == Some(TransferState::Paused))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        ids.iter()
            .all(|id| q.state(*id) == Some(TransferState::Paused)),
        "pause_all left some running"
    );
    let _ = &ev;
    q.resume_all();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        q.shutdown(Duration::from_secs(20)).await,
        "shutdown did not finish everything"
    );
    for id in &ids {
        assert!(q.state(*id).is_some_and(|s| s.is_terminal()));
    }
    assert!(
        q.enqueue(spec_local(&tmp.path().join("a0"), &tmp.path().join("late")))
            .is_err(),
        "enqueue after shutdown"
    );
    assert!(
        partials(tmp.path()).is_empty(),
        "{:?}",
        partials(tmp.path())
    );
    // remove_endpoint: refused while in use.
    let q2 = TransferQueue::new(QueueConfig::default()).unwrap();
    let mem = Mem::new();
    mem.file("/f", pat(1_000_000, 1), 0o644, 5);
    let (c, _h) = serve(
        &mem,
        ServerCfg {
            latency: Duration::from_millis(20),
            ..ServerCfg::default()
        },
        pass_all,
    )
    .await;
    let ep = q2.add_endpoint(Arc::new(FixedClient(c)), 1);
    let id = q2
        .enqueue(TransferSpec {
            source: Location::Remote(ep, "/f".into()),
            destination: Location::Local(tmp.path().join("r")),
            options: opts(),
            priority: 0,
        })
        .unwrap();
    assert!(q2.remove_endpoint(ep).is_err());
    q2.wait(id).await;
    assert!(q2.remove_endpoint(ep).is_ok());
}

/// The brief: dropping the future of the old async `cancel` stranded the entry. Cancel is a plain
/// call now; a cancelled-then-forgotten entry and a hanging provider cannot strand anything, and
/// events from several consumers agree.
#[tokio::test(flavor = "multi_thread")]
async fn two_consumers_see_the_same_state_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a");
    std::fs::write(&a, b"hello").unwrap();
    let q = TransferQueue::new(QueueConfig::default()).unwrap();
    let (e1, e2) = (q.events(), q.events());
    let id = q.enqueue(spec_local(&a, &tmp.path().join("b"))).unwrap();
    q.wait(id).await;
    let drain = |e: &QueueEvents| {
        let mut v = Vec::new();
        while let Some(x) = e.try_recv() {
            if let QueueEvent::State { state, .. } = x {
                v.push(state);
            }
        }
        v
    };
    let (s1, s2) = (drain(&e1), drain(&e2));
    assert_eq!(s1, s2);
    assert_eq!(s1.last(), Some(&TransferState::Completed));
}

/// Finding 6 and the walk: a tree where the first batch holds only refused names still lists the rest.
#[tokio::test(flavor = "multi_thread")]
async fn names_refused_in_one_batch_do_not_hide_the_valid_ones_in_the_next() {
    let mem = Mem::new();
    mem.file("/src/ok", b"fine".to_vec(), 0o644, 5);
    let sent = Arc::new(AtomicU32::new(0));
    let s2 = sent.clone();
    let (c, _h) = serve(&mem, ServerCfg::default(), move |r: &Req| {
        if r.ty == READDIR && s2.fetch_add(1, Ordering::SeqCst) == 0 {
            return Hook::Reply(vec![names(
                r.id,
                &[
                    (b"a/b", 0o100644, Some(1)),
                    (b"..", 0o40755, None),
                    (b"c\0d", 0o100644, Some(1)),
                ],
            )]);
        }
        Hook::Pass
    })
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let r = run(&remote(&c, "/src"), &local(&tmp.path().join("d")), opts())
        .await
        .unwrap();
    assert_eq!(report(&r).files_completed, 1);
    assert_eq!(std::fs::read(tmp.path().join("d/ok")).unwrap(), b"fine");
}

/// Handles opened for a tree never exceed what the server said it supports.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_handle_limit_is_respected_by_a_busy_tree() {
    let mem = Mem::new();
    big_tree(&mem, 60);
    let (c, h) = serve(
        &mem,
        ServerCfg {
            limits: Some((262_144, 261_120, 6)),
            handle_limit: Some(6),
            readdir_batch: 10,
            ..ServerCfg::default()
        },
        pass_all,
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let mut o = opts();
    o.tree_concurrency = 8;
    let r = run(&remote(&c, "/src"), &local(&tmp.path().join("d")), o)
        .await
        .unwrap();
    assert_eq!(report(&r).failures_total, 0, "{:?}", report(&r).failures);
    assert!(h.max_open_handles() <= 6, "{}", h.max_open_handles());
}

#[tokio::test]
async fn unused_helpers_are_used() {
    let _ = HashMap::<u8, u8>::new();
}
