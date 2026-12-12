//! Test support, not API: a seeded generator, the case driver (seed replay, case counts, panic
//! report with the trace) and a small independent layout generator/printer, shared by the model
//! test (`tests/model.rs`) and the decoder properties (`parser/tests/props.rs`,
//! `layout/tests/props.rs`).
//!
//! Replay and scale: `NEKOTERM_TMUX_MODEL_SEED=<case>` runs one case of the named test,
//! `NEKOTERM_TMUX_MODEL_CASES=<n>` sets the number of cases per test.

use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Instant;

/// xorshift64*: small, deterministic, no dependency.
#[derive(Clone)]
pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn new(seed: u64) -> Rng {
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        for _ in 0..4 {
            r.next();
        }
        r
    }

    #[allow(clippy::should_implement_trait)]
    pub(crate) fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform-enough value in `0..n` (0 when `n` is 0).
    pub(crate) fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            ((self.next() >> 11) % n as u64) as usize
        }
    }

    /// `true` with probability `percent` / 100.
    pub(crate) fn pct(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    pub(crate) fn range(&mut self, lo: usize, hi_inclusive: usize) -> usize {
        lo + self.below(hi_inclusive - lo + 1)
    }

    pub(crate) fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }

    pub(crate) fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| (self.next() >> 24) as u8).collect()
    }
}

pub(crate) fn env_cases(default: u64) -> u64 {
    std::env::var("NEKOTERM_TMUX_MODEL_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

pub(crate) fn env_seed() -> Option<u64> {
    std::env::var("NEKOTERM_TMUX_MODEL_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
}

/// What happened in a case, kept to print when it fails.
#[derive(Default)]
pub(crate) struct Trace(RefCell<Vec<String>>);

impl Trace {
    pub(crate) fn note(&self, s: impl Into<String>) {
        let mut v = self.0.borrow_mut();
        if v.len() < 2000 {
            v.push(s.into());
        } else if v.len() == 2000 {
            v.push("... (trace truncated)".into());
        }
    }

    fn dump(&self) -> String {
        self.0.borrow().join("\n  ")
    }
}

fn panic_text(p: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else if let Some(s) = p.downcast_ref::<&str>() {
        (*s).to_string()
    } else {
        "(non-string panic)".to_string()
    }
}

fn case_rng(test: &str, case: u64) -> Rng {
    let salt = test.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    });
    Rng::new(case.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ salt)
}

/// Run `cases` cases (or the one named by the seed variable) of `f`; a panic inside is re-raised
/// with the test name, the case number and the trace. `f` returns `true` when the case's
/// liveness check was excused (a fault that makes the stream unanswerable by design); the number
/// of those is capped at `excuse_cap_percent` of the run (one is always allowed).
pub(crate) fn run_cases(
    test: &str,
    module: &str,
    default: u64,
    excuse_cap_percent: u64,
    f: impl Fn(u64, &mut Rng, &Trace) -> bool,
) {
    let range = match env_seed() {
        Some(s) => s..s + 1,
        None => 0..env_cases(default),
    };
    let started = Instant::now();
    let mut n = 0u64;
    let mut excused = 0u64;
    for case in range {
        let trace = Trace::default();
        let mut rng = case_rng(test, case);
        match catch_unwind(AssertUnwindSafe(|| f(case, &mut rng, &trace))) {
            Ok(ex) => excused += u64::from(ex),
            Err(p) => panic!(
                "{test}: case {case} failed: {}\nreplay: NEKOTERM_TMUX_MODEL_SEED={case} cargo test -p nekoterm-core --lib {module}::{test}\ntrace:\n  {}",
                panic_text(&p),
                trace.dump()
            ),
        }
        n += 1;
    }
    eprintln!(
        "{test}: {n} cases in {:?}; liveness excused as a fault by design in {excused}",
        started.elapsed()
    );
    if env_seed().is_none() && n >= 20 {
        assert!(
            excused <= 1 || excused * 100 <= n * excuse_cap_percent,
            "{test}: liveness was excused in {excused} of {n} cases (cap {excuse_cap_percent}%)"
        );
    }
}

/// The tmux layout checksum, written again here (independent of the code under test).
pub(crate) fn ref_checksum(body: &str) -> u16 {
    let mut c: u16 = 0;
    for b in body.bytes() {
        c = c.rotate_right(1);
        c = c.wrapping_add(u16::from(b));
    }
    c
}

/// A layout tree as the test builds it (not the parser's type).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GenNode {
    Pane {
        id: u64,
        w: u16,
        h: u16,
        x: u16,
        y: u16,
    },
    Split {
        horizontal: bool,
        w: u16,
        h: u16,
        x: u16,
        y: u16,
        kids: Vec<GenNode>,
    },
}

impl GenNode {
    pub(crate) fn print(&self, out: &mut String) {
        use std::fmt::Write as _;
        match self {
            GenNode::Pane { id, w, h, x, y } => {
                let _ = write!(out, "{w}x{h},{x},{y},{id}");
            }
            GenNode::Split {
                horizontal,
                w,
                h,
                x,
                y,
                kids,
            } => {
                let _ = write!(out, "{w}x{h},{x},{y}");
                out.push(if *horizontal { '{' } else { '[' });
                for (i, k) in kids.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    k.print(out);
                }
                out.push(if *horizontal { '}' } else { ']' });
            }
        }
    }

    pub(crate) fn pane_ids(&self, out: &mut Vec<u64>) {
        match self {
            GenNode::Pane { id, .. } => out.push(*id),
            GenNode::Split { kids, .. } => kids.iter().for_each(|k| k.pane_ids(out)),
        }
    }
}

/// A consistent layout (children plus one border cell between them fill the parent) holding
/// `panes` in depth-first order.
pub(crate) fn gen_tree(rng: &mut Rng, panes: &[u64], w: u16, h: u16, x: u16, y: u16) -> GenNode {
    if panes.len() == 1 {
        return GenNode::Pane {
            id: panes[0],
            w,
            h,
            x,
            y,
        };
    }
    let horizontal = rng.pct(50);
    let total = if horizontal { w } else { h };
    // Each child needs at least one cell and each border one cell.
    let max_kids = (usize::from(total).saturating_add(1) / 2)
        .min(panes.len())
        .min(4);
    let (horizontal, total, max_kids) = if max_kids >= 2 {
        (horizontal, total, max_kids)
    } else {
        let other = if horizontal { h } else { w };
        let mk = (usize::from(other).saturating_add(1) / 2)
            .min(panes.len())
            .min(4);
        (!horizontal, other, mk)
    };
    if max_kids < 2 {
        // Too small to split: a single pane takes it and the rest are dropped by the caller's
        // choice of `panes`; keep it total by making the first pane the leaf.
        return GenNode::Pane {
            id: panes[0],
            w,
            h,
            x,
            y,
        };
    }
    let k = rng.range(2, max_kids);
    // Pane counts per child.
    let mut counts = vec![1usize; k];
    for _ in 0..panes.len() - k {
        counts[rng.below(k)] += 1;
    }
    // Extents per child: 1 cell each, spread the rest.
    let avail = usize::from(total) - (k - 1);
    let mut ext = vec![1usize; k];
    for _ in 0..avail - k {
        ext[rng.below(k)] += 1;
    }
    let mut kids = Vec::with_capacity(k);
    let mut off = 0usize;
    let mut at = 0usize;
    for i in 0..k {
        let e = ext[i] as u16;
        let slice = &panes[at..at + counts[i]];
        at += counts[i];
        let kid = if horizontal {
            gen_tree(rng, slice, e, h, x + off as u16, y)
        } else {
            gen_tree(rng, slice, w, e, x, y + off as u16)
        };
        kids.push(kid);
        off += usize::from(e) + 1;
    }
    GenNode::Split {
        horizontal,
        w,
        h,
        x,
        y,
        kids,
    }
}

/// The wire form `cccc,<body>` of a tree.
pub(crate) fn layout_string(tree: &GenNode) -> String {
    let mut body = String::new();
    tree.print(&mut body);
    format!("{:04x},{body}", ref_checksum(&body))
}
