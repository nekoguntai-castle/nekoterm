//! Randomised queue test: long random sequences of pause, resume, cancel, requeue, "transfer
//! again", connection loss, skipped files and conflict answers on trees, local to local and
//! against the scripted server (upload and download), several transfers at once. After every
//! sequence the invariants of the engine are checked from the outside:
//!
//! * the checker knows the conflict policy and the answers given: under Skip (and an Ask that was
//!   answered Skip; a question nobody answers makes the transfer wait, it is never a skip) the user's file is byte for byte unchanged; under Rename the user's file is
//!   unchanged *and* a complete copy exists beside it, once per fresh start; only Overwrite
//!   (policy or answer) may replace a user's file, and then only by the complete copy;
//! * the user acts during pauses (delete a file, replace it with a file of the same or another
//!   size, create `x (1)`, create a name that looks like a temporary) and, since review 5, also
//!   *while a pass runs* (create the final name of a file that is being copied, plant a symbolic link
//!   at a visible temporary name): what the user did last is what must survive, unless a decision
//!   made *after* it allows replacing (an "Overwrite all" excuses only what the user did before
//!   the answer or within the attempt it was given in: a sticky answer does not outlive an attempt);
//! * a sentinel file outside the destination root, which planted links point at, is never touched,
//!   and the destination holds no link that the test did not plant;
//! * a server whose plain rename replaces (with and without `hardlink@openssh.com`), and sources
//!   that change while they are read (every destination file is one complete version of its
//!   source, never a mix);
//! * a server that refuses hidden names (every file then fails, nothing is touched) and one without
//!   `posix-rename` (killed between the steps of a replace) are part of the scenarios;
//! * `CleanedUp` is checked directly: when the event is seen no temporary of ours exists, and
//!   nothing in the destination changes afterwards (snapshot, wait, compare);
//! * no file of the user's is deleted or truncated (it is as it was, or, where the policy
//!   replaces it, the complete new file);
//! * every file reported `Completed` is there with the right content, and nothing else is
//!   partial (a file at a final name is a complete copy);
//! * no temporary file of ours is left once a cancel's clean-up has ended (and none after a
//!   completion);
//! * exactly one terminal event per transfer, and the states of every transfer follow the
//!   state machine;
//! * all slots are released (a fresh transfer runs at once) and nothing is left unfinished.
//!
//! `NEKOTERM_RANDOM_SEEDS` (default 16) seeds are run, starting at `NEKOTERM_RANDOM_BASE`
//! (default 1); a failure names its seed, which replays the same operation sequence (the
//! interleaving with the engine is the scheduler's).

use super::common;
use common::scripted_sftp::*;
use nekoterm_core::ssh::sftp::*;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct Rng(u64);
impl Rng {
    fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03 | 1)
    }
    fn next(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n.max(1)
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.next(100) < percent
    }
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

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    LocalToLocal,
    Upload,
    Download,
}

/// What a chain of transfers (enqueue, requeue, ...) moves. Fixed once the chain is built.
#[derive(Clone)]
struct Static {
    idx: usize,
    name: &'static str,
    files: Vec<(String, Vec<u8>)>,
    /// Where the destination is: a local directory or a remote path.
    dst_local: Option<PathBuf>,
    dst_remote: Option<String>,
    /// Every later version a source file has had (the sources of some seeds are rewritten while the
    /// transfers run); `files` holds the first. A destination file is correct if it is one of them.
    versions: Arc<Mutex<HashMap<String, Vec<Vec<u8>>>>>,
}

impl Static {
    fn want_is(&self, rel: &str, v: &[u8]) -> bool {
        self.want(rel).is_some_and(|w| w == v)
            || self
                .versions
                .lock()
                .unwrap()
                .get(rel)
                .is_some_and(|vs| vs.iter().any(|x| x == v))
    }
    fn prefix(&self) -> String {
        match (&self.dst_local, &self.dst_remote) {
            (Some(d), _) => format!("{}/", d.display()),
            (_, Some(r)) => format!("{r}/"),
            _ => String::new(),
        }
    }
    fn rel_of(&self, destination: &str) -> Option<String> {
        destination.strip_prefix(&self.prefix()).map(str::to_string)
    }
    fn want(&self, rel: &str) -> Option<&Vec<u8>> {
        self.files.iter().find(|(r, _)| r == rel).map(|(_, d)| d)
    }
}

struct Chain {
    st: Static,
    src: Location,
    dst: Location,
    opts: TransferOptions,
    ids: Vec<TransferId>,
    skipped: HashSet<String>,
    /// How many times the chain started from nothing (a fresh ledger): each may copy a file once more.
    fresh: usize,
}

struct World {
    mem: Mem,
    handles: Mutex<Vec<ServerHandle>>,
    connects: AtomicUsize,
    latency: Duration,
    /// The server refuses to create names ending in `.nekopart` (permission denied).
    deny_hidden: bool,
    posix_rename: bool,
    /// A plain rename replaces an existing file on this server; with or without `hardlink@openssh.com`.
    rename_replaces: bool,
    hardlink: bool,
    renames: Arc<AtomicUsize>,
    /// The destinations of the publishes at which a connection was lost (the connection is lost with other
    /// requests, a probe among them, in flight).
    lost: Arc<Mutex<Vec<String>>>,
    /// Some pipelined writes to temporary files go wrong (see the hook in `Provider`).
    write_faults: bool,
    writes: Arc<AtomicUsize>,
    /// The temporary files (absolute remote paths) that an injected write fault hit.
    faults: Arc<Mutex<Vec<String>>>,
}

struct Provider(Arc<World>);
impl ClientProvider for Provider {
    fn client(&self) -> futures_util::future::BoxFuture<'_, Result<SftpClient, SftpError>> {
        Box::pin(async move {
            self.0.connects.fetch_add(1, Ordering::SeqCst);
            let (deny, posix, n) = (
                self.0.deny_hidden,
                self.0.posix_rename,
                self.0.renames.clone(),
            );
            let lost = self.0.lost.clone();
            let (write_faults, writes) = (self.0.write_faults, self.0.writes.clone());
            let faults = self.0.faults.clone();
            let cell: Arc<Mutex<Option<ServerHandle>>> = Arc::new(Mutex::new(None));
            let cell2 = cell.clone();
            let hook = move |r: &Req| {
                if deny
                    && r.ty == OPEN
                    && r.path.as_deref().is_some_and(|p| p.ends_with(".nekopart"))
                {
                    return Hook::Reply(vec![status(r.id, FX_PERMISSION_DENIED)]);
                }
                // Review 6: a pipelined write goes wrong while the ones behind it succeed. Every third later write to a
                // temporary file either is answered "failure" (that file fails and keeps its partial file, which has
                // a hole above the contiguous end; the chain asks again), or is silently not executed and the
                // connection dies a moment later (it was queued in a worker when the connection died). The next
                // attempt must not resume past the hole (the partial file's size is the highest offset written).
                // (Only writes that are not the first of their file: a hole needs a write before it.)
                if write_faults
                    && r.ty == WRITE
                    && r.offset > 0
                    && r.path.as_deref().is_some_and(|p| p.ends_with(".nekopart"))
                {
                    let k = writes.fetch_add(1, Ordering::SeqCst);
                    // (At most two faults for one temporary file: with more, a file of many chunks fails again at every
                    // attempt and the chain never ends.)
                    let hit = faults
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|p| r.path.as_deref() == Some(p.as_str()))
                        .count();
                    if k % 3 == 2 && hit < 2 {
                        faults
                            .lock()
                            .unwrap()
                            .push(r.path.clone().unwrap_or_default());
                        if (k / 3) % 2 == 0 {
                            return Hook::Reply(vec![status(r.id, FX_FAILURE)]);
                        }
                        lost.lock()
                            .unwrap()
                            .push(r.path.clone().unwrap_or_default());
                        let h = cell2.lock().unwrap().clone();
                        if let Some(h) = h {
                            tokio::spawn(async move {
                                tokio::time::sleep(Duration::from_millis(3)).await;
                                h.kill();
                            });
                        }
                        return Hook::Silence;
                    }
                }
                // The publishing rename (also the steps of a replace without posix-rename) is where the
                // connection is lost, in both ways that matter: before the server did it (a replace is then
                // half done), and after (it did it, and the answer never arrived).
                let publishing = (r.ty == RENAME
                    || (r.ty == EXTENDED
                        && matches!(
                            r.ext.as_deref(),
                            Some("posix-rename@openssh.com" | "hardlink@openssh.com")
                        )))
                    && r.path2
                        .as_deref()
                        .is_some_and(|p| !p.ends_with(".nekopart"));
                if publishing {
                    let which = n.fetch_add(1, Ordering::SeqCst) % 4;
                    if which < 2 {
                        lost.lock()
                            .unwrap()
                            .push(r.path2.clone().unwrap_or_default());
                    }
                    match which {
                        0 => return Hook::Kill,
                        1 => {
                            let h = cell2.lock().unwrap().clone();
                            if let Some(h) = h {
                                tokio::spawn(async move {
                                    tokio::time::sleep(Duration::from_millis(1)).await;
                                    h.kill();
                                });
                            }
                            return Hook::Park("lost answer".into());
                        }
                        _ => {}
                    }
                }
                Hook::Pass
            };
            let (c, h) = serve(
                &self.0.mem,
                ServerCfg {
                    posix_rename: posix,
                    rename_replaces: self.0.rename_replaces,
                    hardlink: self.0.hardlink,
                    latency: self.0.latency,
                    readdir_batch: 3,
                    ..ServerCfg::default()
                },
                hook,
            )
            .await;
            *cell.lock().unwrap() = Some(h.clone());
            self.0.handles.lock().unwrap().push(h);
            Ok(c)
        })
    }
}

fn files_local(root: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let mut todo = vec![(root.to_path_buf(), String::new())];
    while let Some((d, rel)) = todo.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let r = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            match e.file_type() {
                Ok(t) if t.is_dir() => todo.push((e.path(), r)),
                // (A link is not a regular file: `links_local` lists those.)
                Ok(t) if t.is_symlink() => {}
                _ => out.push((r, e.path())),
            }
        }
    }
    out
}

/// The symbolic links under a local root: relative path -> target.
fn links_local(root: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut todo = vec![(root.to_path_buf(), String::new())];
    while let Some((d, rel)) = todo.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let r = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            match e.file_type() {
                Ok(t) if t.is_dir() => todo.push((e.path(), r)),
                Ok(t) if t.is_symlink() => out.push((
                    r,
                    std::fs::read_link(e.path())
                        .map(|t| t.display().to_string())
                        .unwrap_or_default(),
                )),
                _ => {}
            }
        }
    }
    out
}

/// Every symbolic link at a chain's destination: relative path -> target.
fn link_snapshot(world: &World, c: &Static) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(d) = &c.dst_local {
        out.extend(links_local(d));
    }
    if let Some(r) = &c.dst_remote {
        for path in world.mem.all() {
            if let Some(rel) = path.strip_prefix(&format!("{r}/"))
                && world.mem.kind(&path) == Some(Node::Link)
            {
                out.insert(
                    rel.to_string(),
                    world.mem.readlink(&path).unwrap_or_default(),
                );
            }
        }
    }
    out
}

/// What the sentinel file holds. Nothing may ever change it: planted links point at it.
const SENTINEL: &[u8] = b"SENTINEL: a file outside the destination, never to be touched";
const SENTINEL_REMOTE: &str = "/outside/sentinel";

/// Every regular file at a chain's destination: relative path -> content.
fn snapshot(world: &World, c: &Static) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    if let Some(d) = &c.dst_local {
        for (rel, p) in files_local(d) {
            out.insert(rel, std::fs::read(p).unwrap_or_default());
        }
    }
    if let Some(r) = &c.dst_remote {
        for path in world.mem.all() {
            if let Some(rel) = path.strip_prefix(&format!("{r}/"))
                && world.mem.kind(&path) == Some(Node::File)
            {
                out.insert(rel.to_string(), world.mem.read(&path).unwrap_or_default());
            }
        }
    }
    out
}

/// Did the user rewrite, while a pass ran, the very name that "keep both" gave the copy of `rel`, the name the
/// engine reported for its copy (`reported`: the destinations of the `Completed` events of the chain)? The engine
/// had looked at that name before the act, made the copy there, and what the user left is what survives; a
/// rewrite while the chain was paused is not an excuse (the next pass looks again), nor is a write to a name
/// that looks like a copy but is not the one the engine reported.
fn copy_rewritten_live(
    user: &[UserEv],
    chain: usize,
    rel: &str,
    reported: &HashSet<String>,
) -> bool {
    user.iter().any(|u| {
        u.chain == chain
            && u.live
            && base_of_renamed(&u.name).as_deref() == Some(rel)
            && reported.contains(&u.name)
    })
}

/// `a/b (2).bin` -> `a/b.bin` (what "keep both" makes of a name).
fn base_of_renamed(rel: &str) -> Option<String> {
    let (dir, name) = rel.rsplit_once('/').map_or(("", rel), |(d, n)| (d, n));
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    let open = stem.rfind(" (")?;
    let digits = stem[open + 2..].strip_suffix(')')?;
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let n = format!("{}{ext}", &stem[..open]);
    Some(if dir.is_empty() {
        n
    } else {
        format!("{dir}/{n}")
    })
}

/// What the user did to a name, last write wins.
#[derive(Clone, Debug)]
struct UserEv {
    seq: u64,
    chain: usize,
    name: String,
    /// `None`: deleted.
    content: Option<Vec<u8>>,
    /// The attempt of the chain this belongs to (how many times a transfer of the chain had gone
    /// `Running`; an act while paused belongs to the attempt that follows).
    epoch: u64,
    /// Done while a pass was running: the engine may have looked at the name before the act, so a completed
    /// chain need not have kept both beside it.
    live: bool,
}

#[derive(Clone, Debug)]
struct Ans {
    seq: u64,
    chain: usize,
    name: String,
    action: ConflictAction,
    all: bool,
    /// The attempt of the chain the answer was given in.
    epoch: u64,
}

#[derive(Default)]
struct Shared {
    seq: AtomicU64,
    user: Mutex<Vec<UserEv>>,
    answers: Mutex<Vec<Ans>>,
    violations: Mutex<Vec<String>>,
    /// Transfers that went `Running`, per chain.
    started: Mutex<HashMap<usize, u64>>,
    /// Links the test planted: (chain, relative name).
    planted: Mutex<HashSet<(usize, String)>>,
    /// What the user did, for the failure report (the engine's events are in the other log).
    notes: Mutex<Vec<String>>,
}

impl Shared {
    fn next_seq(&self) -> u64 {
        self.seq.fetch_add(1, Ordering::SeqCst) + 1
    }
    fn epoch(&self, chain: usize) -> u64 {
        self.started
            .lock()
            .unwrap()
            .get(&chain)
            .copied()
            .unwrap_or(0)
    }
}

fn chain_of(statics: &[Static], destination: &str) -> Option<usize> {
    statics.iter().position(|c| {
        let p = c.prefix();
        destination == p.trim_end_matches('/') || destination.starts_with(&p)
    })
}

async fn run_seed(seed: u64) -> Result<(), String> {
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    // (The bound is here, not around the call, so that a seed that hangs still says what it saw.)
    let r = match tokio::time::timeout(Duration::from_secs(170), run_seed_inner(seed, log.clone()))
        .await
    {
        Ok(r) => r,
        Err(_) => Err("timed out".to_string()),
    };
    r.map_err(|e| {
        let g = log.lock().unwrap();
        let from = g.len().saturating_sub(400);
        format!(
            "{e}\n--- events (the last {}) ---\n{}",
            g.len() - from,
            g[from..].join("\n")
        )
    })
}

/// An empty file of a probe (the rename probe, the case probe) whose removal a lost connection cut short: only
/// when a connection was lost at a publish of that chain (`lost`), never otherwise.
fn probe_leftover(leaf: &str, content: &[u8], lost: bool) -> bool {
    lost && content.is_empty() && leaf.starts_with(".probe.")
}

/// Did an injected write fault hit this temporary file (a path relative to the chain's destination)?
fn faulted(world: &World, st: &Static, rel: &str) -> bool {
    let full = format!("{}{rel}", st.prefix());
    world.faults.lock().unwrap().contains(&full)
}

/// The final name a temporary name (`dir/.NAME.<16 hex>[-N].nekopart`) was made for.
fn final_of_temp(rel: &str) -> Option<String> {
    let (dir, leaf) = rel.rsplit_once('/').map_or(("", rel), |(d, n)| (d, n));
    let inner = leaf.strip_prefix('.')?.strip_suffix(".nekopart")?;
    let inner = match inner.rfind('-') {
        Some(i) if inner[i + 1..].chars().all(|c| c.is_ascii_digit()) && i + 1 < inner.len() => {
            &inner[..i]
        }
        _ => inner,
    };
    let name = inner.get(..inner.len().checked_sub(17)?)?;
    Some(if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    })
}

/// Was a connection lost at a publish under this chain's destination?
fn lost_in(world: &World, st: &Static) -> bool {
    let prefix = st.prefix();
    !prefix.is_empty()
        && world
            .lost
            .lock()
            .unwrap()
            .iter()
            .any(|p| p == "*" || p.starts_with(&prefix))
}

fn temp_like(rel: &str, n: u64) -> String {
    let (dir, name) = rel.rsplit_once('/').map_or(("", rel), |(d, n)| (d, n));
    let hex = format!(
        "{:016x}",
        0x0123_4567_89ab_cdefu64 ^ (n.wrapping_mul(0x9E37_79B9_7F4A_7C15))
    );
    let t = format!(".{name}.{hex}.nekopart");
    if dir.is_empty() {
        t
    } else {
        format!("{dir}/{t}")
    }
}

async fn run_seed_inner(seed: u64, log_out: Arc<Mutex<Vec<String>>>) -> Result<(), String> {
    let mut rng = Rng::new(seed);
    let kind = [Kind::LocalToLocal, Kind::Upload, Kind::Download][rng.next(3) as usize];
    // Scenario: the conflict policy, and whether the user has files at the destination.
    let scenario = rng.next(5);
    let (policy, user_files) = match scenario {
        0 => (
            [
                ConflictPolicy::Overwrite,
                ConflictPolicy::Skip,
                ConflictPolicy::Rename,
                ConflictPolicy::Ask,
            ][rng.next(4) as usize],
            true,
        ),
        1 => (
            [
                ConflictPolicy::Skip,
                ConflictPolicy::Rename,
                ConflictPolicy::Ask,
            ][rng.next(3) as usize],
            true,
        ),
        2 => (
            [ConflictPolicy::Overwrite, ConflictPolicy::Rename][rng.next(2) as usize],
            rng.chance(60),
        ),
        3 => (ConflictPolicy::Ask, true),
        _ => (
            [
                ConflictPolicy::Overwrite,
                ConflictPolicy::Rename,
                ConflictPolicy::Ask,
            ][rng.next(3) as usize],
            true,
        ),
    };
    // Server variants (a remote destination only).
    let deny_hidden = kind == Kind::Upload && rng.chance(15);
    let posix_rename = !(kind == Kind::Upload && rng.chance(40));
    // With hidden names refused no temporary file can be made: every file fails (AtomicUnavailable). On a server
    // without `posix-rename` a file that exists cannot be replaced: that file fails (ReplaceUnavailable), the
    // user's file untouched, and the others go on.
    // A server whose plain rename replaces (some do): the engine publishes new names with a hard link where the server has
    // one; without it a file that is not decided about cannot be published safely, so such files fail
    // (`NoReplaceUnavailable`), and a replace of a decided file (posix-rename) still works.
    let rename_replaces = kind == Kind::Upload && rng.chance(25);
    let hardlink = kind == Kind::Upload && rng.chance(50);
    let no_publish = rename_replaces && !hardlink;
    // Some seeds rewrite their sources while the transfers run.
    let mutate_sources = rng.chance(20);
    let expect_fail = deny_hidden
        || no_publish
        || mutate_sources
        || (!posix_rename && matches!(policy, ConflictPolicy::Overwrite | ConflictPolicy::Ask));
    let latency = Duration::from_millis(rng.next(3));
    let world = Arc::new(World {
        mem: Mem::new(),
        handles: Mutex::new(Vec::new()),
        connects: AtomicUsize::new(0),
        latency,
        deny_hidden,
        posix_rename,
        rename_replaces,
        hardlink,
        renames: Arc::new(AtomicUsize::new(0)),
        lost: Arc::new(Mutex::new(Vec::new())),
        // (From a generator of its own: the other choices of a seed stay what they were.)
        write_faults: kind == Kind::Upload && Rng::new(seed ^ 0xFA17).chance(35),
        writes: Arc::new(AtomicUsize::new(0)),
        faults: Arc::new(Mutex::new(Vec::new())),
    });
    world.mem.dir("/up");
    let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
    // A file outside every destination, which links planted by the test point at.
    let sentinel = tmp.path().join("sentinel");
    std::fs::write(&sentinel, SENTINEL).map_err(|e| e.to_string())?;
    world.mem.file(SENTINEL_REMOTE, SENTINEL.to_vec(), 0o644, 3);
    let q = TransferQueue::new(QueueConfig {
        max_total: 2,
        retry: RetryPolicy {
            max_attempts: 200,
            base_delay: Duration::from_millis(5),
            max_delay: Duration::from_millis(25),
        },
        conflict_timeout: Duration::from_secs(3),
    })
    .map_err(|e| e.to_string())?;
    let ep = q.add_endpoint(Arc::new(Provider(world.clone())), 2);

    // The files of one chain: a few directories, sizes that take a moment at the rate limit,
    // names that make trouble (`g` and `g (1)`, names that look like temporaries, names that
    // differ only in case).
    let nfiles = 5 + rng.next(5) as usize;
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    for i in 0..nfiles {
        let dir = match rng.next(3) {
            0 => String::new(),
            1 => "d1/".to_string(),
            _ => "d1/d2/".to_string(),
        };
        let ext = if rng.chance(50) { ".bin" } else { "" };
        files.push((
            format!("{dir}f{i}{ext}"),
            pat(40_000 + rng.next(220_000) as usize, i as u8 + seed as u8),
        ));
    }
    for (n, extra) in [
        "g",
        "g (1)",
        "h.nekopart",
        "d1/.k.00112233aabbccdd.nekopart",
    ]
    .into_iter()
    .enumerate()
    {
        if rng.chance(70) {
            files.push((
                extra.to_string(),
                pat(3_000 + rng.next(30_000) as usize, 100 + n as u8),
            ));
        }
    }
    if rng.chance(50) {
        files.push(("Cc.txt".to_string(), pat(5_000, 7)));
        files.push(("cc.txt".to_string(), pat(6_000, 8)));
    }
    let shared = Arc::new(Shared::default());
    let mut chains: Vec<Chain> = Vec::new();
    for (ci, name) in ["a", "b"].into_iter().enumerate() {
        let mut o = TransferOptions {
            name_rules: LocalNameRules::UNIX,
            progress_interval: Duration::from_millis(5),
            ..TransferOptions::default()
        };
        o.conflict = policy;
        o.tree_concurrency = 1 + rng.next(3) as usize;
        o.rate_limit = Some(1_000_000 + rng.next(3_000_000));
        o.chunk_size = [16 * 1024, 64 * 1024, 255 * 1024][rng.next(3) as usize];
        o.preserve_mtime = rng.chance(60);
        let mut user: Vec<(String, Vec<u8>)> = Vec::new();
        if user_files {
            for (rel, _) in &files {
                if rng.chance(30) {
                    user.push((rel.clone(), format!("USER FILE of {rel}").into_bytes()));
                }
                // The user's own `x (1)` and a name shaped like our temporaries (not ours).
                if rng.chance(8) {
                    user.push((
                        format!("{rel} (1)"),
                        format!("USER ONE of {rel}").into_bytes(),
                    ));
                }
                if rng.chance(8) {
                    user.push((
                        temp_like(rel, ci as u64 + 1),
                        format!("USER TEMPLIKE of {rel}").into_bytes(),
                    ));
                }
            }
        }
        // Where the files come from and go to.
        let (src, dst, dst_local, dst_remote) = match kind {
            Kind::LocalToLocal => {
                let s = tmp.path().join(format!("src_{name}"));
                let d = tmp.path().join(format!("dst_{name}"));
                (
                    Location::Local(s),
                    Location::Local(d.clone()),
                    Some(d),
                    None,
                )
            }
            Kind::Upload => {
                let s = tmp.path().join(format!("src_{name}"));
                (
                    Location::Local(s),
                    Location::Remote(ep, format!("/up/{name}").as_str().into()),
                    None,
                    Some(format!("/up/{name}")),
                )
            }
            Kind::Download => {
                let d = tmp.path().join(format!("dst_{name}"));
                (
                    Location::Remote(ep, format!("/srcs/{name}").as_str().into()),
                    Location::Local(d.clone()),
                    Some(d),
                    None,
                )
            }
        };
        // Create the source tree and the user's files.
        for (rel, data) in &files {
            match &src {
                Location::Local(s) => {
                    let p = s.join(rel);
                    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                    std::fs::write(&p, data).unwrap();
                }
                Location::Remote(_, rp) => world.mem.file(
                    &format!("{}/{rel}", String::from_utf8_lossy(rp.as_bytes())),
                    data.clone(),
                    0o644,
                    1_700_000_000 + ci as u32,
                ),
            }
        }
        for (rel, data) in &user {
            match (&dst_local, &dst_remote) {
                (Some(d), _) => {
                    let p = d.join(rel);
                    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                    std::fs::write(&p, data).unwrap();
                }
                (_, Some(r)) => world
                    .mem
                    .file(&format!("{r}/{rel}"), data.clone(), 0o644, 5),
                _ => {}
            }
            shared.user.lock().unwrap().push(UserEv {
                seq: 0,
                chain: ci,
                name: rel.clone(),
                content: Some(data.clone()),
                epoch: 0,
                live: false,
            });
        }
        let st = Static {
            idx: ci,
            name,
            files: files.clone(),
            dst_local,
            dst_remote,
            versions: Arc::new(Mutex::new(HashMap::new())),
        };
        chains.push(Chain {
            st,
            src,
            dst,
            opts: o,
            ids: Vec::new(),
            skipped: HashSet::new(),
            fresh: 0,
        });
    }
    let statics: Arc<Vec<Static>> = Arc::new(chains.iter().map(|c| c.st.clone()).collect());

    // Event collection.
    let ev = q.events();
    #[derive(Default, Clone)]
    struct Seen {
        states: HashMap<TransferId, Vec<TransferState>>,
        completed: HashMap<TransferId, Vec<String>>,
        /// The last event of each file of each transfer: what it was (`Started`, `Completed`, `Failed`).
        file_last: HashMap<(TransferId, String), &'static str>,
        /// How many times each file of each transfer failed with the injected write error.
        injected_failed: HashMap<(TransferId, String), usize>,
        questions: usize,
        log: Vec<String>,
    }
    let seen = Arc::new(Mutex::new(Seen::default()));
    let collector = {
        let seen = seen.clone();
        let (shared, statics, world, q) =
            (shared.clone(), statics.clone(), world.clone(), q.clone());
        let mut r = Rng::new(seed ^ 0xABCD);
        let log_out = log_out.clone();
        tokio::spawn(async move {
            let mut keep: Vec<ConflictRequest> = Vec::new();
            let mut pending: HashMap<u64, String> = HashMap::new();
            loop {
                let e = ev.recv().await;
                if !matches!(e, QueueEvent::Progress { .. }) {
                    let line: String = format!("{:?}", e).chars().take(260).collect();
                    log_out.lock().unwrap().push(line.clone());
                    seen.lock().unwrap().log.push(line);
                }
                match e {
                    QueueEvent::State { id, state, .. } => {
                        if state == TransferState::Running
                            && let Some(ci) = q
                                .transfers()
                                .iter()
                                .find(|t| t.id == id)
                                .and_then(|t| chain_of(&statics, &t.destination.to_string()))
                        {
                            *shared.started.lock().unwrap().entry(ci).or_default() += 1;
                        }
                        seen.lock()
                            .unwrap()
                            .states
                            .entry(id)
                            .or_default()
                            .push(state)
                    }
                    QueueEvent::File {
                        id,
                        event:
                            FileEvent::Completed {
                                path, destination, ..
                            },
                        ..
                    } => {
                        let mut g = seen.lock().unwrap();
                        g.file_last.insert((id, path.to_string()), "Completed");
                        g.completed
                            .entry(id)
                            .or_default()
                            .push(destination.to_string());
                    }
                    QueueEvent::File {
                        id,
                        event: FileEvent::Failed { path, error },
                        ..
                    } => {
                        let mut g = seen.lock().unwrap();
                        g.file_last.insert((id, path.to_string()), "Failed");
                        let e = format!("{error:?}");
                        if e.contains("op: \"write\"") && e.contains("StatusCode(4)") {
                            *g.injected_failed.entry((id, path.to_string())).or_default() += 1;
                        }
                    }
                    QueueEvent::File {
                        id,
                        event: FileEvent::Started { path },
                        ..
                    } => {
                        seen.lock()
                            .unwrap()
                            .file_last
                            .insert((id, path.to_string()), "Started");
                    }
                    QueueEvent::Conflict { request, .. } => {
                        seen.lock().unwrap().questions += 1;
                        pending
                            .insert(request.request_id, request.conflict.destination.to_string());
                        let choices = [
                            ConflictAction::Skip,
                            ConflictAction::Rename,
                            ConflictAction::Overwrite,
                        ];
                        let a = choices[r.next(choices.len() as u64) as usize];
                        if r.chance(15) {
                            // Leave this one open: after the timeout the transfer waits for an answer (never a skip) and the settle loop resumes it, which asks again.
                            keep.push(request);
                        } else {
                            request.answer(ConflictDecision {
                                action: a,
                                apply_to_all: r.chance(20),
                            });
                        }
                        if keep.len() > 20 {
                            keep.remove(0);
                        }
                    }
                    QueueEvent::ConflictClosed {
                        request_id,
                        reason: ConflictClosed::Answered(d),
                        ..
                    } => {
                        if let Some(dest) = pending.remove(&request_id)
                            && let Some(ci) = chain_of(&statics, &dest)
                        {
                            let name = statics[ci].rel_of(&dest).unwrap_or_default();
                            let seq = shared.next_seq();
                            shared.answers.lock().unwrap().push(Ans {
                                seq,
                                chain: ci,
                                name,
                                action: d.action,
                                all: d.apply_to_all,
                                epoch: shared.epoch(ci),
                            });
                        }
                    }
                    QueueEvent::CleanedUp { id } => {
                        // The clean-up is over: no temporary of ours exists, and nothing changes any more.
                        let Some(info) = q.transfers().into_iter().find(|t| t.id == id) else {
                            continue;
                        };
                        let Some(ci) = chain_of(&statics, &info.destination.to_string()) else {
                            continue;
                        };
                        let busy = {
                            let (q, statics) = (q.clone(), statics.clone());
                            move || {
                                q.transfers().iter().any(|t| {
                                    t.state == TransferState::Running
                                        && chain_of(&statics, &t.destination.to_string())
                                            == Some(ci)
                                })
                            }
                        };
                        if busy() {
                            continue;
                        }
                        let started0 = shared
                            .started
                            .lock()
                            .unwrap()
                            .get(&ci)
                            .copied()
                            .unwrap_or(0);
                        let users0 = shared.user.lock().unwrap().len();
                        let snap1 = snapshot(&world, &statics[ci]);
                        let user_names: HashSet<String> = shared
                            .user
                            .lock()
                            .unwrap()
                            .iter()
                            .filter(|u| u.chain == ci)
                            .map(|u| u.name.clone())
                            .collect();
                        for rel in snap1.keys() {
                            let leaf = rel.rsplit('/').next().unwrap_or(rel);
                            // (A probe whose removal a lost connection cut short is an empty hidden file, see `check_chain`.)
                            if is_partial_name(leaf.as_bytes())
                                // (A write fault fails a file for good and its partial file stays: only a
                                // temporary file that a fault hit may be there.)
                                && !faulted(&world, &statics[ci], rel)
                                && !probe_leftover(leaf, &snap1[rel], lost_in(&world, &statics[ci]))
                                && statics[ci].want(rel).is_none()
                                && !user_names.contains(rel)
                            {
                                shared.violations.lock().unwrap().push(format!("chain {}: {id:?} CleanedUp was announced but {rel} (a temporary of ours) is still there ({} bytes)", statics[ci].name, snap1[rel].len()));
                            }
                        }
                        let (shared2, statics2, world2, busy2) =
                            (shared.clone(), statics.clone(), world.clone(), busy.clone());
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(250)).await;
                            if busy2()
                                || shared2
                                    .started
                                    .lock()
                                    .unwrap()
                                    .get(&ci)
                                    .copied()
                                    .unwrap_or(0)
                                    != started0
                                || shared2.user.lock().unwrap().len() != users0
                            {
                                return;
                            }
                            let snap2 = snapshot(&world2, &statics2[ci]);
                            if snap2 != snap1 {
                                let changed: Vec<&String> = snap1
                                    .keys()
                                    .chain(snap2.keys())
                                    .filter(|k| snap1.get(*k) != snap2.get(*k))
                                    .take(4)
                                    .collect();
                                shared2.violations.lock().unwrap().push(format!("chain {}: {id:?} files changed after CleanedUp was announced: {changed:?}", statics2[ci].name));
                            }
                        });
                    }
                    _ => {}
                }
            }
        })
    };

    let spec_of = |c: &Chain| TransferSpec {
        source: c.src.clone(),
        destination: c.dst.clone(),
        options: c.opts.clone(),
        priority: 0,
    };
    for c in &mut chains {
        let id = q.enqueue(spec_of(c)).map_err(|e| format!("enqueue: {e}"))?;
        c.ids.push(id);
    }

    // Some seeds rewrite their sources while the transfers run (every version is recorded first, so
    // the checker knows what a complete copy may look like).
    let mut mutators = Vec::new();
    if mutate_sources {
        for c in &chains {
            let (st, src) = (c.st.clone(), c.src.clone());
            let (world, shared) = (world.clone(), shared.clone());
            let mut r = Rng::new(seed ^ 0x5151 ^ c.st.idx as u64);
            mutators.push(tokio::spawn(async move {
                for _ in 0..(6 + r.next(8)) {
                    tokio::time::sleep(Duration::from_millis(30 + r.next(90))).await;
                    let (rel, _) = &st.files[r.next(st.files.len() as u64) as usize];
                    let data = pat(40_000 + r.next(220_000) as usize, 9 + r.next(200) as u8);
                    let ver = shared.next_seq();
                    st.versions
                        .lock()
                        .unwrap()
                        .entry(rel.clone())
                        .or_default()
                        .push(data.clone());
                    match &src {
                        Location::Local(s) => {
                            let p = s.join(rel);
                            if std::fs::write(&p, &data).is_ok() {
                                let _ =
                                    std::fs::File::options().write(true).open(&p).and_then(|f| {
                                        f.set_modified(
                                            std::time::UNIX_EPOCH
                                                + Duration::from_secs(2_000_000 + ver),
                                        )
                                    });
                            }
                        }
                        Location::Remote(_, rp) => world.mem.file(
                            &format!("{}/{rel}", String::from_utf8_lossy(rp.as_bytes())),
                            data,
                            0o644,
                            2_000_000 + ver as u32,
                        ),
                    }
                }
            }));
        }
    }

    // The random operations.
    let nops = 25 + rng.next(40);
    for _ in 0..nops {
        let ci = rng.next(chains.len() as u64) as usize;
        let id = *chains[ci].ids.last().unwrap();
        match rng.next(19) {
            0..=2 => {
                q.pause(id);
            }
            16..=18 => {
                // The user acts while a pass runs (creates a name that is being copied, plants a link).
                if q.state(id) == Some(TransferState::Running) {
                    user_acts(&world, &chains[ci].st, &shared, &mut rng, &sentinel, true);
                }
            }
            3..=5 => {
                q.resume(id);
            }
            6 => {
                q.cancel(id);
            }
            7 | 8 => {
                // After a terminal state: continue it, or start it again from nothing, or (right
                // after a cancel, clean-up maybe still running) enqueue the same thing.
                let st = q.state(id);
                if st.as_ref().is_some_and(|s| s.is_terminal()) {
                    let mut fresh = st == Some(TransferState::Completed);
                    let new = match rng.next(3) {
                        0 => q.requeue(id),
                        1 => {
                            fresh = true;
                            q.transfer_again(id)
                        }
                        _ => {
                            fresh = true;
                            q.enqueue(spec_of(&chains[ci]))
                        }
                    };
                    match new {
                        Ok(n) => {
                            chains[ci].ids.push(n);
                            chains[ci].fresh += usize::from(fresh);
                        }
                        Err(e) => {
                            return Err(format!(
                                "chain {} re-enqueue refused: {e}",
                                chains[ci].st.name
                            ));
                        }
                    }
                }
            }
            9 | 10 => {
                if kind != Kind::LocalToLocal {
                    let h = world.handles.lock().unwrap().last().cloned();
                    if let Some(h) = h {
                        // (Which chain the connection served is not known: "*" is every chain.)
                        world.lost.lock().unwrap().push("*".into());
                        h.kill();
                    }
                }
            }
            11 => {
                let (rel, _) =
                    &chains[ci].st.files[rng.next(chains[ci].st.files.len() as u64) as usize];
                let rel = rel.clone();
                if q.skip_file(id, &rel) {
                    chains[ci].skipped.insert(rel);
                }
            }
            _ => {
                // The user acts on the destination while the transfer is paused.
                if q.state(id).is_some_and(|s| s.is_terminal()) {
                    continue;
                }
                q.pause(id);
                let mut paused = false;
                for _ in 0..40 {
                    match q.state(id) {
                        Some(TransferState::Paused) => {
                            paused = true;
                            break;
                        }
                        Some(s) if s.is_terminal() => break,
                        _ => tokio::time::sleep(Duration::from_millis(10)).await,
                    }
                }
                if paused {
                    user_acts(&world, &chains[ci].st, &shared, &mut rng, &sentinel, false);
                    if rng.chance(50) {
                        q.resume(id);
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(3 + rng.next(30))).await;
    }

    for m in &mutators {
        m.abort();
    }
    // Settle: let every chain end. A paused one is resumed; cancelled or failed ones are
    // continued in some cases (and must then complete), left cancelled in others.
    for c in &mut chains {
        let want_finish = rng.chance(70);
        loop {
            let id = *c.ids.last().unwrap();
            let st = tokio::time::timeout(Duration::from_secs(90), async {
                loop {
                    match q.state(id) {
                        Some(TransferState::Paused | TransferState::WaitingForAnswer { .. }) => {
                            q.resume(id);
                        }
                        Some(s) if s.is_terminal() => return s,
                        _ => {}
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .map_err(|_| {
                format!(
                    "chain {}: transfer {id:?} never finished: {:?}",
                    c.st.name,
                    q.state(id)
                )
            })?;
            match st {
                TransferState::Completed => break,
                TransferState::Cancelled if !want_finish => break,
                // A server that refuses hidden names cannot make a temporary file: every file fails, every time.
                TransferState::Failed { .. } if expect_fail => {
                    q.wait_cleaned(id).await;
                    break;
                }
                TransferState::Cancelled | TransferState::Failed { .. } => {
                    // Wait for the clean-up of a cancel before asking again.
                    q.wait_cleaned(id).await;
                    let (n, fresh) = if rng.chance(50) {
                        (q.requeue(id), false)
                    } else {
                        (q.enqueue(spec_of(c)), true)
                    };
                    c.fresh += usize::from(fresh);
                    c.ids.push(
                        n.map_err(|e| format!("chain {} final enqueue refused: {e}", c.st.name))?,
                    );
                }
                _ => unreachable!(),
            }
        }
    }
    for c in &chains {
        for id in &c.ids {
            tokio::time::timeout(Duration::from_secs(30), q.wait_cleaned(*id))
                .await
                .map_err(|_| format!("clean-up of {id:?} never ended"))?;
        }
    }
    tokio::time::sleep(Duration::from_millis(400)).await;
    collector.abort();
    log_out
        .lock()
        .unwrap()
        .extend(shared.notes.lock().unwrap().clone());

    // ---- checks -----------------------------------------------------------------------------
    if let Some(v) = shared.violations.lock().unwrap().first() {
        return Err(v.clone());
    }
    // Nothing was written through a planted link, and no link of ours was published.
    if std::fs::read(&sentinel).ok().as_deref() != Some(SENTINEL) {
        return Err(
            "the sentinel outside the destination was changed: a planted link was written through"
                .into(),
        );
    }
    if world.mem.read(SENTINEL_REMOTE).as_deref() != Some(SENTINEL) {
        return Err("the remote sentinel was changed: a planted link was written through".into());
    }
    {
        let planted = shared.planted.lock().unwrap().clone();
        for c in &chains {
            for (name, target) in link_snapshot(&world, &c.st) {
                if !planted.contains(&(c.st.idx, name.clone())) {
                    return Err(format!(
                        "chain {}: a link nobody planted at {name} -> {target} (a planted link was published?)",
                        c.st.name
                    ));
                }
            }
        }
    }
    let seen = seen.lock().unwrap().clone();
    for c in &chains {
        for id in &c.ids {
            let states = seen
                .states
                .get(id)
                .ok_or_else(|| format!("{id:?}: no events"))?;
            let terminals = states.iter().filter(|s| s.is_terminal()).count();
            if terminals != 1 {
                return Err(format!(
                    "chain {} {id:?}: {terminals} terminal events: {states:?}",
                    c.st.name
                ));
            }
            for w in states.windows(2) {
                if !transition_allowed(&w[0], &w[1])
                    && !(w[0] == TransferState::Queued && w[1] == TransferState::Queued)
                {
                    return Err(format!(
                        "chain {} {id:?}: illegal move {:?} -> {:?}",
                        c.st.name, w[0], w[1]
                    ));
                }
            }
            if states.last() != q.state(*id).as_ref() {
                return Err(format!(
                    "chain {} {id:?}: last event {:?} but state {:?}",
                    c.st.name,
                    states.last(),
                    q.state(*id)
                ));
            }
            // (The error of a transfer that failed on a write-fault seed is the injected one: a write the server
            // answered with a failure.)
            if let Some(TransferState::Failed { error }) = q.state(*id)
                && !expect_fail
                && !(world.write_faults && {
                    let e = format!("{error:?}");
                    e.contains("op: \"write\"") && e.contains("StatusCode(4)")
                })
            {
                return Err(format!("chain {} {id:?}: Failed: {error}", c.st.name));
            }
        }
    }
    // Slots: a fresh transfer runs at once, nothing is left unfinished.
    if q.transfers().iter().any(|t| !t.state.is_terminal()) {
        return Err(format!(
            "unfinished transfers: {:?}",
            q.transfers()
                .iter()
                .filter(|t| !t.state.is_terminal())
                .collect::<Vec<_>>()
        ));
    }
    let (p1, p2) = (tmp.path().join("probe_in"), tmp.path().join("probe_out"));
    std::fs::write(&p1, b"probe").unwrap();
    let probe = q
        .enqueue(TransferSpec {
            source: Location::Local(p1),
            destination: Location::Local(p2.clone()),
            options: TransferOptions::default(),
            priority: 0,
        })
        .map_err(|e| e.to_string())?;
    let pst = tokio::time::timeout(Duration::from_secs(10), q.wait(probe))
        .await
        .map_err(|_| "slots were not released: a fresh transfer did not run".to_string())?;
    if pst != Some(TransferState::Completed) || std::fs::read(&p2).ok().as_deref() != Some(b"probe")
    {
        return Err(format!("probe: {pst:?}"));
    }

    let user_log = shared.user.lock().unwrap().clone();
    let answers = shared.answers.lock().unwrap().clone();
    for c in &chains {
        let last = *c.ids.last().unwrap();
        let final_state = q.state(last).unwrap();
        let present = snapshot(&world, &c.st);
        let acts: Vec<String> = user_log
            .iter()
            .filter(|u| u.chain == c.st.idx && u.seq > 0)
            .map(|u| {
                format!(
                    "{}:{}:{}",
                    u.seq,
                    u.name,
                    u.content
                        .as_ref()
                        .map_or("deleted".to_string(), |d| format!("{}b", d.len()))
                )
            })
            .collect();
        let ans: Vec<String> = answers
            .iter()
            .filter(|a| a.chain == c.st.idx)
            .map(|a| {
                format!(
                    "{}:{}:{:?}{}",
                    a.seq,
                    a.name,
                    a.action,
                    if a.all { "*" } else { "" }
                )
            })
            .collect();
        let pres: Vec<String> = present
            .iter()
            .map(|(n, v)| format!("{n}={}", v.len()))
            .collect();
        let ctx = |m: String| {
            format!(
                "chain {} (kind {kind:?}, policy {policy:?}, preserve_mtime {}, deny_hidden {deny_hidden}, posix_rename {posix_rename}, rename_replaces {rename_replaces}, hardlink {hardlink}, mutate_sources {mutate_sources}, ids {:?}, final {final_state:?}, fresh {}, user acts {acts:?}, answers {ans:?}, present {pres:?}): {m}",
                c.st.name, c.opts.preserve_mtime, c.ids, c.fresh
            )
        };
        check_chain(&Check {
            c,
            policy,
            deny_hidden,
            posix_rename,
            lenient: no_publish || mutate_sources,
            final_state: &final_state,
            present: &present,
            user: &user_log,
            answers: &answers,
            lost: lost_in(&world, &c.st),
            write_faults: world.write_faults,
            faulted: world
                .faults
                .lock()
                .unwrap()
                .iter()
                .filter_map(|p| c.st.rel_of(p))
                .collect(),
            reported: c
                .ids
                .iter()
                .flat_map(|id| seen.completed.get(id).cloned().unwrap_or_default())
                .filter_map(|d| c.st.rel_of(&d))
                .collect(),
            injected_failed: {
                let mut n: HashMap<String, usize> = HashMap::new();
                for id in &c.ids {
                    for ((i, path), k) in &seen.injected_failed {
                        if i == id {
                            *n.entry(path.clone()).or_default() += k;
                        }
                    }
                }
                n
            },
            failed_last: {
                let mut last: HashMap<&str, &'static str> = HashMap::new();
                for id in &c.ids {
                    for ((i, path), kind) in &seen.file_last {
                        if i == id {
                            last.insert(path.as_str(), kind);
                        }
                    }
                }
                last.into_iter()
                    .filter(|(_, k)| *k == "Failed")
                    .map(|(p, _)| p.to_string())
                    .collect()
            },
        })
        .map_err(&ctx)?;
        // Every file reported completed is there, complete (unless the user touched that name since).
        for id in &c.ids {
            let mut once = HashSet::new();
            for dest in seen.completed.get(id).cloned().unwrap_or_default() {
                let Some(rel) = c.st.rel_of(&dest) else {
                    return Err(ctx(format!(
                        "{id:?}: completed destination {dest} is outside the transfer"
                    )));
                };
                // The user touched this name meanwhile (deleted it, replaced it): copying it again is right.
                if user_log
                    .iter()
                    .any(|u| u.chain == c.st.idx && u.name == rel && u.seq > 0)
                {
                    continue;
                }
                if !once.insert(dest.clone()) && c.st.versions.lock().unwrap().is_empty() {
                    return Err(ctx(format!("{id:?}: {dest} reported completed twice")));
                }
                let src_rel = if c.st.want(&rel).is_some() {
                    rel.clone()
                } else {
                    base_of_renamed(&rel).unwrap_or_default()
                };
                let Some(want) = c.st.want(&src_rel) else {
                    return Err(ctx(format!("{id:?}: completed {rel} is not a source file")));
                };
                let by_copy = base_of_renamed(&rel);
                match present.get(&rel) {
                    Some(now)
                        if c.st.want_is(&src_rel, now)
                            || by_copy.as_ref().is_some_and(|b| c.st.want_is(b, now)) => {}
                    other => {
                        return Err(ctx(format!(
                            "{id:?}: reported completed, but {rel} is {} bytes (want {})",
                            other.map_or(0, Vec::len),
                            want.len()
                        )));
                    }
                }
            }
        }
    }
    Ok(())
}

/// The user does something to the destination of a chain that is paused.
fn user_acts(
    world: &World,
    c: &Static,
    shared: &Shared,
    rng: &mut Rng,
    sentinel: &Path,
    running: bool,
) {
    let present = snapshot(world, c);
    // The attempt this belongs to: a pause is followed by an attempt of its own.
    let epoch = shared.epoch(c.idx) + u64::from(!running);
    // A link planted at a visible temporary name, pointing at a file outside the destination. (While a pass
    // runs only locally: the scripted server finds an open handle by path, a real one by inode.)
    if rng.chance(if running { 30 } else { 15 })
        && (!running || c.dst_local.is_some())
        && shared.planted.lock().unwrap().len() < 6
    {
        // (Not the user's own files that merely look like our temporaries.)
        let users: HashSet<String> = shared
            .user
            .lock()
            .unwrap()
            .iter()
            .filter(|u| u.chain == c.idx)
            .map(|u| u.name.clone())
            .collect();
        let temps: Vec<String> = present
            .keys()
            .filter(|k| {
                !users.contains(*k)
                    && is_partial_name(k.rsplit('/').next().unwrap_or(k).as_bytes())
                    && c.files.iter().any(|(rel, _)| temp_of(k, rel))
            })
            .cloned()
            .collect();
        if !temps.is_empty() {
            let k = temps[rng.next(temps.len() as u64) as usize].clone();
            let ok = match (&c.dst_local, &c.dst_remote) {
                (Some(d), _) => {
                    std::fs::remove_file(d.join(&k)).is_ok()
                        && std::os::unix::fs::symlink(sentinel, d.join(&k)).is_ok()
                }
                (_, Some(r)) => {
                    let p = format!("{r}/{k}");
                    world.mem.remove(&p);
                    world.mem.symlink(&p, SENTINEL_REMOTE);
                    true
                }
                _ => false,
            };
            if ok {
                shared.planted.lock().unwrap().insert((c.idx, k));
            }
            return;
        }
    }
    let absent: Vec<String> = c
        .files
        .iter()
        .map(|(r, _)| r.clone())
        .filter(|r| !present.contains_key(r))
        .collect();
    // Prefer a file with a partial copy in progress, or one that is finished: those are the ones
    // whose remembered decisions and results the action can invalidate.
    let in_progress: Vec<String> = c
        .files
        .iter()
        .filter(|(rel, _)| {
            present.keys().any(|k| {
                is_partial_name(k.rsplit('/').next().unwrap_or(k).as_bytes()) && temp_of(k, rel)
            })
        })
        .map(|(r, _)| r.clone())
        .collect();
    let finished: Vec<String> = c
        .files
        .iter()
        .filter(|(rel, want)| present.get(rel) == Some(want))
        .map(|(r, _)| r.clone())
        .collect();
    let rel = if running && !absent.is_empty() && rng.chance(60) {
        // The final name of a file that is being copied right now.
        absent[rng.next(absent.len() as u64) as usize].clone()
    } else if !in_progress.is_empty() && rng.chance(80) {
        in_progress[rng.next(in_progress.len() as u64) as usize].clone()
    } else if !finished.is_empty() && rng.chance(50) {
        finished[rng.next(finished.len() as u64) as usize].clone()
    } else {
        c.files[rng.next(c.files.len() as u64) as usize].0.clone()
    };
    let want_len = c.want(&rel).map_or(10, Vec::len);
    let n = shared.seq.load(Ordering::SeqCst) + 1;
    let force_new = running && !present.contains_key(&rel);
    let (name, content): (String, Option<Vec<u8>>) = match if force_new { 3 } else { rng.next(6) } {
        0 => (rel.clone(), None),
        1 | 2 => (rel.clone(), Some(vec![b'S'; want_len])),
        3 => (rel.clone(), Some(format!("USER MUT {n}").into_bytes())),
        4 => (
            format!("{rel} (1)"),
            Some(format!("USER ONE {n}").into_bytes()),
        ),
        _ => (
            temp_like(&rel, 9 + n),
            Some(format!("USER TEMPLIKE {n}").into_bytes()),
        ),
    };
    // Only where the directory exists already.
    let parent = name.rsplit_once('/').map(|(d, _)| d);
    let parent_ok = match (&c.dst_local, &c.dst_remote) {
        (Some(d), _) => parent.is_none_or(|p| d.join(p).is_dir()),
        (_, Some(r)) => {
            parent.is_none_or(|p| world.mem.kind(&format!("{r}/{p}")) == Some(Node::Dir))
        }
        _ => false,
    };
    if !parent_ok {
        return;
    }
    match content {
        Some(data) => {
            // A new modification time, as an editor would leave.
            let seq = shared.next_seq();
            match (&c.dst_local, &c.dst_remote) {
                (Some(d), _) => {
                    // (The destination may not exist yet: then the user did nothing.)
                    // A name the user creates while a pass runs is created exclusively: if our copy got there
                    // first the user did nothing (writing into our published file would be the user rewriting it).
                    let wrote = if force_new {
                        std::fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(d.join(&name))
                            .and_then(|mut f| std::io::Write::write_all(&mut f, &data))
                    } else {
                        std::fs::write(d.join(&name), &data)
                    };
                    if wrote.is_err() {
                        return;
                    }
                    // An explicit, unique modification time, like the remote files get. Without it the
                    // time is the file system's coarse clock: a same-size rewrite in place within one tick
                    // of the engine's own last write to that file (a copy made without `preserve_mtime`)
                    // is the same file to any look at size, time and inode, and no stat-based check can
                    // tell the two apart (seed 2544 hit that once in about 30 replays).
                    let _ = std::fs::File::options()
                        .write(true)
                        .open(d.join(&name))
                        .and_then(|f| {
                            f.set_modified(
                                std::time::UNIX_EPOCH + Duration::from_secs(77_000 + seq),
                            )
                        });
                }
                (_, Some(r)) => {
                    if force_new && world.mem.exists(&format!("{r}/{name}")) {
                        return;
                    }
                    world.mem.file(
                        &format!("{r}/{name}"),
                        data.clone(),
                        0o644,
                        77_000 + seq as u32,
                    )
                }
                _ => {}
            }
            shared.notes.lock().unwrap().push(format!(
                "USER seq {seq}: chain {} {} {name} ({} bytes, epoch {epoch})",
                c.idx,
                if running {
                    "while running"
                } else {
                    "while paused"
                },
                data.len()
            ));
            shared.user.lock().unwrap().push(UserEv {
                seq,
                chain: c.idx,
                name,
                content: Some(data),
                epoch,
                live: running,
            });
        }
        None => {
            if present.contains_key(&name) {
                let seq = shared.next_seq();
                match (&c.dst_local, &c.dst_remote) {
                    (Some(d), _) => {
                        let _ = std::fs::remove_file(d.join(&name));
                    }
                    (_, Some(r)) => {
                        world.mem.remove(&format!("{r}/{name}"));
                    }
                    _ => {}
                }
                shared.user.lock().unwrap().push(UserEv {
                    seq,
                    chain: c.idx,
                    name,
                    content: None,
                    epoch,
                    live: running,
                });
            }
        }
    }
}

/// Is `k` the temporary of `rel` (same directory, `.rel.<hex>[-n].nekopart`)?
fn temp_of(k: &str, rel: &str) -> bool {
    let (kd, kn) = k.rsplit_once('/').map_or(("", k), |(d, n)| (d, n));
    let (rd, rn) = rel.rsplit_once('/').map_or(("", rel), |(d, n)| (d, n));
    kd == rd && kn.starts_with(&format!(".{rn}."))
}

struct Check<'a> {
    c: &'a Chain,
    policy: ConflictPolicy,
    deny_hidden: bool,
    posix_rename: bool,
    /// Failures that have other causes are expected: refused hidden names, a server that cannot publish, sources
    /// that change.
    lenient: bool,
    final_state: &'a TransferState,
    present: &'a BTreeMap<String, Vec<u8>>,
    user: &'a [UserEv],
    answers: &'a [Ans],
    /// A connection was lost at a publish of this chain.
    lost: bool,
    /// The server fails some writes for good: that file fails and keeps its partial file (the chain may end
    /// `Failed`, or go on with a new ledger, which never removes what the old one left), and the files after it
    /// need not all have been copied.
    write_faults: bool,
    /// The temporary files (relative to the chain's destination) that an injected fault hit.
    faulted: HashSet<String>,
    /// The names (relative to the chain's destination) the engine reported for the files it completed.
    reported: HashSet<String>,
    /// The files (final names) whose last event, over the chain's transfers, was `Failed`.
    failed_last: HashSet<String>,
    /// How many times each file failed with the injected write error, over the chain's transfers: each such
    /// failure may leave one partial file (the failed file keeps it; a new ledger never removes it).
    injected_failed: HashMap<String, usize>,
}

fn check_chain(k: &Check) -> Result<(), String> {
    let c = &k.c.st;
    // The last thing the user did to each name (the initial files count, at time 0).
    let mut last: HashMap<&str, &UserEv> = HashMap::new();
    for u in k.user.iter().filter(|u| u.chain == c.idx) {
        if last.get(u.name.as_str()).is_none_or(|p| p.seq <= u.seq) {
            last.insert(&u.name, u);
        }
    }
    let ans: Vec<&Ans> = k.answers.iter().filter(|a| a.chain == c.idx).collect();
    let renames_possible = k.policy == ConflictPolicy::Rename
        || ans.iter().any(|a| a.action == ConflictAction::Rename);
    // May the engine have replaced what the user left in `name` at time `since`?
    let may_replace = |name: &str, since: u64, epoch: u64| -> bool {
        if c.want(name).is_none() || k.deny_hidden || !k.posix_rename {
            return false;
        }
        match k.policy {
            ConflictPolicy::Overwrite => true,
            ConflictPolicy::Skip | ConflictPolicy::Rename => false,
            // An "Overwrite all" covers what the user did before the answer and what happens within the attempt
            // it was given in; a later attempt asks again (no blanket excuse).
            ConflictPolicy::Ask => ans.iter().any(|a| {
                matches!(a.action, ConflictAction::Overwrite)
                    && ((a.name == name && a.seq >= since)
                        || (a.all && (a.seq >= since || a.epoch == epoch)))
            }),
        }
    };
    let lower: Vec<String> = c.files.iter().map(|(r, _)| r.to_lowercase()).collect();
    let mut copies: HashMap<String, usize> = HashMap::new();
    let mut leftovers: HashMap<String, usize> = HashMap::new();
    let mut names: HashSet<&str> = k.present.keys().map(String::as_str).collect();
    names.extend(c.files.iter().map(|(r, _)| r.as_str()));
    names.extend(last.keys().copied());
    let mut names: Vec<&str> = names.into_iter().collect();
    names.sort_unstable();
    for name in names {
        let cur = k.present.get(name);
        let want = c.want(name);
        match (last.get(name), want) {
            // The user has something there (or had).
            (Some(u), _) => match &u.content {
                Some(cu) => {
                    let replace = may_replace(name, u.seq, u.epoch);
                    let ok = match cur {
                        Some(v) => v == cu || (replace && c.want_is(name, v)),
                        // Gone: nothing the engine does removes a user's file without replacing it.
                        None => false,
                    };
                    if !ok {
                        return Err(format!(
                            "the user's {name} (last put there at {}: {} bytes) is now {} (policy {:?}, may replace: {replace}, names like it: {:?}): {}",
                            u.seq,
                            cu.len(),
                            cur.map_or("gone".to_string(), |v| format!("{} bytes", v.len())),
                            k.policy,
                            k.present
                                .keys()
                                .filter(|n| n.contains(name.trim_end_matches(" (1)")))
                                .collect::<Vec<_>>(),
                            if cur.is_none() {
                                "deleted"
                            } else if want.is_some_and(|w| cur == Some(w)) {
                                "replaced without a decision"
                            } else {
                                "truncated or damaged"
                            }
                        ));
                    }
                }
                None => {
                    // Deleted by the user: gone, or copied again (or taken by the "keep both" copy of another file).
                    let by_copy = renames_possible
                        && base_of_renamed(name)
                            .is_some_and(|b| cur.is_some_and(|v| c.want_is(&b, v)));
                    if let Some(v) = cur
                        && !(want.is_some() && c.want_is(name, v))
                        && !by_copy
                    {
                        return Err(format!(
                            "{name}: deleted by the user, now {} bytes that are not the source",
                            v.len()
                        ));
                    }
                }
            },
            (None, Some(w)) => {
                // A real source name that "keep both" gave to the copy of another file (`g (1)` for `g`): the
                // real one then went elsewhere (it yields, publishing never replaces).
                let taken_by_copy = renames_possible
                    && base_of_renamed(name).is_some_and(|b| cur.is_some_and(|v| c.want_is(&b, v)));
                if let Some(v) = cur
                    && !c.want_is(name, v)
                    && !taken_by_copy
                {
                    return Err(format!(
                        "{name}: {} bytes, neither the source ({} bytes) nor the user's file: partial or damaged",
                        v.len(),
                        w.len()
                    ));
                }
            }
            (None, None) => {
                let Some(v) = cur else { continue };
                // Not a source name and the user never made it: a "keep both" copy, or a collision rename.
                let leaf = name.rsplit('/').next().unwrap_or(name);
                let base = base_of_renamed(name).filter(|b| c.want(b).is_some());
                match base {
                    Some(b) if c.want_is(&b, v) => {
                        let collision =
                            lower.iter().filter(|l| **l == b.to_lowercase()).count() > 1;
                        if !renames_possible && !collision {
                            return Err(format!(
                                "{name}: a renamed copy of {b}, but nothing asked for \"keep both\""
                            ));
                        }
                        *copies.entry(b).or_default() += 1;
                    }
                    // (A probe that a lost connection interrupted leaves an empty hidden file until the next probe or clean-up of
                    // its ledger; `f5_a_probe_interrupted_by_a_lost_connection_is_cleaned_up_later` covers the removal.)
                    _ if probe_leftover(leaf, v, k.lost) => {}
                    // A partial file that an injected fault left: the file failed with the injected error (the
                    // partial file of a failed file stays, and a new ledger never removes what an old one left),
                    // at most one for each such failure.
                    _ if is_partial_name(leaf.as_bytes())
                        && k.write_faults
                        && k.faulted.contains(name)
                        && final_of_temp(name).is_some_and(|f| {
                            let allowed = |f: &str| k.injected_failed.get(f).copied().unwrap_or(0);
                            let base = base_of_renamed(&f).unwrap_or_else(|| f.clone());
                            let cap = allowed(&f).max(allowed(&base));
                            let n = leftovers.entry(base).or_default();
                            *n += 1;
                            *n <= cap
                        }) => {}
                    _ if is_partial_name(leaf.as_bytes()) => {
                        return Err(format!(
                            "temporary files left: {name} ({} bytes, starts {:?})",
                            v.len(),
                            String::from_utf8_lossy(&v[..v.len().min(14)])
                        ));
                    }
                    _ => {
                        return Err(format!(
                            "a file nobody asked for: {name} ({} bytes)",
                            v.len()
                        ));
                    }
                }
            }
        }
    }
    for (b, n) in &copies {
        // (A source that was rewritten is a new thing to keep beside the old copy.)
        let rewrites = c.versions.lock().unwrap().get(b).map_or(0, Vec::len);
        // (So is a destination file the user rewrote or made after our copy: the next attempt keeps both again.)
        let touched = k
            .user
            .iter()
            .filter(|u| u.chain == c.idx && u.name == *b && u.seq > 0)
            .count();
        if *n > 1 + k.c.fresh + rewrites + touched {
            return Err(format!(
                "{b} was copied {n} times under new names, but the chain started from nothing {} times",
                k.c.fresh
            ));
        }
    }
    // A completed chain has every file (but skipped ones).
    if *k.final_state == TransferState::Completed {
        for (rel, _) in &c.files {
            // (A name the user touched while a pass ran may have been touched after the engine had looked at it: what
            // the user left is what survives, which the check above has seen.)
            if k.c.skipped.contains(rel) || last.get(rel.as_str()).is_some_and(|u| u.live) {
                continue;
            }
            let has_copy = k.present.iter().any(|(n, v)| {
                n != rel
                    && c.want_is(rel, v)
                    && base_of_renamed(n).as_deref() == Some(rel.as_str())
                    && !last.get(n.as_str()).is_some_and(|u| u.content.is_some())
            });
            let cur = k.present.get(rel);
            match last
                .get(rel.as_str())
                .and_then(|u| u.content.as_ref().map(|cu| (u.seq, u.epoch, u.live, cu)))
            {
                Some((seq, epoch, live, cu)) => {
                    let replace = may_replace(rel, seq, epoch);
                    if replace && k.policy == ConflictPolicy::Overwrite {
                        // The policy says overwrite: the complete copy is there.
                        if !cur.is_some_and(|v| c.want_is(rel, v)) {
                            return Err(format!(
                                "completed, but {rel} is {} bytes: the policy {:?} replaces what the user left there",
                                cur.map_or(0, Vec::len),
                                k.policy
                            ));
                        }
                    } else if cur != Some(cu)
                        && !(replace && cur.is_some_and(|v| c.want_is(rel, v)))
                    {
                        return Err(format!(
                            "completed, but the user's {rel} is not what the user left"
                        ));
                    }
                    if k.policy == ConflictPolicy::Rename
                        && !has_copy
                        && !live
                        && !copy_rewritten_live(k.user, c.idx, rel, &k.reported)
                    {
                        return Err(format!(
                            "completed with \"keep both\", but there is no copy beside the user's {rel}"
                        ));
                    }
                }
                None => match cur {
                    None if !has_copy => return Err(format!("completed, but {rel} is missing")),
                    // (The name may be taken by the "keep both" copy of another file; the real one then went elsewhere.)
                    Some(now) if !c.want_is(rel, now) && !(renames_possible && has_copy) => {
                        return Err(format!("completed, but {rel} is wrong"));
                    }
                    _ => {}
                },
            }
        }
    }
    // A chain that ended in failure only because a server without `posix-rename` refused to replace
    // files that were there: every file nobody had touched (no user file at its name, ever) was copied
    // all the same ("the other files of a tree go on"), unless the user skipped it.
    if matches!(k.final_state, TransferState::Failed { .. })
        && !k.deny_hidden
        && !k.posix_rename
        && !k.lenient
    {
        for (rel, _) in &c.files {
            if k.c.skipped.contains(rel) || last.contains_key(rel.as_str()) {
                continue;
            }
            // (A file that an injected write fault failed for good is not copied.)
            if k.write_faults && k.failed_last.contains(rel) {
                continue;
            }
            let has_copy = k.present.iter().any(|(n, v)| {
                n != rel && c.want_is(rel, v) && base_of_renamed(n).as_deref() == Some(rel.as_str())
            });
            if !k.present.get(rel).is_some_and(|v| c.want_is(rel, v)) && !has_copy {
                return Err(format!(
                    "the chain failed (no posix-rename), but {rel}, which nobody had a file at, was not copied"
                ));
            }
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn random_operations_never_lose_or_corrupt_a_file() {
    let n: u64 = std::env::var("NEKOTERM_RANDOM_SEEDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(16);
    let base: u64 = std::env::var("NEKOTERM_RANDOM_BASE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    let mut failures = Vec::new();
    let mut set = tokio::task::JoinSet::new();
    let mut next = 0;
    let mut running = 0;
    while next < n || running > 0 {
        while next < n && running < 4 {
            let seed = base + next;
            set.spawn(async move {
                (
                    seed,
                    tokio::time::timeout(Duration::from_secs(180), run_seed(seed)).await,
                )
            });
            next += 1;
            running += 1;
        }
        if let Some(r) = set.join_next().await {
            running -= 1;
            match r {
                Ok((seed, Ok(Ok(())))) => eprintln!("seed {seed}: ok"),
                Ok((seed, Ok(Err(e)))) => failures.push(format!("seed {seed}: {e}")),
                Ok((seed, Err(_))) => failures.push(format!("seed {seed}: timed out")),
                Err(e) => failures.push(format!("a seed task panicked: {e}")),
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {n} seeds failed:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// The checker's own rule for a copy that the user rewrote (seed 50374): a live write to the very name the engine
/// reported for its copy excuses a missing copy beside the user's file; a write while paused, or to another name,
/// does not.
#[test]
fn a_copy_rewritten_live_is_excused_and_one_rewritten_while_paused_is_not() {
    let ev = |live: bool, name: &str, chain: usize| UserEv {
        seq: 1,
        chain,
        name: name.to_string(),
        content: Some(b"user".to_vec()),
        epoch: 1,
        live,
    };
    let reported: HashSet<String> = ["d1/f0 (1)".to_string()].into();
    assert!(copy_rewritten_live(
        &[ev(true, "d1/f0 (1)", 0)],
        0,
        "d1/f0",
        &reported
    ));
    assert!(!copy_rewritten_live(
        &[ev(false, "d1/f0 (1)", 0)],
        0,
        "d1/f0",
        &reported
    ));
    // (Another chain, or another file, is no excuse; neither is a write to a name the engine did not report.)
    assert!(!copy_rewritten_live(
        &[ev(true, "d1/f0 (1)", 1)],
        0,
        "d1/f0",
        &reported
    ));
    assert!(!copy_rewritten_live(
        &[ev(true, "d1/f1 (1)", 0)],
        0,
        "d1/f0",
        &reported
    ));
    assert!(!copy_rewritten_live(
        &[ev(true, "d1/f0 (2)", 0)],
        0,
        "d1/f0",
        &reported
    ));
}
