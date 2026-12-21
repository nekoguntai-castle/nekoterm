//! Progress counting, rate and ETA estimation, event throttling and a bandwidth limiter.
//! The maths take explicit `Instant`s so they are tested without sleeping.

use crate::ssh::Untrusted;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Time constant of the rate average: the rate follows changes within a few seconds.
const RATE_TAU: Duration = Duration::from_secs(3);
/// Samples closer together than this are merged (rates over a few milliseconds are noise).
const MIN_SAMPLE: Duration = Duration::from_millis(100);
/// Sentinel for "total not known (yet)".
const UNKNOWN: u64 = u64::MAX;

/// A point-in-time view of one transfer.
#[derive(Debug, Clone, PartialEq)]
pub struct ProgressSnapshot {
    /// Payload bytes moved so far (for resumed files this includes the part that was already there).
    pub bytes_done: u64,
    /// Total payload bytes; `None` while a tree is still being walked or a size is unknown.
    pub bytes_total: Option<u64>,
    pub files_done: u64,
    pub files_total: Option<u64>,
    /// Smoothed transfer rate in bytes per second.
    pub rate: f64,
    /// Estimated time left; `None` without a total or without a rate.
    pub eta: Option<Duration>,
    pub elapsed: Duration,
    /// The file being transferred, for display.
    pub current: Option<Untrusted>,
}

impl ProgressSnapshot {
    /// 0.0 to 1.0, when the total is known.
    pub fn fraction(&self) -> Option<f64> {
        let t = self.bytes_total?;
        if t == 0 {
            Some(1.0)
        } else {
            Some((self.bytes_done as f64 / t as f64).min(1.0))
        }
    }
}

/// Exponentially weighted rate estimator over irregular samples.
#[derive(Debug, Clone)]
pub struct RateEstimator {
    last: Option<(Instant, u64)>,
    rate: f64,
    primed: bool,
}

impl Default for RateEstimator {
    fn default() -> Self {
        RateEstimator::new()
    }
}

impl RateEstimator {
    pub fn new() -> RateEstimator {
        RateEstimator {
            last: None,
            rate: 0.0,
            primed: false,
        }
    }

    /// Record that `total` bytes had been moved at `now`. Samples must not go backwards in
    /// time; a total that decreases (a restarted file) is treated as a reset.
    pub fn sample(&mut self, now: Instant, total: u64) {
        let Some((t0, b0)) = self.last else {
            self.last = Some((now, total));
            return;
        };
        if now < t0 {
            return;
        }
        let dt = now - t0;
        if dt < MIN_SAMPLE {
            return;
        }
        if total < b0 {
            self.last = Some((now, total));
            self.primed = false;
            self.rate = 0.0;
            return;
        }
        let inst = (total - b0) as f64 / dt.as_secs_f64();
        if self.primed {
            let alpha = 1.0 - (-dt.as_secs_f64() / RATE_TAU.as_secs_f64()).exp();
            self.rate += alpha * (inst - self.rate);
        } else {
            self.rate = inst;
            self.primed = true;
        }
        self.last = Some((now, total));
    }

    /// Bytes per second (0 before two samples).
    pub fn rate(&self) -> f64 {
        self.rate
    }

    /// Time to move `remaining` bytes at the current rate.
    pub fn eta(&self, remaining: u64) -> Option<Duration> {
        if remaining == 0 {
            return Some(Duration::ZERO);
        }
        if !self.primed || self.rate < 1.0 {
            return None;
        }
        let secs = remaining as f64 / self.rate;
        if !secs.is_finite() || secs > 100.0 * 365.0 * 86_400.0 {
            return None;
        }
        Some(Duration::from_secs_f64(secs))
    }
}

/// Shared counters of one transfer, updated from many tasks.
#[derive(Debug)]
pub(crate) struct Counters {
    pub bytes_done: AtomicU64,
    pub bytes_total: AtomicU64,
    pub files_done: AtomicU64,
    pub files_total: AtomicU64,
}

impl Counters {
    pub fn new() -> Counters {
        Counters {
            bytes_done: AtomicU64::new(0),
            bytes_total: AtomicU64::new(UNKNOWN),
            files_done: AtomicU64::new(0),
            files_total: AtomicU64::new(UNKNOWN),
        }
    }
    pub fn set_bytes_total(&self, t: u64) {
        self.bytes_total.store(t, Ordering::Relaxed);
    }
    pub fn add_bytes_total(&self, n: u64) {
        let _ = self
            .bytes_total
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
                Some(if c == UNKNOWN { n } else { c.saturating_add(n) })
            });
    }
    pub fn add_files_total(&self, n: u64) {
        let _ = self
            .files_total
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
                Some(if c == UNKNOWN { n } else { c.saturating_add(n) })
            });
    }
}

type Sink = Box<dyn Fn(ProgressSnapshot) + Send + Sync>;

/// Turns counter changes into throttled snapshots.
pub(crate) struct Tracker {
    pub counters: Arc<Counters>,
    start: Instant,
    interval: Duration,
    interval_ms: u64,
    last_emit_ms: AtomicU64,
    state: Mutex<TrackerState>,
    current: Mutex<Option<Untrusted>>,
    sink: Sink,
}

struct TrackerState {
    est: RateEstimator,
    last_emit: Option<Instant>,
    /// The totals will not grow any more (a single file, or a tree whose walk is over).
    total_final: bool,
}

impl Tracker {
    pub fn new(interval: Duration, sink: Sink) -> Tracker {
        let interval = interval.max(Duration::from_millis(10));
        let interval_ms = u64::try_from(interval.as_millis()).unwrap_or(u64::MAX);
        Tracker {
            counters: Arc::new(Counters::new()),
            start: Instant::now(),
            interval,
            interval_ms,
            last_emit_ms: AtomicU64::new(u64::MAX),
            state: Mutex::new(TrackerState {
                est: RateEstimator::new(),
                last_emit: None,
                total_final: false,
            }),
            current: Mutex::new(None),
            sink,
        }
    }

    pub fn set_current(&self, name: Option<Untrusted>) {
        *self
            .current
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = name;
    }

    /// Count `n` more bytes and emit a snapshot when the interval has passed.
    pub fn add_bytes(&self, n: u64) {
        self.counters.bytes_done.fetch_add(n, Ordering::Relaxed);
        self.maybe_emit(false);
    }

    /// A file finished.
    pub fn file_done(&self) {
        self.counters.files_done.fetch_add(1, Ordering::Relaxed);
        self.maybe_emit(false);
    }

    /// A file's bytes were counted and then thrown away (restart after a failed resume check).
    #[cfg(test)]
    pub fn rewind_bytes(&self, n: u64) {
        let _ = self
            .counters
            .bytes_done
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
                Some(c.saturating_sub(n))
            });
    }

    /// The walk is over: the totals will not grow any more.
    pub fn totals_final(&self) {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.total_final = true;
    }

    /// Bytes still to move, as far as the total is known (0 when it is not).
    pub fn remaining(&self) -> u64 {
        let done = self.counters.bytes_done.load(Ordering::Relaxed);
        let total = self.counters.bytes_total.load(Ordering::Relaxed);
        if total == UNKNOWN {
            0
        } else {
            total.saturating_sub(done)
        }
    }

    /// Emit now regardless of the interval (start and end of a transfer).
    pub fn flush(&self) {
        self.maybe_emit(true);
    }

    #[cfg(test)]
    pub fn snapshot(&self) -> ProgressSnapshot {
        let now = Instant::now();
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.build(&mut st, now)
    }

    fn build(&self, st: &mut TrackerState, now: Instant) -> ProgressSnapshot {
        let done = self.counters.bytes_done.load(Ordering::Relaxed);
        st.est.sample(now, done);
        let total = self.counters.bytes_total.load(Ordering::Relaxed);
        let ft = self.counters.files_total.load(Ordering::Relaxed);
        let bytes_total = (total != UNKNOWN).then_some(total.max(done));
        ProgressSnapshot {
            bytes_done: done,
            bytes_total,
            files_done: self.counters.files_done.load(Ordering::Relaxed),
            files_total: (ft != UNKNOWN).then_some(ft),
            rate: st.est.rate(),
            // While a tree is still being walked the total keeps growing: no honest ETA yet.
            eta: if st.total_final {
                bytes_total.and_then(|t| st.est.eta(t - done))
            } else {
                None
            },
            elapsed: now.duration_since(self.start),
            current: self
                .current
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        }
    }

    fn maybe_emit(&self, force: bool) {
        if !force {
            let last = self.last_emit_ms.load(Ordering::Relaxed);
            if last != u64::MAX {
                let now_ms = u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX);
                if now_ms.saturating_sub(last) < self.interval_ms {
                    return;
                }
            }
        }
        let now = Instant::now();
        let snap = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !force
                && st
                    .last_emit
                    .is_some_and(|t| now.duration_since(t) < self.interval)
            {
                return;
            }
            st.last_emit = Some(now);
            let ms = u64::try_from(now.duration_since(self.start).as_millis()).unwrap_or(u64::MAX);
            self.last_emit_ms.store(ms, Ordering::Relaxed);
            self.build(&mut st, now)
        };
        (self.sink)(snap);
    }
}

/// Token bucket for a bytes-per-second limit.
#[derive(Debug)]
pub(crate) struct RateLimiter {
    rate: f64,
    /// Bytes we may send now; may go negative (debt), which is slept off.
    tokens: f64,
    last: Instant,
}

impl RateLimiter {
    pub fn new(bytes_per_sec: u64, now: Instant) -> RateLimiter {
        // One second of burst at most, and at least one chunk.
        RateLimiter {
            rate: bytes_per_sec.max(1) as f64,
            tokens: 0.0,
            last: now,
        }
    }

    /// How long to wait before `n` more bytes may be sent, and account for them.
    pub fn delay_for(&mut self, n: u64, now: Instant) -> Duration {
        let dt = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + dt * self.rate).min(self.rate);
        self.tokens -= n as f64;
        if self.tokens >= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(-self.tokens / self.rate)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    #[test]
    fn steady_rate_and_eta() {
        let t0 = Instant::now();
        let mut e = RateEstimator::new();
        e.sample(t0, 0);
        for i in 1..=10u64 {
            e.sample(at(t0, i * 1000), i * 1_000_000);
        }
        assert!((e.rate() - 1_000_000.0).abs() < 1.0, "{}", e.rate());
        let eta = e.eta(5_000_000).unwrap();
        assert!((eta.as_secs_f64() - 5.0).abs() < 0.01);
        assert_eq!(e.eta(0), Some(Duration::ZERO));
    }

    #[test]
    fn rate_follows_a_change_and_decays_when_stalled() {
        let t0 = Instant::now();
        let mut e = RateEstimator::new();
        e.sample(t0, 0);
        e.sample(at(t0, 1000), 1_000_000);
        // Speed doubles for ten seconds.
        for i in 2..=11u64 {
            e.sample(at(t0, i * 1000), 1_000_000 + (i - 1) * 2_000_000);
        }
        assert!(
            e.rate() > 1_900_000.0 && e.rate() <= 2_000_001.0,
            "{}",
            e.rate()
        );
        // Stall for ten seconds.
        let b = 1_000_000 + 10 * 2_000_000;
        for i in 12..=21u64 {
            e.sample(at(t0, i * 1000), b);
        }
        assert!(e.rate() < 100_000.0, "{}", e.rate());
    }

    #[test]
    fn no_rate_no_eta_and_backwards_input_is_safe() {
        let t0 = Instant::now();
        let mut e = RateEstimator::new();
        assert_eq!(e.eta(10), None);
        e.sample(t0, 0);
        assert_eq!(e.eta(10), None);
        e.sample(at(t0, 10), 5); // too close: merged
        assert_eq!(e.rate(), 0.0);
        e.sample(at(t0, 1000), 1000);
        e.sample(at(t0, 500), 2000); // time went backwards: ignored
        e.sample(at(t0, 2000), 10); // bytes went backwards: reset
        assert_eq!(e.rate(), 0.0);
        assert_eq!(e.eta(100), None);
        // Absurd ETA is not reported.
        let mut f = RateEstimator::new();
        f.sample(t0, 0);
        f.sample(at(t0, 1000), 2);
        assert_eq!(f.eta(u64::MAX), None);
    }

    #[test]
    fn fraction_is_bounded() {
        let s = |done, total| ProgressSnapshot {
            bytes_done: done,
            bytes_total: total,
            files_done: 0,
            files_total: None,
            rate: 0.0,
            eta: None,
            elapsed: Duration::ZERO,
            current: None,
        };
        assert_eq!(s(5, Some(10)).fraction(), Some(0.5));
        assert_eq!(s(50, Some(10)).fraction(), Some(1.0));
        assert_eq!(s(0, Some(0)).fraction(), Some(1.0));
        assert_eq!(s(5, None).fraction(), None);
    }

    #[test]
    fn tracker_throttles_events() {
        let n = Arc::new(AtomicU64::new(0));
        let n2 = n.clone();
        let t = Tracker::new(
            Duration::from_millis(50),
            Box::new(move |_| {
                n2.fetch_add(1, Ordering::Relaxed);
            }),
        );
        t.counters.set_bytes_total(1_000_000);
        for _ in 0..10_000 {
            t.add_bytes(1);
        }
        // Many updates in far less than one interval: one event at most (the first).
        assert!(
            n.load(Ordering::Relaxed) <= 2,
            "{}",
            n.load(Ordering::Relaxed)
        );
        std::thread::sleep(Duration::from_millis(80));
        t.add_bytes(1);
        assert!(n.load(Ordering::Relaxed) >= 2);
        let s = t.snapshot();
        assert_eq!(s.bytes_done, 10_001);
        assert_eq!(s.bytes_total, Some(1_000_000));
        // Total is still growing: no ETA yet.
        assert_eq!(s.eta, None);
    }

    #[test]
    fn totals_grow_while_walking() {
        let t = Tracker::new(Duration::from_millis(10), Box::new(|_| {}));
        t.counters.add_bytes_total(10);
        t.counters.add_bytes_total(15);
        t.counters.add_files_total(2);
        assert_eq!(t.snapshot().bytes_total, Some(25));
        assert_eq!(t.snapshot().files_total, Some(2));
        t.add_bytes(40); // more than announced (a lying size): the total follows
        assert_eq!(t.snapshot().bytes_total, Some(40));
        t.rewind_bytes(100);
        assert_eq!(t.snapshot().bytes_done, 0);
    }

    #[test]
    fn limiter_spaces_out_sends() {
        let t0 = Instant::now();
        let mut l = RateLimiter::new(1000, t0);
        assert!(l.delay_for(1000, t0) >= Duration::from_millis(990));
        // After sleeping that long, the next 500 bytes cost half a second.
        let d = l.delay_for(500, at(t0, 1000));
        assert!(
            d >= Duration::from_millis(490) && d <= Duration::from_millis(510),
            "{d:?}"
        );
        // Idle time does not build up more than one second of burst.
        let mut m = RateLimiter::new(1000, t0);
        assert_eq!(m.delay_for(1000, at(t0, 60_000)), Duration::ZERO);
        assert!(m.delay_for(1000, at(t0, 60_000)) >= Duration::from_millis(990));
    }
}
