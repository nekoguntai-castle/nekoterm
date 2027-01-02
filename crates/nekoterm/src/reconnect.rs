//! Opt-in auto-reconnect state machine for SSH and telnet sessions.
//!
//! Pure timing and eligibility rules live here so every safety boundary (no Private tabs, no auth
//! or host-key failures, no normal exits, bounded 5-attempt exponential backoff, reset on connect)
//! is tested without a window. `ssh_view.rs` and `streams/view.rs` drive timers from this state.

use crate::disconnect::{Reason, Transport};
use crate::session::SessionEnd;
use nekoterm_store::settings::AppSettings;
use std::time::{Duration, Instant};

/// Stored under the generic `ui.*` settings keys: absent means off (opt-in).
pub const AUTO_RECONNECT_KEY: &str = "ui.auto_reconnect";

/// Maximum consecutive auto-reconnect attempts before stopping cleanly.
pub const MAX_AUTO_RECONNECT_ATTEMPTS: u32 = 5;

/// Bounded exponential backoff schedule in seconds for attempts 1..=5.
pub const BACKOFF_SECS: [u64; 5] = [2, 4, 8, 15, 30];

/// Message shown in the disconnect banner once all auto-reconnect attempts are exhausted.
pub const STOPPED_MESSAGE: &str = "Auto-reconnect stopped after 5 attempts";

/// Minimum time a session must remain connected before its reconnect attempt counter resets.
pub const MIN_STABLE_CONNECTED: Duration = Duration::from_secs(5);

/// Whether auto-reconnect is enabled in settings (absent or unreadable: off).
pub fn enabled(s: &AppSettings) -> bool {
    s.extra
        .get(AUTO_RECONNECT_KEY)
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// Enable or disable auto-reconnect in settings (off removes the key since absent means off).
pub fn set_enabled(s: &mut AppSettings, on: bool) {
    if on {
        s.extra.insert(AUTO_RECONNECT_KEY.to_string(), true.into());
    } else {
        s.extra.remove(AUTO_RECONNECT_KEY);
    }
}

/// Backoff duration for a 1-based attempt number (`1..=5` -> `2s, 4s, 8s, 15s, 30s`).
pub fn backoff_delay(attempt: u32) -> Duration {
    let idx = attempt.saturating_sub(1) as usize;
    let secs = BACKOFF_SECS
        .get(idx)
        .copied()
        .unwrap_or(BACKOFF_SECS[BACKOFF_SECS.len() - 1]);
    Duration::from_secs(secs)
}

/// Whether `reason` represents an unexpected network/transport drop that may be retried when
/// auto-reconnect is enabled for an already-established session.
///
/// Explicitly excludes: auth failures, key/agent problems, host-key changes/rejections/revocations,
/// DNS failures, refused ports, missing algorithms, normal program exits, and user cancellations.
pub fn is_retryable_reason(reason: &Reason) -> bool {
    match reason {
        Reason::ConnectionLost(_)
        | Reason::TimedOut
        | Reason::Unreachable
        | Reason::ClosedBeforeLogin
        | Reason::ServerClosed => true,
        Reason::JumpHost { why, .. } => is_retryable_reason(why),
        Reason::AuthRejected
        | Reason::KeyUnusable
        | Reason::AgentProblem
        | Reason::HostNotFound
        | Reason::Refused
        | Reason::HostKeyChanged(_)
        | Reason::HostKeyRefused
        | Reason::HostKeyRevoked
        | Reason::NoCommonAlgorithm
        | Reason::ProxyFailed
        | Reason::ServerRefusedSession
        | Reason::SerialUnplugged
        | Reason::SerialNotFound
        | Reason::Session { .. }
        | Reason::SerialBusy
        | Reason::RdpNlaRequired
        | Reason::RdpGraphicsUnsupported { .. }
        | Reason::PasswordRejected
        | Reason::CertUntrusted { .. }
        | Reason::CertRefused { .. }
        | Reason::SetupFailed { .. }
        | Reason::RdpCertChanged { .. }
        | Reason::RdpPinDamaged(_)
        | Reason::ProgramEnded(_)
        | Reason::Cancelled
        | Reason::Other(_) => false,
    }
}

/// Transport-aware check for whether `reason` represents an unexpected drop eligible for retry.
///
/// For Telnet, `Reason::ServerClosed` (produced by `SessionEnd::ClosedByRemote`) is indistinguishable
/// from a normal `exit`/`logout` or immediate TCP EOF, so it is excluded.
pub fn is_retryable_reason_for(transport: Transport, reason: &Reason) -> bool {
    match transport {
        Transport::Ssh => is_retryable_reason(reason),
        Transport::Telnet => !matches!(reason, Reason::ServerClosed) && is_retryable_reason(reason),
        // The engines reconnect by themselves: a session that ended is over.
        Transport::Serial | Transport::Mosh | Transport::Et => false,
    }
}

/// Whether a ended session (`SessionEnd` + mapped `Reason`) is eligible to auto-reconnect.
pub fn is_retryable_end(transport: Transport, end: &SessionEnd, reason: &Reason) -> bool {
    if !matches!(transport, Transport::Ssh | Transport::Telnet) {
        return false;
    }
    if end.is_clean()
        || matches!(
            end,
            SessionEnd::Exited(_)
                | SessionEnd::Signaled(_)
                | SessionEnd::Terminated(_)
                | SessionEnd::ClosedLocally
        )
    {
        return false;
    }
    if transport == Transport::Telnet && matches!(end, SessionEnd::ClosedByRemote) {
        return false;
    }
    is_retryable_reason_for(transport, reason)
}

/// Display snapshot for an active auto-reconnect countdown in the disconnect banner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CountdownDisplay {
    pub remaining_secs: u64,
    pub attempt: u32,
    pub max_attempts: u32,
}

impl CountdownDisplay {
    pub fn text(self) -> String {
        format!(
            "Reconnecting in {}s (attempt {} of {})...",
            self.remaining_secs, self.attempt, self.max_attempts
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum State {
    Idle,
    Countdown { attempt: u32, next_at: Instant },
    Attempting,
    Stopped,
}

/// Per-pane bounded auto-reconnect state machine.
#[derive(Clone, Debug)]
pub struct AutoReconnect {
    ever_connected: bool,
    connected_at: Option<Instant>,
    attempts: u32,
    generation: u64,
    state: State,
}

impl Default for AutoReconnect {
    fn default() -> Self {
        Self::new()
    }
}

impl AutoReconnect {
    pub fn new() -> Self {
        Self {
            ever_connected: false,
            connected_at: None,
            attempts: 0,
            generation: 0,
            state: State::Idle,
        }
    }

    /// The session reached `Running`: mark the session as established and record when it connected.
    pub fn on_connected(&mut self) {
        self.on_connected_at(Instant::now());
    }

    /// Testable seam for [`Self::on_connected`]: `attempts` resets only once the session stays
    /// connected for at least [`MIN_STABLE_CONNECTED`].
    pub fn on_connected_at(&mut self, now: Instant) {
        self.ever_connected = true;
        self.connected_at = Some(now);
        self.state = State::Idle;
        self.generation = self.generation.wrapping_add(1);
    }

    /// The user edited the target ("Edit and retry") or restarted onto a new target: forget prior
    /// connection history.
    pub fn reset_for_new_target(&mut self) {
        self.ever_connected = false;
        self.connected_at = None;
        self.attempts = 0;
        self.state = State::Idle;
        self.generation = self.generation.wrapping_add(1);
    }

    /// User manually pressed Reconnect (`R` / Enter / button / sidebar): stop any timer and reset
    /// attempts so a fresh 5-attempt cycle is available once connected again.
    pub fn on_manual_reconnect(&mut self) {
        self.connected_at = None;
        self.attempts = 0;
        self.state = State::Idle;
        self.generation = self.generation.wrapping_add(1);
    }

    /// User cancelled auto-reconnect (`Cancel` button / `Esc`) or an attempted reconnect was
    /// aborted/declined, or the pane closed/locked.
    pub fn cancel(&mut self) {
        self.connected_at = None;
        self.attempts = 0;
        self.state = State::Idle;
        self.generation = self.generation.wrapping_add(1);
    }

    /// Evaluate a disconnect or failed reconnect attempt.
    ///
    /// Returns `Some((generation, delay))` if a countdown timer was armed, or `None` if
    /// auto-reconnect did not arm (disabled, private tab, never established, non-retryable fault,
    /// or cap reached).
    pub fn on_disconnect(
        &mut self,
        transport: Transport,
        reason: &Reason,
        setting_enabled: bool,
        private: bool,
        now: Instant,
    ) -> Option<(u64, Duration)> {
        self.on_disconnect_at(
            transport,
            reason,
            setting_enabled,
            private,
            Duration::ZERO,
            now,
        )
    }

    /// Evaluate a disconnect or failed reconnect attempt at `now` with an optional `min_delay`
    /// floor (used by streams so auto-reconnect never bypasses failure cooldown).
    pub fn on_disconnect_at(
        &mut self,
        transport: Transport,
        reason: &Reason,
        setting_enabled: bool,
        private: bool,
        min_delay: Duration,
        now: Instant,
    ) -> Option<(u64, Duration)> {
        self.generation = self.generation.wrapping_add(1);
        if let Some(since) = self.connected_at.take()
            && now.saturating_duration_since(since) >= MIN_STABLE_CONNECTED
        {
            self.attempts = 0;
        }
        if !setting_enabled
            || private
            || !self.ever_connected
            || !is_retryable_reason_for(transport, reason)
        {
            self.state = State::Idle;
            self.attempts = 0;
            return None;
        }
        if self.attempts >= MAX_AUTO_RECONNECT_ATTEMPTS {
            self.state = State::Stopped;
            return None;
        }
        self.attempts += 1;
        let delay = backoff_delay(self.attempts).max(min_delay);
        self.state = State::Countdown {
            attempt: self.attempts,
            next_at: now + delay,
        };
        Some((self.generation, delay))
    }

    /// Consume the armed countdown if `generation` matches the current generation and `now >= next_at`.
    /// Enters `State::Attempting` and preserves `ever_connected` and `attempts` so a failed
    /// reconnect advances to the next step.
    pub fn take_due(&mut self, generation: u64, now: Instant) -> bool {
        if generation != self.generation {
            return false;
        }
        match self.state {
            State::Countdown { next_at, .. } if now >= next_at => {
                self.state = State::Attempting;
                self.generation = self.generation.wrapping_add(1);
                true
            }
            _ => false,
        }
    }

    pub fn is_counting_down(&self) -> bool {
        matches!(self.state, State::Countdown { .. })
    }

    /// A reconnect is scheduled (counting down) or under way. When this ends without a
    /// connection (cancelled, or all attempts used) the session is down for good.
    pub fn is_pending(&self) -> bool {
        self.is_counting_down() || self.is_attempting()
    }

    pub fn is_attempting(&self) -> bool {
        matches!(self.state, State::Attempting)
    }

    #[cfg(test)]
    pub fn is_stopped(&self) -> bool {
        matches!(self.state, State::Stopped)
    }

    pub fn countdown(&self, now: Instant) -> Option<CountdownDisplay> {
        let State::Countdown { attempt, next_at } = self.state else {
            return None;
        };
        let ms = next_at.saturating_duration_since(now).as_millis();
        let remaining_secs = ms.div_ceil(1000) as u64;
        Some(CountdownDisplay {
            remaining_secs,
            attempt,
            max_attempts: MAX_AUTO_RECONNECT_ATTEMPTS,
        })
    }

    pub fn stopped_message(&self) -> Option<&'static str> {
        matches!(self.state, State::Stopped).then_some(STOPPED_MESSAGE)
    }

    #[cfg(test)]
    pub fn ever_connected(&self) -> bool {
        self.ever_connected
    }

    #[cfg(test)]
    pub fn attempts(&self) -> u32 {
        self.attempts
    }
}

/// Host view interface for driving bounded auto-reconnect countdowns and firing reconnects.
pub trait AutoReconnectHost: Sized + 'static {
    fn auto_reconnect(&self) -> &AutoReconnect;
    fn take_auto_reconnect_due(&mut self, generation: u64, now: Instant) -> bool;
    fn clear_auto_reconnect_task(&mut self);
    fn cancel_auto_reconnect(&mut self, cx: &mut gpui::Context<Self>);
    fn bound_window(&self) -> Option<gpui::WindowId>;
    /// Whether the view is eligible to keep counting down on each 1 s tick (down, edit closed).
    fn auto_reconnect_can_tick(&self) -> bool;
    /// Whether the view is eligible to fire now (down, edit closed, not already reconnecting,
    /// and any retry back-off elapsed).
    fn auto_reconnect_can_fire(&self) -> bool;
    /// Fire a due auto-reconnect when a window is available.
    fn trigger_auto_reconnect(&mut self, window: &mut gpui::Window, cx: &mut gpui::Context<Self>);
    /// Fire a due auto-reconnect when no window is available (headless fallback).
    fn trigger_auto_reconnect_headless(&mut self, cx: &mut gpui::Context<Self>);
}

/// Check settings, view eligibility, and `take_due(generation, now)`.
/// Returns `true` (and clears the task slot) iff the reconnect should fire now.
pub fn try_fire_due<V: AutoReconnectHost>(
    view: &mut V,
    generation: u64,
    now: Instant,
    cx: &mut gpui::Context<V>,
) -> bool {
    if !enabled(&crate::app::settings(cx)) {
        view.cancel_auto_reconnect(cx);
        return false;
    }
    if !view.auto_reconnect_can_fire() || view.auto_reconnect().is_attempting() {
        return false;
    }
    if !view.take_auto_reconnect_due(generation, now) {
        return false;
    }
    view.clear_auto_reconnect_task();
    true
}

/// Fire a due auto-reconnect in `window` if still enabled, eligible, and due for `generation`.
pub fn fire_auto_reconnect<V: AutoReconnectHost>(
    view: &mut V,
    generation: u64,
    window: &mut gpui::Window,
    cx: &mut gpui::Context<V>,
) {
    if try_fire_due(view, generation, Instant::now(), cx) {
        view.trigger_auto_reconnect(window, cx);
    }
}

/// Spawn the 1-second countdown polling task that refreshes the banner until `until` and then
/// fires the auto-reconnect in the view's window (or via the headless fallback if no window
/// exists).
pub fn spawn_countdown<V: AutoReconnectHost>(
    generation: u64,
    until: Instant,
    cx: &mut gpui::Context<V>,
) -> gpui::Task<()> {
    cx.spawn(async move |this, cx| {
        loop {
            let now = Instant::now();
            if now >= until {
                break;
            }
            let left = until.saturating_duration_since(now);
            cx.background_executor()
                .timer(left.min(Duration::from_secs(1)) + Duration::from_millis(20))
                .await;
            let keep_going = this
                .update(cx, |v, cx| {
                    if !enabled(&crate::app::settings(cx)) {
                        v.cancel_auto_reconnect(cx);
                        return false;
                    }
                    let still =
                        v.auto_reconnect_can_tick() && v.auto_reconnect().is_counting_down();
                    cx.notify();
                    still
                })
                .unwrap_or(false);
            if !keep_going {
                return;
            }
        }
        let win_id = this.read_with(cx, |v, _| v.bound_window()).ok().flatten();
        let handle = cx.update(|app| {
            win_id
                .and_then(|id| app.windows().into_iter().find(|w| w.window_id() == id))
                .or_else(|| crate::window_hub::target_terminal_window(app))
        });
        if let Ok(Some(w)) = handle {
            let _ = w.update(cx, |_, window, cx| {
                let _ = this.update(cx, |v, cx| {
                    fire_auto_reconnect(v, generation, window, cx);
                });
            });
        } else {
            let _ = this.update(cx, |v, cx| {
                if try_fire_due(v, generation, Instant::now(), cx) {
                    v.trigger_auto_reconnect_headless(cx);
                }
            });
        }
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_ended_mosh_or_et_session_is_never_retried() {
        let end = SessionEnd::Lost("gone".into());
        let reason = Reason::ConnectionLost("gone".into());
        assert!(is_retryable_end(Transport::Ssh, &end, &reason));
        for t in [Transport::Mosh, Transport::Et] {
            assert!(!is_retryable_end(t, &end, &reason));
            assert!(!is_retryable_reason_for(t, &reason));
        }
    }

    use super::*;

    #[test]
    fn setting_defaults_off_and_round_trips() {
        let mut s = AppSettings::default();
        assert!(!enabled(&s));
        set_enabled(&mut s, true);
        assert!(enabled(&s));
        assert_eq!(
            s.extra.get(AUTO_RECONNECT_KEY),
            Some(&serde_json::json!(true))
        );
        set_enabled(&mut s, false);
        assert!(!enabled(&s));
        assert!(!s.extra.contains_key(AUTO_RECONNECT_KEY));
    }

    #[test]
    fn backoff_schedule_is_bounded() {
        assert_eq!(backoff_delay(1), Duration::from_secs(2));
        assert_eq!(backoff_delay(2), Duration::from_secs(4));
        assert_eq!(backoff_delay(3), Duration::from_secs(8));
        assert_eq!(backoff_delay(4), Duration::from_secs(15));
        assert_eq!(backoff_delay(5), Duration::from_secs(30));
        assert_eq!(backoff_delay(6), Duration::from_secs(30));
        assert_eq!(backoff_delay(0), Duration::from_secs(2));
    }

    #[test]
    fn retryable_vs_non_retryable_reasons() {
        for ok in [
            Reason::ConnectionLost("reset".into()),
            Reason::TimedOut,
            Reason::Unreachable,
            Reason::ServerClosed,
            Reason::JumpHost {
                hop: 0,
                why: Box::new(Reason::TimedOut),
            },
        ] {
            assert!(is_retryable_reason(&ok), "should retry: {ok:?}");
        }

        for bad in [
            Reason::AuthRejected,
            Reason::KeyUnusable,
            Reason::AgentProblem,
            Reason::HostNotFound,
            Reason::Refused,
            Reason::HostKeyChanged(String::new()),
            Reason::HostKeyRefused,
            Reason::HostKeyRevoked,
            Reason::NoCommonAlgorithm,
            Reason::ProxyFailed,
            Reason::ServerRefusedSession,
            Reason::SerialUnplugged,
            Reason::SerialNotFound,
            Reason::SerialBusy,
            Reason::RdpNlaRequired,
            Reason::RdpGraphicsUnsupported { codec: 0x000B },
            Reason::ProgramEnded("exited with status 0".into()),
            Reason::ProgramEnded("exited with status 1".into()),
            Reason::Cancelled,
            Reason::Other("bad config".into()),
            Reason::JumpHost {
                hop: 0,
                why: Box::new(Reason::AuthRejected),
            },
            Reason::JumpHost {
                hop: 0,
                why: Box::new(Reason::HostKeyChanged(String::new())),
            },
        ] {
            assert!(!is_retryable_reason(&bad), "must NOT retry: {bad:?}");
        }
    }

    #[test]
    fn retryable_end_rejects_clean_exits_telnet_closed_by_remote_and_serial() {
        let lost = Reason::ConnectionLost("eof".into());
        assert!(is_retryable_end(
            Transport::Ssh,
            &SessionEnd::Lost("eof".into()),
            &lost
        ));
        assert!(is_retryable_end(
            Transport::Ssh,
            &SessionEnd::ClosedByRemote,
            &Reason::ServerClosed
        ));
        assert!(!is_retryable_end(
            Transport::Telnet,
            &SessionEnd::ClosedByRemote,
            &Reason::ServerClosed
        ));
        assert!(is_retryable_end(
            Transport::Telnet,
            &SessionEnd::Lost("reset".into()),
            &lost
        ));
        assert!(is_retryable_end(
            Transport::Telnet,
            &SessionEnd::Faulted {
                fault: nekoterm_core::stream::Fault::Dropped,
                why: "dropped".into(),
            },
            &lost
        ));
        assert!(is_retryable_end(
            Transport::Telnet,
            &SessionEnd::Faulted {
                fault: nekoterm_core::stream::Fault::TimedOut,
                why: "timed out".into(),
            },
            &Reason::TimedOut
        ));
        assert!(is_retryable_end(
            Transport::Telnet,
            &SessionEnd::Faulted {
                fault: nekoterm_core::stream::Fault::NetworkUnreachable,
                why: "unreachable".into(),
            },
            &Reason::Unreachable
        ));
        assert!(!is_retryable_end(
            Transport::Serial,
            &SessionEnd::Lost("unplugged".into()),
            &lost
        ));
        assert!(!is_retryable_end(
            Transport::Ssh,
            &SessionEnd::Exited(0),
            &Reason::ProgramEnded("0".into())
        ));
        assert!(!is_retryable_end(
            Transport::Ssh,
            &SessionEnd::Exited(1),
            &Reason::ProgramEnded("1".into())
        ));
        assert!(!is_retryable_end(
            Transport::Ssh,
            &SessionEnd::ClosedLocally,
            &Reason::Cancelled
        ));

        let t0 = Instant::now();
        let mut ar = AutoReconnect::new();
        ar.on_connected_at(t0);
        assert_eq!(
            ar.on_disconnect(Transport::Telnet, &Reason::ServerClosed, true, false, t0),
            None
        );
    }

    #[test]
    fn never_reconnects_when_disabled_private_or_never_established() {
        let t0 = Instant::now();
        let lost = Reason::ConnectionLost("reset".into());

        // Never connected yet: even with setting enabled, does not arm.
        let mut ar = AutoReconnect::new();
        assert_eq!(
            ar.on_disconnect(Transport::Ssh, &lost, true, false, t0),
            None
        );
        assert!(!ar.is_counting_down());
        assert_eq!(ar.stopped_message(), None);

        // Once connected, disabled setting does not arm.
        ar.on_connected();
        assert_eq!(
            ar.on_disconnect(Transport::Ssh, &lost, false, false, t0),
            None
        );

        // Private tab never arms, even after connecting.
        assert_eq!(
            ar.on_disconnect(Transport::Ssh, &lost, true, true, t0),
            None
        );

        // Serial never arms.
        assert_eq!(
            ar.on_disconnect(Transport::Serial, &lost, true, false, t0),
            None
        );
    }

    #[test]
    fn caps_at_five_attempts_and_resets_on_connect() {
        let mut t = Instant::now();
        let mut ar = AutoReconnect::new();
        ar.on_connected();
        let lost = Reason::ConnectionLost("reset".into());
        let expected_secs = [2u64, 4, 8, 15, 30];

        for (i, &secs) in expected_secs.iter().enumerate() {
            let attempt = (i + 1) as u32;
            let (generation, delay) = ar
                .on_disconnect(Transport::Ssh, &lost, true, false, t)
                .expect("should arm");
            assert_eq!(delay, Duration::from_secs(secs));
            assert!(ar.is_counting_down());
            let cd = ar.countdown(t).expect("countdown");
            assert_eq!(cd.attempt, attempt);
            assert_eq!(cd.remaining_secs, secs);
            assert_eq!(
                cd.text(),
                format!("Reconnecting in {secs}s (attempt {attempt} of 5)...")
            );

            // Stale generation or early time must not fire.
            assert!(!ar.take_due(generation + 1, t + delay));
            assert!(!ar.take_due(generation, t + delay - Duration::from_millis(1)));

            t += delay;
            assert!(ar.take_due(generation, t));
            assert!(!ar.is_counting_down());
            assert_eq!(ar.attempts(), attempt);
        }

        // 6th failure stops cleanly at 5 attempts.
        assert_eq!(
            ar.on_disconnect(Transport::Ssh, &Reason::TimedOut, true, false, t),
            None
        );
        assert!(!ar.is_counting_down());
        assert_eq!(ar.stopped_message(), Some(STOPPED_MESSAGE));

        // Reconnecting successfully and staying connected >= MIN_STABLE_CONNECTED resets counter.
        ar.on_connected_at(t);
        t += MIN_STABLE_CONNECTED;
        assert_eq!(ar.stopped_message(), None);
        let (_, delay) = ar
            .on_disconnect(Transport::Telnet, &lost, true, false, t)
            .expect("fresh cycle");
        assert_eq!(delay, Duration::from_secs(2));
        assert_eq!(ar.attempts(), 1);
    }

    #[test]
    fn rapid_flap_under_min_stable_duration_still_hits_five_attempt_cap() {
        let mut t = Instant::now();
        let mut ar = AutoReconnect::new();
        let lost = Reason::ConnectionLost("reset".into());

        // Initial connect then immediate drop.
        ar.on_connected_at(t);
        t += Duration::from_millis(100);
        for attempt in 1..=MAX_AUTO_RECONNECT_ATTEMPTS {
            let (generation, delay) = ar
                .on_disconnect(Transport::Ssh, &lost, true, false, t)
                .expect("should arm");
            assert_eq!(ar.attempts(), attempt);
            t += delay;
            assert!(ar.take_due(generation, t));
            assert!(ar.is_attempting());
            // Reconnects briefly for 100ms (< 5s), then drops again.
            ar.on_connected_at(t);
            t += Duration::from_millis(100);
        }

        // 6th rapid drop hits the 5-attempt cap and stops instead of resetting to 0.
        assert_eq!(
            ar.on_disconnect(Transport::Ssh, &lost, true, false, t),
            None
        );
        assert!(ar.is_stopped());
        assert_eq!(ar.stopped_message(), Some(STOPPED_MESSAGE));
    }

    #[test]
    fn a_reconnect_is_pending_while_counting_down_or_attempting_only() {
        let t = Instant::now();
        let mut ar = AutoReconnect::new();
        let lost = Reason::ConnectionLost("reset".into());
        assert!(!ar.is_pending());
        ar.on_connected_at(t);
        assert!(!ar.is_pending());
        let (g, delay) = ar
            .on_disconnect(Transport::Ssh, &lost, true, false, t)
            .expect("arm");
        assert!(ar.is_pending(), "counting down");
        assert!(ar.take_due(g, t + delay));
        assert!(ar.is_pending(), "attempting");
        ar.cancel();
        assert!(!ar.is_pending(), "cancelled");
        // all attempts used: stopped, nothing pending
        ar.on_connected_at(t);
        let mut now = t;
        for _ in 0..MAX_AUTO_RECONNECT_ATTEMPTS {
            let (g, d) = ar
                .on_disconnect(Transport::Ssh, &lost, true, false, now)
                .expect("arm");
            now += d;
            assert!(ar.take_due(g, now));
        }
        assert_eq!(
            ar.on_disconnect(Transport::Ssh, &lost, true, false, now),
            None
        );
        assert!(!ar.is_pending(), "stopped");
    }

    #[test]
    fn manual_reconnect_and_cancel_clear_attempting_and_stopped_states() {
        let mut t = Instant::now();
        let mut ar = AutoReconnect::new();
        let lost = Reason::ConnectionLost("reset".into());
        ar.on_connected_at(t);

        for _ in 0..MAX_AUTO_RECONNECT_ATTEMPTS {
            let (generation, delay) = ar
                .on_disconnect(Transport::Ssh, &lost, true, false, t)
                .expect("arm");
            t += delay;
            assert!(ar.take_due(generation, t));
            assert!(ar.is_attempting());
            // Second take_due with same or next generation must not double-fire.
            assert!(!ar.take_due(generation, t));
            assert!(!ar.take_due(generation + 1, t));
        }
        assert_eq!(
            ar.on_disconnect(Transport::Ssh, &lost, true, false, t),
            None
        );
        assert!(ar.is_stopped());

        // Manual reconnect resets attempts = 0 and clears Stopped, allowing a fresh 5-attempt cycle.
        ar.on_manual_reconnect();
        assert_eq!(ar.attempts(), 0);
        assert!(!ar.is_stopped());
        assert!(!ar.is_attempting());
        ar.on_connected_at(t);
        let (_, delay) = ar
            .on_disconnect(
                Transport::Ssh,
                &lost,
                true,
                false,
                t + Duration::from_millis(100),
            )
            .expect("fresh cycle after manual reconnect");
        assert_eq!(delay, Duration::from_secs(2));
        assert_eq!(ar.attempts(), 1);

        // Cancelling during Attempting clears Attempting and attempts cleanly.
        let (generation, delay) = (ar.generation, Duration::from_secs(2));
        t += Duration::from_millis(100) + delay;
        assert!(ar.take_due(generation, t));
        assert!(ar.is_attempting());
        ar.cancel();
        assert!(!ar.is_attempting());
        assert!(!ar.is_counting_down());
        assert_eq!(ar.attempts(), 0);
    }

    #[test]
    fn cancel_and_non_retryable_fault_stop_timer() {
        let t0 = Instant::now();
        let mut ar = AutoReconnect::new();
        ar.on_connected();
        let (generation, delay) = ar
            .on_disconnect(Transport::Ssh, &Reason::TimedOut, true, false, t0)
            .expect("arm");
        assert!(ar.is_counting_down());
        ar.cancel();
        assert!(!ar.is_counting_down());
        assert_eq!(ar.attempts(), 0);
        assert!(!ar.take_due(generation, t0 + delay));

        // Non-retryable fault mid-recovery (e.g. host key changed or auth failed) stops cleanly.
        let (generation2, delay2) = ar
            .on_disconnect(Transport::Ssh, &Reason::TimedOut, true, false, t0)
            .expect("arm");
        assert!(ar.take_due(generation2, t0 + delay2));
        assert_eq!(
            ar.on_disconnect(
                Transport::Ssh,
                &Reason::AuthRejected,
                true,
                false,
                t0 + delay2
            ),
            None
        );
        assert!(!ar.is_counting_down());
        assert_eq!(ar.attempts(), 0);
    }

    #[test]
    fn edit_target_resets_ever_connected() {
        let t0 = Instant::now();
        let mut ar = AutoReconnect::new();
        ar.on_connected();
        assert!(ar.ever_connected());
        ar.reset_for_new_target();
        assert!(!ar.ever_connected());
        assert_eq!(
            ar.on_disconnect(
                Transport::Ssh,
                &Reason::ConnectionLost("eof".into()),
                true,
                false,
                t0
            ),
            None
        );
    }

    #[test]
    fn reconnect_driver_never_bypasses_host_cancel_auto_reconnect() {
        let src = include_str!("reconnect.rs");
        let end = src
            .find("\n#[cfg(test)]\nmod tests {")
            .expect("test module");
        let code = &src[..end];
        assert_eq!(
            code.matches(".cancel()").count(),
            0,
            "reconnect.rs production code must cancel through AutoReconnectHost::cancel_auto_reconnect"
        );
    }
}

#[cfg(all(test, not(windows)))]
mod driver_tests {
    use super::*;
    use gpui::{Context, IntoElement, Render, Window, div};
    use std::sync::Arc;

    struct FakeHost {
        ar: AutoReconnect,
        task: Option<gpui::Task<()>>,
        bound: Option<gpui::WindowId>,
        can_tick: bool,
        can_fire: bool,
        fired_window: usize,
        fired_headless: usize,
        cancelled: usize,
    }

    impl Render for FakeHost {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }

    impl AutoReconnectHost for FakeHost {
        fn auto_reconnect(&self) -> &AutoReconnect {
            &self.ar
        }

        fn take_auto_reconnect_due(&mut self, generation: u64, now: Instant) -> bool {
            self.ar.take_due(generation, now)
        }

        fn clear_auto_reconnect_task(&mut self) {
            self.task = None;
        }

        fn cancel_auto_reconnect(&mut self, cx: &mut Context<Self>) {
            self.ar.cancel();
            self.task = None;
            self.cancelled += 1;
            cx.notify();
        }

        fn bound_window(&self) -> Option<gpui::WindowId> {
            self.bound
        }

        fn auto_reconnect_can_tick(&self) -> bool {
            self.can_tick
        }

        fn auto_reconnect_can_fire(&self) -> bool {
            self.can_fire
        }

        fn trigger_auto_reconnect(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
            self.fired_window += 1;
        }

        fn trigger_auto_reconnect_headless(&mut self, _cx: &mut Context<Self>) {
            self.fired_headless += 1;
        }
    }

    fn set_global(cx: &mut gpui::VisualTestContext, on: bool) {
        cx.update(|_, app| {
            let mut s = AppSettings::default();
            set_enabled(&mut s, on);
            app.set_global(crate::app::SettingsGlobal(Arc::new(s)));
        });
    }

    #[gpui::test]
    fn driver_fire_once_and_respects_guards(cx: &mut gpui::TestAppContext) {
        let (view, cx): (_, &mut gpui::VisualTestContext) = cx.add_window_view(|w, _| FakeHost {
            ar: AutoReconnect::new(),
            task: None,
            bound: Some(w.window_handle().window_id()),
            can_tick: true,
            can_fire: true,
            fired_window: 0,
            fired_headless: 0,
            cancelled: 0,
        });
        set_global(cx, true);

        let now = Instant::now();
        let (gen_id, delay) = view.update(cx, |v, _| {
            v.ar.on_connected_at(now);
            v.ar.on_disconnect(
                Transport::Ssh,
                &Reason::ConnectionLost("drop".into()),
                true,
                false,
                now,
            )
            .expect("arm")
        });

        // Blocked when can_fire is false (e.g. retry back-off not elapsed): does not consume due.
        cx.update(|_, app| {
            view.update(app, |v, cx| {
                v.can_fire = false;
                assert!(!try_fire_due(v, gen_id, now + delay, cx));
                assert!(v.ar.is_counting_down());
            });
        });

        // Stale generation does not fire.
        cx.update(|_, app| {
            view.update(app, |v, cx| {
                v.can_fire = true;
                assert!(!try_fire_due(v, gen_id + 1, now + delay, cx));
                assert!(v.ar.is_counting_down());
            });
        });

        // Due generation fires exactly once, and a second attempt is a no-op.
        cx.update(|_, app| {
            view.update(app, |v, cx| {
                assert!(try_fire_due(v, gen_id, now + delay, cx));
                assert!(v.ar.is_attempting());
                assert!(!try_fire_due(v, gen_id, now + delay, cx));
                assert!(!try_fire_due(v, gen_id + 1, now + delay, cx));
            });
        });

        // fire_auto_reconnect invokes trigger_auto_reconnect exactly once when already due.
        let past = Instant::now() - Duration::from_secs(10);
        let (gen_due, _) = view.update(cx, |v, _| {
            v.ar.on_disconnect(Transport::Ssh, &Reason::TimedOut, true, false, past)
                .expect("arm due")
        });
        cx.update(|w, app| {
            view.update(app, |v, cx| {
                fire_auto_reconnect(v, gen_due, w, cx);
                fire_auto_reconnect(v, gen_due, w, cx);
                assert_eq!(v.fired_window, 1);
                assert_eq!(v.fired_headless, 0);
            });
        });

        // Disabling setting cancels cleanly instead of firing.
        let (gen2, delay2) = view.update(cx, |v, _| {
            v.ar.on_disconnect(Transport::Ssh, &Reason::TimedOut, true, false, now + delay)
                .expect("arm2")
        });
        set_global(cx, false);
        cx.update(|_, app| {
            view.update(app, |v, cx| {
                assert!(!try_fire_due(v, gen2, now + delay + delay2, cx));
                assert!(!v.ar.is_counting_down());
                assert_eq!(v.cancelled, 1);
            });
        });
    }

    #[gpui::test]
    fn driver_spawn_countdown_fires_and_cancellation_prevents_firing(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx): (_, &mut gpui::VisualTestContext) = cx.add_window_view(|w, _| FakeHost {
            ar: AutoReconnect::new(),
            task: None,
            bound: Some(w.window_handle().window_id()),
            can_tick: true,
            can_fire: true,
            fired_window: 0,
            fired_headless: 0,
            cancelled: 0,
        });
        set_global(cx, true);

        // Zero-delay countdown fires once through the bound window and clears its task slot.
        let past = Instant::now() - Duration::from_secs(10);
        view.update(cx, |v, cx| {
            v.ar.on_connected_at(past);
            let (g, d) =
                v.ar.on_disconnect(
                    Transport::Ssh,
                    &Reason::ConnectionLost("drop".into()),
                    true,
                    false,
                    past,
                )
                .expect("arm past");
            v.task = Some(spawn_countdown(g, past + d, cx));
        });
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            assert_eq!(v.fired_window, 1);
            assert_eq!(v.fired_headless, 0);
            assert!(v.task.is_none());
            assert!(v.ar.is_attempting());
        });

        // Cancelling before due drops the task and prevents any subsequent fire.
        let now = Instant::now();
        let (gen_id, delay) = view.update(cx, |v, cx| {
            let (g, d) =
                v.ar.on_disconnect(
                    Transport::Ssh,
                    &Reason::ConnectionLost("drop again".into()),
                    true,
                    false,
                    now,
                )
                .expect("arm");
            v.task = Some(spawn_countdown(g, now + d, cx));
            (g, d)
        });
        cx.update(|w, app| {
            view.update(app, |v, cx| {
                v.cancel_auto_reconnect(cx);
                assert!(v.task.is_none());
                assert!(!v.ar.is_counting_down());
                fire_auto_reconnect(v, gen_id, w, cx);
                assert!(!try_fire_due(v, gen_id, now + delay, cx));
                assert_eq!(v.fired_window, 1);
                assert_eq!(v.fired_headless, 0);
            });
        });
    }
}
