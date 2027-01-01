//! Pure state and formatting helpers for Serial Pro Tools (byte counters, live rates, idle decay,
//! view modes, and timestamp gutter formatting).

use crate::terminal::{LineStamp, TimestampMode};
use std::time::{Duration, Instant};

/// Minimum interval between counter/rate UI repaints while serial traffic flows.
pub const COUNTER_REPAINT_MIN: Duration = Duration::from_millis(250);
/// Minimum interval between Hex view UI repaints during high-throughput bursts.
pub const HEX_REPAINT_MIN: Duration = Duration::from_millis(40);
/// Idle duration after which live TX/RX rates decay back to 0 B/s (single one-shot timer).
pub const RATE_IDLE_DECAY: Duration = Duration::from_millis(1200);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SerialViewMode {
    #[default]
    Terminal,
    Split,
    HexOnly,
}

impl SerialViewMode {
    pub fn cycle(self) -> Self {
        match self {
            SerialViewMode::Terminal => SerialViewMode::Split,
            SerialViewMode::Split => SerialViewMode::HexOnly,
            SerialViewMode::HexOnly => SerialViewMode::Terminal,
        }
    }

    pub fn is_hex_visible(self) -> bool {
        !matches!(self, SerialViewMode::Terminal)
    }

    pub fn is_terminal_visible(self) -> bool {
        !matches!(self, SerialViewMode::HexOnly)
    }
}

/// UI-side counter snapshot & live-rate state over `SerialSession`'s monotonic wire counters.
///
/// Keeping core counters strictly monotonic and tracking `base_tx` / `base_rx` here avoids ABA
/// races on reset and preserves counter continuity across USB auto-replugs.
#[derive(Clone, Debug, Default)]
pub struct SerialCounters {
    base_tx: u64,
    base_rx: u64,
    last_tx: u64,
    last_rx: u64,
    last_sample: Option<(Instant, u64, u64)>,
    last_paint: Option<Instant>,
    /// True when bytes changed within `COUNTER_REPAINT_MIN` of the last paint and still need a
    /// trailing-edge flush so the final count of a burst is never left stale.
    dirty_unpainted: bool,
    pub tx_bps: f64,
    pub rx_bps: f64,
    /// Generation bumped whenever bytes move, used to cancel stale idle-decay timers.
    pub decay_gen: u64,
}

impl SerialCounters {
    /// Reset everything when a brand-new session starts (`StreamView::start`).
    pub fn reset_for_new_session(&mut self) {
        *self = SerialCounters::default();
    }

    /// Zero the displayed counters without touching core monotonic counters.
    pub fn reset_display(&mut self, live_tx: u64, live_rx: u64, now: Instant) {
        self.base_tx = live_tx;
        self.base_rx = live_rx;
        self.last_tx = live_tx;
        self.last_rx = live_rx;
        self.last_sample = Some((now, live_tx, live_rx));
        self.last_paint = Some(now);
        self.dirty_unpainted = false;
        self.tx_bps = 0.0;
        self.rx_bps = 0.0;
        self.decay_gen = self.decay_gen.wrapping_add(1);
    }

    pub fn displayed_tx(&self) -> u64 {
        self.last_tx.saturating_sub(self.base_tx)
    }

    pub fn displayed_rx(&self) -> u64 {
        self.last_rx.saturating_sub(self.base_rx)
    }

    /// Sample monotonic `(live_tx, live_rx)` counters at `now`.
    ///
    /// Returns `(should_repaint, arm_decay_gen)`:
    /// * `should_repaint` is true at most once per [`COUNTER_REPAINT_MIN`] while traffic flows.
    /// * `arm_decay_gen` is `Some(gen)` when bytes advanced and the caller should arm a one-shot
    ///   [`RATE_IDLE_DECAY`] timer to zero rates once idle.
    pub fn sample(&mut self, live_tx: u64, live_rx: u64, now: Instant) -> (bool, Option<u64>) {
        // Guard against a fresh session whose monotonic counters restarted below our base.
        if live_tx < self.base_tx {
            self.base_tx = 0;
        }
        if live_rx < self.base_rx {
            self.base_rx = 0;
        }
        let changed = live_tx != self.last_tx || live_rx != self.last_rx;
        self.last_tx = live_tx;
        self.last_rx = live_rx;

        let mut arm_decay = None;
        if let Some((prev_at, prev_tx, prev_rx)) = self.last_sample {
            let dt = now.saturating_duration_since(prev_at).as_secs_f64();
            if changed && dt >= 0.05 {
                let dtx = live_tx.saturating_sub(prev_tx) as f64;
                let drx = live_rx.saturating_sub(prev_rx) as f64;
                // Mild EMA smoothing so bursty UART reads show stable rates.
                let inst_tx = dtx / dt;
                let inst_rx = drx / dt;
                self.tx_bps = if self.tx_bps > 0.0 {
                    self.tx_bps * 0.4 + inst_tx * 0.6
                } else {
                    inst_tx
                };
                self.rx_bps = if self.rx_bps > 0.0 {
                    self.rx_bps * 0.4 + inst_rx * 0.6
                } else {
                    inst_rx
                };
                self.last_sample = Some((now, live_tx, live_rx));
                self.decay_gen = self.decay_gen.wrapping_add(1);
                arm_decay = Some(self.decay_gen);
            } else if changed {
                self.decay_gen = self.decay_gen.wrapping_add(1);
                arm_decay = Some(self.decay_gen);
            }
        } else {
            self.last_sample = Some((now, live_tx, live_rx));
            if changed {
                self.decay_gen = self.decay_gen.wrapping_add(1);
                arm_decay = Some(self.decay_gen);
            }
        }

        let should_repaint = (changed || self.dirty_unpainted)
            && self
                .last_paint
                .is_none_or(|p| now.saturating_duration_since(p) >= COUNTER_REPAINT_MIN);
        if should_repaint {
            self.last_paint = Some(now);
            self.dirty_unpainted = false;
        } else if changed {
            self.dirty_unpainted = true;
        }
        (should_repaint, arm_decay)
    }

    /// True if a recent byte update was throttled and is waiting for a trailing-edge flush.
    pub fn has_unpainted_update(&self) -> bool {
        self.dirty_unpainted
    }

    /// Remaining wait until a trailing-edge flush can paint cleanly.
    pub fn remaining_throttle(&self, now: Instant) -> Duration {
        match self.last_paint {
            Some(p) => COUNTER_REPAINT_MIN.saturating_sub(now.saturating_duration_since(p)),
            None => Duration::ZERO,
        }
    }

    /// Mark any pending throttled update painted (called when the trailing-edge timer fires).
    pub fn flush_pending(&mut self, now: Instant) -> bool {
        if !self.dirty_unpainted {
            return false;
        }
        self.dirty_unpainted = false;
        self.last_paint = Some(now);
        true
    }

    /// Decay live rates back to 0 B/s if no newer traffic arrived since `gen`.
    /// Returns `true` if the displayed rate actually changed (needs a repaint).
    pub fn decay_if_idle(&mut self, gen_id: u64) -> bool {
        if gen_id != self.decay_gen {
            return false;
        }
        let had_rate = self.tx_bps > 0.0 || self.rx_bps > 0.0;
        self.tx_bps = 0.0;
        self.rx_bps = 0.0;
        had_rate
    }

    /// Compact pill label for `stream-bar` and optional bottom status bar mirror.
    pub fn pill_label(&self) -> String {
        format!(
            "TX {} \u{00b7} RX {}",
            crate::inband_ui::format_bytes(self.displayed_tx()),
            crate::inband_ui::format_bytes(self.displayed_rx())
        )
    }

    /// Detailed tooltip with exact byte counts, live B/s rates, and reset hint.
    pub fn tooltip(&self) -> String {
        format!(
            "TX: {} bytes ({}) \u{00b7} RX: {} bytes ({})\nClick to reset TX / RX counters",
            self.displayed_tx(),
            crate::inband_ui::format_rate(self.tx_bps),
            self.displayed_rx(),
            crate::inband_ui::format_rate(self.rx_bps),
        )
    }
}

/// Format a per-line gutter timestamp string (`<= 12` ASCII chars) for [`TimestampMode`].
pub fn format_timestamp_gutter(
    mode: TimestampMode,
    stamp: LineStamp,
    prev_mono_ns: Option<u64>,
) -> String {
    match mode {
        TimestampMode::Off => String::new(),
        TimestampMode::WallClock => {
            let total_ms = stamp.wall_ms_of_day % 86_400_000;
            let h = total_ms / 3_600_000;
            let m = (total_ms / 60_000) % 60;
            let s = (total_ms / 1_000) % 60;
            let ms = total_ms % 1_000;
            format!("{h:02}:{m:02}:{s:02}.{ms:03}")
        }
        TimestampMode::Delta => {
            let delta_ns = prev_mono_ns
                .map(|p| stamp.mono_ns.saturating_sub(p))
                .unwrap_or(0);
            let delta_ms = delta_ns / 1_000_000;
            if delta_ms < 100_000 {
                let secs = delta_ms / 1_000;
                let ms = delta_ms % 1_000;
                format!("+{secs}.{ms:03}s")
            } else if delta_ms < 3_600_000 {
                let mins = delta_ms / 60_000;
                let secs = (delta_ms / 1_000) % 60;
                format!("+{mins}m{secs:02}s")
            } else {
                let hours = (delta_ms / 3_600_000).min(999);
                let mins = (delta_ms / 60_000) % 60;
                format!("+{hours}h{mins:02}m")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serial_counters_sample_throttle_decay_and_reset() {
        let mut c = SerialCounters::default();
        let t0 = Instant::now();
        let (paint0, decay0) = c.sample(100, 200, t0);
        assert!(paint0);
        assert!(decay0.is_some());
        assert_eq!(c.displayed_tx(), 100);
        assert_eq!(c.displayed_rx(), 200);

        // Within 250ms repaint throttle window: updates totals, marks dirty_unpainted, skips paint.
        let t1 = t0 + Duration::from_millis(100);
        let (paint1, decay1) = c.sample(200, 400, t1);
        assert!(!paint1);
        assert!(c.has_unpainted_update());
        assert!(c.remaining_throttle(t1) >= Duration::from_millis(140));
        assert!(decay1.is_some());
        assert!(c.tx_bps > 0.0 && c.rx_bps > 0.0);

        // Trailing-edge flush paints the final burst total even if no further bytes arrive.
        let t_flush = t0 + Duration::from_millis(260);
        assert!(c.flush_pending(t_flush));
        assert!(!c.has_unpainted_update());
        assert!(!c.flush_pending(t_flush));

        // Stale decay gen is ignored.
        assert!(!c.decay_if_idle(decay0.unwrap()));
        assert!(c.tx_bps > 0.0);

        // Current decay gen zeroes rates when idle.
        assert!(c.decay_if_idle(decay1.unwrap()));
        assert_eq!(c.tx_bps, 0.0);
        assert_eq!(c.rx_bps, 0.0);
        assert!(!c.decay_if_idle(decay1.unwrap()));

        // After 250ms from t_flush: repaints again.
        let t2 = t_flush + Duration::from_millis(300);
        let (paint2, _) = c.sample(250, 500, t2);
        assert!(paint2);

        // User reset zeroes displayed counts while core counters remain monotonic.
        c.reset_display(250, 500, t2);
        assert_eq!(c.displayed_tx(), 0);
        assert_eq!(c.displayed_rx(), 0);
        let t3 = t2 + Duration::from_millis(300);
        let (paint3, _) = c.sample(300, 550, t3);
        assert!(paint3);
        assert_eq!(c.displayed_tx(), 50);
        assert_eq!(c.displayed_rx(), 50);

        // New session restarts counters from 0 cleanly.
        c.reset_for_new_session();
        assert_eq!(c.displayed_tx(), 0);
        assert_eq!(c.displayed_rx(), 0);
    }

    #[test]
    fn formats_wall_clock_and_delta_timestamps() {
        let s1 = LineStamp {
            wall_ms_of_day: (9 * 3600 + 5 * 60 + 7) * 1000 + 42,
            mono_ns: 1_000_000_000,
        };
        assert_eq!(
            format_timestamp_gutter(TimestampMode::WallClock, s1, None),
            "09:05:07.042"
        );
        assert_eq!(
            format_timestamp_gutter(TimestampMode::Delta, s1, None),
            "+0.000s"
        );

        let s2 = LineStamp {
            wall_ms_of_day: s1.wall_ms_of_day + 42,
            mono_ns: s1.mono_ns + 42_000_000,
        };
        assert_eq!(
            format_timestamp_gutter(TimestampMode::Delta, s2, Some(s1.mono_ns)),
            "+0.042s"
        );

        let s3 = LineStamp {
            wall_ms_of_day: s1.wall_ms_of_day,
            mono_ns: s1.mono_ns + 125_000_000_000,
        };
        assert_eq!(
            format_timestamp_gutter(TimestampMode::Delta, s3, Some(s1.mono_ns)),
            "+2m05s"
        );

        let s4 = LineStamp {
            wall_ms_of_day: s1.wall_ms_of_day,
            mono_ns: s1.mono_ns + 7_320_000_000_000,
        };
        assert_eq!(
            format_timestamp_gutter(TimestampMode::Delta, s4, Some(s1.mono_ns)),
            "+2h02m"
        );
    }
}
