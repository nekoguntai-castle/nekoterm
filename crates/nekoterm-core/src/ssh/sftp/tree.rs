//! Directory trees: walk the source, recreate directories at the destination, and feed files to
//! a bounded set of concurrent file transfers.
//!
//! The walk never follows a symbolic link unless [`SymlinkPolicy::Follow`] says so, and then
//! only into directories not already on the path (a loop is cut and reported), within
//! [`TransferOptions::max_depth`] and [`TransferOptions::max_tree_entries`]. Names from a
//! remote source go through [`sanitize_component`]; a local destination directory that is
//! really a symlink is refused, so a link planted in the destination cannot redirect a
//! recursive download out of the tree.

use super::client::{DirReader, SftpClient};
use super::error::SftpError;
use super::localfs;
use super::path::{LocalNameRules, NameSet, RemotePath, check_remote_name, sanitize_component};
use super::transfer::{
    Dest, FileEvent, FileOutcome, Info, LocalChild, Place, RemoteNames, Run, Signal, SkipReason,
    SymlinkPolicy, transfer_file_counted,
};
use super::wire::FileType;
use crate::ssh::Untrusted;
use futures_util::future::BoxFuture;
use futures_util::stream::{FuturesUnordered, StreamExt};
use std::ffi::OsString;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, watch};

const MAX_LIST: usize = 100;

/// What a tree transfer did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TreeReport {
    pub files_completed: u64,
    pub files_skipped: u64,
    pub bytes: u64,
    pub dirs_created: u64,
    pub links_created: u64,
    /// Items that failed, with the reason (the first 100; see `failures_total`).
    pub failures: Vec<(Untrusted, SftpError)>,
    pub failures_total: u64,
    /// Names changed locally because of a collision or an unusable character: (server name, local name).
    pub renamed: Vec<(Untrusted, String)>,
    /// Loops cut, dangling links, entries refused: anything the user may want to know.
    pub warnings: Vec<Untrusted>,
}

impl TreeReport {
    fn fail(&mut self, what: Untrusted, e: SftpError) {
        self.failures_total += 1;
        if self.failures.len() < MAX_LIST {
            self.failures.push((what, e));
        }
    }
    fn warn(&mut self, w: impl AsRef<str>) {
        if self.warnings.len() < MAX_LIST {
            self.warnings.push(Untrusted::line(w.as_ref(), 300));
        }
    }
}

/// A directory entry, from either side.
struct Node {
    name: Vec<u8>,
    /// The OS string of a local entry (so non-UTF-8 names survive).
    os_name: Option<OsString>,
    info: Info,
}

enum Lister {
    /// A local directory listed through its open descriptor; children are reached through it.
    Local(Arc<localfs::Dir>, Option<Box<localfs::DirIter>>),
    Remote(Box<DirReader>),
}

impl Lister {
    async fn open(p: &Place) -> Result<Lister, SftpError> {
        match p {
            Place::Local(path) => {
                // The root the user named: links in it are followed.
                let pp = path.clone();
                let dir = localfs::blocking(move || localfs::Dir::open_root(&pp))
                    .await
                    .map_err(|e| SftpError::local("list", path, &e))?;
                Lister::start_local(Arc::new(dir)).await
            }
            Place::LocalIn(c) => {
                // A child directory: never through a link.
                let (parent, name) = (c.dir().clone(), c.name().to_os_string());
                let dir = localfs::on_dir(&parent, move |d| d.open_child(&name))
                    .await
                    .map_err(|e| SftpError::local("list", &c.path(), &e))?;
                Lister::start_local(Arc::new(dir)).await
            }
            Place::Remote(c, path) => Ok(Lister::Remote(Box::new(c.read_dir(path).await?))),
        }
    }

    async fn start_local(dir: Arc<localfs::Dir>) -> Result<Lister, SftpError> {
        let d2 = dir.clone();
        let it = localfs::on_dir(&dir, move |d| d.list())
            .await
            .map_err(|e| SftpError::local("list", d2.path(), &e))?;
        Ok(Lister::Local(dir, Some(Box::new(it))))
    }

    async fn next_batch(&mut self) -> Result<Option<Vec<Node>>, SftpError> {
        match self {
            Lister::Remote(r) => Ok(r.next_batch().await?.map(|v| {
                v.into_iter()
                    .map(|e| Node {
                        name: e.name.0,
                        os_name: None,
                        info: Info::from_attrs(&e.attrs),
                    })
                    .collect()
            })),
            Lister::Local(dir, it) => {
                let Some(mut iter) = it.take() else {
                    return Ok(None);
                };
                let d = dir.clone();
                let (iter, batch) = localfs::blocking(move || {
                    let r = iter.next_batch(&d, 256);
                    Ok((iter, r))
                })
                .await
                .map_err(|e| SftpError::local("list", dir.path(), &e))?;
                let batch = batch.map_err(|e| SftpError::local("list", dir.path(), &e))?;
                if batch.is_empty() {
                    return Ok(None);
                }
                *it = Some(iter);
                Ok(Some(
                    batch
                        .into_iter()
                        .map(|(os, m)| Node {
                            name: localfs::name_bytes(&os),
                            os_name: Some(os),
                            info: Info::from_lmeta(&m),
                        })
                        .collect(),
                ))
            }
        }
    }

    fn rejected(&self) -> usize {
        match self {
            Lister::Remote(r) => r.rejected().0,
            Lister::Local(..) => 0,
        }
    }
}

type FileDone = (Untrusted, u64, u64, Result<FileOutcome, SftpError>);

struct Job {
    src: Place,
    dst: Dest,
    info: Info,
    label: Untrusted,
    names: Arc<Mutex<NameSet>>,
}

/// A destination directory.
#[derive(Clone)]
enum DstDir {
    Local(Arc<localfs::Dir>),
    Remote(SftpClient, RemotePath),
}

impl DstDir {
    fn child(&self, name: &[u8]) -> Dest {
        match self {
            DstDir::Local(d) => Dest::Local {
                dir: d.clone(),
                name: localfs::os_name(name),
            },
            DstDir::Remote(c, p) => Dest::Remote(c.clone(), p.join(name)),
        }
    }
}

/// Why a walk (or a part of it) ended without finishing the listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WalkEnd {
    Done,
    /// A pause or cancel was seen *by the walker*: the signal is reported, never recomputed.
    Stopped(Signal),
    /// The consumer has left (a fatal error or a stop it saw): nobody takes jobs any more.
    ConsumerGone,
}

struct Ctx<'a> {
    run: &'a Run,
    /// Taken (dropped) when the walk ends, which ends the consumer's `recv`.
    jobs: Mutex<Option<mpsc::Sender<Job>>>,
    report: Mutex<TreeReport>,
    entries: AtomicU64,
    /// Entries the walk itself skips (links, devices): seen again by every attempt.
    walk_skipped: AtomicU64,
    /// Set (true) by the consumer when it leaves, to wake a walker blocked anywhere.
    abort: watch::Sender<bool>,
}

impl Ctx<'_> {
    fn rep(&self) -> std::sync::MutexGuard<'_, TreeReport> {
        self.report
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    fn walk_skip(&self) {
        self.rep().files_skipped += 1;
        self.walk_skipped.fetch_add(1, Ordering::Relaxed);
    }
    fn sender(&self) -> Option<mpsc::Sender<Job>> {
        self.jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
    fn close_jobs(&self) {
        self.jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }
    /// Await `f` unless a pause/cancel arrives or the consumer leaves.
    async fn guarded<T>(&self, f: impl std::future::Future<Output = T>) -> Result<T, WalkEnd> {
        let mut ab = self.abort.subscribe();
        tokio::select! {
            biased;
            s = self.run.ctl.wait_stop() => Err(WalkEnd::Stopped(s)),
            _ = ab.wait_for(|v| *v) => Err(WalkEnd::ConsumerGone),
            v = f => Ok(v),
        }
    }
}

pub(crate) struct TreeResult {
    pub report: TreeReport,
    pub stop: Option<Signal>,
}

fn merge_stop(a: Option<Signal>, b: Option<Signal>) -> Option<Signal> {
    match (a, b) {
        (Some(Signal::Cancel), _) | (_, Some(Signal::Cancel)) => Some(Signal::Cancel),
        (Some(s), _) | (_, Some(s)) => Some(s),
        _ => None,
    }
}

/// Transfer the directory `src` into the directory `dst` (created when missing).
pub(crate) async fn transfer_tree(
    run: &Run,
    src: &Place,
    dst: &Place,
) -> Result<TreeResult, SftpError> {
    let root = open_dst_root(dst, run.temps.inflight()).await?;
    // Which names are the same file is a property of the destination directory, not of the OS
    // this runs on: a case-insensitive mount on Linux needs the rules a Mac would use.
    let probed_run;
    let run = match &root {
        DstDir::Local(d) if !run.opts.name_rules.case_insensitive => {
            let d = d.clone();
            match localfs::on_dir(&d, |d| Ok(d.probe_case_insensitive())).await {
                Ok(Some(true)) => {
                    probed_run = Run {
                        opts: Arc::new(super::transfer::TransferOptions {
                            name_rules: super::path::LocalNameRules {
                                case_insensitive: true,
                                ..run.opts.name_rules
                            },
                            ..(*run.opts).clone()
                        }),
                        ..run.clone()
                    };
                    &probed_run
                }
                _ => run,
            }
        }
        _ => run,
    };
    run.tracker.counters.add_bytes_total(0);
    run.tracker.counters.add_files_total(0);
    let (tx, mut rx) = mpsc::channel::<Job>(64);
    let (abort, _) = watch::channel(false);
    let ctx = Ctx {
        run,
        jobs: Mutex::new(Some(tx)),
        report: Mutex::new(TreeReport::default()),
        entries: AtomicU64::new(0),
        walk_skipped: AtomicU64::new(0),
        abort,
    };
    let conc = run.opts.tree_concurrency.clamp(1, 64);

    let root_key = if run.opts.symlinks == SymlinkPolicy::Follow {
        dir_key(src).await.ok()
    } else {
        None
    };
    let ctx_ref = &ctx;
    let walker = async move {
        let r = walk(
            ctx_ref,
            src.clone(),
            root,
            0,
            root_key.into_iter().collect(),
            String::new(),
        )
        .await;
        run.tracker.totals_final();
        ctx_ref.close_jobs();
        r
    };
    // The consumer owns the receiver: when it leaves, the channel closes and a walker blocked
    // on a full channel is released at once.
    let consumer = async move {
        let mut inflight: FuturesUnordered<BoxFuture<'_, FileDone>> = FuturesUnordered::new();
        let mut stop: Option<Signal> = None;
        let mut fatal: Option<SftpError> = None;
        let mut open = true;
        loop {
            if (stop.is_some() || fatal.is_some()) && inflight.is_empty() {
                break;
            }
            tokio::select! {
                biased;
                Some((label, size, counted, res)) = inflight.next(), if !inflight.is_empty() => {
                    match res {
                        Ok(FileOutcome::Completed { bytes, destination, .. }) => {
                            ctx_ref.rep().files_completed += 1;
                            ctx_ref.rep().bytes += bytes;
                            run.temps.clear_failure(&label.to_string());
                            run.tracker.file_done();
                            run.emit(FileEvent::Completed { path: label, bytes, destination });
                        }
                        Ok(FileOutcome::Skipped(SkipReason::FinishedEarlier)) => {
                            // Done and counted by an earlier attempt: neither counted nor announced again.
                            let rem = size.saturating_sub(counted);
                            if rem > 0 {
                                run.tracker.add_bytes(rem);
                            }
                            run.tracker.file_done();
                        }
                        Ok(FileOutcome::Skipped(reason)) => {
                            ctx_ref.rep().files_skipped += 1;
                            run.temps.clear_failure(&label.to_string());
                            // Skipped bytes count as done so the bar still reaches the end.
                            let rem = size.saturating_sub(counted);
                            if rem > 0 {
                                run.tracker.add_bytes(rem);
                            }
                            run.tracker.file_done();
                            run.emit(FileEvent::Skipped { path: label, reason });
                        }
                        Ok(FileOutcome::Paused) => stop = merge_stop(stop, Some(Signal::Pause)),
                        Ok(FileOutcome::Cancelled) => stop = merge_stop(stop, Some(Signal::Cancel)),
                        Err(e) => {
                            if e.ends_session() || e.lost_session() || run.opts.fail_fast || run.over_cap() {
                                run.emit(FileEvent::Failed { path: label, error: e.clone() });
                                fatal = fatal.or(Some(e));
                            } else {
                                run.emit(FileEvent::Failed { path: label.clone(), error: e.clone() });
                                ctx_ref.rep().fail(label, e);
                                run.tracker.file_done();
                            }
                        }
                    }
                }
                job = rx.recv(), if open && inflight.len() < conc && stop.is_none() && fatal.is_none() => {
                    match job {
                        Some(j) => {
                            let size = j.info.size.unwrap_or(0);
                            inflight.push(Box::pin(async move {
                                // A file the user skipped before its turn is never opened.
                                let key = j.label.to_string();
                                let Some(fctl) = run.fctl.begin(&key, &run.ctl) else {
                                    // Whatever an earlier attempt left of it goes too.
                                    run.temps.remove_partial_of(&j.dst).await;
                                    return (j.label, size, 0, Ok(FileOutcome::Skipped(SkipReason::UserSkipped)));
                                };
                                let frun = Run { ctl: fctl, label: Some(j.label.clone()), ..run.clone() };
                                run.tracker.set_current(Some(j.label.clone()));
                                run.emit(FileEvent::Started { path: j.label.clone() });
                                let (r, counted) = transfer_file_counted(&frun, &j.src, &j.dst, &j.info, Some(&j.names), run.opts.symlinks == SymlinkPolicy::Follow).await;
                                run.fctl.end(&key);
                                // A file the user skipped ends as a cancel of that file alone.
                                let r = match r {
                                    Ok(FileOutcome::Cancelled) if frun.ctl.signal() == Signal::Cancel && frun.ctl.transfer_signal() != Signal::Cancel => {
                                        // Whatever an earlier attempt wrote of it goes too, wherever the skip caught the
                                        // file (writing, or still at a question: nothing was written in this pass).
                                        let gone = run.temps.remove_partial_of(&j.dst).await;
                                        if !gone && !j.dst.is_usable() {
                                            Err(SftpError::ConnectionLost("the partial file of a skipped file could not be removed".into()))
                                        } else {
                                            Ok(FileOutcome::Skipped(SkipReason::UserSkipped))
                                        }
                                    }
                                    r => r,
                                };
                                (j.label, size, counted, r)
                            }));
                        }
                        None => open = false,
                    }
                }
                s = run.ctl.wait_stop(), if stop.is_none() => stop = Some(s),
                else => {
                    if !open && inflight.is_empty() { break }
                    if inflight.is_empty() && (stop.is_some() || fatal.is_some()) { break }
                }
            }
            if !open && inflight.is_empty() {
                break;
            }
        }
        drop(rx);
        ctx_ref.abort.send_replace(true);
        (stop, fatal)
    };

    let (wr, (stop, fatal)) = tokio::join!(walker, consumer);
    let mut attempt = std::mem::take(&mut *ctx.rep());
    let walk_skipped = ctx.walk_skipped.load(Ordering::Relaxed);
    let mut stop = stop;
    let mut late: Option<SftpError> = None;
    match wr {
        Ok(WalkEnd::Done | WalkEnd::ConsumerGone) => {}
        // The walker saw a stop the consumer may not have (a pause followed by a quick resume):
        // report exactly what it saw; the queue then continues from the partial files.
        Ok(WalkEnd::Stopped(s)) => stop = merge_stop(stop, Some(s)),
        Err(e) if e.is_transient() || e.ends_session() => late = Some(e),
        Err(e) => attempt.fail(src.display(), e),
    }
    // What this attempt did joins what the earlier ones did, whatever way it ended.
    let report = run.temps.absorb_report(&attempt, walk_skipped);
    if let Some(e) = fatal {
        return Err(e);
    }
    if let Some(e) = late {
        return Err(e);
    }
    Ok(TreeResult { report, stop })
}

async fn open_dst_root(
    dst: &Place,
    inflight: &Arc<localfs::Inflight>,
) -> Result<DstDir, SftpError> {
    let by_path;
    let dst = if let Place::LocalIn(c) = dst {
        by_path = Place::Local(c.path());
        &by_path
    } else {
        dst
    };
    match dst {
        Place::Local(p) => {
            let pp = p.clone();
            let tracker = inflight.clone();
            let d = localfs::blocking_in(inflight, move || {
                std::fs::create_dir_all(&pp)?;
                localfs::Dir::open_root_tracked(&pp, &tracker)
            })
            .await
            .map_err(|e| SftpError::local("mkdir", p, &e))?;
            Ok(DstDir::Local(Arc::new(d)))
        }
        Place::Remote(c, p) => {
            c.mkdir_all(p, None).await?;
            Ok(DstDir::Remote(c.clone(), p.clone()))
        }
        Place::LocalIn(_) => Err(SftpError::Internal(
            "a walked entry is not a destination".into(),
        )),
    }
}

/// A canonical key for loop detection.
async fn dir_key(p: &Place) -> Result<Vec<u8>, SftpError> {
    match p {
        Place::LocalIn(c) => {
            let path = c.path();
            let c = tokio::fs::canonicalize(&path)
                .await
                .map_err(|e| SftpError::local("realpath", &path, &e))?;
            Ok(localfs::name_bytes(c.as_os_str()))
        }
        Place::Local(path) => {
            let c = tokio::fs::canonicalize(path)
                .await
                .map_err(|e| SftpError::local("realpath", path, &e))?;
            Ok(localfs::name_bytes(c.as_os_str()))
        }
        Place::Remote(c, path) => Ok(c.realpath(path).await?.as_bytes().to_vec()),
    }
}

/// Make (or open) the child directory `child` of `parent`; the bool says whether it is new.
async fn make_dst_dir(
    parent: &DstDir,
    name: &[u8],
    child: &Dest,
) -> Result<(DstDir, bool), SftpError> {
    match (parent, child) {
        (DstDir::Local(d), Dest::Local { name: n, .. }) => {
            let n = n.clone();
            let shown = d.path().join(&n);
            let r = localfs::on_dir(d, move |dir| {
                let made = match dir.lstat(&n)? {
                    Some(m) if m.kind == localfs::Kind::Dir => false,
                    Some(_) => {
                        return Err(std::io::Error::other(
                            "exists and is not a plain directory (a symbolic link or a file); refusing to write through it",
                        ));
                    }
                    None => {
                        dir.mkdir(&n)?;
                        true
                    }
                };
                // Opened without following links, so a swap after the check cannot redirect us.
                Ok((dir.open_child(&n)?, made))
            })
            .await;
            match r {
                Ok((sub, made)) => Ok((DstDir::Local(Arc::new(sub)), made)),
                Err(e) => Err(SftpError::Local {
                    op: "mkdir",
                    path: shown.display().to_string(),
                    message: e.to_string(),
                    transient: false,
                }),
            }
        }
        (DstDir::Remote(c, _), Dest::Remote(_, p)) => {
            let made = match c.try_lstat(p).await? {
                Some(a) if a.is_dir() => false,
                Some(_) => return Err(SftpError::Exists { path: p.display() }),
                None => {
                    c.mkdir(p, Some(0o700)).await?;
                    true
                }
            };
            let _ = name;
            Ok((DstDir::Remote(c.clone(), p.clone()), made))
        }
        _ => Err(SftpError::Internal("destination kinds do not match".into())),
    }
}

/// The names of one destination directory, claimed as entries are listed.
enum Claimed {
    Name(Vec<u8>),
    Refused(SftpError),
}

fn claim_name(
    o: &super::transfer::TransferOptions,
    dst: &DstDir,
    from_remote: bool,
    names: &Arc<Mutex<NameSet>>,
    raw: &[u8],
    ctx: &Ctx<'_>,
    shown: &Untrusted,
) -> Claimed {
    let mut ns = names
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match dst {
        DstDir::Local(_) => match sanitize_component(raw, o.name_rules) {
            Ok(clean) => {
                let (unique, collided) = ns.claim(&clean.name, o.name_rules);
                if clean.changed || collided {
                    let mut r = ctx.rep();
                    if r.renamed.len() < MAX_LIST {
                        r.renamed.push((shown.clone(), unique.clone()));
                    }
                }
                Claimed::Name(unique.into_bytes())
            }
            Err(e) => Claimed::Refused(e),
        },
        DstDir::Remote(..) => {
            if from_remote && o.remote_to_remote_names == RemoteNames::Sanitize {
                // Names a server picked must not mean something else on another server.
                const SAFE: LocalNameRules = LocalNameRules {
                    windows: true,
                    case_insensitive: false,
                    unicode_insensitive: false,
                };
                return match sanitize_component(raw, SAFE) {
                    Ok(clean) => {
                        let (unique, collided) = ns.claim(&clean.name, LocalNameRules::UNIX);
                        if clean.changed || collided {
                            let mut r = ctx.rep();
                            if r.renamed.len() < MAX_LIST {
                                r.renamed.push((shown.clone(), unique.clone()));
                            }
                        }
                        Claimed::Name(unique.into_bytes())
                    }
                    Err(e) => Claimed::Refused(e),
                };
            }
            match check_remote_name(raw) {
                Ok(()) if ns.reserve(&String::from_utf8_lossy(raw), LocalNameRules::UNIX) => {
                    Claimed::Name(raw.to_vec())
                }
                Ok(()) => Claimed::Refused(SftpError::InvalidName {
                    name: shown.clone(),
                    reason: "name collides with another entry or a temporary name",
                }),
                Err(e) => Claimed::Refused(e),
            }
        }
    }
}

fn walk<'a>(
    ctx: &'a Ctx<'a>,
    src: Place,
    dst: DstDir,
    depth: usize,
    ancestors: Vec<Vec<u8>>,
    rel: String,
) -> BoxFuture<'a, Result<WalkEnd, SftpError>> {
    Box::pin(async move {
        let run = ctx.run;
        let o = &*run.opts;
        if depth > o.max_depth {
            ctx.rep().warn(format!(
                "not descending into {}: deeper than {} levels",
                src.display(),
                o.max_depth
            ));
            return Ok(WalkEnd::Done);
        }
        let from_remote = matches!(src, Place::Remote(..));
        let mut lister = match ctx.guarded(Lister::open(&src)).await {
            Ok(Ok(l)) => l,
            Ok(Err(e)) if !e.is_transient() && !e.ends_session() => {
                ctx.rep().fail(src.display(), e);
                return Ok(WalkEnd::Done);
            }
            Ok(Err(e)) => return Err(e),
            Err(end) => return Ok(end),
        };
        let names = Arc::new(Mutex::new(NameSet::new()));
        // A remote directory that folds case: `A` and `a` of one tree are one name there (a reported
        // collision), not two files of which the second silently replaces our own copy of the first.
        if let DstDir::Remote(c, p) = &dst
            && super::transfer::remote_folds_case(&run.temps, c, p).await == Some(true)
        {
            names
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .fold_case();
        }
        loop {
            let sig = run.ctl.signal();
            if sig != Signal::Run {
                return Ok(WalkEnd::Stopped(sig));
            }
            let batch = match ctx.guarded(lister.next_batch()).await {
                Ok(r) => r?,
                Err(end) => return Ok(end),
            };
            let Some(batch) = batch else { break };
            for node in batch {
                if ctx.entries.fetch_add(1, Ordering::Relaxed) >= o.max_tree_entries {
                    return Err(SftpError::Limit(
                        "tree has more entries than the configured maximum",
                    ));
                }
                // 1. Names.
                // `leaf` is the server's name; `shown` the path from the transfer root, in full.
                let leaf = Untrusted::line(&String::from_utf8_lossy(&node.name), 120);
                let rel_child = format!("{rel}{}", String::from_utf8_lossy(&node.name));
                let shown = Untrusted::line(&rel_child, 8192);
                let dst_name =
                    match claim_name(o, &dst, from_remote, &names, &node.name, ctx, &leaf) {
                        Claimed::Name(n) => n,
                        Claimed::Refused(e) => {
                            ctx.rep().fail(shown, e);
                            continue;
                        }
                    };
                let child_dst = dst.child(&dst_name);
                let mut child_src = match (&src, &lister) {
                    (Place::Remote(c, d), _) => Place::Remote(c.clone(), d.join(&node.name)),
                    (_, Lister::Local(dir, _)) => Place::LocalIn(LocalChild::new(
                        dir.clone(),
                        node.os_name.clone().unwrap_or_default(),
                    )),
                    _ => {
                        return Err(SftpError::Internal(
                            "a local walk without a local listing".into(),
                        ));
                    }
                };

                // 2. By kind.
                let mut info = node.info.clone();
                let mut kind = info.kind;
                if kind == FileType::Unknown {
                    // The server listed no permissions: ask.
                    match child_src.lstat().await {
                        Ok(Some(i)) => {
                            info = i;
                            kind = info.kind;
                        }
                        Ok(None) => continue,
                        Err(e) if !e.is_transient() && !e.ends_session() => {
                            ctx.rep().fail(shown, e);
                            continue;
                        }
                        Err(e) => return Err(e),
                    }
                }
                let mut child_ancestors = None;
                if kind == FileType::Symlink {
                    match o.symlinks {
                        SymlinkPolicy::Skip => {
                            ctx.walk_skip();
                            continue;
                        }
                        SymlinkPolicy::CopyLink => {
                            copy_link(ctx, &child_src, &child_dst, &shown).await?;
                            continue;
                        }
                        SymlinkPolicy::Follow => match child_src.stat().await {
                            Ok(Some(t)) => {
                                info = t;
                                kind = info.kind;
                                // The user asked for links to be followed: reach this one by
                                // its path (a plain child is only ever opened without following).
                                let by_path = if let Place::LocalIn(c) = &child_src {
                                    Some(c.path())
                                } else {
                                    None
                                };
                                if let Some(pth) = by_path {
                                    child_src = Place::Local(pth);
                                }
                                if kind == FileType::Dir {
                                    match dir_key(&child_src).await {
                                        Ok(k)
                                            if ancestors.contains(&k)
                                                || k == dir_key(&src).await.unwrap_or_default() =>
                                        {
                                            ctx.rep().warn(format!(
                                                "symbolic link loop not followed: {}",
                                                child_src.display()
                                            ));
                                            continue;
                                        }
                                        Ok(k) => {
                                            let mut a = ancestors.clone();
                                            a.push(k);
                                            child_ancestors = Some(a);
                                        }
                                        Err(e) => {
                                            ctx.rep().fail(shown, e);
                                            continue;
                                        }
                                    }
                                }
                            }
                            Ok(None) => {
                                ctx.rep().warn(format!(
                                    "dangling symbolic link skipped: {}",
                                    child_src.display()
                                ));
                                continue;
                            }
                            Err(e) if !e.is_transient() && !e.ends_session() => {
                                ctx.rep().fail(shown, e);
                                continue;
                            }
                            Err(e) => return Err(e),
                        },
                    }
                }
                match kind {
                    FileType::Dir => {
                        let made = make_dst_dir(&dst, &dst_name, &child_dst).await;
                        let (sub, new) = match made {
                            Ok(x) => x,
                            Err(e) if !e.is_transient() && !e.ends_session() => {
                                ctx.rep().fail(shown, e);
                                continue;
                            }
                            Err(e) => return Err(e),
                        };
                        if new {
                            ctx.rep().dirs_created += 1;
                        }
                        let a = match child_ancestors {
                            Some(a) => a,
                            None if o.symlinks == SymlinkPolicy::Follow => {
                                let mut a = ancestors.clone();
                                match dir_key(&child_src).await {
                                    Ok(k) => {
                                        if !a.contains(&k) {
                                            a.push(k);
                                        }
                                    }
                                    Err(e) if e.is_transient() || e.ends_session() => {
                                        return Err(e);
                                    }
                                    Err(_) => {}
                                }
                                a
                            }
                            None => ancestors.clone(),
                        };
                        let end = walk(
                            ctx,
                            child_src,
                            sub.clone(),
                            depth + 1,
                            a,
                            format!("{rel_child}/"),
                        )
                        .await?;
                        if end != WalkEnd::Done {
                            return Ok(end);
                        }
                        // Directory permissions last, once its contents are in place, on the
                        // open directory (never by path).
                        if let (DstDir::Local(d), true, Some(m)) =
                            (&sub, o.preserve_permissions, info.mode)
                        {
                            let um = run.umask;
                            let m = m & 0o777;
                            let m = if o.exact_permissions { m } else { m & !um };
                            let mode = m | 0o700;
                            let r = localfs::on_dir(d, move |dir| dir.set_mode(mode)).await;
                            if let Err(e) = r
                                && !o.lenient_attributes
                            {
                                ctx.rep()
                                    .fail(shown, SftpError::local("chmod", d.path(), &e));
                            }
                        }
                    }
                    FileType::File => {
                        run.tracker.counters.add_bytes_total(info.size.unwrap_or(0));
                        run.tracker.counters.add_files_total(1);
                        let job = Job {
                            src: child_src,
                            dst: child_dst,
                            info,
                            label: shown,
                            names: names.clone(),
                        };
                        let Some(sender) = ctx.sender() else {
                            return Ok(WalkEnd::ConsumerGone);
                        };
                        match ctx.guarded(sender.send(job)).await {
                            Ok(Ok(())) => {}
                            Ok(Err(_)) => return Ok(WalkEnd::ConsumerGone),
                            Err(end) => return Ok(end),
                        }
                    }
                    _ => {
                        ctx.walk_skip();
                        ctx.rep()
                            .warn(format!("not a file, directory or link, skipped: {shown}"));
                    }
                }
            }
        }
        let rej = lister.rejected();
        if rej > 0 {
            ctx.rep().warn(format!(
                "{rej} name(s) in {} refused (separator, NUL, empty or repeated)",
                src.display()
            ));
        }
        Ok(WalkEnd::Done)
    })
}

async fn copy_link(
    ctx: &Ctx<'_>,
    src: &Place,
    dst: &Dest,
    shown: &Untrusted,
) -> Result<(), SftpError> {
    // Read the link's text.
    let text: Vec<u8> = match src {
        Place::LocalIn(c) => match localfs::link_text(&c.path()) {
            Ok(t) => t,
            Err(e) => {
                ctx.rep()
                    .fail(shown.clone(), SftpError::local("readlink", &c.path(), &e));
                return Ok(());
            }
        },
        Place::Local(p) => match localfs::link_text(p) {
            Ok(t) => t,
            Err(e) => {
                ctx.rep()
                    .fail(shown.clone(), SftpError::local("readlink", p, &e));
                return Ok(());
            }
        },
        Place::Remote(c, p) => match c.readlink(p).await {
            Ok(t) => t.as_bytes().to_vec(),
            Err(e) if !e.is_transient() && !e.ends_session() => {
                ctx.rep().fail(shown.clone(), e);
                return Ok(());
            }
            Err(e) => return Err(e),
        },
    };
    if text.contains(&0) || text.is_empty() {
        ctx.rep()
            .warn(format!("link with an unusable target skipped: {shown}"));
        return Ok(());
    }
    // A link never replaces anything: if the name is taken (a file, a directory, another link: the
    // user's, or an earlier copy) the link is skipped under every conflict policy, and that is
    // reported. Nothing is removed here. The create below fails if something appears in between.
    match dst.lstat().await {
        Ok(Some(_)) => {
            ctx.walk_skip();
            ctx.rep()
                .warn(format!("link {shown} not created: the name is taken"));
            ctx.run.emit(FileEvent::Skipped {
                path: shown.clone(),
                reason: SkipReason::LinkNameTaken,
            });
            return Ok(());
        }
        Ok(None) => {}
        Err(e) if !e.is_transient() && !e.ends_session() => {
            ctx.rep().fail(shown.clone(), e);
            return Ok(());
        }
        Err(e) => return Err(e),
    }
    let made = match dst {
        Dest::Local { dir, name } => {
            let (n, t) = (name.clone(), text.clone());
            localfs::on_dir(dir, move |d| d.symlink(&t, &n))
                .await
                .map_err(|e| SftpError::local("symlink", &dir.path().join(name), &e))
        }
        Dest::Remote(c, p) => c.symlink(RemotePath::new(text.clone()), p).await,
    };
    match made {
        Ok(()) => ctx.rep().links_created += 1,
        Err(e) if e.is_transient() || e.ends_session() => return Err(e),
        Err(e) => {
            // Windows without the privilege, a server that refuses links: not worth failing the tree.
            ctx.rep().warn(format!("link {shown} not created: {e}"));
            ctx.walk_skip();
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Review 2 ("uploads walk local source trees by path"): below the root a local source is
    /// reached through open directories, so a subdirectory swapped for a link after its parent was
    /// listed is refused, and a file swapped for a link is not read through it.
    #[tokio::test]
    async fn a_local_source_below_the_root_is_never_reached_through_a_link() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("root");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub").join("f"), b"inside").unwrap();
        std::fs::write(root.join("file"), b"inside").unwrap();
        let outside = d.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("secret"), b"SECRET").unwrap();
        std::fs::write(d.path().join("secret_file"), b"SECRET").unwrap();

        // The walk lists the root and hands out children made through its descriptor.
        let mut l = Lister::open(&Place::Local(root.clone())).await.unwrap();
        let Lister::Local(dir, _) = &l else {
            panic!("not a local listing")
        };
        let dir = dir.clone();
        let batch = l.next_batch().await.unwrap().unwrap();
        assert_eq!(batch.len(), 2);
        // ... and then the subdirectory and the file are swapped for links.
        std::fs::remove_dir_all(root.join("sub")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("sub")).unwrap();
        std::fs::remove_file(root.join("file")).unwrap();
        std::os::unix::fs::symlink(d.path().join("secret_file"), root.join("file")).unwrap();

        let sub = Place::LocalIn(LocalChild::new(dir.clone(), "sub".into()));
        assert!(
            Lister::open(&sub).await.is_err(),
            "a directory swapped for a link was descended into"
        );
        let file = Place::LocalIn(LocalChild::new(dir, "file".into()));
        let r = file.read_range(0, 10).await;
        assert!(
            r.is_err(),
            "a file swapped for a link was read through it: {r:?}"
        );
    }

    /// The listing is by descriptor and in batches.
    #[tokio::test]
    async fn a_local_listing_comes_in_batches_and_names_are_exact() {
        let d = tempfile::tempdir().unwrap();
        for i in 0..600 {
            std::fs::write(d.path().join(format!("n{i:03}")), b"x").unwrap();
        }
        let mut l = Lister::open(&Place::Local(d.path().into())).await.unwrap();
        let mut total = 0;
        let mut batches = 0;
        while let Some(b) = l.next_batch().await.unwrap() {
            assert!(b.len() <= 256);
            total += b.len();
            batches += 1;
        }
        assert_eq!((total, batches), (600, 3));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn follow_symlinks_tracks_plain_directories_in_ancestors_to_catch_loops() {
        use super::super::partial::TempFiles;
        use super::super::progress::Tracker;
        use super::super::transfer::{ControlToken, FileControl, TransferOptions};
        use std::time::Duration;

        tokio::time::timeout(Duration::from_secs(5), async {
            let d = tempfile::tempdir().unwrap();
            let src_root = d.path().join("src");
            let dst_root = d.path().join("dst");
            std::fs::create_dir_all(src_root.join("sub").join("inner")).unwrap();
            std::fs::write(src_root.join("sub").join("a.txt"), b"hello").unwrap();
            // Two-hop loop through plain directories: src -> sub -> inner -> ../sub.
            std::os::unix::fs::symlink(
                src_root.join("sub"),
                src_root.join("sub").join("inner").join("loop_to_sub"),
            )
            .unwrap();

            let opts = Arc::new(TransferOptions {
                symlinks: SymlinkPolicy::Follow,
                ..TransferOptions::default()
            });
            let tracker = Arc::new(Tracker::new(Duration::from_millis(10), Box::new(|_| {})));
            let run = Run {
                opts,
                ctl: ControlToken::new(),
                tracker,
                ask: Arc::new(tokio::sync::Mutex::new(())),
                temps: TempFiles::new(),
                umask: 0o022,
                files: None,
                fctl: FileControl::new(),
                label: None,
            };
            let res = transfer_tree(
                &run,
                &Place::Local(src_root),
                &Place::Local(dst_root.clone()),
            )
            .await
            .unwrap();
            assert_eq!(res.report.files_completed, 1, "sub must not be duplicated");
            assert!(
                res.report
                    .warnings
                    .iter()
                    .any(|w| w.as_str().contains("symbolic link loop not followed")),
                "expected loop warning: {:?}",
                res.report.warnings
            );
            assert!(dst_root.join("sub").join("a.txt").exists());
            assert!(
                !dst_root
                    .join("sub")
                    .join("inner")
                    .join("loop_to_sub")
                    .exists()
            );
        })
        .await
        .expect("follow_symlinks_tracks_plain_directories_in_ancestors_to_catch_loops timed out");
    }

    #[tokio::test]
    async fn tree_post_copy_skip_does_not_double_count_into_max_total_bytes() {
        use super::super::partial::TempFiles;
        use super::super::progress::Tracker;
        use super::super::transfer::{
            Conflict, ConflictAction, ConflictDecision, ConflictPolicy, ConflictResolver,
            ControlToken, FileControl, TransferOptions,
        };
        use std::time::Duration;

        tokio::time::timeout(Duration::from_secs(5), async {
            let d = tempfile::tempdir().unwrap();
            let src_root = d.path().join("src");
            let dst_root = d.path().join("dst");
            std::fs::create_dir_all(&src_root).unwrap();
            std::fs::create_dir_all(&dst_root).unwrap();
            std::fs::write(src_root.join("a.bin"), vec![b'x'; 100]).unwrap();

            let dst_race = dst_root.join("a.bin");
            let raced = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let raced_cb = raced.clone();
            let tracker = Arc::new(Tracker::new(
                Duration::from_millis(10),
                Box::new(move |snap| {
                    if snap.bytes_done > 0
                        && !raced_cb.swap(true, std::sync::atomic::Ordering::SeqCst)
                    {
                        let _ = std::fs::write(&dst_race, b"appeared-mid-copy");
                    }
                }),
            ));
            struct SkipResolver(Arc<std::sync::atomic::AtomicUsize>);
            impl ConflictResolver for SkipResolver {
                fn resolve<'a>(
                    &'a self,
                    _c: &'a Conflict,
                ) -> std::pin::Pin<
                    Box<dyn std::future::Future<Output = ConflictDecision> + Send + 'a>,
                > {
                    Box::pin(async move {
                        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        ConflictDecision {
                            action: ConflictAction::Skip,
                            apply_to_all: false,
                        }
                    })
                }
            }
            let asks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let opts = Arc::new(TransferOptions {
                conflict: ConflictPolicy::Ask,
                resolver: Some(Arc::new(SkipResolver(asks.clone()))),
                max_total_bytes: Some(150),
                keep_partial_on_failure: false,
                ..TransferOptions::default()
            });
            let run = Run {
                opts,
                ctl: ControlToken::new(),
                tracker: tracker.clone(),
                ask: Arc::new(tokio::sync::Mutex::new(())),
                temps: TempFiles::new(),
                umask: 0o022,
                files: None,
                fctl: FileControl::new(),
                label: None,
            };
            let res = transfer_tree(&run, &Place::Local(src_root), &Place::Local(dst_root))
                .await
                .unwrap();
            assert_eq!(asks.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(res.report.files_skipped, 1);
            assert_eq!(
                tracker
                    .counters
                    .bytes_done
                    .load(std::sync::atomic::Ordering::Relaxed),
                100
            );
        })
        .await
        .expect("tree_post_copy_skip_does_not_double_count_into_max_total_bytes timed out");
    }
}
