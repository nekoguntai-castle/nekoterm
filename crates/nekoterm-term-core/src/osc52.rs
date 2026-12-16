//! OSC 52 clipboard write policy (`ui.osc52`) and bounded, rate-limited pending queue.
//!
//! Security model:
//! - Default is `Write` ("write"): remote/local programs such as `tmux` or Neovim can write text
//!   to the local clipboard, but only from the focused pane of the focused window ([`write_allowed`]),
//!   and each write shows a toast ([`TOAST`]).
//! - Clipboard reads (`ClipboardLoad`) are ALWAYS refused so remote hosts can never read local
//!   clipboard secrets.
//! - Payloads larger than [`MAX_OSC52_BYTES`] (1 MiB) are dropped.
//! - Rapid floods are rate-limited and only the newest pending write is kept (at most 1 MiB).
//! - Clipboard contents are never written to logs or `Debug` output.

use nekoterm_store::settings::AppSettings;
use std::collections::HashMap;
use std::hash::Hash;
use std::time::{Duration, Instant};

/// Generic settings key for OSC 52 clipboard access.
pub const KEY: &str = "ui.osc52";

/// Maximum accepted decoded clipboard write payload (1 MiB).
pub const MAX_OSC52_BYTES: usize = 1024 * 1024;

/// Token bucket burst and refill interval so legitimate rapid yanks work while hostile floods
/// are throttled.
const BURST_CAP: u32 = 4;
const REFILL_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Osc52Mode {
    Off,
    #[default]
    Write,
}

pub fn serialize(m: Osc52Mode) -> &'static str {
    match m {
        Osc52Mode::Off => "off",
        Osc52Mode::Write => "write",
    }
}

pub fn parse(s: &str) -> Osc52Mode {
    match s {
        "off" => Osc52Mode::Off,
        _ => Osc52Mode::Write,
    }
}

pub fn chosen(s: &AppSettings) -> Osc52Mode {
    s.extra
        .get(KEY)
        .and_then(|v| v.as_str())
        .map_or(Osc52Mode::Write, parse)
}

/// The toast shown when a program set the clipboard (never the text itself).
pub const TOAST: &str = "Clipboard set by the remote";

/// Shown (at most once per pane per [`BLOCKED_TOAST_GAP`]) when a write from a pane without focus was
/// refused. Never the text.
pub const BLOCKED_TOAST: &str = "Clipboard write from a background tab was blocked";

/// A pane that keeps writing the clipboard gets one "set" toast per this long.
pub const SET_TOAST_GAP: Duration = Duration::from_secs(5);

/// A pane that keeps trying from the background gets one "blocked" toast per this long.
pub const BLOCKED_TOAST_GAP: Duration = Duration::from_secs(120);

/// At most one thing per key (a pane) per `gap`: keeps a hostile pane from filling the screen with
/// toasts. Keys that are older than the gap are forgotten, so it stays as small as the number of
/// panes that were active lately.
#[derive(Debug)]
pub struct PaneGate<K> {
    last: HashMap<K, Instant>,
    gap: Duration,
}

impl<K: Hash + Eq + Copy> PaneGate<K> {
    pub fn new(gap: Duration) -> Self {
        Self {
            last: HashMap::new(),
            gap,
        }
    }

    /// May `key` have one now? Counts as taken when it says yes.
    pub fn allow(&mut self, key: K, now: Instant) -> bool {
        let gap = self.gap;
        self.last
            .retain(|_, at| now.saturating_duration_since(*at) < gap);
        if self.last.contains_key(&key) {
            return false;
        }
        self.last.insert(key, now);
        true
    }
}

/// May an OSC 52 write from a pane reach the clipboard now? Only from the pane that has keyboard
/// focus (the active pane of the shown tab, not hidden by a zoom) in the window that has focus: a
/// background pane or tab could otherwise replace what the user copied (paste-jacking).
pub fn write_allowed(pane_focused_and_active: bool, window_active: bool) -> bool {
    pane_focused_and_active && window_active
}

/// Bounded single-slot queue with token-bucket rate limiting for OSC 52 clipboard writes.
/// Intentionally omits `Debug` on the payload so clipboard contents never appear in logs.
pub struct ClipboardQueue {
    pending: Option<String>,
    tokens: u32,
    last_refill: Option<Instant>,
    /// Writes thrown away since the last report (see [`take_dropped_at`](Self::take_dropped_at)).
    dropped: Dropped,
    last_report: Option<Instant>,
}

/// What became of one OSC 52 write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Push {
    /// Queued as a new write: the caller wakes the UI.
    New,
    /// Over the rate limit, but it replaced an older write that still waits.
    Replaced,
    /// Larger than [`MAX_OSC52_BYTES`]: dropped.
    TooLarge,
    /// Over the rate limit with nothing waiting: dropped.
    RateLimited,
}

impl Push {
    pub fn is_new(self) -> bool {
        self == Push::New
    }
    /// The write was lost (the user may want to hear of it).
    pub fn is_dropped(self) -> bool {
        matches!(self, Push::TooLarge | Push::RateLimited)
    }
}

/// How many writes were dropped, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Dropped {
    pub too_large: u32,
    pub rate_limited: u32,
}

impl Dropped {
    /// The notice: what was lost and why. No clipboard text is in it.
    pub fn text(&self) -> String {
        let mut why = Vec::new();
        if self.too_large > 0 {
            why.push(format!(
                "{} over {} MiB",
                self.too_large,
                MAX_OSC52_BYTES / (1024 * 1024)
            ));
        }
        if self.rate_limited > 0 {
            why.push(format!("{} too fast", self.rate_limited));
        }
        format!(
            "A program in this tab tried to copy to the clipboard, but {} not copied ({}).",
            if self.too_large + self.rate_limited == 1 {
                "a write was"
            } else {
                "writes were"
            },
            why.join(", ")
        )
    }
}

/// At most one report of dropped writes per this long; more drops add up for the next one.
const REPORT_INTERVAL: Duration = Duration::from_secs(10);

impl Default for ClipboardQueue {
    fn default() -> Self {
        Self {
            pending: None,
            tokens: BURST_CAP,
            last_refill: None,
            dropped: Dropped::default(),
            last_report: None,
        }
    }
}

impl std::fmt::Debug for ClipboardQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClipboardQueue")
            .field("has_pending", &self.pending.is_some())
            .field("tokens", &self.tokens)
            .finish()
    }
}

impl ClipboardQueue {
    /// Queue a clipboard write if within [`MAX_OSC52_BYTES`] and allowed by the rate limit.
    /// Says what became of it ([`Push`]); a dropped write is counted for [`take_dropped_at`](Self::take_dropped_at).
    pub fn push_at(&mut self, now: Instant, text: String) -> Push {
        if text.len() > MAX_OSC52_BYTES {
            self.dropped.too_large = self.dropped.too_large.saturating_add(1);
            return Push::TooLarge;
        }
        match self.last_refill {
            None => self.last_refill = Some(now),
            Some(prev) => {
                let elapsed = now.saturating_duration_since(prev);
                let intervals = elapsed.as_millis() / REFILL_INTERVAL.as_millis();
                if intervals > 0 {
                    let add = intervals.min(u128::from(BURST_CAP)) as u32;
                    self.tokens = self.tokens.saturating_add(add).min(BURST_CAP);
                    self.last_refill = Some(if self.tokens == BURST_CAP {
                        now
                    } else {
                        prev + REFILL_INTERVAL.saturating_mul(add)
                    });
                }
            }
        }
        if self.tokens == 0 {
            // Over the limit: not a new write for the caller to announce, but the newest text
            // replaces an older one that still waits (the last yank is what the user means). With
            // nothing waiting it is dropped: nothing would tell the UI to look for it.
            if let Some(pending) = self.pending.as_mut() {
                *pending = text;
                return Push::Replaced;
            }
            self.dropped.rate_limited = self.dropped.rate_limited.saturating_add(1);
            return Push::RateLimited;
        }
        self.tokens -= 1;
        self.pending = Some(text);
        Push::New
    }

    /// The writes dropped since the last report, if any and the last report is old enough (so a
    /// flood is one notice, not one per write); the count starts again.
    pub fn take_dropped_at(&mut self, now: Instant) -> Option<Dropped> {
        if self.dropped == Dropped::default() {
            return None;
        }
        if let Some(last) = self.last_report
            && now.saturating_duration_since(last) < REPORT_INTERVAL
        {
            return None;
        }
        self.last_report = Some(now);
        Some(std::mem::take(&mut self.dropped))
    }

    /// Drain the latest queued write, if any.
    pub fn take(&mut self) -> Option<String> {
        self.pending.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn setting_defaults_to_write_and_parses_off() {
        let mut s = AppSettings::default();
        assert_eq!(chosen(&s), Osc52Mode::Write);
        s.extra.insert(KEY.into(), json!("off"));
        assert_eq!(chosen(&s), Osc52Mode::Off);
        s.extra.insert(KEY.into(), json!("write"));
        assert_eq!(chosen(&s), Osc52Mode::Write);
        // Unknown values fall back safely to default Write (never read).
        s.extra.insert(KEY.into(), json!("read"));
        assert_eq!(chosen(&s), Osc52Mode::Write);
    }

    #[test]
    fn oversized_payload_is_dropped_without_panic() {
        let mut q = ClipboardQueue::default();
        let now = Instant::now();
        let too_big = "x".repeat(MAX_OSC52_BYTES + 1);
        assert!(!q.push_at(now, too_big).is_new());
        assert!(q.take().is_none());

        let exact = "x".repeat(MAX_OSC52_BYTES);
        assert!(q.push_at(now, exact).is_new());
        assert_eq!(q.take().map(|s| s.len()), Some(MAX_OSC52_BYTES));
    }

    /// Audit 5 F6: a dropped write is counted and reported once per interval, with the reason.
    #[test]
    fn dropped_writes_are_reported_once_per_interval_with_the_reason() {
        let mut q = ClipboardQueue::default();
        let t0 = Instant::now();
        assert_eq!(
            q.push_at(t0, "x".repeat(MAX_OSC52_BYTES + 1)),
            Push::TooLarge
        );
        assert!(q.push_at(t0, "x".repeat(MAX_OSC52_BYTES + 1)).is_dropped());
        let d = q.take_dropped_at(t0).expect("first report");
        assert_eq!((d.too_large, d.rate_limited), (2, 0));
        assert!(d.text().contains("2 over 1 MiB"), "{}", d.text());
        // Nothing new: no report. New drops inside the interval wait for the next report.
        assert_eq!(q.take_dropped_at(t0), None);
        for i in 0..BURST_CAP {
            assert!(q.push_at(t0, format!("m{i}")).is_new());
        }
        let _ = q.take();
        assert_eq!(q.push_at(t0, "flood".into()), Push::RateLimited);
        assert_eq!(q.take_dropped_at(t0 + Duration::from_secs(1)), None);
        let d = q
            .take_dropped_at(t0 + REPORT_INTERVAL)
            .expect("second report");
        assert_eq!((d.too_large, d.rate_limited), (0, 1));
        assert!(d.text().contains("a write was not copied (1 too fast)"));
        // A write that replaced a waiting one is not a drop.
        let mut q = ClipboardQueue::default();
        for i in 0..BURST_CAP {
            assert!(q.push_at(t0, format!("m{i}")).is_new());
        }
        assert_eq!(q.push_at(t0, "newer".into()), Push::Replaced);
        assert_eq!(q.take_dropped_at(t0), None);
    }

    #[test]
    fn rate_limit_drops_flood_and_keeps_latest() {
        let mut q = ClipboardQueue::default();
        let t0 = Instant::now();
        for i in 0..BURST_CAP {
            assert!(q.push_at(t0, format!("msg-{i}")).is_new());
        }
        // Burst exhausted: the next write is not counted as a new one, but it replaces the older
        // write still waiting: the newest text is what the program wanted on the clipboard.
        assert!(!q.push_at(t0, "flood".into()).is_new());
        assert_eq!(q.take().as_deref(), Some("flood"));

        // With nothing waiting, a write over the limit is dropped (it would sit unannounced).
        assert!(!q.push_at(t0, "late-flood".into()).is_new());
        assert!(q.take().is_none());

        // After one refill interval, one write is accepted again.
        assert!(q.push_at(t0 + REFILL_INTERVAL, "after".into()).is_new());
        assert_eq!(q.take().as_deref(), Some("after"));
    }

    #[test]
    fn a_write_is_allowed_only_from_the_focused_pane_of_the_focused_window() {
        assert!(write_allowed(true, true));
        assert!(!write_allowed(false, true), "a background pane or tab");
        assert!(
            !write_allowed(true, false),
            "the window is not the active one"
        );
        assert!(!write_allowed(false, false));
    }

    #[test]
    fn a_gate_lets_one_through_per_key_per_gap_and_forgets_old_keys() {
        let gap = Duration::from_secs(5);
        let mut g = PaneGate::new(gap);
        let t0 = Instant::now();
        assert!(g.allow(1u32, t0));
        assert!(
            !g.allow(1, t0 + Duration::from_secs(1)),
            "a burst is one toast"
        );
        assert!(
            g.allow(2, t0 + Duration::from_secs(1)),
            "another pane has its own"
        );
        assert!(!g.allow(1, t0 + Duration::from_secs(4)));
        assert!(g.allow(1, t0 + gap), "after the gap it may again");
        assert!(!g.allow(1, t0 + gap + Duration::from_secs(1)));
        // Old keys are dropped when the gate is used again.
        assert!(g.allow(3, t0 + gap * 3));
        assert_eq!(g.last.len(), 1);
    }

    #[test]
    fn debug_does_not_leak_clipboard_contents() {
        let mut q = ClipboardQueue::default();
        q.push_at(Instant::now(), "TOP_SECRET_CLIPBOARD_TOKEN".into());
        let dbg = format!("{q:?}");
        assert!(!dbg.contains("TOP_SECRET_CLIPBOARD_TOKEN"));
    }

    #[test]
    fn huge_elapsed_duration_does_not_overflow_refill() {
        let mut q = ClipboardQueue::default();
        let t0 = Instant::now();
        for i in 0..BURST_CAP {
            assert!(q.push_at(t0, format!("m-{i}")).is_new());
        }
        assert!(!q.push_at(t0, "dropped".into()).is_new());

        // ~63 years: elapsed.as_millis() / 250 exceeds u32::MAX.
        let t_far = t0 + Duration::from_secs(2_000_000_000);
        for i in 0..BURST_CAP {
            assert!(q.push_at(t_far, format!("far-{i}")).is_new());
        }
        // Burst cap must still hold on subsequent calls immediately after t_far.
        assert!(
            !q.push_at(t_far + Duration::from_millis(1), "excess".into())
                .is_new()
        );
    }
}
