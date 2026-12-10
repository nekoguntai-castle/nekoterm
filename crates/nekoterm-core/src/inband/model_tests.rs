//! Randomized model-based tests of the in-band file transfer machines (ZMODEM, XMODEM, YMODEM,
//! YMODEM-G, trzsz), sender against receiver through a faulty channel.
//!
//! Each case builds a random batch (file count, sizes on and around block and subpacket
//! boundaries, normal and hostile names), runs the real sender and the real receiver against each
//! other over a simulated pipe with a virtual clock, and checks after the batch:
//!
//! * safety: every file reported done is on disk with exactly the sent bytes (XMODEM: plus the
//!   padding it cannot tell from data); nothing exists outside the destination folder; the
//!   destination holds exactly the files reported done, no leftovers, no temporary files;
//!   every final counter agrees with the per-file events; progress never exceeds the file's size;
//! * liveness (as a test bound): over a fair channel (a bounded number of drops, duplicated or
//!   corrupted byte runs, or reordered chunks (not for the XMODEM family), then clean) the batch finishes, and a batch that met no
//!   fault finishes without waiting out any retry timer (virtual time, so a leaked per-file state
//!   that costs one retry timer per file shows up as elapsed time);
//! * termination: where the protocol cannot recover from damage (trzsz has no retransmission,
//!   YMODEM-G aborts on the first error) the transfer still ends, and ends either right or failed.
//!
//! Replay: every failure prints the case number. `NEKOTERM_INBAND_MODEL_SEED=<case>` runs only that
//! case of the failing test; `NEKOTERM_INBAND_MODEL_CASES=<n>` sets the number of cases per
//! test (default [`DEFAULT_CASES`]).

use super::testkit::Rng;
use super::*;
use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(super) const DEFAULT_CASES: u64 = 40;
const STEP_CAP: usize = 4_000_000;
/// Most cases per test (percent) whose liveness check may be excused as a known issue. Measured over
/// 600 cases: YMODEM 7.2% (43), XMODEM 0.3% (2), ZMODEM, YMODEM-G and trzsz 0. The cap sits above the
/// YMODEM figure so a new case mix does not trip it by chance, and far below the 23% (278 of 1,200
/// XMODEM/YMODEM cases) the earlier blanket filters excused. A new known issue that grows the rate past it
/// must be fixed or get its own test, not a higher cap.
const SKIP_CAP_PERCENT: u64 = 10;

// ----- case driver -------------------------------------------------------------------------------

pub(super) fn env_cases(default: u64) -> u64 {
    std::env::var("NEKOTERM_INBAND_MODEL_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

pub(super) fn env_seed() -> Option<u64> {
    std::env::var("NEKOTERM_INBAND_MODEL_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
}

/// What happened in a case, kept to print when it fails.
#[derive(Default)]
pub(super) struct Trace(RefCell<Vec<String>>);

impl Trace {
    pub(super) fn note(&self, s: impl Into<String>) {
        let mut v = self.0.borrow_mut();
        if v.len() < 3000 {
            v.push(s.into());
        } else if v.len() == 3000 {
            v.push("... (trace truncated)".into());
        }
    }
    fn dump(&self) -> String {
        self.0.borrow().join("\n  ")
    }
}

pub(super) fn panic_text(p: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else if let Some(s) = p.downcast_ref::<&str>() {
        (*s).to_string()
    } else {
        "(non-string panic)".to_string()
    }
}

pub(super) fn case_rng(test: &str, case: u64) -> Rng {
    let salt = test.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ b as u64).wrapping_mul(0x100_0000_01b3)
    });
    Rng::new(case.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ salt)
}

/// Run `cases` cases (or the one named by the seed variable) of `f`; a panic inside is re-raised
/// with the test name, the case number and the trace.
pub(super) fn run_cases(test: &str, default: u64, f: impl Fn(u64, &mut Rng, &Trace)) {
    let range = match env_seed() {
        Some(s) => s..s + 1,
        None => 0..env_cases(default),
    };
    let started = Instant::now();
    SKIPS.with(|s| s.borrow_mut().clear());
    let mut n = 0u64;
    for case in range {
        let trace = Trace::default();
        let mut rng = case_rng(test, case);
        let r = catch_unwind(AssertUnwindSafe(|| f(case, &mut rng, &trace)));
        if let Err(p) = r {
            panic!(
                "{test}: case {case} failed: {}\nreplay: NEKOTERM_INBAND_MODEL_SEED={case} cargo test -p nekoterm-core --features inband --lib inband::{test}\ntrace:\n  {}",
                panic_text(&p),
                trace.dump()
            );
        }
        n += 1;
    }
    let skips: Vec<(&str, u32)> =
        SKIPS.with(|s| std::mem::take(&mut *s.borrow_mut()).into_iter().collect());
    let skipped: u32 = skips.iter().map(|s| s.1).sum();
    eprintln!(
        "{test}: {n} cases in {:?}; liveness skipped as a known issue in {skipped}: {skips:?}",
        started.elapsed()
    );
    // A single replayed case proves nothing about the rate.
    if env_seed().is_none() && n >= 20 {
        assert!(
            u64::from(skipped) * 100 <= n * SKIP_CAP_PERCENT,
            "{test}: liveness was skipped in {skipped} of {n} cases (cap {SKIP_CAP_PERCENT}%): {skips:?}"
        );
    }
}

// ----- the faulty pipe -------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Remove a run of 1..=8 bytes.
    Drop,
    /// Repeat a run of 1..=8 bytes right after itself.
    Dup,
    /// Flip one bit of one byte.
    Corrupt,
    /// Deliver this chunk after the next one or two chunks.
    Reorder,
}

/// One direction of the pipe. Applies at most `budget` faults, then behaves (a fair channel).
struct Chan {
    name: &'static str,
    rng: Rng,
    budget: u32,
    /// Chance (per thousand) that a chunk is hit while budget remains.
    permille: u64,
    kinds: Vec<Kind>,
    applied: u32,
    held: Vec<(Vec<u8>, u8)>,
    /// A corruption turned a `C` prompt into a `G` (one bit apart).
    c_to_g: bool,
    /// The bytes this direction delivered contained two 0x18 in a row (what a receiver reads as the
    /// sender's CAN CAN, whether it was data or damage).
    can_can: bool,
    last_out: u8,
    /// Test seam: XOR `mask` into the `nth` byte (counting from 0) equal to `byte`.
    xor_nth: Option<(u8, u8, usize)>,
    /// Test seam: drop the first chunk that contains these bytes.
    drop_containing: Option<Vec<u8>>,
    /// Test seam: let this many chunks pass untouched before faults may start.
    skip_chunks: usize,
    /// Test seam: cut this many bytes off the front of the first chunk (a lost frame start).
    trim_front: usize,
    /// Test seam for the mutation checks: drop exactly the chunk with this number.
    drop_chunk: Option<usize>,
    /// Test seam: cut `len` bytes out of chunk number `idx` at offset `at` (idx, at, len).
    cut: Option<(usize, usize, usize)>,
    seen: usize,
}

impl Chan {
    fn clean(name: &'static str) -> Chan {
        Chan {
            name,
            rng: Rng::new(1),
            budget: 0,
            permille: 0,
            kinds: Vec::new(),
            applied: 0,
            held: Vec::new(),
            c_to_g: false,
            can_can: false,
            last_out: 0,
            xor_nth: None,
            drop_containing: None,
            skip_chunks: 0,
            trim_front: 0,
            drop_chunk: None,
            cut: None,
            seen: 0,
        }
    }

    fn faulty(name: &'static str, seed: u64, budget: u32, permille: u64, kinds: Vec<Kind>) -> Chan {
        Chan {
            rng: Rng::new(seed),
            budget,
            permille,
            kinds,
            ..Chan::clean(name)
        }
    }

    /// Chunks to deliver, in order, for one chunk that went in.
    fn pass(&mut self, mut chunk: Vec<u8>, tr: &Trace) -> Vec<Vec<u8>> {
        let idx = self.seen;
        self.seen += 1;
        if idx == 0 && self.trim_front > 0 {
            let n = self.trim_front.min(chunk.len());
            chunk.drain(..n);
            self.applied += 1;
            tr.note(format!(
                "{}: first {n} bytes cut off (test seam)",
                self.name
            ));
        }
        if let Some((byte, mask, nth)) = &mut self.xor_nth {
            let mut hit = None;
            for (i, b) in chunk.iter().enumerate() {
                if *b == *byte {
                    if *nth == 0 {
                        hit = Some(i);
                        break;
                    }
                    *nth -= 1;
                }
            }
            if let Some(i) = hit {
                let mask = *mask;
                chunk[i] ^= mask;
                self.xor_nth = None;
                self.applied += 1;
                tr.note(format!(
                    "{}: chunk {idx}: byte {i} XOR {mask:#04x} (test seam)",
                    self.name
                ));
                if mask == 0x04 && chunk[i] == 0x47 {
                    self.c_to_g = true;
                }
            }
        }
        if self
            .drop_containing
            .as_ref()
            .is_some_and(|pat| chunk.windows(pat.len()).any(|w| w == &pat[..]))
        {
            self.drop_containing = None;
            self.applied += 1;
            tr.note(format!(
                "{}: chunk {idx} ({} bytes) dropped, it held the wanted bytes (test seam)",
                self.name,
                chunk.len()
            ));
            chunk.clear();
        }
        let mut out = Vec::new();
        let mut hold_this = false;
        if let Some((at_chunk, at, len)) = self.cut
            && at_chunk == idx
            && at + len <= chunk.len()
        {
            chunk.drain(at..at + len);
            self.cut = None;
            self.applied += 1;
            tr.note(format!(
                "{}: chunk {idx}: {len} bytes cut out at {at} (test seam)",
                self.name
            ));
        }
        if self.drop_chunk == Some(idx) {
            self.applied += 1;
            tr.note(format!(
                "{}: chunk {idx} ({} bytes) dropped (test seam)",
                self.name,
                chunk.len()
            ));
            chunk.clear();
        } else if self.budget > 0
            && idx >= self.skip_chunks
            && !chunk.is_empty()
            && !self.kinds.is_empty()
            && self.rng.below(1000) < self.permille
        {
            self.budget -= 1;
            self.applied += 1;
            let kind = self.kinds[self.rng.below(self.kinds.len() as u64) as usize];
            let at = self.rng.below(chunk.len() as u64) as usize;
            let run = (1 + self.rng.below(8) as usize).min(chunk.len() - at);
            match kind {
                Kind::Drop => {
                    tr.note(format!(
                        "{}: chunk {idx}: drop {run} bytes at {at} of {}: {:02x?}",
                        self.name,
                        chunk.len(),
                        &chunk[at..at + run]
                    ));
                    chunk.drain(at..at + run);
                }
                Kind::Dup => {
                    tr.note(format!(
                        "{}: chunk {idx}: repeat {run} bytes at {at} of {}: {:02x?}",
                        self.name,
                        chunk.len(),
                        &chunk[at..at + run]
                    ));
                    let r: Vec<u8> = chunk[at..at + run].to_vec();
                    chunk.splice(at + run..at + run, r);
                }
                Kind::Corrupt => {
                    let bit = self.rng.below(8);
                    tr.note(format!(
                        "{}: chunk {idx}: flip bit {bit} of byte {at} of {}",
                        self.name,
                        chunk.len()
                    ));
                    let before = chunk[at];
                    chunk[at] ^= 1 << bit;
                    if before == 0x43 && chunk[at] == 0x47 {
                        self.c_to_g = true;
                    }
                }
                Kind::Reorder => {
                    let after = 1 + self.rng.below(2) as u8;
                    tr.note(format!(
                        "{}: chunk {idx} ({} bytes) delivered after the next {after} chunk(s)",
                        self.name,
                        chunk.len()
                    ));
                    hold_this = true;
                    self.held.push((std::mem::take(&mut chunk), after));
                }
            }
        }
        if !hold_this {
            if !chunk.is_empty() {
                out.push(chunk);
            }
            for h in &mut self.held {
                h.1 -= 1;
            }
            let (due, keep): (Vec<_>, Vec<_>) = self.held.drain(..).partition(|h| h.1 == 0);
            self.held = keep;
            out.extend(due.into_iter().map(|h| h.0));
        }
        for c in &out {
            for &b in c {
                if self.last_out == 0x18 && b == 0x18 {
                    self.can_can = true;
                }
                self.last_out = b;
            }
        }
        out
    }

    /// The pipe is idle: nothing more will overtake the held chunks.
    fn flush(&mut self) -> Vec<Vec<u8>> {
        self.held.drain(..).map(|h| h.0).collect()
    }
}

#[derive(Debug, Clone, Copy)]
enum ChunkMode {
    Whole,
    Bytes,
    Random(usize),
}

struct Side {
    m: Box<dyn Machine>,
    events: Vec<TransferEvent>,
    /// Everything this side produced, for capturing valid streams (capped).
    log: Vec<u8>,
    /// Produced and not yet delivered.
    wire: VecDeque<u8>,
    chan: Chan,
}

struct Run {
    a_events: Vec<TransferEvent>,
    b_events: Vec<TransferEvent>,
    elapsed: Duration,
    stuck: bool,
    steps: usize,
    a_applied: u32,
    b_applied: u32,
    b_c_to_g: bool,
    a_can_can: bool,
    a_log: Vec<u8>,
    b_log: Vec<u8>,
}

fn call(side: &mut Side, now: Instant, f: impl FnOnce(&mut dyn Machine, &mut Io)) {
    let mut out = Vec::new();
    let mut io = Io {
        out: &mut out,
        events: &mut side.events,
        now,
    };
    f(side.m.as_mut(), &mut io);
    // What the driver does: a restart (ZRPOS) or an abort makes what was queued stale.
    if side.m.phase() == Phase::Aborted || side.m.take_purge() {
        side.wire.clear();
    }
    if side.log.len() < 1 << 20 {
        side.log.extend_from_slice(&out);
    }
    side.wire.extend(out);
}

/// Run the two machines against each other. `a` talks through `ca` to `b`, and `b` through `cb`.
#[allow(clippy::too_many_arguments)]
fn run_pair(
    a: Box<dyn Machine>,
    b: Box<dyn Machine>,
    ca: Chan,
    cb: Chan,
    mode: ChunkMode,
    seed: u64,
    t0: Instant,
    tr: &Trace,
) -> Run {
    let mut a = Side {
        m: a,
        events: Vec::new(),
        log: Vec::new(),
        wire: VecDeque::new(),
        chan: ca,
    };
    let mut b = Side {
        m: b,
        events: Vec::new(),
        log: Vec::new(),
        wire: VecDeque::new(),
        chan: cb,
    };
    let mut crng = Rng::new(seed);
    let mut now = t0;
    call(&mut a, now, |m, io| m.pump(io));
    call(&mut b, now, |m, io| m.pump(io));
    let mut steps = 0;
    while steps < STEP_CAP {
        steps += 1;
        let both_over = a.m.phase() != Phase::Running && b.m.phase() != Phase::Running;
        let mut progressed = false;
        for dir in 0..2 {
            let (src, dst) = if dir == 0 {
                (&mut a, &mut b)
            } else {
                (&mut b, &mut a)
            };
            if src.wire.is_empty() {
                continue;
            }
            let avail = src.wire.len();
            let n = match mode {
                ChunkMode::Whole => avail,
                ChunkMode::Bytes => 1,
                ChunkMode::Random(max) => (1 + crng.below(max as u64) as usize).min(avail),
            };
            let chunk: Vec<u8> = src.wire.drain(..n).collect();
            if wire_log() {
                tr.note(format!(
                    "{:>8.3}s {} {} bytes: {:02x?}",
                    now.saturating_duration_since(t0).as_secs_f64(),
                    if dir == 0 { "a->b" } else { "b->a" },
                    chunk.len(),
                    &chunk[..chunk.len().min(24)]
                ));
            }
            for c in src.chan.pass(chunk, tr) {
                call(dst, now, |m, io| m.input(io, &c));
            }
            progressed = true;
        }
        for side in [&mut a, &mut b] {
            if side.wire.is_empty() && side.m.phase() == Phase::Running && side.m.wants_pump() {
                let before = side.wire.len();
                call(side, now, |m, io| m.pump(io));
                if side.wire.len() > before {
                    progressed = true;
                }
            }
        }
        if both_over && a.wire.is_empty() && b.wire.is_empty() {
            break;
        }
        if !progressed {
            // Chunks held back for reordering are released when the pipe goes quiet.
            let mut released = false;
            for dir in 0..2 {
                let (src, dst) = if dir == 0 {
                    (&mut a, &mut b)
                } else {
                    (&mut b, &mut a)
                };
                for c in src.chan.flush() {
                    call(dst, now, |m, io| m.input(io, &c));
                    released = true;
                }
            }
            if released {
                continue;
            }
            let d = [a.m.deadline(), b.m.deadline()].into_iter().flatten().min();
            match d {
                Some(t) if a.m.phase() == Phase::Running || b.m.phase() == Phase::Running => {
                    now = now.max(t);
                    call(&mut a, now, |m, io| m.tick(io));
                    call(&mut b, now, |m, io| m.tick(io));
                }
                _ => break,
            }
        }
    }
    let stuck = a.m.phase() == Phase::Running || b.m.phase() == Phase::Running;
    Run {
        a_events: a.events,
        b_events: b.events,
        elapsed: now.saturating_duration_since(t0),
        stuck,
        steps,
        a_applied: a.chan.applied,
        b_applied: b.chan.applied,
        b_c_to_g: b.chan.c_to_g,
        a_can_can: a.chan.can_can,
        a_log: a.log,
        b_log: b.log,
    }
}

// ----- batches ---------------------------------------------------------------------------------

#[derive(Clone)]
struct Sent {
    name: String,
    dir: Vec<String>,
    data: Vec<u8>,
    /// The receiver may refuse this name (it sanitises to nothing, or to a hidden name).
    refusable: bool,
}

/// What a name becomes in the protocol's own text before the receiver sees it.
fn wire_name(name: &str, nul_ends_name: bool) -> Option<String> {
    let bytes = name.as_bytes();
    let bytes = if nul_ends_name {
        bytes.split(|&b| b == 0).next().unwrap_or(&[])
    } else {
        bytes
    };
    sanitize_name(bytes).ok()
}

fn refusable_name(name: &str, nul_ends_name: bool) -> bool {
    let bytes = name.as_bytes();
    let bytes = if nul_ends_name {
        bytes.split(|&b| b == 0).next().unwrap_or(&[])
    } else {
        bytes
    };
    match sanitize_name(bytes) {
        Err(_) => true,
        Ok(s) => s.starts_with('.'),
    }
}

fn hostile_names() -> Vec<String> {
    let mut v: Vec<String> = [
        "../x",
        "..\\x",
        "../../../../../../etc/passwd",
        "/etc/passwd",
        "\\\\server\\share\\x",
        "C:\\Windows\\win.ini",
        "C:x",
        "a/../../b",
        "x\0y",
        "\0",
        "NUL",
        "nul.txt",
        "CON",
        "com1",
        "LPT9.log",
        "AUX.",
        "COM\u{b9}",
        ".",
        "..",
        "...",
        " ",
        "a ",
        "a.",
        "x:y",
        "x:y:$DATA",
        "a*b?c",
        "tab\tname",
        "esc\x1b[31m",
        "\u{202e}gpj.exe",
        ".hidden",
        "~",
        "-rf",
        "dir/",
        "/",
        "",
        "..\\..\\..\\Windows\\x",
        "foo/../../..",
        "a\u{0}../../x",
        "x/./y",
        "\u{fffd}",
        "caf\u{e9}\u{301}",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    for n in [150usize, 199, 200, 201, 255, 300, 1000] {
        v.push("x".repeat(n));
    }
    v.push("a/".repeat(40) + "x");
    v
}

fn normal_name(rng: &mut Rng, idx: usize) -> String {
    const EXT: [&str; 5] = ["txt", "bin", "tar.gz", "", "log"];
    let stem: String = (0..1 + rng.below(10))
        .map(|_| (b'a' + rng.below(26) as u8) as char)
        .collect();
    let ext = EXT[rng.below(EXT.len() as u64) as usize];
    if ext.is_empty() {
        format!("n{idx}{stem}")
    } else {
        format!("n{idx}{stem}.{ext}")
    }
}

fn gen_data(rng: &mut Rng, len: usize) -> Vec<u8> {
    const SPECIAL: [u8; 14] = [
        0x18, 0x11, 0x13, 0x91, 0x93, 0x8d, 0x0d, b'@', 0x10, 0x90, b'*', 0x7f, 0xff, 0x1a,
    ];
    match rng.below(5) {
        0 => rng.bytes(len),
        1 => vec![0; len],
        2 => (0..len).map(|i| i as u8).collect(),
        3 => (0..len)
            .map(|_| {
                if rng.below(3) == 0 {
                    SPECIAL[rng.below(SPECIAL.len() as u64) as usize]
                } else {
                    rng.next() as u8
                }
            })
            .collect(),
        _ => (0..len)
            .map(|i| {
                if i % 40 == 39 {
                    b'\n'
                } else {
                    b'a' + (i % 26) as u8
                }
            })
            .collect(),
    }
}

/// A size on or next to one of `bounds`, empty, or anywhere below `cap`.
fn gen_size(rng: &mut Rng, bounds: &[usize], cap: usize) -> usize {
    match rng.below(10) {
        0..=5 => {
            let b = bounds[rng.below(bounds.len() as u64) as usize];
            let d = rng.below(3) as i64 - 1;
            ((b as i64 + d).max(0) as usize).min(cap)
        }
        6 => 0,
        _ => rng.below(cap as u64 + 1) as usize,
    }
}

fn gen_batch(
    rng: &mut Rng,
    count: usize,
    bounds: &[usize],
    cap: usize,
    total_cap: usize,
    hostile: bool,
    nul_ends_name: bool,
) -> Vec<Sent> {
    let hostile_pool = hostile_names();
    let mut v = Vec::new();
    let mut total = 0;
    for i in 0..count {
        let mut size = gen_size(rng, bounds, cap);
        if total + size > total_cap {
            size = size.min(total_cap.saturating_sub(total));
        }
        total += size;
        let name = if hostile && rng.below(3) != 0 {
            hostile_pool[rng.below(hostile_pool.len() as u64) as usize].clone()
        } else {
            normal_name(rng, i)
        };
        let refusable = refusable_name(&name, nul_ends_name);
        v.push(Sent {
            name,
            dir: Vec::new(),
            data: gen_data(rng, size),
            refusable,
        });
    }
    v
}

fn out_files(files: &[Sent]) -> Vec<OutFile> {
    files
        .iter()
        .map(|f| {
            let mut o = MemSource::file(&f.name, f.data.clone());
            o.meta.dir = f.dir.clone();
            o
        })
        .collect()
}

// ----- the filesystem around the destination ---------------------------------------------------

type Tree = BTreeMap<String, (bool, u64)>;

fn walk(root: &Path, base: &Path, skip: Option<&Path>, out: &mut Tree) {
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        let rel = p
            .strip_prefix(base)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let md = match std::fs::symlink_metadata(&p) {
            Ok(m) => m,
            Err(_) => continue,
        };
        out.insert(rel, (md.is_dir(), if md.is_dir() { 0 } else { md.len() }));
        if md.is_dir() && skip != Some(p.as_path()) {
            walk(&p, base, skip, out);
        }
    }
}

/// Where a case writes: `base/guard.txt`, `base/sub/inner.txt` and the destination `base/sub/dest`.
struct Site {
    _tmp: tempfile::TempDir,
    base: PathBuf,
    dest: PathBuf,
    before: Tree,
}

impl Site {
    fn new() -> Site {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path().join("base");
        let dest = base.join("sub").join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(base.join("guard.txt"), b"guard").unwrap();
        std::fs::write(base.join("sub").join("inner.txt"), b"inner").unwrap();
        let mut s = Site {
            _tmp: tmp,
            base,
            dest,
            before: Tree::new(),
        };
        s.before = s.outside();
        s
    }
    /// Everything under the base except what is inside the destination.
    fn outside(&self) -> Tree {
        let mut t = Tree::new();
        walk(&self.base, &self.base, Some(&self.dest), &mut t);
        t
    }
    /// Everything inside the destination, relative to it.
    fn inside(&self) -> Tree {
        let mut t = Tree::new();
        walk(&self.dest, &self.dest, None, &mut t);
        t
    }
}

// ----- the checks ------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Family {
    Zmodem,
    XmodemPlain,
    Ymodem,
    Trzsz,
}

struct Spec<'a> {
    family: Family,
    sent: &'a [Sent],
    /// Directory components are part of the batch (trzsz directory mode).
    dir_mode: bool,
    /// The batch must finish whatever the channel did (fair-channel protocols), or only when no
    /// fault was applied.
    recovers: bool,
    /// Longest virtual time a fault-free batch may take: no retry timer may be waited out.
    base_bound: Duration,
    retry: Duration,
    /// Names the receiver is allowed to refuse make a batch failure acceptable (trzsz refuses a
    /// bad name by ending the batch).
    hostile_dirs: bool,
    /// A NUL ends the name on the wire (ZMODEM, YMODEM).
    nul_ends: bool,
    /// trzsz ends the whole batch at a name it refuses; no later file is expected.
    batch_may_fail: bool,
    /// XMODEM family: a lost final ACK leaves the sender without an answer from a receiver that has
    /// already left; it then reports failure although the receiver has everything.
    sender_may_fail: bool,
}

fn finals(evs: &[TransferEvent]) -> Vec<&TransferEvent> {
    evs.iter()
        .filter(|e| {
            matches!(
                e,
                TransferEvent::Finished { .. }
                    | TransferEvent::Cancelled { .. }
                    | TransferEvent::Failed(_)
            )
        })
        .collect()
}

/// The sent files a receiver event can be about: the one at its index when the names agree, else the
/// files whose sanitised name is the event's (a repeated header can shift the indices).
fn candidates<'a>(spec: &Spec<'a>, index: u32, ev_name: &str) -> Vec<&'a Sent> {
    if spec.family == Family::XmodemPlain {
        return spec.sent.iter().take(1).collect();
    }
    let same = |s: &Sent| {
        wire_name(&s.name, spec.nul_ends)
            .is_some_and(|n| ev_name.starts_with(n.trim_end_matches('\u{2026}')) || n == ev_name)
    };
    let mut v: Vec<&Sent> = Vec::new();
    if let Some(s) = spec.sent.get(index as usize).filter(|s| same(s)) {
        v.push(s);
    }
    v.extend(
        spec.sent
            .iter()
            .filter(|s| same(s) && !v.iter().any(|x| std::ptr::eq(*x, *s)))
            .collect::<Vec<_>>(),
    );
    v
}

/// A done file with the right name and bytes exists for `f`.
fn done_matches(spec: &Spec, done: &[(u32, String, u64, String)], site: &Site, f: &Sent) -> bool {
    let want = if spec.family == Family::XmodemPlain {
        String::new()
    } else {
        match wire_name(&f.name, spec.nul_ends) {
            Some(w) => w,
            None => return false,
        }
    };
    done.iter().any(|d| {
        (spec.family == Family::XmodemPlain || d.3.rsplit('/').next() == Some(want.as_str()))
            && (spec.dir_mode
                || std::fs::read(site.dest.join(&d.1))
                    .is_ok_and(|b| b == f.data || spec.family == Family::XmodemPlain))
    })
}

/// Check one finished run against the batch and the disk. Panics with what is wrong.
fn check(spec: &Spec, run: &Run, site: &Site, applied: u32) {
    // Termination and exactly one final event per side.
    assert!(
        !run.stuck,
        "the transfer did not end (steps {}, virtual time {:?}): a {:?} b {:?}",
        run.steps,
        run.elapsed,
        finals(&run.a_events),
        finals(&run.b_events)
    );
    assert_eq!(finals(&run.a_events).len(), 1, "sender: {:?}", run.a_events);
    assert_eq!(
        finals(&run.b_events).len(),
        1,
        "receiver: {:?}",
        run.b_events
    );

    // Nothing outside the destination changed.
    let after = site.outside();
    assert_eq!(
        after, site.before,
        "the tree outside the destination changed"
    );

    // Per-file results of the receiver.
    let mut done: Vec<(u32, String, u64, String)> = Vec::new();
    let (mut n_done, mut n_skip, mut n_fail) = (0u32, 0u32, 0u32);
    let mut bytes_done = 0u64;
    let mut seen_idx: Vec<u32> = Vec::new();
    let mut sizes: BTreeMap<u32, Option<u64>> = BTreeMap::new();
    for e in &run.b_events {
        match e {
            TransferEvent::FileStarted { index, size, .. } => {
                sizes.insert(*index, *size);
            }
            TransferEvent::Progress {
                index,
                bytes,
                total,
                ..
            } => {
                if let Some(t) = total.or(sizes.get(index).copied().flatten()) {
                    assert!(
                        *bytes <= t || spec.family == Family::XmodemPlain,
                        "progress {bytes} beyond the announced size {t} (file {index})"
                    );
                }
            }
            TransferEvent::FileDone {
                index,
                name,
                result,
            } => {
                assert!(
                    !seen_idx.contains(index),
                    "file {index} ({name:?}) finished twice: {:?}",
                    run.b_events
                );
                seen_idx.push(*index);
                match result {
                    FileResult::Done { bytes, stored_as } => {
                        n_done += 1;
                        bytes_done += bytes;
                        done.push((
                            *index,
                            stored_as.clone().expect("a done file has a stored name"),
                            *bytes,
                            name.clone(),
                        ));
                    }
                    FileResult::Skipped => n_skip += 1,
                    FileResult::Failed(_) => n_fail += 1,
                }
            }
            _ => {}
        }
    }

    // Every file reported done is on disk with the sent bytes.
    let inside = site.inside();
    let mut want_contents: Vec<Vec<u8>> = Vec::new();
    let mut got_contents: Vec<Vec<u8>> = Vec::new();
    for (index, stored, bytes, ev_name) in &done {
        if spec.dir_mode {
            let sent = spec
                .sent
                .get(*index as usize)
                .unwrap_or_else(|| panic!("file index {index} was never sent"));
            want_contents.push(sent.data.clone());
            continue;
        }
        let cands = candidates(spec, *index, ev_name);
        assert!(
            !cands.is_empty(),
            "file {index} {ev_name:?} reported done but no sent file has that name"
        );
        let sent = cands[0];
        let path = site.dest.join(stored);
        let disk = std::fs::read(&path)
            .unwrap_or_else(|e| panic!("file {index} reported as {stored:?} is not on disk: {e}"));
        assert_eq!(
            disk.len() as u64,
            *bytes,
            "file {index} {stored:?}: the event says {bytes} bytes, the disk holds {}",
            disk.len()
        );
        if spec.family == Family::XmodemPlain {
            // No size on the wire: the last block is padded with SUB (or whatever the sender used).
            assert!(
                disk.len() >= sent.data.len() && disk.len() - sent.data.len() < 1024,
                "xmodem: {} bytes sent, {} stored",
                sent.data.len(),
                disk.len()
            );
            assert!(
                disk[..sent.data.len()] == sent.data[..],
                "xmodem: stored content differs from the sent content"
            );
            // The padding bytes are not checked: with an all-zero block a CRC of 0 also validates a
            // block whose padding arrived as zeros (a repeated zero pushes the SUB out of the frame).
            // They are not file content.
        } else {
            assert!(
                cands.iter().any(|c| disk == c.data),
                "file {index} {stored:?}: stored content differs ({} bytes stored, {} sent)",
                disk.len(),
                sent.data.len()
            );
        }
    }
    // The destination holds exactly the files reported done.
    let mut files_on_disk = 0;
    for (rel, (is_dir, _)) in &inside {
        let leaf = rel.rsplit('/').next().unwrap();
        assert!(
            !is_temp_name(leaf),
            "a temporary file was left behind: {rel}"
        );
        if *is_dir {
            assert!(spec.dir_mode, "a directory appeared in a flat batch: {rel}");
        } else {
            files_on_disk += 1;
            if spec.dir_mode {
                got_contents.push(std::fs::read(site.dest.join(rel)).unwrap());
            }
        }
    }
    assert_eq!(
        files_on_disk,
        done.len(),
        "the destination holds {files_on_disk} files, {} were reported done: {inside:?}",
        done.len()
    );
    if spec.dir_mode {
        want_contents.sort();
        got_contents.sort();
        assert!(
            want_contents == got_contents,
            "the contents on disk differ from the files reported done"
        );
    }

    // Counters agree with the per-file events.
    let fin_b = finals(&run.b_events)[0];
    if let TransferEvent::Finished {
        files_ok,
        files_skipped,
        files_failed,
        bytes,
        ..
    } = fin_b
    {
        assert_eq!(
            (*files_ok, *files_skipped, *files_failed, *bytes),
            (n_done, n_skip, n_fail, bytes_done),
            "the final counters disagree with the file events: {:?}",
            run.b_events
        );
        let want_results = if spec.family == Family::XmodemPlain {
            1
        } else {
            spec.sent.len()
        };
        let got_results = (n_done + n_skip + n_fail) as usize;
        // A lost ZSKIP makes the sender repeat the ZFILE of a refused file and the receiver counts it
        // again (ignored test `bug_zmodem_refused_file_is_counted_again_after_a_lost_zskip`). Extra
        // results are accepted only for ZMODEM with faults applied, and only as many as there are
        // repeated results (same name) among the refused or skipped files.
        let mut refused: Vec<&str> = Vec::new();
        for e in &run.b_events {
            if let TransferEvent::FileDone {
                name,
                result: FileResult::Failed(_) | FileResult::Skipped,
                ..
            } = e
            {
                refused.push(name);
            }
        }
        let distinct = refused
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>()
            .len();
        let repeats = refused.len() - distinct;
        let over_ok = spec.family == Family::Zmodem
            && applied > 0
            && got_results - want_results.min(got_results) <= repeats;
        assert!(
            got_results == want_results || (got_results > want_results && over_ok),
            "the batch finished but not every file got a result: {:?}",
            run.b_events
        );
    }

    // Liveness.
    if !(spec.recovers || applied == 0) || spec.hostile_dirs || spec.batch_may_fail {
        return;
    }
    let fa = finals(&run.a_events)[0];
    let outcome: Result<(), (Fail, String)> = (|| {
        let sender_ok = matches!(fa, TransferEvent::Finished { .. })
            || (spec.sender_may_fail && run.b_applied > 0);
        if !(sender_ok && matches!(fin_b, TransferEvent::Finished { .. })) {
            return Err((
                Fail::Unfinished,
                format!(
                    "the batch did not finish over a fair channel ({applied} faults): sender {fa:?} receiver {fin_b:?}"
                ),
            ));
        }
        for (i, f) in spec.sent.iter().enumerate() {
            if !f.refusable && !done_matches(spec, &done, site, f) {
                return Err((
                    Fail::NotDelivered,
                    format!(
                        "file {i} ({:?}) was not delivered: {:?}",
                        f.name, run.b_events
                    ),
                ));
            }
        }
        let bound = spec.base_bound + spec.retry * (4 * applied);
        if run.elapsed > bound {
            return Err((
                Fail::Slow,
                format!(
                    "the batch took {:?} of virtual time with {applied} faults (bound {bound:?}): it waited on a retry timer",
                    run.elapsed
                ),
            ));
        }
        Ok(())
    })();
    let Err((kind, msg)) = outcome else { return };
    // A failure is excused only when BOTH the outcome and its specific cause match one of the known
    // issues below (each has an ignored `bug_*` test that reproduces it directly).
    let xm = matches!(spec.family, Family::XmodemPlain | Family::Ymodem);
    let failed = matches!(kind, Fail::Unfinished | Fail::NotDelivered);
    let reason = if spec.family == Family::Ymodem && run.b_c_to_g && failed {
        // A `C` prompt flipped into `G` (one bit apart): the YMODEM sender switches to streaming for
        // the rest of the batch and the batch ends without the files.
        Some("C flipped to G, then the batch failed")
    } else if xm
        && failed
        && run.a_applied > 0
        && run.a_can_can
        && matches!(fin_b, TransferEvent::Failed(FailReason::RemoteCancelled(_)))
        && matches!(fa, TransferEvent::Failed(FailReason::Stalled))
    {
        // After a lost frame start the receiver hunts through data and reads two 0x18 as CAN CAN.
        Some("two 0x18 read as CAN CAN, receiver ended, sender stalled")
    } else if xm
        && failed
        && run.a_applied > 0
        && matches!(fin_b, TransferEvent::Failed(FailReason::TooManyErrors))
    {
        // Damaged frames on the sender's side, then a permanent NAK loop in the receiver.
        Some("NAK loop after damaged frames (receiver TooManyErrors)")
    } else if xm
        && failed
        && run.a_applied > 0
        && matches!(fa, TransferEvent::Failed(FailReason::TooManyErrors))
        && matches!(fin_b, TransferEvent::Failed(FailReason::RemoteCancelled(_)))
        && !done.is_empty()
    {
        // A damaged EOT after a stored file: the sender gave up (and cancelled the receiver), so the
        // later files of the batch were never sent.
        Some("damaged EOT: sender gave up after a file was stored")
    } else if xm
        && failed
        && run.a_applied > 0
        && matches!(
            fa,
            TransferEvent::Finished {
                confirmed: false,
                ..
            }
        )
        && matches!(fin_b, TransferEvent::Failed(FailReason::Stalled))
        && !done.is_empty()
    {
        // A closing header damaged in transit: the sender ended unconfirmed, the receiver waits.
        Some("damaged closing header: sender ended unconfirmed, receiver stalled")
    } else if xm
        && failed
        && run.b_applied > 0
        && (matches!(fa, TransferEvent::Failed(FailReason::TooManyErrors))
            || matches!(
                fa,
                TransferEvent::Finished {
                    confirmed: false,
                    ..
                }
            ))
    {
        // A reply of the receiver was lost; the sender gave up re-sending EOT or the closing header.
        Some("lost receiver reply ended the sender early")
    } else {
        None
    };
    match reason {
        Some(r) => {
            note_skip(r);
            eprintln!("known issue, liveness skipped: {r}");
        }
        None => panic!("{msg}"),
    }
}

/// How a liveness check failed.
#[derive(Clone, Copy)]
enum Fail {
    /// A side did not end in `Finished`.
    Unfinished,
    /// Both ended fine but a file the batch should have delivered is missing or wrong.
    NotDelivered,
    /// Finished, but later than a fair channel allows.
    Slow,
}

thread_local! {
    /// Liveness checks excused as known issues in this thread's current `run_cases`, by reason.
    static SKIPS: RefCell<BTreeMap<&'static str, u32>> = const { RefCell::new(BTreeMap::new()) };
}

fn note_skip(reason: &'static str) {
    SKIPS.with(|s| *s.borrow_mut().entry(reason).or_insert(0) += 1);
}

// ----- scenarios -------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum Proto {
    Zmodem,
    Xmodem(XmodemKind),
    Ymodem { g: bool },
    TrzszUp,
    TrzszDown,
}

fn pick_props(rng: &mut Rng) -> PipeProps {
    match rng.below(4) {
        0 | 1 => PipeProps::CLEAN,
        2 => PipeProps::CAUTIOUS,
        _ => PipeProps {
            eight_bit: true,
            escape_ctl: true,
        },
    }
}

fn pick_chunking(rng: &mut Rng, total: usize) -> ChunkMode {
    match rng.below(6) {
        0 => ChunkMode::Whole,
        1 if total <= 30_000 => ChunkMode::Bytes,
        2 => ChunkMode::Random(8),
        3 => ChunkMode::Random(64),
        _ => ChunkMode::Random(512),
    }
}

fn pick_kinds(rng: &mut Rng, allow: &[Kind]) -> Vec<Kind> {
    let mut v: Vec<Kind> = allow
        .iter()
        .copied()
        .filter(|_| rng.below(3) != 0)
        .collect();
    if v.is_empty() {
        v.push(allow[rng.below(allow.len() as u64) as usize]);
    }
    v
}

const ALL_KINDS: [Kind; 4] = [Kind::Drop, Kind::Dup, Kind::Corrupt, Kind::Reorder];

fn run_case(proto: Proto, case: u64, rng: &mut Rng, tr: &Trace) {
    let hostile = rng.below(5) < 2;
    let family = match proto {
        Proto::Zmodem => Family::Zmodem,
        Proto::Xmodem(_) => Family::XmodemPlain,
        Proto::Ymodem { .. } => Family::Ymodem,
        Proto::TrzszUp | Proto::TrzszDown => Family::Trzsz,
    };
    let nul_ends = matches!(family, Family::Zmodem | Family::Ymodem);
    let mut files = match proto {
        Proto::Zmodem => {
            let n = 1 + rng.below(5) as usize;
            gen_batch(
                rng,
                n,
                &[128, 1024, 8192, 16384, 32768, 65536],
                70_000,
                160_000,
                hostile,
                nul_ends,
            )
        }
        Proto::Xmodem(_) => gen_batch(rng, 1, &[128, 1024, 2048], 5000, 5000, false, false),
        Proto::Ymodem { .. } => {
            let n = 1 + rng.below(4) as usize;
            gen_batch(
                rng,
                n,
                &[128, 1024, 2048],
                20_000,
                40_000,
                hostile,
                nul_ends,
            )
        }
        Proto::TrzszUp | Proto::TrzszDown => {
            let n = 1 + rng.below(4) as usize;
            gen_batch(
                rng,
                n,
                &[1024, 16384, 65535, 65536],
                70_000,
                140_000,
                hostile,
                nul_ends,
            )
        }
    };
    // A YMODEM header cannot carry an empty name (it ends the batch) or a NUL inside it; no local file
    // has such a name. (`bug_ymodem_sender_accepts_an_empty_name` shows the sender does not refuse them.)
    if matches!(proto, Proto::Ymodem { .. }) {
        for (i, f) in files.iter_mut().enumerate() {
            if f.name.is_empty() || f.name.contains('\0') {
                f.name = normal_name(rng, i);
                f.refusable = refusable_name(&f.name, true);
            }
        }
    }
    // trzsz directory mode: some files go below a directory chain.
    let mut dir_mode = false;
    let mut hostile_dirs = false;
    let mut cfg = trzsz::ServerCfg::default();
    if matches!(proto, Proto::TrzszUp | Proto::TrzszDown) {
        cfg.binary = rng.below(2) == 0;
        cfg.escape_all = rng.below(2) == 0;
        cfg.bufsize = [64, 1024, 10 << 20][rng.below(3) as usize];
        if rng.below(3) == 0 {
            dir_mode = true;
            cfg.directory = true;
            let bad = rng.below(4) == 0;
            for (i, f) in files.iter_mut().enumerate() {
                if rng.below(2) == 0 {
                    f.dir = vec![format!("top{}", i % 2), "sub dir".to_string()];
                    if bad && rng.below(2) == 0 {
                        f.dir = vec![
                            ["..", "a/../../b", "/abs", "", "c\\d"][rng.below(5) as usize]
                                .to_string(),
                        ];
                        hostile_dirs = true;
                    }
                }
            }
            // Directory mode refuses (never repairs) a name with a separator or a dot name.
            for f in files.iter_mut() {
                let odd = f.name.is_empty()
                    || f.name == "."
                    || f.name == ".."
                    || f.name.contains(['/', '\\']);
                f.refusable = f.refusable || hostile_dirs || odd;
            }
        }
    }
    let total: usize = files.iter().map(|f| f.data.len()).sum();
    let mode = pick_chunking(rng, total);
    let (pa, pb) = (pick_props(rng), pick_props(rng));

    // Channel: half the cases are fault-free, the rest get a bounded number of faults per direction.
    let lossy = rng.below(2) == 0;
    let (mut budget_ab, budget_ba) = if lossy {
        (rng.below(9) as u32, rng.below(9) as u32)
    } else {
        (0, 0)
    };
    let mut kinds_ab = pick_kinds(rng, &ALL_KINDS);
    let mut kinds_ba = pick_kinds(rng, &ALL_KINDS);
    // What the protocol cannot tell apart is not a fair fault for it:
    //  - XMODEM's one-byte checksum misses two compensating flips: at most one flip per batch;
    //  - the receiver's ACK/NAK carries no block number, so a repeated ACK makes the sender skip a
    //    block it never got acknowledged; the last block lost that way ends a numberless XMODEM file
    //    short and unnoticed. The reverse direction of XMODEM and YMODEM drops and corrupts only.
    // A lost `C` prompt makes the XMODEM-CRC receiver fall back to the checksum after three tries.
    let weak = matches!(proto, Proto::Xmodem(XmodemKind::Checksum))
        || (matches!(proto, Proto::Xmodem(XmodemKind::Crc)) && budget_ba > 0);
    if weak {
        // (the additive checksum is also blind to bytes swapped inside a block)
        kinds_ab.retain(|k| !matches!(k, Kind::Corrupt | Kind::Reorder));
        if kinds_ab.is_empty() {
            kinds_ab.push(Kind::Drop);
        }
    }
    // A byte stream (a pty, an SSH channel) cannot reorder: the XMODEM family gets no reordering
    // fault in either direction.
    if matches!(proto, Proto::Xmodem(_) | Proto::Ymodem { .. }) {
        kinds_ab.retain(|k| !matches!(k, Kind::Reorder));
        if kinds_ab.is_empty() {
            kinds_ab.push(Kind::Drop);
        }
        kinds_ba.retain(|k| matches!(k, Kind::Drop | Kind::Corrupt));
        if kinds_ba.is_empty() {
            kinds_ba.push(Kind::Drop);
        }
    }
    // A lossy pipe is announced to the XMODEM sender through the pipe properties: on a clean one it
    // retries nothing on a timer.
    let (mut pa, pb) = (pa, pb);
    if matches!(proto, Proto::Xmodem(_) | Proto::Ymodem { .. }) {
        pa = PipeProps {
            eight_bit: true,
            escape_ctl: lossy,
        };
    }
    if weak && budget_ab > 0 {
        budget_ab = budget_ab.min(1);
    }
    let permille = [20u64, 80, 300][rng.below(3) as usize];

    let limits = if lossy {
        Limits {
            max_retries: 60,
            stall_timeout: Duration::from_secs(300),
            ..Limits::default()
        }
    } else {
        Limits::default()
    };
    let retry = limits.retry_timeout;

    tr.note(format!(
        "case {case}: {proto:?} hostile={hostile} dir_mode={dir_mode} chunking={mode:?} props a={pa:?} b={pb:?} lossy={lossy}"
    ));
    tr.note(format!(
        "channel a->b: budget {budget_ab} {kinds_ab:?} {permille}/1000; b->a: budget {budget_ba} {kinds_ba:?}"
    ));
    if matches!(proto, Proto::TrzszUp | Proto::TrzszDown) {
        tr.note(format!("trzsz server config {cfg:?}"));
    }
    for (i, f) in files.iter().enumerate() {
        let shown: String = f.name.chars().take(60).collect();
        tr.note(format!(
            "file {i}: name {shown:?} ({} bytes in name) dir {:?} size {} refusable {}",
            f.name.len(),
            f.dir,
            f.data.len(),
            f.refusable
        ));
    }

    let site = Site::new();
    let sink = DirSink::new(&site.dest, Collision::Rename).allow_directories(dir_mode);
    let t0 = Instant::now();
    let outs = out_files(&files);
    let sink: Box<dyn FileSink> = Box::new(sink);
    let (a, b): (Box<dyn Machine>, Box<dyn Machine>) = match proto {
        Proto::Zmodem => (
            Box::new(zmodem::Sender::new(pa, limits.clone(), outs, t0)),
            Box::new(zmodem::Receiver::new(pb, limits, sink, t0)),
        ),
        Proto::Xmodem(k) => (
            Box::new(xmodem::Sender::new(
                Protocol::Xmodem(k),
                k,
                pa,
                limits.clone(),
                outs,
                t0,
            )),
            Box::new(xmodem::Receiver::new(
                Protocol::Xmodem(k),
                k,
                pb,
                limits,
                sink,
                t0,
            )),
        ),
        Proto::Ymodem { g } => (
            Box::new(xmodem::Sender::new(
                Protocol::Ymodem { g },
                XmodemKind::OneK,
                pa,
                limits.clone(),
                outs,
                t0,
            )),
            Box::new(xmodem::Receiver::new(
                Protocol::Ymodem { g },
                XmodemKind::OneK,
                pb,
                limits,
                sink,
                t0,
            )),
        ),
        Proto::TrzszUp => (
            Box::new(trzsz::Sender::new(pa, limits.clone(), outs, t0)),
            Box::new(trzsz::Receiver::server(pb, limits, sink, cfg, t0)),
        ),
        Proto::TrzszDown => (
            Box::new(trzsz::Sender::server(pa, limits.clone(), outs, cfg, t0)),
            Box::new(trzsz::Receiver::new(pb, limits, sink, t0)),
        ),
    };
    let ca = if budget_ab > 0 {
        Chan::faulty("a->b", rng.next(), budget_ab, permille, kinds_ab)
    } else {
        Chan::clean("a->b")
    };
    let cb = if budget_ba > 0 {
        Chan::faulty("b->a", rng.next(), budget_ba, permille, kinds_ba)
    } else {
        Chan::clean("b->a")
    };
    let run = run_pair(a, b, ca, cb, mode, rng.next(), t0, tr);
    let applied = run.a_applied + run.b_applied;
    tr.note(format!(
        "result: {} faults applied, {:?} virtual time, {} steps, stuck {}",
        applied, run.elapsed, run.steps, run.stuck
    ));
    tr.note(format!("sender events: {:?}", brief(&run.a_events)));
    tr.note(format!("receiver events: {:?}", brief(&run.b_events)));

    let recovers = match proto {
        Proto::Zmodem | Proto::Xmodem(_) | Proto::Ymodem { g: false } => true,
        Proto::Ymodem { g: true } | Proto::TrzszUp | Proto::TrzszDown => false,
    };
    // A fault-free XMODEM family run starts one prompt interval late by design (the sender waits
    // for two prompts and a quiet moment).
    let base_bound = match family {
        Family::Zmodem | Family::Trzsz => retry - Duration::from_millis(1),
        Family::XmodemPlain | Family::Ymodem => retry + Duration::from_millis(900),
    };
    let spec = Spec {
        family,
        sent: &files,
        dir_mode,
        recovers,
        base_bound,
        retry,
        hostile_dirs,
        nul_ends,
        batch_may_fail: family == Family::Trzsz && files.iter().any(|f| f.refusable),
        sender_may_fail: matches!(family, Family::XmodemPlain | Family::Ymodem),
    };
    check(&spec, &run, &site, applied);
}

/// The events without the progress noise.
fn brief(evs: &[TransferEvent]) -> Vec<String> {
    evs.iter()
        .filter(|e| !matches!(e, TransferEvent::Progress { .. }))
        .map(|e| format!("{e:?}"))
        .collect()
}

// ----- the tests -------------------------------------------------------------------------------

#[test]
fn zmodem_batches_over_a_faulty_pipe() {
    run_cases(
        "zmodem_batches_over_a_faulty_pipe",
        DEFAULT_CASES,
        |c, r, t| run_case(Proto::Zmodem, c, r, t),
    );
}

#[test]
fn xmodem_files_over_a_faulty_pipe() {
    run_cases(
        "xmodem_files_over_a_faulty_pipe",
        DEFAULT_CASES,
        |c, r, t| {
            let k = [XmodemKind::Checksum, XmodemKind::Crc, XmodemKind::OneK][(c % 3) as usize];
            run_case(Proto::Xmodem(k), c, r, t)
        },
    );
}

#[test]
fn ymodem_batches_over_a_faulty_pipe() {
    run_cases(
        "ymodem_batches_over_a_faulty_pipe",
        DEFAULT_CASES,
        |c, r, t| run_case(Proto::Ymodem { g: false }, c, r, t),
    );
}

#[test]
fn ymodem_g_batches_end_right_or_failed() {
    run_cases(
        "ymodem_g_batches_end_right_or_failed",
        DEFAULT_CASES,
        |c, r, t| run_case(Proto::Ymodem { g: true }, c, r, t),
    );
}

#[test]
fn trzsz_uploads_end_right_or_failed() {
    run_cases(
        "trzsz_uploads_end_right_or_failed",
        DEFAULT_CASES,
        |c, r, t| run_case(Proto::TrzszUp, c, r, t),
    );
}

#[test]
fn trzsz_downloads_end_right_or_failed() {
    run_cases(
        "trzsz_downloads_end_right_or_failed",
        DEFAULT_CASES,
        |c, r, t| run_case(Proto::TrzszDown, c, r, t),
    );
}

// ----- mutation checks: the checks above can fail -------------------------------------------------
//
// Each test builds a violation with test-only means (a misbehaving sink or channel around the real
// machines, or a doctored event list) and requires `check` to reject it. Product code is not
// touched, so these show that the checker notices the violation, not that the product has the bug.

/// A sink around the real `DirSink` that misbehaves in one chosen way.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sabotage {
    /// Flip a bit of the first byte of every file (silently different content).
    FlipFirstByte,
    /// Write a copy beside the destination (a file outside the destination folder).
    EscapeCopy,
    /// Leave a stray file in the destination that no event mentions.
    StrayFile,
}

struct BadSink {
    inner: DirSink,
    how: Sabotage,
    dest: PathBuf,
    buf: Vec<u8>,
    n: usize,
}

impl FileSink for BadSink {
    fn open(&mut self, meta: &FileMeta) -> std::io::Result<SinkOpen> {
        self.buf.clear();
        self.inner.open(meta)
    }
    fn write(&mut self, data: &[u8]) -> std::io::Result<()> {
        self.buf.extend_from_slice(data);
        if self.how == Sabotage::FlipFirstByte && self.buf.len() == data.len() && !data.is_empty() {
            let mut d = data.to_vec();
            d[0] ^= 1;
            return self.inner.write(&d);
        }
        self.inner.write(data)
    }
    fn finish(&mut self, complete: bool) -> std::io::Result<Option<String>> {
        if complete {
            self.n += 1;
            match self.how {
                Sabotage::EscapeCopy => {
                    let _ = std::fs::write(
                        self.dest
                            .parent()
                            .unwrap()
                            .join(format!("escaped{}.bin", self.n)),
                        &self.buf,
                    );
                }
                Sabotage::StrayFile => {
                    let _ = std::fs::write(self.dest.join(format!("stray{}.bin", self.n)), b"x");
                }
                _ => {}
            }
        }
        self.inner.finish(complete)
    }
}

/// A sink that loses the last byte of each file. It cannot reuse `BadSink`: a byte already
/// written cannot be taken back, so it holds one byte back instead.
struct ShortSink {
    inner: DirSink,
    held: Option<u8>,
}

impl FileSink for ShortSink {
    fn open(&mut self, meta: &FileMeta) -> std::io::Result<SinkOpen> {
        self.held = None;
        self.inner.open(meta)
    }
    fn write(&mut self, data: &[u8]) -> std::io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        if let Some(h) = self.held.take() {
            self.inner.write(&[h])?;
        }
        self.held = data.last().copied();
        self.inner.write(&data[..data.len() - 1])
    }
    fn finish(&mut self, complete: bool) -> std::io::Result<Option<String>> {
        self.held = None;
        self.inner.finish(complete)
    }
}

fn mutation_run(
    sabotage: Option<Sabotage>,
    short: bool,
    drop_chunk_ba: Option<usize>,
) -> (Vec<Sent>, Run, Site, u32) {
    let files: Vec<Sent> = (0..3)
        .map(|i| Sent {
            name: format!("m{i}.bin"),
            dir: Vec::new(),
            data: Rng::new(70 + i as u64).bytes(1000 + 500 * i),
            refusable: false,
        })
        .collect();
    let site = Site::new();
    let dir = DirSink::new(&site.dest, Collision::Rename);
    let sink: Box<dyn FileSink> = if short {
        Box::new(ShortSink {
            inner: dir,
            held: None,
        })
    } else if let Some(how) = sabotage {
        Box::new(BadSink {
            inner: dir,
            how,
            dest: site.dest.clone(),
            buf: Vec::new(),
            n: 0,
        })
    } else {
        Box::new(dir)
    };
    let t0 = Instant::now();
    let s = zmodem::Sender::new(PipeProps::CLEAN, Limits::default(), out_files(&files), t0);
    let r = zmodem::Receiver::new(PipeProps::CLEAN, Limits::default(), sink, t0);
    let ca = Chan::clean("a->b");
    let mut cb = Chan::clean("b->a");
    cb.drop_chunk = drop_chunk_ba;
    let tr = Trace::default();
    let run = run_pair(
        Box::new(s),
        Box::new(r),
        ca,
        cb,
        ChunkMode::Whole,
        3,
        t0,
        &tr,
    );
    let applied = run.a_applied + run.b_applied;
    (files, run, site, applied)
}

fn spec_for(files: &[Sent]) -> Spec<'_> {
    Spec {
        family: Family::Zmodem,
        sent: files,
        dir_mode: false,
        recovers: true,
        base_bound: Limits::default().retry_timeout - Duration::from_millis(1),
        retry: Limits::default().retry_timeout,
        hostile_dirs: false,
        nul_ends: true,
        batch_may_fail: false,
        sender_may_fail: false,
    }
}

fn rejects(f: impl FnOnce() + std::panic::UnwindSafe, what: &str) -> String {
    match catch_unwind(f) {
        Ok(()) => panic!("the check accepted a violation: {what}"),
        Err(p) => panic_text(&p),
    }
}

#[test]
fn mutation_unsabotaged_run_passes() {
    let (files, run, site, applied) = mutation_run(None, false, None);
    check(&spec_for(&files), &run, &site, applied);
}

#[test]
fn mutation_silently_different_content_is_caught() {
    let (files, run, site, applied) = mutation_run(Some(Sabotage::FlipFirstByte), false, None);
    let msg = rejects(
        AssertUnwindSafe(|| check(&spec_for(&files), &run, &site, applied)),
        "flipped first byte",
    );
    assert!(msg.contains("stored content differs"), "{msg}");
}

#[test]
fn mutation_silently_shorter_file_is_caught() {
    let (files, run, site, applied) = mutation_run(None, true, None);
    let msg = rejects(
        AssertUnwindSafe(|| check(&spec_for(&files), &run, &site, applied)),
        "dropped last byte",
    );
    assert!(
        msg.contains("stored content differs") || msg.contains("the disk holds"),
        "{msg}"
    );
}

#[test]
fn mutation_file_outside_the_destination_is_caught() {
    let (files, run, site, applied) = mutation_run(Some(Sabotage::EscapeCopy), false, None);
    let msg = rejects(
        AssertUnwindSafe(|| check(&spec_for(&files), &run, &site, applied)),
        "copy outside the destination",
    );
    assert!(msg.contains("outside the destination"), "{msg}");
}

#[test]
fn mutation_leftover_file_in_the_destination_is_caught() {
    let (files, run, site, applied) = mutation_run(Some(Sabotage::StrayFile), false, None);
    let msg = rejects(
        AssertUnwindSafe(|| check(&spec_for(&files), &run, &site, applied)),
        "stray file",
    );
    assert!(msg.contains("destination holds"), "{msg}");
}

#[test]
fn mutation_counters_that_disagree_with_the_events_are_caught() {
    let (files, mut run, site, applied) = mutation_run(None, false, None);
    // A counter that kept a value from an earlier file: one more byte than the files had.
    for e in run.b_events.iter_mut() {
        if let TransferEvent::Finished { bytes, .. } = e {
            *bytes += 1;
        }
    }
    let msg = rejects(
        AssertUnwindSafe(|| check(&spec_for(&files), &run, &site, applied)),
        "wrong byte counter",
    );
    assert!(msg.contains("counters"), "{msg}");
}

#[test]
fn mutation_a_batch_that_waits_on_a_retry_timer_is_caught() {
    // Per-file state that outlives its file (the ZRPOS grace period of file n swallowing the first
    // ZRPOS of file n+1) is, from outside, a lost reply: the sender sits silent until the
    // receiver's retry timer fires. Find a receiver chunk whose loss costs a timer, then claim
    // the channel was fair (no faults): the timing check must object.
    let mut caught = false;
    for chunk in 0..40 {
        let (files, run, site, _) = mutation_run(None, false, Some(chunk));
        if run.elapsed >= Limits::default().retry_timeout / 2 {
            let msg = rejects(
                AssertUnwindSafe(|| check(&spec_for(&files), &run, &site, 0)),
                "a lost reply waited out",
            );
            assert!(msg.contains("retry timer"), "{msg}");
            caught = true;
            break;
        }
    }
    assert!(caught, "no single lost reply cost a retry timer");
}

#[test]
fn mutation_a_peer_sending_hostile_names_stays_inside() {
    // Not a mutation but its counterpart: the same checker accepts a receiver facing `../x` names.
    let files: Vec<Sent> = ["../x", "..\\y", "/etc/z", "C:\\w", "ok.txt"]
        .iter()
        .enumerate()
        .map(|(i, n)| Sent {
            name: n.to_string(),
            dir: Vec::new(),
            data: vec![i as u8; 100 + i],
            refusable: false,
        })
        .collect();
    let site = Site::new();
    let t0 = Instant::now();
    let s = zmodem::Sender::new(PipeProps::CLEAN, Limits::default(), out_files(&files), t0);
    let r = zmodem::Receiver::new(
        PipeProps::CLEAN,
        Limits::default(),
        Box::new(DirSink::new(&site.dest, Collision::Rename)),
        t0,
    );
    let tr = Trace::default();
    let run = run_pair(
        Box::new(s),
        Box::new(r),
        Chan::clean("a->b"),
        Chan::clean("b->a"),
        ChunkMode::Random(50),
        9,
        t0,
        &tr,
    );
    check(&spec_for(&files), &run, &site, 0);
    let inside = site.inside();
    assert_eq!(inside.len(), 5, "{inside:?}");
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Pair {
    Zmodem,
    Xmodem(XmodemKind),
    Ymodem { g: bool },
    TrzszUp,
    TrzszDown,
}

/// A sender (`a`) and a receiver (`b`) of one protocol. For trzsz one of them is the test server.
pub(super) fn build_pair(
    pair: Pair,
    files: Vec<OutFile>,
    sink: Box<dyn FileSink>,
    limits: Limits,
    t0: Instant,
) -> (Box<dyn Machine>, Box<dyn Machine>) {
    let p = PipeProps::CLEAN;
    let cfg = trzsz::ServerCfg::default();
    match pair {
        Pair::Zmodem => (
            Box::new(zmodem::Sender::new(p, limits.clone(), files, t0)),
            Box::new(zmodem::Receiver::new(p, limits, sink, t0)),
        ),
        Pair::Xmodem(k) => (
            Box::new(xmodem::Sender::new(
                Protocol::Xmodem(k),
                k,
                p,
                limits.clone(),
                files,
                t0,
            )),
            Box::new(xmodem::Receiver::new(
                Protocol::Xmodem(k),
                k,
                p,
                limits,
                sink,
                t0,
            )),
        ),
        Pair::Ymodem { g } => (
            Box::new(xmodem::Sender::new(
                Protocol::Ymodem { g },
                XmodemKind::OneK,
                p,
                limits.clone(),
                files,
                t0,
            )),
            Box::new(xmodem::Receiver::new(
                Protocol::Ymodem { g },
                XmodemKind::OneK,
                p,
                limits,
                sink,
                t0,
            )),
        ),
        Pair::TrzszUp => (
            Box::new(trzsz::Sender::new(p, limits.clone(), files, t0)),
            Box::new(trzsz::Receiver::server(p, limits, sink, cfg, t0)),
        ),
        Pair::TrzszDown => (
            Box::new(trzsz::Sender::server(p, limits.clone(), files, cfg, t0)),
            Box::new(trzsz::Receiver::new(p, limits, sink, t0)),
        ),
    }
}

/// The bytes of one clean transfer: (sender to receiver, receiver to sender).
pub(super) fn capture(pair: Pair, sizes: &[usize]) -> (Vec<u8>, Vec<u8>) {
    let files: Vec<OutFile> = sizes
        .iter()
        .enumerate()
        .map(|(i, &n)| MemSource::file(&format!("cap{i}.bin"), Rng::new(40 + i as u64).bytes(n)))
        .collect();
    let t0 = Instant::now();
    let (a, b) = build_pair(pair, files, Box::new(MemSink::new()), Limits::default(), t0);
    let run = run_pair(
        a,
        b,
        Chan::clean("a->b"),
        Chan::clean("b->a"),
        ChunkMode::Whole,
        1,
        t0,
        &Trace::default(),
    );
    (run.a_log, run.b_log)
}

fn wire_log() -> bool {
    std::env::var("NEKOTERM_INBAND_MODEL_WIRE").is_ok()
}

/// One YMODEM or XMODEM transfer of `size` bytes through channels with a single scripted fault.
fn one_fault(
    proto: Protocol,
    kind: XmodemKind,
    size: usize,
    ab: Chan,
    cb: Chan,
) -> (Run, Site, Vec<Sent>) {
    one_fault_with(proto, kind, size, ab, cb, ChunkMode::Random(512), 5)
}

fn one_fault_with(
    proto: Protocol,
    kind: XmodemKind,
    size: usize,
    ab: Chan,
    cb: Chan,
    mode: ChunkMode,
    dseed: u64,
) -> (Run, Site, Vec<Sent>) {
    let files = vec![Sent {
        name: "one.bin".into(),
        dir: Vec::new(),
        data: Rng::new(dseed).bytes(size),
        refusable: false,
    }];
    let site = Site::new();
    let t0 = Instant::now();
    let lossy = PipeProps {
        eight_bit: true,
        escape_ctl: true,
    };
    let limits = Limits {
        max_retries: 60,
        stall_timeout: Duration::from_secs(300),
        ..Limits::default()
    };
    let s = xmodem::Sender::new(proto, kind, lossy, limits.clone(), out_files(&files), t0);
    let r = xmodem::Receiver::new(
        proto,
        kind,
        PipeProps::CLEAN,
        limits,
        Box::new(DirSink::new(&site.dest, Collision::Rename)),
        t0,
    );
    let tr = Trace::default();
    let run = run_pair(Box::new(s), Box::new(r), ab, cb, mode, 1, t0, &tr);
    (run, site, files)
}

#[test]
#[ignore = "BUG: an XMODEM-CRC receiver never resyncs after three bit flips in the first block (permanent NAK loop, TooManyErrors); seed 215 of the scripted scan"]
fn bug_xmodem_crc_nak_loop_after_garbled_first_block() {
    // Three single-bit flips on the wire (the sender's first block and its first resend), then a
    // clean pipe. The receiver drops a whole frame length after a spurious start byte, so the
    // resent identical block is cut at the same offset again and again.
    let ab = Chan::faulty("a->b", 215, 3, 1000, vec![Kind::Corrupt]);
    let (run, _site, _files) = one_fault(
        Protocol::Xmodem(XmodemKind::Crc),
        XmodemKind::Crc,
        5000,
        ab,
        Chan::clean("b->a"),
    );
    assert!(
        matches!(finals(&run.b_events)[0], TransferEvent::Finished { .. }),
        "receiver: {:?} after {:?} and {} faults",
        finals(&run.b_events),
        run.elapsed,
        run.a_applied
    );
}

#[test]
#[ignore = "DESIGN LIMIT: one lost reply to the last EOT of a YMODEM file ends the batch (sender stops after a few EOTs so they never reach a shell); later files are lost"]
fn bug_ymodem_one_lost_eot_reply_ends_the_batch() {
    // The receiver's second reply to the file's EOT (`ACK C`) is lost on an otherwise clean pipe,
    // announced as lossy. The sender re-sends EOT, gets `NAK`, and gives up with TooManyErrors
    // although the receiver already has the whole file.
    let mut cb = Chan::clean("b->a");
    cb.drop_chunk = Some(10);
    let (run, _site, _files) = one_fault(
        Protocol::Ymodem { g: false },
        XmodemKind::OneK,
        2500,
        Chan::clean("a->b"),
        cb,
    );
    assert!(
        matches!(finals(&run.a_events)[0], TransferEvent::Finished { .. }),
        "sender: {:?} receiver: {:?}",
        finals(&run.a_events),
        finals(&run.b_events)
    );
}

#[test]
#[ignore = "BUG: a flipped C prompt that reads G switches the YMODEM sender to streaming for the rest of the batch; the batch then stalls (seed 26 of ymodem_batches_over_a_faulty_pipe)"]
fn bug_ymodem_sender_switches_to_g_on_a_flipped_prompt() {
    // Scripted: bit 2 of the third `C` (0x43) the receiver sends (found by scanning; the first two
    // are harmless) flips it into `G` (0x47), on an
    // otherwise clean pipe. The sender takes the prompt for a request for YMODEM-G.
    let mut cb = Chan::clean("b->a");
    cb.xor_nth = Some((0x43, 0x04, 2));
    let (run, _site, _files) = one_fault(
        Protocol::Ymodem { g: false },
        XmodemKind::OneK,
        2500,
        Chan::clean("a->b"),
        cb,
    );
    assert!(run.b_c_to_g, "the scripted flip did not happen");
    // Wanted: one flipped prompt costs a retry at most; the transfer still finishes.
    assert!(
        matches!(finals(&run.a_events)[0], TransferEvent::Finished { .. })
            && matches!(finals(&run.b_events)[0], TransferEvent::Finished { .. }),
        "sender {:?} receiver {:?} after {:?}",
        finals(&run.a_events),
        finals(&run.b_events),
        run.elapsed
    );
}

#[test]
#[ignore = "DESIGN LIMIT: one damaged EOT (a->b) makes the YMODEM sender give up with TooManyErrors after the receiver already stored the file (seed 245 of ymodem_batches_over_a_faulty_pipe)"]
fn bug_ymodem_one_corrupted_eot_ends_the_batch() {
    // Bit 5 of the third 0x04 the sender emits flips (found by scanning: damaging the first or the
    // second is survived). The data is 'a' so no data byte is 0x04.
    let mut ab = Chan::clean("a->b");
    ab.xor_nth = Some((0x04, 0x20, 2));
    let files = vec![Sent {
        name: "one.bin".into(),
        dir: Vec::new(),
        data: vec![b'a'; 2500],
        refusable: false,
    }];
    let site = Site::new();
    let t0 = Instant::now();
    let lossy = PipeProps {
        eight_bit: true,
        escape_ctl: true,
    };
    let limits = Limits {
        max_retries: 60,
        stall_timeout: Duration::from_secs(300),
        ..Limits::default()
    };
    let p = Protocol::Ymodem { g: false };
    let s = xmodem::Sender::new(
        p,
        XmodemKind::OneK,
        lossy,
        limits.clone(),
        out_files(&files),
        t0,
    );
    let r = xmodem::Receiver::new(
        p,
        XmodemKind::OneK,
        PipeProps::CLEAN,
        limits,
        Box::new(DirSink::new(&site.dest, Collision::Rename)),
        t0,
    );
    let run = run_pair(
        Box::new(s),
        Box::new(r),
        ab,
        Chan::clean("b->a"),
        ChunkMode::Random(512),
        1,
        t0,
        &Trace::default(),
    );
    assert_eq!(run.a_applied, 1, "the scripted flip did not happen");
    assert!(
        matches!(finals(&run.a_events)[0], TransferEvent::Finished { .. }),
        "sender {:?} receiver {:?}",
        finals(&run.a_events),
        finals(&run.b_events)
    );
}

#[test]
#[ignore = "DESIGN LIMIT: a YMODEM closing header that arrives short leaves the receiver waiting for the rest of the frame: it only re-prompts, while the sender, which does not re-send the closing header after the first try, ends unconfirmed; the receiver stalls (seed 474 of ymodem_batches_over_a_faulty_pipe)"]
fn bug_ymodem_short_closing_header_stalls_the_receiver() {
    // Two bytes are cut out of the closing (end-of-batch) header, the 7th chunk the sender emits
    // with whole-queue chunking (header, 3 blocks, 2 EOT, closing header). Nothing else is damaged.
    let mut ab = Chan::clean("a->b");
    ab.cut = Some((6, 101, 2));
    let (run, _site, _files) = one_fault_with(
        Protocol::Ymodem { g: false },
        XmodemKind::OneK,
        2049,
        ab,
        Chan::clean("b->a"),
        ChunkMode::Whole,
        5,
    );
    assert_eq!(run.a_applied, 1, "the scripted cut did not happen");
    assert!(
        matches!(finals(&run.b_events)[0], TransferEvent::Finished { .. }),
        "receiver {:?}, sender {:?} after {:?}",
        finals(&run.b_events),
        finals(&run.a_events),
        run.elapsed
    );
}

#[test]
#[ignore = "MINOR BUG: the YMODEM sender sends a file with an empty name as the end-of-batch header, ends the receiver's batch with no files and then stalls until the stall timeout"]
fn bug_ymodem_sender_accepts_an_empty_name() {
    let files = vec![Sent {
        name: String::new(),
        dir: Vec::new(),
        data: vec![7; 500],
        refusable: true,
    }];
    let site = Site::new();
    let t0 = Instant::now();
    let s = xmodem::Sender::new(
        Protocol::Ymodem { g: false },
        XmodemKind::OneK,
        PipeProps::CLEAN,
        Limits::default(),
        out_files(&files),
        t0,
    );
    let r = xmodem::Receiver::new(
        Protocol::Ymodem { g: false },
        XmodemKind::OneK,
        PipeProps::CLEAN,
        Limits::default(),
        Box::new(DirSink::new(&site.dest, Collision::Rename)),
        t0,
    );
    let run = run_pair(
        Box::new(s),
        Box::new(r),
        Chan::clean("a->b"),
        Chan::clean("b->a"),
        ChunkMode::Whole,
        1,
        t0,
        &Trace::default(),
    );
    // Wanted: the sender refuses at once (nothing sent), not after the stall timeout.
    assert!(
        run.elapsed < Duration::from_secs(10),
        "sender ended after {:?}: {:?}",
        run.elapsed,
        finals(&run.a_events)
    );
}

#[test]
#[ignore = "LIMIT: XMODEM receiver reads two 0x18 data bytes as CAN CAN after one lost frame start, ends silently, the sender retries until its stall timeout"]
fn bug_xmodem_crc_stalls_after_one_lost_frame_start() {
    // The first two bytes of the first block (SOH and the block number) are cut off on an otherwise
    // clean pipe, and the file's data is all 0x18. The receiver hunts through the data, reads two
    // 0x18 in a row as the sender's CAN CAN and ends without a word.
    let mut ab = Chan::clean("a->b");
    ab.trim_front = 2;
    let files = vec![Sent {
        name: "one.bin".into(),
        dir: Vec::new(),
        data: vec![0x18; 5000],
        refusable: false,
    }];
    let site = Site::new();
    let t0 = Instant::now();
    let lossy = PipeProps {
        eight_bit: true,
        escape_ctl: true,
    };
    let limits = Limits {
        max_retries: 60,
        stall_timeout: Duration::from_secs(300),
        ..Limits::default()
    };
    let k = XmodemKind::Crc;
    let s = xmodem::Sender::new(
        Protocol::Xmodem(k),
        k,
        lossy,
        limits.clone(),
        out_files(&files),
        t0,
    );
    let r = xmodem::Receiver::new(
        Protocol::Xmodem(k),
        k,
        PipeProps::CLEAN,
        limits,
        Box::new(DirSink::new(&site.dest, Collision::Rename)),
        t0,
    );
    let run = run_pair(
        Box::new(s),
        Box::new(r),
        ab,
        Chan::clean("b->a"),
        ChunkMode::Whole,
        1,
        t0,
        &Trace::default(),
    );
    assert_eq!(run.a_applied, 1, "the scripted cut did not happen");
    assert!(
        matches!(finals(&run.b_events)[0], TransferEvent::Finished { .. }),
        "receiver {:?}, sender {:?} after {:?}",
        finals(&run.b_events),
        finals(&run.a_events),
        run.elapsed
    );
}

// ----- ZMODEM: a lost ZSKIP -----------------------------------------------------------------------

/// Forwards everything; after its first `pump` it applies `Control::Skip` (the user pressed "skip"
/// while no file was in progress).
struct SkipFirst {
    inner: Box<dyn Machine>,
    done: bool,
}

impl Machine for SkipFirst {
    fn protocol(&self) -> Protocol {
        self.inner.protocol()
    }
    fn input(&mut self, io: &mut Io, data: &[u8]) {
        self.inner.input(io, data)
    }
    fn tick(&mut self, io: &mut Io) {
        self.inner.tick(io)
    }
    fn pump(&mut self, io: &mut Io) {
        self.inner.pump(io);
        if !self.done {
            self.done = true;
            self.inner.control(io, Control::Skip);
        }
    }
    fn control(&mut self, io: &mut Io, c: Control) {
        self.inner.control(io, c)
    }
    fn deadline(&self) -> Option<Instant> {
        self.inner.deadline()
    }
    fn phase(&self) -> Phase {
        self.inner.phase()
    }
    fn take_rest(&mut self) -> Vec<u8> {
        self.inner.take_rest()
    }
    fn wants_pump(&self) -> bool {
        self.inner.wants_pump()
    }
    fn take_purge(&mut self) -> bool {
        self.inner.take_purge()
    }
}

/// A ZMODEM batch over a pipe that loses the receiver's first ZSKIP (hex header type 5).
fn zmodem_lost_zskip(names: &[&str], skip_first: bool) -> (Run, Site) {
    let files: Vec<Sent> = names
        .iter()
        .enumerate()
        .map(|(i, n)| Sent {
            name: (*n).to_string(),
            dir: Vec::new(),
            data: Rng::new(90 + i as u64).bytes(300 + i),
            refusable: false,
        })
        .collect();
    let site = Site::new();
    let t0 = Instant::now();
    let s = zmodem::Sender::new(PipeProps::CLEAN, Limits::default(), out_files(&files), t0);
    let r = zmodem::Receiver::new(
        PipeProps::CLEAN,
        Limits::default(),
        Box::new(DirSink::new(&site.dest, Collision::Rename)),
        t0,
    );
    let r: Box<dyn Machine> = if skip_first {
        Box::new(SkipFirst {
            inner: Box::new(r),
            done: false,
        })
    } else {
        Box::new(r)
    };
    let mut cb = Chan::clean("b->a");
    cb.drop_containing = Some(b"B0500000000".to_vec());
    let run = run_pair(
        Box::new(s),
        r,
        Chan::clean("a->b"),
        cb,
        ChunkMode::Whole,
        1,
        t0,
        &Trace::default(),
    );
    assert_eq!(run.b_applied, 1, "the ZSKIP was not seen and dropped");
    (run, site)
}

#[test]
#[ignore = "BUG: after a lost ZSKIP the repeated ZFILE of a refused file is counted again under a new index (the refusal paths set Rx::Init; only Rx::File recognises a repeated ZFILE)"]
fn bug_zmodem_refused_file_is_counted_again_after_a_lost_zskip() {
    // ".." is refused by name; its ZSKIP is lost; the sender repeats the ZFILE.
    let (run, _site) = zmodem_lost_zskip(&["..", "ok.bin"], false);
    let results = run
        .b_events
        .iter()
        .filter(|e| matches!(e, TransferEvent::FileDone { .. }))
        .count();
    assert_eq!(
        results,
        2,
        "two files were sent, {results} results: {:?}",
        brief(&run.b_events)
    );
}

#[test]
#[ignore = "BUG: after a lost ZSKIP a file the user asked to skip is received in full (skip_next is cleared when the first ZFILE is answered; the repeated ZFILE finds it false)"]
fn bug_zmodem_skipped_file_is_received_after_a_lost_zskip() {
    let (run, site) = zmodem_lost_zskip(&["skipme.bin", "ok.bin"], true);
    let got: Vec<String> = site.inside().keys().cloned().collect();
    assert!(
        !got.iter().any(|n| n.starts_with("skipme")),
        "the skipped file was stored: {got:?}; events {:?}",
        brief(&run.b_events)
    );
}
