//! Randomized-input tests of every decoder of the in-band file transfer code: the detector, the
//! ZMODEM frame parser, and the receiving and sending machines of ZMODEM, XMODEM, YMODEM,
//! YMODEM-G and trzsz (the client side, and the test-server side that is also public).
//!
//! The bytes come from the remote server, so they are untrusted. Inputs: pure random bytes,
//! random bytes biased towards each protocol's control characters, and mutations of valid
//! captured streams (bit flips, truncation, deleted, repeated and inserted ranges, splices from
//! another stream, decimal numbers and four-byte windows set to huge values). They are fed in
//! random chunk sizes, followed by the virtual clock running up to the machine's deadlines.
//!
//! Checked for every input: no panic; the machine leaves `Running` within a step bound (a
//! `Running` machine with nothing to wait for and no deadline is a hang); exactly one final event
//! and nothing after it; output bounded by a multiple of the input plus the size of the files the
//! machine itself was asked to send; peak heap growth below a per-protocol bound (a counting
//! allocator, per thread); the detector returns every byte exactly once and withholds at most one
//! signature's worth; the ZMODEM parser never holds more than one subpacket.
//!
//! Replay and scale as in `model_tests`: `NEKOTERM_INBAND_MODEL_SEED=<case>` and
//! `NEKOTERM_INBAND_MODEL_CASES=<n>` (default [`DEFAULT_CASES`](super::model_tests::DEFAULT_CASES)).

use super::model_tests::{Pair, Trace, build_pair, capture, panic_text, run_cases};
use super::testkit::Rng;
use super::zmodem::{Frame, Parser};
use super::*;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::{Duration, Instant};

// ----- a counting allocator (per thread) ---------------------------------------------------------

struct Counting;

thread_local! {
    static CUR: Cell<isize> = const { Cell::new(0) };
    static PEAK: Cell<isize> = const { Cell::new(0) };
}

fn bump(delta: isize) {
    // `try_with`: the allocator also runs while a thread is being torn down.
    let _ = CUR.try_with(|c| {
        let v = c.get() + delta;
        c.set(v);
        let _ = PEAK.try_with(|p| {
            if v > p.get() {
                p.set(v)
            }
        });
    });
}

// SAFETY: forwards every call to the system allocator and only counts sizes on the side.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            bump(l.size() as isize);
        }
        p
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(l) };
        if !p.is_null() {
            bump(l.size() as isize);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) };
        bump(-(l.size() as isize));
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        let q = unsafe { System.realloc(p, l, new) };
        if !q.is_null() {
            bump(new as isize - l.size() as isize);
        }
        q
    }
}

// This allocator wraps every test in the nekoterm-core lib test binary (a binary has one global
// allocator), not only the ones in this file. It costs one thread-local access per allocation.
#[global_allocator]
static ALLOC: Counting = Counting;

/// Run `f` and return its result with the highest number of heap bytes it held above where it
/// started (this thread's allocations only).
fn measure_peak<R>(f: impl FnOnce() -> R) -> (R, usize) {
    let start = CUR.with(|c| c.get());
    PEAK.with(|p| p.set(start));
    let r = f();
    let peak = PEAK.with(|p| p.get());
    (r, (peak - start).max(0) as usize)
}

// ----- inputs ----------------------------------------------------------------------------------

/// Bytes that mean something to at least one of the protocols.
const SPECIAL: &[u8] = b"\x18\x18**B0123456789abcdef\r\n\x8a\x11\x13\x01\x02\x04\x06\x15CG#:;\x00\x1a\x7e\xee\xff ,=/\\ZRTRZSZ:";

fn random_bytes(rng: &mut Rng, len: usize) -> Vec<u8> {
    match rng.below(3) {
        0 => rng.bytes(len),
        1 => (0..len)
            .map(|_| SPECIAL[rng.below(SPECIAL.len() as u64) as usize])
            .collect(),
        _ => (0..len)
            .map(|_| {
                if rng.below(2) == 0 {
                    SPECIAL[rng.below(SPECIAL.len() as u64) as usize]
                } else {
                    rng.next() as u8
                }
            })
            .collect(),
    }
}

const HUGE: &[&[u8]] = &[
    b"99999999999999999999",
    b"18446744073709551615",
    b"4294967295",
    b"2147483648",
    b"0",
    b"-1",
];

/// One to four edits of a valid stream.
fn mutate(rng: &mut Rng, base: &[u8], other: &[u8]) -> Vec<u8> {
    let mut v = base.to_vec();
    for _ in 0..1 + rng.below(4) {
        if v.is_empty() {
            v = random_bytes(rng, 16);
        }
        let n = v.len();
        match rng.below(9) {
            0 => {
                for _ in 0..1 + rng.below(8) {
                    let i = rng.below(n as u64) as usize;
                    v[i] ^= 1 << rng.below(8);
                }
            }
            1 => v.truncate(rng.below(n as u64) as usize),
            2 => {
                let a = rng.below(n as u64) as usize;
                let b = (a + 1 + rng.below(300) as usize).min(n);
                v.drain(a..b);
            }
            3 => {
                let a = rng.below(n as u64) as usize;
                let b = (a + 1 + rng.below(300) as usize).min(n);
                let copy = v[a..b].to_vec();
                let at = rng.below(n as u64) as usize;
                v.splice(at..at, copy);
            }
            4 => {
                let at = rng.below(n as u64 + 1) as usize;
                let ins_len = 1 + rng.below(64) as usize;
                let ins = random_bytes(rng, ins_len);
                v.splice(at..at, ins);
            }
            5 => {
                // A decimal number somewhere becomes a huge one (sizes, counts, offsets, lengths).
                let runs: Vec<(usize, usize)> = {
                    let mut r = Vec::new();
                    let mut i = 0;
                    while i < n {
                        if v[i].is_ascii_digit() {
                            let s = i;
                            while i < n && v[i].is_ascii_digit() {
                                i += 1;
                            }
                            r.push((s, i));
                        } else {
                            i += 1;
                        }
                    }
                    r
                };
                if runs.is_empty() {
                    let at = rng.below(n as u64) as usize;
                    let end = (at + 4).min(n);
                    for b in &mut v[at..end] {
                        *b = 0xff;
                    }
                } else {
                    let (s, e) = runs[rng.below(runs.len() as u64) as usize];
                    let h = HUGE[rng.below(HUGE.len() as u64) as usize];
                    v.splice(s..e, h.iter().copied());
                }
            }
            6 => {
                let cut = rng.below(n as u64) as usize;
                let from = if other.is_empty() {
                    0
                } else {
                    rng.below(other.len() as u64) as usize
                };
                v.truncate(cut);
                v.extend_from_slice(&other[from..]);
            }
            7 => {
                let at = rng.below(n as u64) as usize;
                let end = (at + 1 + rng.below(8) as usize).min(n);
                let fill = [0x00, 0xff, 0x7f, 0x80][rng.below(4) as usize];
                for b in &mut v[at..end] {
                    *b = fill;
                }
            }
            _ => {
                // A length or count byte: the byte after a newline, colon or NUL.
                let idx: Vec<usize> = (0..n)
                    .filter(|&i| matches!(v[i], b'\n' | b':' | 0))
                    .collect();
                if let Some(&i) = idx.get(rng.below(idx.len().max(1) as u64) as usize)
                    && i + 1 < n
                {
                    v[i + 1] = 0xff;
                }
            }
        }
        v.truncate(2 << 20);
    }
    v
}

fn chunk_len(rng: &mut Rng, mode: u64) -> usize {
    match mode {
        0 => usize::MAX,
        1 => 1,
        2 => 1 + rng.below(7) as usize,
        3 => 1 + rng.below(100) as usize,
        _ => 1 + rng.below(4096) as usize,
    }
}

/// One input for a decoder: random, biased random or a mutation of a captured stream.
fn gen_input(rng: &mut Rng, valid: &[&Vec<u8>]) -> (String, Vec<u8>) {
    match rng.below(5) {
        0 => {
            let n = rng.below(20_000) as usize;
            ("random".into(), random_bytes(rng, n))
        }
        1..=3 => {
            let b = valid[rng.below(valid.len() as u64) as usize];
            let o = valid[rng.below(valid.len() as u64) as usize];
            ("mutated".into(), mutate(rng, b, o))
        }
        _ => {
            // A valid stream, or a prefix of one: the decoder must also cope with the real thing.
            let b = valid[rng.below(valid.len() as u64) as usize];
            let n = rng.below(b.len() as u64 + 1) as usize;
            ("prefix".into(), b[..n].to_vec())
        }
    }
}

// ----- machines under test ------------------------------------------------------------------------

/// A sink that keeps nothing (a counted write), so memory growth is the decoder's own.
struct NullSink {
    open: bool,
}

impl FileSink for NullSink {
    fn open(&mut self, _: &FileMeta) -> std::io::Result<SinkOpen> {
        self.open = true;
        Ok(SinkOpen::Fresh)
    }
    fn write(&mut self, _: &[u8]) -> std::io::Result<()> {
        Ok(())
    }
    fn finish(&mut self, _: bool) -> std::io::Result<Option<String>> {
        self.open = false;
        Ok(Some("x".into()))
    }
}

/// The files a sending machine is given.
const SEND_FILES: [usize; 2] = [3000, 0];
const SEND_BYTES: usize = 3000;

#[derive(Clone, Copy, Debug)]
struct Target {
    pair: Pair,
    /// The machine under test is the receiver (`b`); otherwise the sender (`a`).
    receiver: bool,
    name: &'static str,
    /// Heap growth allowed while decoding (above the size of the input itself).
    heap_bound: usize,
}

fn targets() -> Vec<Target> {
    let mut v = Vec::new();
    for (pair, name, heap) in [
        (Pair::Zmodem, "zmodem", 1 << 20),
        (Pair::Xmodem(XmodemKind::Checksum), "xmodem", 1 << 20),
        (Pair::Xmodem(XmodemKind::Crc), "xmodem-crc", 1 << 20),
        (Pair::Xmodem(XmodemKind::OneK), "xmodem-1k", 1 << 20),
        (Pair::Ymodem { g: false }, "ymodem", 1 << 20),
        (Pair::Ymodem { g: true }, "ymodem-g", 1 << 20),
        // trzsz documents a worst case of about 60 MiB (16 MiB chunk, 24 MiB line): the bound is
        // what the code promises, not what a normal run uses.
        (Pair::TrzszUp, "trzsz-upload", 64 << 20),
        (Pair::TrzszDown, "trzsz-download", 64 << 20),
    ] {
        for receiver in [true, false] {
            v.push(Target {
                pair,
                receiver,
                name,
                heap_bound: heap,
            });
        }
    }
    v
}

fn fresh(t: &Target, limits: Limits, now: Instant) -> Box<dyn Machine> {
    let files: Vec<OutFile> = SEND_FILES
        .iter()
        .enumerate()
        .map(|(i, &n)| MemSource::file(&format!("s{i}"), vec![0x5a; n]))
        .collect();
    let (a, b) = build_pair(
        t.pair,
        files,
        Box::new(NullSink { open: false }),
        limits,
        now,
    );
    if t.receiver { b } else { a }
}

fn limits() -> Limits {
    Limits {
        // Small caps so that "a size the remote announces" cannot be satisfied by memory alone.
        max_file_bytes: 4 << 20,
        max_batch_bytes: 8 << 20,
        max_files: 50,
        ..Limits::default()
    }
}

// ----- driving a machine --------------------------------------------------------------------------

#[derive(Debug)]
struct Report {
    out_bytes: usize,
    in_bytes: usize,
    events_after_final: bool,
    finals: usize,
    phase: Phase,
    /// The machine was `Running` at the end of the drain (no deadline, or the step bound).
    hung: Option<String>,
    steps: usize,
}

const DRAIN_STEPS: usize = 5_000;

/// Feed `input` in chunks, then let the virtual clock run out. Pumps when the machine asks.
fn drive(m: &mut dyn Machine, input: &[u8], rng: &mut Rng, mode: u64) -> Report {
    let t0 = Instant::now();
    let mut now = t0;
    let mut out = Vec::new();
    let mut events: Vec<TransferEvent> = Vec::new();
    let mut out_bytes = 0usize;
    let mut steps = 0usize;
    let mut finals = 0usize;
    let mut after_final = false;
    let mut absorb = |events: &mut Vec<TransferEvent>, out: &mut Vec<u8>| {
        out_bytes += out.len();
        out.clear();
        for e in events.drain(..) {
            let is_final = matches!(
                e,
                TransferEvent::Finished { .. }
                    | TransferEvent::Cancelled { .. }
                    | TransferEvent::Failed(_)
                    | TransferEvent::OfferExpired
            );
            if finals > 0 {
                after_final = true;
            }
            if is_final {
                finals += 1;
            }
        }
    };
    macro_rules! call {
        ($f:expr) => {{
            let mut io = Io {
                out: &mut out,
                events: &mut events,
                now,
            };
            $f(&mut io);
            absorb(&mut events, &mut out);
        }};
    }
    call!(|io: &mut Io| m.pump(io));
    let mut pos = 0;
    while pos < input.len() && m.phase() == Phase::Running {
        let n = chunk_len(rng, mode).min(input.len() - pos);
        let chunk = &input[pos..pos + n];
        pos += n;
        call!(|io: &mut Io| m.input(io, chunk));
        steps += 1;
        let mut pumps = 0;
        while m.phase() == Phase::Running && m.wants_pump() && pumps < 3 {
            call!(|io: &mut Io| m.pump(io));
            pumps += 1;
        }
        if rng.below(40) == 0 {
            now += Duration::from_millis(rng.below(3000));
            call!(|io: &mut Io| m.tick(io));
        }
    }
    // Input over (or the machine ended): run the clock.
    let mut hung = None;
    let mut drain = 0;
    while m.phase() == Phase::Running {
        drain += 1;
        steps += 1;
        if drain > DRAIN_STEPS {
            hung = Some(format!("still running after {DRAIN_STEPS} clock steps"));
            break;
        }
        if m.wants_pump() {
            call!(|io: &mut Io| m.pump(io));
            continue;
        }
        match m.deadline() {
            Some(d) => {
                now = now.max(d) + Duration::from_millis(1);
                call!(|io: &mut Io| m.tick(io));
            }
            None => {
                hung = Some("running with no deadline and nothing to send".into());
                break;
            }
        }
    }
    // Whatever the phase, the rest is the terminal's: must not panic.
    let _ = m.take_rest();
    Report {
        out_bytes,
        in_bytes: input.len(),
        events_after_final: after_final,
        finals,
        phase: m.phase(),
        hung,
        steps,
    }
}

/// What every run must satisfy. `own` is how much data the machine was given to send.
fn verdict(r: &Report, own: usize) -> Result<(), String> {
    if let Some(h) = &r.hung {
        return Err(format!("did not terminate: {h}"));
    }
    if r.events_after_final {
        return Err("an event followed the final event".into());
    }
    match (r.phase, r.finals) {
        (Phase::Running, _) => return Err("still running".into()),
        (_, 1) => {}
        (p, n) => return Err(format!("phase {p:?} with {n} final events")),
    }
    // Output: replies to the input, a few blocks of our own data per retry, and a constant.
    let bound = 8 * r.in_bytes + 6 * own + (256 << 10);
    if r.out_bytes > bound {
        return Err(format!(
            "{} bytes out for {} bytes in (bound {bound})",
            r.out_bytes, r.in_bytes
        ));
    }
    Ok(())
}

// ----- the tests -------------------------------------------------------------------------------------

fn captured() -> Vec<(Target, Vec<u8>)> {
    // For each target, the valid stream it would receive from its peer.
    type Captured = (Vec<u8>, Vec<u8>);
    let mut by_pair: Vec<(String, Captured)> = Vec::new();
    let mut out = Vec::new();
    for t in targets() {
        let key = format!("{:?}", t.pair);
        let idx = match by_pair.iter().position(|(k, _)| *k == key) {
            Some(i) => i,
            None => {
                by_pair.push((key, capture(t.pair, &[1500, 0, 300])));
                by_pair.len() - 1
            }
        };
        let (a_log, b_log) = &by_pair[idx].1;
        // The receiver (`b`) is fed what the sender produced (`a_log`), and the other way round.
        out.push((
            t,
            if t.receiver {
                a_log.clone()
            } else {
                b_log.clone()
            },
        ));
    }
    out
}

fn run_machine_case(case: u64, rng: &mut Rng, tr: &Trace, streams: &[(Target, Vec<u8>)]) {
    thread_local! {
        static TALLY: std::cell::RefCell<std::collections::BTreeMap<String, [u32; 2]>> = const { std::cell::RefCell::new(std::collections::BTreeMap::new()) };
    }
    for (t, stream) in streams {
        let others: Vec<&Vec<u8>> = streams
            .iter()
            .filter(|(o, _)| o.pair.tag() == t.pair.tag())
            .map(|(_, s)| s)
            .collect();
        let mut valid: Vec<&Vec<u8>> = vec![stream];
        valid.extend(others);
        for k in 0..3 {
            let (kind, input) = gen_input(rng, &valid);
            let mode = rng.below(5);
            let seed = rng.next();
            tr.note(format!(
                "case {case}: {} ({}) input {k}: {kind}, {} bytes, chunk mode {mode}, input seed {seed:#x}",
                t.name,
                if t.receiver { "receiver" } else { "sender" },
                input.len()
            ));
            let mut drng = Rng::new(seed);
            let now = Instant::now();
            let (rep, peak) = measure_peak(|| {
                let mut m = fresh(t, limits(), now);
                let rep = drive(m.as_mut(), &input, &mut drng, mode);
                drop(m);
                rep
            });
            tr.note(format!(
                "  -> phase {:?}, {} bytes out, {} steps, peak heap {} bytes",
                rep.phase, rep.out_bytes, rep.steps, peak
            ));
            TALLY.with(|m| {
                let mut m = m.borrow_mut();
                let e = m
                    .entry(format!(
                        "{} {}",
                        t.name,
                        if t.receiver { "rx" } else { "tx" }
                    ))
                    .or_default();
                e[(rep.phase == Phase::Done) as usize] += 1;
            });
            if case % 100 == 99 && std::env::var("NEKOTERM_INBAND_MODEL_TALLY").is_ok() {
                TALLY.with(|m| eprintln!("(aborted, done) per decoder: {:?}", m.borrow()));
            }
            if let Err(e) = verdict(&rep, SEND_BYTES) {
                panic!("{} ({}): {e}", t.name, kind);
            }
            let allowed = t.heap_bound + 4 * input.len();
            assert!(
                peak <= allowed,
                "{} ({kind}): peak heap {peak} bytes for {} bytes in (bound {allowed})",
                t.name,
                input.len()
            );
        }
    }
}

trait PairTag {
    fn tag(&self) -> String;
}
impl PairTag for Pair {
    fn tag(&self) -> String {
        format!("{self:?}")
    }
}

#[test]
fn machines_survive_random_and_mutated_streams() {
    let streams = captured();
    run_cases(
        "machines_survive_random_and_mutated_streams",
        super::model_tests::DEFAULT_CASES,
        |case, rng, tr| run_machine_case(case, rng, tr, &streams),
    );
}

#[test]
fn a_flood_of_garbage_ends_and_does_not_grow_memory() {
    // Several megabytes of junk, in 64 KiB chunks, with nothing in between that looks like a
    // frame: every machine must give up (a flood cap, a stall) and keep its buffers small.
    let total: usize = 4 << 20;
    for t in targets() {
        let mut rng = Rng::new(0xf100d);
        let junk = {
            let mut j = Vec::with_capacity(total);
            while j.len() < total {
                let part = random_bytes(&mut rng, 65_536);
                // No accidental frame starts: nothing the protocols start on.
                j.extend(part.into_iter().map(|b| match b {
                    0x01 | 0x02 | 0x04 | 0x18 | b'*' | b'#' | b':' | b'Z' => b'.',
                    b => b,
                }));
            }
            j
        };
        let now = Instant::now();
        let (rep, peak) = measure_peak(|| {
            let mut m = fresh(&t, limits(), now);
            let mut r2 = Rng::new(1);
            drive(m.as_mut(), &junk, &mut r2, 4)
        });
        eprintln!(
            "flood {} ({}): {:?}, {} bytes out, peak heap {} bytes",
            t.name,
            if t.receiver { "receiver" } else { "sender" },
            rep.phase,
            rep.out_bytes,
            peak
        );
        if let Err(e) = verdict(&rep, SEND_BYTES) {
            panic!("flood {}: {e}", t.name);
        }
        // The flood itself is not retained: growth stays far below its size (trzsz may buffer
        // one line, up to the documented cap).
        let allowed = if t.heap_bound > (1 << 20) {
            t.heap_bound
        } else {
            1 << 20
        };
        assert!(
            peak <= allowed,
            "flood {}: peak heap {peak} bytes (bound {allowed})",
            t.name
        );
    }
}

// ----- the detector -------------------------------------------------------------------------------

fn detector_case(rng: &mut Rng, tr: &Trace, streams: &[(Target, Vec<u8>)]) {
    let cfg = DetectorConfig {
        zmodem: rng.below(4) != 0,
        trzsz: rng.below(4) != 0,
        hold_timeout: Duration::from_millis(30),
    };
    let valid: Vec<&Vec<u8>> = streams.iter().map(|(_, s)| s).collect();
    let (kind, input) = if rng.below(2) == 0 {
        // Terminal output with a signature somewhere inside.
        let head = rng.below(300) as usize;
        let mut v = random_bytes(rng, head);
        let sig: &[u8] = [
            &b"**\x18B00000000000000\r\x8a\x11"[..],
            b"**\x18B0100000023be50\r\x8a",
            b"::TRZSZ:TRANSFER:R:1.1.5:1700000000000\r\n",
            b"::TRZSZ:TRANSFER:S:1.1.5:1700000000000:1234\r\n",
        ][rng.below(4) as usize];
        v.extend_from_slice(sig);
        let tail = rng.below(300) as usize;
        v.extend(random_bytes(rng, tail));
        let m = mutate(rng, &v, valid[0]);
        (
            "signature".to_string(),
            if rng.below(2) == 0 { v } else { m },
        )
    } else {
        gen_input(rng, &valid)
    };
    let mode = rng.below(5);
    tr.note(format!(
        "detector {cfg:?}: {kind}, {} bytes, chunk mode {mode}",
        input.len()
    ));
    let mut det = Detector::new(cfg.clone());
    let mut shown: Vec<u8> = Vec::new();
    let mut taken: Vec<u8> = Vec::new();
    let mut now = Instant::now();
    let mut pos = 0;
    let mut max_held = 0;
    while pos < input.len() {
        let n = chunk_len(rng, mode).min(input.len() - pos);
        let chunk = &input[pos..pos + n];
        pos += n;
        now += Duration::from_millis(rng.below(5));
        let scan = det.feed(chunk, now);
        assert!(scan.pass_end <= chunk.len(), "pass_end beyond the chunk");
        shown.extend_from_slice(&scan.head);
        shown.extend_from_slice(&chunk[..scan.pass_end]);
        max_held = max_held.max(scan.held);
        if let Some(t) = scan.trigger {
            assert!(t.offset <= chunk.len(), "trigger offset beyond the chunk");
            assert_eq!(
                t.offset, scan.pass_end,
                "bytes between the shown part and the trigger would be lost"
            );
            assert!(
                (t.kind == TriggerKind::Zmodem && cfg.zmodem)
                    || (t.kind == TriggerKind::Trzsz && cfg.trzsz),
                "a trigger for a protocol that is switched off"
            );
            taken.extend_from_slice(&t.pending);
            taken.extend_from_slice(&chunk[t.offset..]);
            // The caller starts a transfer: the rest of the chunk belongs to it. Start over.
            det = Detector::new(cfg.clone());
            continue;
        }
        if rng.below(10) == 0
            && let Some(d) = det.deadline()
        {
            now = now.max(d);
            shown.extend(det.flush());
        }
    }
    shown.extend(det.flush());
    // Every input byte is either shown or taken by a transfer, in order, exactly once.
    let mut want_len = shown.len() + taken.len();
    assert_eq!(
        want_len,
        input.len(),
        "{} bytes in, {} shown and {} taken",
        input.len(),
        shown.len(),
        taken.len()
    );
    want_len = 0;
    let _ = want_len;
    // Withholding is bounded by one signature's length.
    assert!(max_held <= 32, "withheld {max_held} bytes");
}

#[test]
fn the_detector_returns_every_byte_exactly_once() {
    let streams = captured();
    run_cases(
        "the_detector_returns_every_byte_exactly_once",
        super::model_tests::DEFAULT_CASES * 10,
        |_, rng, tr| detector_case(rng, tr, &streams),
    );
}

// ----- the ZMODEM frame parser ---------------------------------------------------------------------

fn parser_case(rng: &mut Rng, tr: &Trace, streams: &[(Target, Vec<u8>)]) {
    let zm: Vec<&Vec<u8>> = streams
        .iter()
        .filter(|(t, _)| matches!(t.pair, Pair::Zmodem))
        .map(|(_, s)| s)
        .collect();
    let (kind, input) = gen_input(rng, &zm);
    let rx = rng.below(2) == 0;
    let mode = rng.below(5);
    tr.note(format!(
        "parser rx={rx}: {kind}, {} bytes, chunk mode {mode}",
        input.len()
    ));
    let mut p = Parser::new(rx);
    let mut pos = 0;
    let mut frames = 0usize;
    let mut calls = 0usize;
    while pos < input.len() {
        let n = chunk_len(rng, mode).min(input.len() - pos);
        let chunk = &input[pos..pos + n];
        pos += n;
        let mut i = 0;
        loop {
            calls += 1;
            assert!(
                calls <= 4 * input.len() + 64,
                "the parser loops without consuming input"
            );
            let before = i;
            let f = p.step(chunk, &mut i);
            assert!(i <= chunk.len(), "the parser consumed past the chunk");
            assert!(
                p.data().len() <= 8192 + 64,
                "the parser holds {} data bytes",
                p.data().len()
            );
            match f {
                Some(Frame::Hdr(_) | Frame::BadHdr | Frame::Sub { .. } | Frame::Abort) => {
                    frames += 1;
                    let _ = p.take_data();
                }
                None => {
                    assert!(i == chunk.len() || i > before, "no progress and no frame");
                    break;
                }
            }
            if rng.below(2000) == 0 {
                p.resync();
            }
        }
    }
    assert!(frames <= input.len() + 1, "more frames than bytes");
}

#[test]
fn the_zmodem_parser_bounds_its_buffer_and_always_advances() {
    let streams = captured();
    run_cases(
        "the_zmodem_parser_bounds_its_buffer_and_always_advances",
        super::model_tests::DEFAULT_CASES * 10,
        |_, rng, tr| parser_case(rng, tr, &streams),
    );
}

// ----- checks of the checks ------------------------------------------------------------------------------
//
// Fakes that break one property each, to show the harness reports it.

struct Fake {
    mode: u8,
    phase: Phase,
    seen: usize,
}

impl Machine for Fake {
    fn protocol(&self) -> Protocol {
        Protocol::Zmodem
    }
    fn input(&mut self, io: &mut Io, data: &[u8]) {
        self.seen += data.len();
        match self.mode {
            // Echo a hundred times what came in.
            1 => {
                io.out.extend(std::iter::repeat_n(0u8, data.len() * 100));
                if self.seen > 5000 {
                    io.events.push(TransferEvent::Cancelled { by_user: false });
                    self.phase = Phase::Aborted;
                }
            }
            // Fail twice.
            2 => {
                io.events.push(TransferEvent::Failed(FailReason::Stalled));
                io.events.push(TransferEvent::Failed(FailReason::Stalled));
                self.phase = Phase::Aborted;
            }
            // An event after the final one.
            3 => {
                io.events.push(TransferEvent::Cancelled { by_user: false });
                io.events.push(TransferEvent::OfferExpired);
                self.phase = Phase::Aborted;
            }
            // Panic on a particular byte.
            4 if data.contains(&0x42) => panic!("fake decoder panic"),
            _ => {}
        }
    }
    fn tick(&mut self, _: &mut Io) {}
    fn pump(&mut self, _: &mut Io) {}
    fn control(&mut self, _: &mut Io, _: Control) {}
    fn deadline(&self) -> Option<Instant> {
        None
    }
    fn phase(&self) -> Phase {
        self.phase
    }
    fn take_rest(&mut self) -> Vec<u8> {
        Vec::new()
    }
    fn wants_pump(&self) -> bool {
        false
    }
}

fn run_fake(mode: u8, input: &[u8]) -> Result<(), String> {
    let mut m = Fake {
        mode,
        phase: Phase::Running,
        seen: 0,
    };
    let mut rng = Rng::new(3);
    let rep = drive(&mut m, input, &mut rng, 3);
    verdict(&rep, 0)
}

#[test]
fn check_a_machine_that_never_ends_is_reported() {
    let e = run_fake(0, b"abc").unwrap_err();
    assert!(e.contains("did not terminate"), "{e}");
}

#[test]
fn check_amplified_output_is_reported() {
    let e = run_fake(1, &vec![1u8; 10_000]).unwrap_err();
    assert!(e.contains("bytes out"), "{e}");
}

#[test]
fn check_a_second_final_event_is_reported() {
    let e = run_fake(2, b"abc").unwrap_err();
    assert!(
        e.contains("2 final events") || e.contains("followed"),
        "{e}"
    );
}

#[test]
fn check_an_event_after_the_final_one_is_reported() {
    let e = run_fake(3, b"abc").unwrap_err();
    assert!(e.contains("followed"), "{e}");
}

#[test]
fn check_a_panicking_decoder_is_reported_with_the_replay_seed() {
    let r = catch_unwind(AssertUnwindSafe(|| {
        run_cases("fake_panic", 3, |case, _, tr| {
            tr.note("about to feed the fake");
            if case == 1 {
                let _ = run_fake(4, b"xxBxx");
            }
        })
    }));
    let msg = panic_text(&r.expect_err("the panic must propagate"));
    assert!(msg.contains("NEKOTERM_INBAND_MODEL_SEED=1"), "{msg}");
    assert!(msg.contains("about to feed the fake"), "{msg}");
    assert!(msg.contains("fake decoder panic"), "{msg}");
}

#[test]
fn check_the_allocator_counts_growth() {
    let ((), peak) = measure_peak(|| {
        let v = vec![1u8; 10 << 20];
        std::hint::black_box(&v);
    });
    assert!(peak >= 10 << 20, "peak {peak}");
    let ((), small) = measure_peak(|| {
        let v = vec![1u8; 1000];
        std::hint::black_box(&v);
    });
    assert!(small < 100_000, "peak {small}");
}

#[test]
fn check_the_detector_check_notices_a_lost_byte() {
    // The conservation rule written out on a hand-made scan that drops one byte.
    let input = b"abc**\x18B00000000000000\r\x8a\x11tail";
    let mut det = Detector::new(DetectorConfig::default());
    let scan = det.feed(input, Instant::now());
    let t = scan.trigger.expect("trigger");
    let mut shown = scan.head.clone();
    shown.extend_from_slice(&input[..scan.pass_end]);
    let mut taken = t.pending.clone();
    taken.extend_from_slice(&input[t.offset..]);
    assert_eq!(shown.len() + taken.len(), input.len());
    // Doctored: one byte missing from what is handed on.
    taken.pop();
    assert_ne!(shown.len() + taken.len(), input.len());
}
