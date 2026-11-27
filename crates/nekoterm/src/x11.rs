//! X11 forwarding in the app: what a connection asks for, whether it may have it, and what the
//! pane shows about it. The engine (`nekoterm_core::ssh::x11`) does the forwarding; this file
//! holds the decisions, which are pure functions so they can be tested without a window.
//!
//! The rules, in the order they are applied:
//!
//! 1. **What is asked for** ([`Plan`]): the bookmark's own setting when it is not off; otherwise
//!    the user's ssh_config for that host (`ForwardX11 yes`, trusted when `ForwardX11Trusted yes`);
//!    quick connect never asks (no option for it in this version). The plan also records where
//!    the setting came from, which the pane shows.
//! 2. **Is there a local display** ([`display_available`])? No (`DISPLAY` unset, a Wayland
//!    session without Xwayland): forwarding is skipped, the session connects, the pane says why.
//! 3. **Restricted** needs no question. **Trusted** is decided after the host key is known
//!    ([`decide`]): allowed without asking only when the user once allowed trusted forwarding for
//!    *this host key*. A different key (the host was reinstalled, or is an impostor) is a new
//!    host: it asks again. An unknown key (nothing recorded) asks.
//!
//! Remembered decisions are records `"<host key fingerprint> <host label>"` in the machine-local
//! setting [`SETTING_KEY`] (not exported, not synced; the label is only for the list in Settings,
//! the fingerprint is what is matched).

use nekoterm_core::ssh::{X11Refusal, X11State, X11Status};
use nekoterm_store::AppSettings;
use nekoterm_store::model::X11Mode;
use std::time::{Duration, Instant};

/// The machine-local setting that holds the remembered trusted hosts.
pub const SETTING_KEY: &str = "ui.trusted_x11_hosts";
/// More records than this are never kept (the oldest go first).
pub const MAX_RECORDS: usize = 256;

/// Where the setting a connection uses came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The bookmark's own X11 setting.
    Bookmark,
    /// The user's ssh_config block for the bookmark's host (`ForwardX11`, `ForwardX11Trusted`).
    SshConfig,
    /// Quick connect (there is no option: always off).
    QuickConnect,
}

impl Source {
    pub fn text(self) -> &'static str {
        match self {
            Source::Bookmark => "this bookmark",
            Source::SshConfig => "your ssh_config for this host (ForwardX11)",
            Source::QuickConnect => "quick connect (no X11 option)",
        }
    }
}

/// What a connection asks for, before the display and the host are looked at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    pub mode: X11Mode,
    pub source: Source,
}

impl Plan {
    pub const OFF: Plan = Plan {
        mode: X11Mode::Off,
        source: Source::Bookmark,
    };

    /// Quick connect: nothing is forwarded whatever ssh_config says (no option in this version).
    pub const QUICK: Plan = Plan {
        mode: X11Mode::Off,
        source: Source::QuickConnect,
    };

    /// A bookmark's plan: its own setting when on, else what ssh_config says for its host
    /// (`config`: `ForwardX11 yes` and `ForwardX11Trusted` of the matching blocks).
    pub fn for_bookmark(own: X11Mode, config: Option<(bool, bool)>) -> Plan {
        if own != X11Mode::Off {
            return Plan {
                mode: own,
                source: Source::Bookmark,
            };
        }
        match config {
            Some((true, trusted)) => Plan {
                mode: if trusted {
                    X11Mode::Trusted
                } else {
                    X11Mode::Restricted
                },
                source: Source::SshConfig,
            },
            _ => Plan::OFF,
        }
    }
}

/// Is there a local display to forward to? Whether an X server answers there is the engine's
/// question at the first request; `DISPLAY` being unset (Wayland without Xwayland, a text
/// console, Windows without an X server configured) is answered here, up front.
/// `NEKOTERM_TEST_NO_X11_DISPLAY=1` says "none" (the end-to-end script cannot unset `DISPLAY` for
/// a window that needs it).
pub fn display_available() -> bool {
    if std::env::var_os("NEKOTERM_TEST_NO_X11_DISPLAY").is_some_and(|v| v == "1") {
        return false;
    }
    nekoterm_core::ssh::x11::local_display().is_some()
}

/// The display forwarding goes to, as text for the pane (`None`: there is none).
pub fn display_name() -> Option<String> {
    if !display_available() {
        return None;
    }
    nekoterm_core::ssh::x11::local_display()
}

/// What the connection does about X11.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Nothing is asked for.
    Off,
    /// Asked for, but there is no local display: skipped, and the pane says why.
    NoDisplay,
    Restricted,
    Trusted,
    /// Trusted was asked for and this host key was never allowed: ask the user first.
    Ask,
}

/// The one decision. `remembered`: the records of the trusted hosts; `host_key`: the fingerprint
/// of the key the target was verified with (`None` before it is known: trusted then asks).
/// Restricted never asks and never becomes trusted; a remembered decision applies only to the
/// key it was made for.
pub fn decide(
    mode: X11Mode,
    display: bool,
    remembered: &[String],
    host_key: Option<&str>,
) -> Decision {
    match mode {
        X11Mode::Off => Decision::Off,
        _ if !display => Decision::NoDisplay,
        X11Mode::Restricted => Decision::Restricted,
        X11Mode::Trusted => match host_key {
            Some(k) if is_remembered(remembered, k) => Decision::Trusted,
            _ => Decision::Ask,
        },
    }
}

/// The record that allows trusted forwarding for host key `fingerprint`. `label` (the host as the
/// user knows it) is shown in the list and is made one line of plain text.
pub fn record(fingerprint: &str, label: &str) -> String {
    let label: String = label
        .chars()
        .filter(|c| !c.is_control())
        .take(120)
        .collect();
    format!("{} {}", fingerprint.trim(), label.trim())
}

/// The fingerprint and label of a record (`None`: not a record).
pub fn parse_record(r: &str) -> Option<(&str, &str)> {
    let (fp, label) = r.split_once(' ').unwrap_or((r, ""));
    fp.starts_with("SHA256:").then_some((fp, label.trim()))
}

pub fn is_remembered(records: &[String], fingerprint: &str) -> bool {
    !fingerprint.is_empty()
        && records
            .iter()
            .any(|r| parse_record(r).is_some_and(|(fp, _)| fp == fingerprint))
}

/// The remembered records in the settings (anything that is not a string is ignored).
pub fn records(s: &AppSettings) -> Vec<String> {
    s.extra
        .get(SETTING_KEY)
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .filter(|r| parse_record(r).is_some())
                .take(MAX_RECORDS)
                .collect()
        })
        .unwrap_or_default()
}

fn store(s: &mut AppSettings, all: Vec<String>) {
    if all.is_empty() {
        s.extra.remove(SETTING_KEY);
    } else {
        s.extra.insert(SETTING_KEY.into(), serde_json::json!(all));
    }
}

/// Remember `rec` (the same host key twice keeps the newer label). Returns whether it changed.
pub fn remember(s: &mut AppSettings, rec: &str) -> bool {
    let Some((fp, _)) = parse_record(rec) else {
        return false;
    };
    let before = records(s);
    let mut all: Vec<String> = before
        .iter()
        .filter(|r| parse_record(r).is_none_or(|(f, _)| f != fp))
        .cloned()
        .collect();
    all.push(rec.to_string());
    let skip = all.len().saturating_sub(MAX_RECORDS);
    let all: Vec<String> = all.into_iter().skip(skip).collect();
    let changed = all != before;
    store(s, all);
    changed
}

/// Forget the host key `fingerprint`. Returns whether anything was removed.
pub fn revoke(s: &mut AppSettings, fingerprint: &str) -> bool {
    let before = records(s);
    let all: Vec<String> = before
        .iter()
        .filter(|r| parse_record(r).is_none_or(|(f, _)| f != fingerprint))
        .cloned()
        .collect();
    let changed = all.len() != before.len();
    store(s, all);
    changed
}

// ---------------------------------------------------------------- asking before trusted

/// The user's answer to "trusted X11 forwarding for this host?" (or the stored one).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// Allowed before for this host key: no question was needed.
    TrustedRemembered,
    /// Allowed now (and remembered, bound to the host key).
    TrustedAllowed,
    /// Restricted for this connection only; asks again next time.
    RestrictedThisTime,
    /// The connection is not wanted (also what a closed dialog or a closed pane means).
    Cancel,
}

/// Where an answer goes: the connection waits on the other end. Dropping every clone without
/// answering is a cancel (the waiting side sees the channel close).
#[derive(Clone)]
pub struct AskReply(
    std::sync::Arc<std::sync::Mutex<Option<futures::channel::oneshot::Sender<Answer>>>>,
);

impl AskReply {
    pub fn new(tx: futures::channel::oneshot::Sender<Answer>) -> AskReply {
        AskReply(std::sync::Arc::new(std::sync::Mutex::new(Some(tx))))
    }

    /// Answer once; later calls do nothing.
    pub fn send(&self, a: Answer) {
        let tx = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(tx) = tx {
            let _ = tx.send(a);
        }
    }

    /// Is nobody waiting any more (the pane closed, the attempt was cancelled)?
    pub fn is_gone(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_none_or(|tx| tx.is_canceled())
    }
}

/// A connection that wants to know whether it may use trusted forwarding.
#[derive(Clone)]
pub struct AskRequest {
    /// The host key fingerprint the answer is bound to.
    pub key: String,
    /// The host as the user knows it (`host:port`), for the dialog and the list.
    pub label: String,
    pub reply: AskReply,
}

// ---------------------------------------------------------------- what the pane shows

/// What the pane knows about forwarding on its current connection.
#[derive(Debug, Clone, PartialEq)]
pub struct PaneX11 {
    pub plan: Plan,
    /// The display it forwards to (`None`: there is none).
    pub display: Option<String>,
    /// What the connection does: set at connect time.
    pub outcome: Outcome,
    /// The engine's latest status (`None` until the first one).
    pub status: Option<X11Status>,
}

/// How this connection's decision came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Not asked for: nothing to show.
    Off,
    /// Asked for, and skipped because there is no local display.
    NoDisplay,
    /// Restricted, as asked.
    Restricted,
    /// Trusted, because this host key was allowed before.
    TrustedRemembered,
    /// Trusted, allowed in the dialog for this and later connections to this host key.
    TrustedAllowed,
    /// Trusted was asked for; the user chose restricted for this connection.
    RestrictedThisTime,
}

impl Outcome {
    pub fn is_trusted(self) -> bool {
        matches!(self, Outcome::TrustedRemembered | Outcome::TrustedAllowed)
    }

    pub fn is_forwarding(self) -> bool {
        !matches!(self, Outcome::Off | Outcome::NoDisplay)
    }
}

impl PaneX11 {
    pub fn new(plan: Plan) -> PaneX11 {
        PaneX11 {
            plan,
            display: None,
            outcome: Outcome::Off,
            status: None,
        }
    }

    /// Does the pane show a chip at all?
    pub fn shows_chip(&self) -> bool {
        self.plan.mode != X11Mode::Off
    }

    /// The chip text and whether it is in the attention colour (trusted).
    pub fn chip(&self) -> (String, bool) {
        let trusted = self.outcome.is_trusted();
        let mode = if trusted { "trusted" } else { "restricted" };
        let text = match self.outcome {
            Outcome::Off => String::new(),
            Outcome::NoDisplay => "X11 off: no display".to_string(),
            _ => match self.status.as_ref().map(|s| s.state) {
                Some(X11State::RefusedByServer) => "X11 refused by the host".to_string(),
                Some(X11State::Unavailable) => "X11 unavailable".to_string(),
                Some(X11State::Halted) => "X11 stopped".to_string(),
                Some(X11State::Ended | X11State::Stopped) => "X11 ended".to_string(),
                Some(X11State::EndedWindowsOpen) => {
                    format!(
                        "X11 ended, {} open",
                        self.status.as_ref().map_or(0, |s| s.open_windows)
                    )
                }
                _ => match self
                    .status
                    .as_ref()
                    .map(|s| s.open_windows)
                    .filter(|n| *n > 0)
                {
                    Some(n) => format!("X11 {mode} · {n}"),
                    None => format!("X11 {mode}"),
                },
            },
        };
        let attention = trusted
            && !matches!(
                self.status.as_ref().map(|s| s.state),
                Some(
                    X11State::Halted
                        | X11State::Ended
                        | X11State::Stopped
                        | X11State::RefusedByServer
                        | X11State::Unavailable
                )
            );
        (text, attention)
    }

    /// The popover's lines, each one line of plain text. Text that came from the server or the
    /// local X server is neutralised by the caller's display helper; nothing here is secret.
    pub fn popover_lines(&self) -> Vec<String> {
        let mut v = Vec::new();
        let asked = match self.plan.mode {
            X11Mode::Off => "off",
            X11Mode::Restricted => "restricted",
            X11Mode::Trusted => "trusted",
        };
        v.push(format!(
            "Setting: {asked}, from {}.",
            self.plan.source.text()
        ));
        match self.outcome {
            Outcome::NoDisplay => {
                v.push(
                    "Not forwarded: there is no local display (DISPLAY is not set; a Wayland session needs Xwayland). The session connected without X11."
                        .into(),
                );
                return v;
            }
            Outcome::TrustedRemembered => {
                v.push("Trusted: you allowed this host key before.".into());
            }
            Outcome::TrustedAllowed => {
                v.push("Trusted: you allowed it for this host key.".into());
            }
            Outcome::RestrictedThisTime => {
                v.push(
                    "Restricted for this connection only: you chose that instead of trusted."
                        .into(),
                );
            }
            Outcome::Restricted | Outcome::Off => {}
        }
        match &self.display {
            Some(d) => v.push(format!("Forwarded to the local display {d}.")),
            None => v.push("No local display.".into()),
        }
        if let Some(s) = &self.status {
            v.push(format!(
                "X11 channels: {} open now, {} in total.",
                s.open_windows, s.total_windows
            ));
            if let Some(l) = refusal_line(s.refused_channels, s.last_refusal.as_ref()) {
                v.push(format!("Refused channels: {l}"));
            } else if let Some(r) = s
                .last_refusal
                .as_ref()
                .filter(|_| matches!(s.state, X11State::Unavailable))
            {
                v.push(format!("Not forwarding: {r}."));
            }
            match s.state {
                X11State::RefusedByServer => v.push(
                    "The host refused X11 forwarding (X11Forwarding is off in its sshd_config, or it has no xauth). The session runs without it."
                        .into(),
                ),
                X11State::Halted => v.push(
                    "Forwarding was stopped for this session. Reconnect to use it again.".into(),
                ),
                _ => {}
            }
        }
        v.push(
            if self.outcome.is_trusted() {
                "What it lets the host do: programs there can read the screen and the keystrokes of every local X11 application, and type for you."
            } else {
                "What it lets the host do: programs there can open windows here; the X server limits them, but they can still see window titles and the clipboard."
            }
            .into(),
        );
        v
    }

    /// Is there anything left to stop?
    pub fn can_stop(&self) -> bool {
        self.outcome.is_forwarding()
            && self.status.as_ref().is_some_and(|s| {
                matches!(
                    s.state,
                    X11State::Requested | X11State::Active | X11State::Unavailable
                ) || s.open_windows > 0
            })
    }
}

/// The one sentence per mode that the bookmark editor shows.
pub fn mode_sentence(m: X11Mode) -> &'static str {
    match m {
        X11Mode::Off => "Off: programs on the host cannot open windows on this computer.",
        X11Mode::Restricted => {
            "Restricted: programs on the host can open windows here, but the X server limits what they can do to your other windows (they can still see window titles and the clipboard)."
        }
        X11Mode::Trusted => {
            "Trusted: programs on the host can read the screen and the keystrokes of every X11 application here, and type for you. NekoTerm asks before the first time for each host."
        }
    }
}

// ---------------------------------------------------------------- events to the pane

/// Limits how often the pane is told about forwarding: the first change goes at once, a burst
/// within `every` is folded into one update at the end of the window. A server that opens and
/// closes channels in a loop therefore costs at most one update per window.
#[derive(Debug)]
pub struct Throttle {
    every: Duration,
    last: Option<Instant>,
}

impl Throttle {
    pub fn new(every: Duration) -> Throttle {
        Throttle { every, last: None }
    }

    /// How long to wait before sending an update that is due now (`ZERO`: send it now). Records
    /// that an update is sent at the end of that wait.
    pub fn wait(&mut self, now: Instant) -> Duration {
        let wait = match self.last {
            Some(t) => (t + self.every).saturating_duration_since(now),
            None => Duration::ZERO,
        };
        self.last = Some(now + wait);
        wait
    }
}

/// The one line shown for refusals: how many and the last reason (server-supplied text inside a
/// reason is already marked untrusted by the engine; the caller neutralises it again for display).
pub fn refusal_line(count: u64, last: Option<&X11Refusal>) -> Option<String> {
    if count == 0 {
        return None;
    }
    Some(match last {
        Some(r) => format!("{count} refused. Last: {r}."),
        None => format!("{count} refused."),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const K1: &str = "SHA256:aaaaaaaa";
    const K2: &str = "SHA256:bbbbbbbb";

    fn allowed(k: &str) -> Vec<String> {
        vec![record(k, "host.example")]
    }

    #[test]
    fn the_decision_table() {
        let none: Vec<String> = Vec::new();
        let ok = allowed(K1);
        // setting x display x remembered x host key
        for display in [true, false] {
            assert_eq!(decide(X11Mode::Off, display, &ok, Some(K1)), Decision::Off);
            assert_eq!(decide(X11Mode::Off, display, &none, None), Decision::Off);
        }
        for m in [X11Mode::Restricted, X11Mode::Trusted] {
            assert_eq!(
                decide(m, false, &ok, Some(K1)),
                Decision::NoDisplay,
                "{m:?}"
            );
        }
        // Restricted never asks and never becomes trusted, remembered or not.
        assert_eq!(
            decide(X11Mode::Restricted, true, &none, Some(K1)),
            Decision::Restricted
        );
        assert_eq!(
            decide(X11Mode::Restricted, true, &ok, Some(K1)),
            Decision::Restricted
        );
        // Trusted: asks the first time, then not.
        assert_eq!(
            decide(X11Mode::Trusted, true, &none, Some(K1)),
            Decision::Ask
        );
        assert_eq!(
            decide(X11Mode::Trusted, true, &ok, Some(K1)),
            Decision::Trusted
        );
        // A different host key is a different host.
        assert_eq!(decide(X11Mode::Trusted, true, &ok, Some(K2)), Decision::Ask);
        // No key known: never trusted without asking.
        assert_eq!(decide(X11Mode::Trusted, true, &ok, None), Decision::Ask);
        assert_eq!(decide(X11Mode::Trusted, true, &ok, Some("")), Decision::Ask);
    }

    #[test]
    fn a_bookmark_setting_wins_over_ssh_config_which_only_fills_in_an_off_bookmark() {
        assert_eq!(
            Plan::for_bookmark(X11Mode::Restricted, Some((true, true))),
            Plan {
                mode: X11Mode::Restricted,
                source: Source::Bookmark
            }
        );
        assert_eq!(
            Plan::for_bookmark(X11Mode::Off, Some((true, true))),
            Plan {
                mode: X11Mode::Trusted,
                source: Source::SshConfig
            }
        );
        assert_eq!(
            Plan::for_bookmark(X11Mode::Off, Some((true, false))),
            Plan {
                mode: X11Mode::Restricted,
                source: Source::SshConfig
            }
        );
        // ForwardX11Trusted alone (no ForwardX11 yes) is not a request.
        assert_eq!(
            Plan::for_bookmark(X11Mode::Off, Some((false, true))),
            Plan::OFF
        );
        assert_eq!(Plan::for_bookmark(X11Mode::Off, None), Plan::OFF);
        assert_eq!(Plan::QUICK.mode, X11Mode::Off);
    }

    #[test]
    fn remembered_hosts_are_bound_to_the_key_and_can_be_revoked() {
        let mut s = AppSettings::default();
        assert!(records(&s).is_empty());
        assert!(remember(&mut s, &record(K1, "web")));
        assert!(!remember(&mut s, &record(K1, "web")), "nothing changed");
        assert!(remember(&mut s, &record(K2, "db\nname")));
        let r = records(&s);
        assert!(is_remembered(&r, K1) && is_remembered(&r, K2));
        assert!(!is_remembered(&r, "SHA256:cccc"));
        assert!(!is_remembered(&r, ""));
        assert_eq!(
            parse_record(&r[1]).map(|p| p.1),
            Some("dbname"),
            "no control characters"
        );
        // The same key again replaces its record (a new label), never adds a second one.
        assert!(remember(&mut s, &record(K1, "web renamed")));
        assert_eq!(records(&s).len(), 2);
        assert!(revoke(&mut s, K1));
        assert!(!revoke(&mut s, K1));
        assert!(!is_remembered(&records(&s), K1));
        assert!(revoke(&mut s, K2));
        assert!(
            !s.extra.contains_key(SETTING_KEY),
            "an empty list is not stored"
        );
        // Garbage in the stored list is ignored, never trusted.
        s.extra.insert(
            SETTING_KEY.into(),
            serde_json::json!([1, "not a record", "SHA256:dddd ok"]),
        );
        assert_eq!(records(&s), vec!["SHA256:dddd ok".to_string()]);
    }

    #[test]
    fn the_pane_throttle_folds_a_burst_into_one_update_per_window() {
        let every = Duration::from_millis(200);
        let mut t = Throttle::new(every);
        let t0 = Instant::now();
        assert_eq!(t.wait(t0), Duration::ZERO, "the first goes at once");
        // 1000 changes within the same 50 ms: each waits for the end of the same window.
        let mut sent = vec![];
        for i in 0..1000u32 {
            let now = t0 + Duration::from_micros(u64::from(i) * 50);
            let w = t.wait(now);
            sent.push(now + w);
        }
        // Each call after the first pushes its slot one window further: a caller that sleeps
        // `wait` and then sends makes at most one update per window.
        for pair in sent.windows(2) {
            assert!(pair[1] >= pair[0] + every || pair[1] == pair[0], "{pair:?}");
        }
        // 1001 slots of 200 ms have been handed out; long after the last one, no wait is left.
        assert_eq!(t.wait(t0 + Duration::from_secs(300)), Duration::ZERO);
    }

    #[test]
    fn refusals_are_one_line_with_a_count() {
        assert_eq!(refusal_line(0, None), None);
        let l = refusal_line(5000, Some(&X11Refusal::TooManyChannels)).expect("a line");
        assert!(l.starts_with("5000 refused. Last: more than"), "{l}");
        assert_eq!(l.lines().count(), 1);
    }

    fn status(state: X11State, open: usize, total: u64, refused: u64) -> X11Status {
        X11Status {
            state,
            open_windows: open,
            total_windows: total,
            refused_channels: refused,
            last_refusal: (refused > 0).then_some(X11Refusal::TooManyChannels),
            bytes_to_server: 0,
            bytes_from_server: 0,
        }
    }

    #[test]
    fn the_chip_says_what_is_happening_and_trusted_is_the_attention_colour() {
        let mut p = PaneX11::new(Plan {
            mode: X11Mode::Trusted,
            source: Source::Bookmark,
        });
        p.outcome = Outcome::TrustedAllowed;
        p.status = Some(status(X11State::Active, 2, 5, 0));
        assert_eq!(p.chip(), ("X11 trusted · 2".to_string(), true));
        p.status = Some(status(X11State::Halted, 0, 5, 0));
        assert_eq!(p.chip(), ("X11 stopped".to_string(), false));
        assert!(!p.can_stop());
        p.outcome = Outcome::RestrictedThisTime;
        p.status = Some(status(X11State::Active, 0, 0, 0));
        assert_eq!(p.chip(), ("X11 restricted".to_string(), false));
        assert!(p.can_stop());
        p.outcome = Outcome::NoDisplay;
        p.status = None;
        assert_eq!(p.chip().0, "X11 off: no display");
        let l = p.popover_lines();
        assert!(l.iter().any(|l| l.contains("no local display")), "{l:?}");
        // Off, nothing asked: no chip.
        assert!(!PaneX11::new(Plan::OFF).shows_chip());
    }

    #[test]
    fn the_popover_counts_channels_and_names_the_refusals_in_one_line() {
        let mut p = PaneX11::new(Plan {
            mode: X11Mode::Restricted,
            source: Source::SshConfig,
        });
        p.outcome = Outcome::Restricted;
        p.display = Some(":99".into());
        p.status = Some(status(X11State::Active, 1, 7, 4000));
        let l = p.popover_lines();
        assert!(
            l[0].contains("restricted") && l[0].contains("ssh_config"),
            "{l:?}"
        );
        assert!(l.iter().any(|x| x.contains(":99")));
        assert!(l.iter().any(|x| x.contains("1 open now, 7 in total")));
        let refused: Vec<_> = l
            .iter()
            .filter(|x| x.starts_with("Refused channels"))
            .collect();
        assert_eq!(refused.len(), 1, "{l:?}");
        assert!(refused[0].contains("4000"));
    }
}
