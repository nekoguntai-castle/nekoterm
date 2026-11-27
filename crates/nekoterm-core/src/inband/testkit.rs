//! Test support, not API: runs two [`Machine`]s against each other over a simulated pipe with a
//! virtual clock, any chunking of the byte stream and injected faults. Used by the unit tests of
//! each protocol and by `tests/inband_*.rs`.

use super::*;
use std::time::Duration;

/// A small deterministic generator (xorshift64*), so failures reproduce from a seed.
#[derive(Clone)]
pub struct Rng(pub u64);
impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next() % n }
    }
    pub fn fill(&mut self, buf: &mut [u8]) {
        for b in buf {
            *b = (self.next() >> 24) as u8;
        }
    }
    pub fn bytes(&mut self, n: usize) -> Vec<u8> {
        let mut v = vec![0; n];
        self.fill(&mut v);
        v
    }
}

/// How the byte stream is cut into the chunks the receiving machine sees.
#[derive(Debug, Clone, Copy)]
pub enum Chunking {
    /// Everything produced so far, in one call.
    Whole,
    /// One byte per call.
    Bytes,
    /// Random sizes from 1 to `max`.
    Random { seed: u64, max: usize },
}

/// Faults applied to bytes in flight (per direction, independently). Rates are parts per million.
#[derive(Debug, Clone, Default)]
pub struct Faults {
    pub drop_ppm: u32,
    pub corrupt_ppm: u32,
    pub garbage_ppm: u32,
    /// Clear bit 7 of every byte (a 7-bit line).
    pub strip_high_bit: bool,
    /// Swallow XON/XOFF (0x11, 0x13 and their 8-bit forms) like software flow control.
    pub eat_flow_control: bool,
    /// Swallow every byte after the n-th for good (a dead link), 0 = never.
    pub die_after: usize,
    /// Flip one bit of the bytes at these stream offsets (exactly placed damage).
    pub flip_at: Vec<usize>,
    pub seed: u64,
}

pub struct Side {
    pub m: Box<dyn Machine>,
    pub events: Vec<TransferEvent>,
    /// Bytes this side produced and the pipe has not delivered yet.
    inflight: Vec<u8>,
    faults: Faults,
    rng: Rng,
    sent: usize,
}

pub struct Outcome {
    pub a_events: Vec<TransferEvent>,
    pub b_events: Vec<TransferEvent>,
    /// Bytes each side produced in total (after faults).
    pub a_to_b: usize,
    pub b_to_a: usize,
    /// Virtual time the run took.
    pub elapsed: Duration,
    /// The loop gave up with a machine still running (no data, no deadlines, or the step cap).
    pub stuck: bool,
}

pub struct Sim {
    pub a: Side,
    pub b: Side,
    pub now: Instant,
    start: Instant,
    chunking: Chunking,
    crng: Rng,
    /// Bytes per side seen by the machine for the whole run, for assertions about the wire.
    pub log_a_to_b: Vec<u8>,
    pub log_b_to_a: Vec<u8>,
    pub keep_log: bool,
}

impl Sim {
    pub fn new(a: Box<dyn Machine>, b: Box<dyn Machine>, chunking: Chunking) -> Sim {
        let now = Instant::now();
        let side = |m| Side {
            m,
            events: Vec::new(),
            inflight: Vec::new(),
            faults: Faults::default(),
            rng: Rng::new(1),
            sent: 0,
        };
        let seed = match chunking {
            Chunking::Random { seed, .. } => seed,
            _ => 7,
        };
        Sim {
            a: side(a),
            b: side(b),
            now,
            start: now,
            chunking,
            crng: Rng::new(seed),
            log_a_to_b: Vec::new(),
            log_b_to_a: Vec::new(),
            keep_log: false,
        }
    }
    pub fn faults_a_to_b(mut self, f: Faults) -> Sim {
        self.a.rng = Rng::new(f.seed);
        self.a.faults = f;
        self
    }
    pub fn faults_b_to_a(mut self, f: Faults) -> Sim {
        self.b.rng = Rng::new(f.seed ^ 0x55);
        self.b.faults = f;
        self
    }

    fn apply_faults(s: &mut Side, mut out: Vec<u8>) -> Vec<u8> {
        let f = &s.faults;
        if f.drop_ppm == 0
            && f.corrupt_ppm == 0
            && f.garbage_ppm == 0
            && !f.strip_high_bit
            && !f.eat_flow_control
            && f.die_after == 0
            && f.flip_at.is_empty()
        {
            s.sent += out.len();
            return out;
        }
        let mut res = Vec::with_capacity(out.len());
        for b in out.drain(..) {
            s.sent += 1;
            if f.die_after != 0 && s.sent > f.die_after {
                continue;
            }
            if f.eat_flow_control && matches!(b & 0x7f, 0x11 | 0x13) {
                continue;
            }
            if f.drop_ppm != 0 && s.rng.below(1_000_000) < f.drop_ppm as u64 {
                continue;
            }
            let mut b = b;
            if f.flip_at.contains(&(s.sent - 1)) {
                b ^= 0x10;
            }
            if f.corrupt_ppm != 0 && s.rng.below(1_000_000) < f.corrupt_ppm as u64 {
                b ^= 1 << s.rng.below(8);
            }
            if f.strip_high_bit {
                b &= 0x7f;
            }
            res.push(b);
            if f.garbage_ppm != 0 && s.rng.below(1_000_000) < f.garbage_ppm as u64 {
                res.push(s.rng.next() as u8);
            }
        }
        res
    }

    fn call(side: &mut Side, now: Instant, f: impl FnOnce(&mut dyn Machine, &mut Io)) {
        let mut out = Vec::new();
        let mut io = Io {
            out: &mut out,
            events: &mut side.events,
            now,
        };
        f(side.m.as_mut(), &mut io);
        let out = Sim::apply_faults(side, out);
        side.inflight.extend_from_slice(&out);
    }

    fn next_chunk(&mut self, avail: usize) -> usize {
        match self.chunking {
            Chunking::Whole => avail,
            Chunking::Bytes => 1,
            Chunking::Random { max, .. } => (1 + self.crng.below(max as u64) as usize).min(avail),
        }
    }

    /// Run until both machines left `Running`, or nothing can happen any more. `step_cap` bounds
    /// the loop. The pipe applies backpressure: a machine is pumped only once its previous output
    /// was fully delivered.
    pub fn run(&mut self, step_cap: usize) -> Outcome {
        // Both sides get a first pump: that is how a side that speaks first speaks.
        Sim::call(&mut self.a, self.now, |m, io| m.pump(io));
        Sim::call(&mut self.b, self.now, |m, io| m.pump(io));
        let mut stuck = false;
        for _ in 0..step_cap {
            let both_over =
                self.a.m.phase() != Phase::Running && self.b.m.phase() != Phase::Running;
            let mut progressed = false;
            // Deliver a -> b, then b -> a, one chunk each.
            for dir in 0..2 {
                let (src, dst) = if dir == 0 {
                    (&mut self.a, &mut self.b)
                } else {
                    (&mut self.b, &mut self.a)
                };
                if src.inflight.is_empty() {
                    continue;
                }
                let avail = src.inflight.len();
                let n = match self.chunking {
                    Chunking::Whole => avail,
                    Chunking::Bytes => 1,
                    Chunking::Random { max, .. } => {
                        (1 + self.crng.below(max as u64) as usize).min(avail)
                    }
                };
                let chunk: Vec<u8> = src.inflight.drain(..n).collect();
                if self.keep_log {
                    if dir == 0 {
                        self.log_a_to_b.extend_from_slice(&chunk)
                    } else {
                        self.log_b_to_a.extend_from_slice(&chunk)
                    }
                }
                Sim::call(dst, self.now, |m, io| m.input(io, &chunk));
                progressed = true;
            }
            let _ = Self::next_chunk;
            // Pump senders whose pipe drained.
            for dir in 0..2 {
                let side = if dir == 0 { &mut self.a } else { &mut self.b };
                if side.inflight.is_empty()
                    && side.m.phase() == Phase::Running
                    && side.m.wants_pump()
                {
                    let before = side.inflight.len();
                    Sim::call(side, self.now, |m, io| m.pump(io));
                    if side.inflight.len() > before {
                        progressed = true;
                    }
                }
            }
            if both_over && self.a.inflight.is_empty() && self.b.inflight.is_empty() {
                break;
            }
            if !progressed {
                // Idle: advance the virtual clock to the next deadline and fire what is due.
                let d = [self.a.m.deadline(), self.b.m.deadline()]
                    .into_iter()
                    .flatten()
                    .min();
                match d {
                    Some(t)
                        if self.a.m.phase() == Phase::Running
                            || self.b.m.phase() == Phase::Running =>
                    {
                        self.now = self.now.max(t);
                        Sim::call(&mut self.a, self.now, |m, io| m.tick(io));
                        Sim::call(&mut self.b, self.now, |m, io| m.tick(io));
                    }
                    _ => {
                        stuck = self.a.m.phase() == Phase::Running
                            || self.b.m.phase() == Phase::Running;
                        break;
                    }
                }
            }
        }
        if self.a.m.phase() == Phase::Running || self.b.m.phase() == Phase::Running {
            stuck = true;
        }
        Outcome {
            a_events: std::mem::take(&mut self.a.events),
            b_events: std::mem::take(&mut self.b.events),
            a_to_b: self.a.sent,
            b_to_a: self.b.sent,
            elapsed: self.now.saturating_duration_since(self.start),
            stuck,
        }
    }
}

/// The last `Finished`/`Cancelled`/`Failed` event, if any.
pub fn final_event(evs: &[TransferEvent]) -> Option<&TransferEvent> {
    evs.iter().rev().find(|e| {
        matches!(
            e,
            TransferEvent::Finished { .. }
                | TransferEvent::Cancelled { .. }
                | TransferEvent::Failed(_)
        )
    })
}

/// Number of final events (must be exactly one for a transfer that ran).
pub fn final_count(evs: &[TransferEvent]) -> usize {
    evs.iter()
        .filter(|e| {
            matches!(
                e,
                TransferEvent::Finished { .. }
                    | TransferEvent::Cancelled { .. }
                    | TransferEvent::Failed(_)
            )
        })
        .count()
}
