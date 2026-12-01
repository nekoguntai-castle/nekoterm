//! Repaint pacing: how long a wake-up from the parser thread waits before the
//! screen is redrawn.
//!
//! A wake-up that arrives after an idle gap is painted at once (keystroke
//! echo must not wait). Wake-ups that follow a recent repaint are held until
//! one frame interval has passed since it. While output is flooding (a lot of
//! bytes arrived since the previous repaint) the interval is longer: nobody
//! can read it, and every skipped frame is one less full-screen render. The
//! final state is still painted as soon as the interval is over, because the
//! last parse always raises a wake-up.

use std::time::{Duration, Instant};

/// Normal minimum time between two repaints.
pub const FRAME_INTERVAL: Duration = Duration::from_millis(8);
/// Minimum time between repaints while output is flooding.
pub const FLOOD_INTERVAL: Duration = Duration::from_millis(66);
/// Bytes parsed since the previous repaint that mark a flood.
pub const FLOOD_BYTES: u64 = 256 * 1024;

#[derive(Default)]
pub struct Pacer {
    last_paint: Option<Instant>,
    bytes_at_last_paint: u64,
    flooding: bool,
}

impl Pacer {
    pub fn new() -> Pacer {
        Pacer::default()
    }

    /// How long to wait, at `now`, before repainting for a wake-up.
    pub fn delay(&self, now: Instant) -> Duration {
        let interval = if self.flooding {
            FLOOD_INTERVAL
        } else {
            FRAME_INTERVAL
        };
        match self.last_paint {
            Some(t) => interval.saturating_sub(now.saturating_duration_since(t)),
            None => Duration::ZERO,
        }
    }

    /// Record a repaint at `now`; `total_bytes` is the parser's running byte count.
    pub fn painted(&mut self, now: Instant, total_bytes: u64) {
        self.flooding = total_bytes.saturating_sub(self.bytes_at_last_paint) >= FLOOD_BYTES;
        self.bytes_at_last_paint = total_bytes;
        self.last_paint = Some(now);
    }

    /// The user pressed a key: leave flood pacing immediately so Ctrl+C or typing echoes within
    /// [`FRAME_INTERVAL`] instead of waiting out [`FLOOD_INTERVAL`].
    pub fn on_input(&mut self) {
        self.flooding = false;
    }

    #[cfg(test)]
    pub fn is_flooding(&self) -> bool {
        self.flooding
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_wake_is_not_delayed() {
        assert_eq!(Pacer::new().delay(Instant::now()), Duration::ZERO);
    }

    #[test]
    fn a_wake_after_an_idle_gap_is_painted_immediately() {
        let t0 = Instant::now();
        let mut p = Pacer::new();
        p.painted(t0, 100);
        assert_eq!(p.delay(t0 + Duration::from_millis(8)), Duration::ZERO);
        assert_eq!(p.delay(t0 + Duration::from_secs(5)), Duration::ZERO);
    }

    #[test]
    fn a_wake_right_after_a_repaint_waits_for_the_rest_of_the_interval() {
        let t0 = Instant::now();
        let mut p = Pacer::new();
        p.painted(t0, 100);
        assert_eq!(
            p.delay(t0 + Duration::from_millis(2)),
            Duration::from_millis(6)
        );
        assert_eq!(p.delay(t0), FRAME_INTERVAL);
    }

    #[test]
    fn a_flood_stretches_the_interval_and_ends_when_the_output_slows() {
        let t0 = Instant::now();
        let mut p = Pacer::new();
        p.painted(t0, 10);
        assert!(!p.is_flooding());
        // 4 MB arrived before the next repaint: flooding.
        p.painted(t0 + Duration::from_millis(10), 4 << 20);
        assert!(p.is_flooding());
        assert_eq!(
            p.delay(t0 + Duration::from_millis(11)),
            FLOOD_INTERVAL - Duration::from_millis(1)
        );
        // The next repaint saw little output: back to normal.
        p.painted(t0 + Duration::from_millis(80), (4 << 20) + 500);
        assert!(!p.is_flooding());
        assert_eq!(
            p.delay(t0 + Duration::from_millis(81)),
            FRAME_INTERVAL - Duration::from_millis(1)
        );
    }

    #[test]
    fn the_final_state_is_never_later_than_one_flood_interval() {
        let t0 = Instant::now();
        let mut p = Pacer::new();
        p.painted(t0, 0);
        p.painted(t0 + Duration::from_millis(5), 10 << 20);
        assert!(p.delay(t0 + Duration::from_millis(5)) <= FLOOD_INTERVAL);
    }

    #[test]
    fn on_input_clears_flooding_immediately() {
        let t0 = Instant::now();
        let mut p = Pacer::new();
        p.painted(t0, 0);
        p.painted(t0 + Duration::from_millis(5), 4 << 20);
        assert!(p.is_flooding());
        assert!(p.delay(t0 + Duration::from_millis(6)) > FRAME_INTERVAL);
        p.on_input();
        assert!(!p.is_flooding());
        assert_eq!(
            p.delay(t0 + Duration::from_millis(6)),
            FRAME_INTERVAL - Duration::from_millis(1)
        );
    }
}
