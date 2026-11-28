//! X11 forwarding in the app: what a connection asks for, whether it may have it, and what the
//! pane shows about it. The engine (`nekoterm_core::ssh::x11`) does the forwarding; this file
//! holds the decisions, which are pure functions so they can be tested without a window.
//!
//! The rules, in the order they are applied:
//!
//! 1. **What is asked for** ([`Plan`]): the bookmark's own setting and nothing else. Off means
//!    off, whatever the user's ssh_config says for the host (`Host * / ForwardX11 yes` is common).
//!    ssh_config's `ForwardX11` is only ever copied into a bookmark when a host is imported from
//!    ssh_config (there is no such import yet). Quick connect never asks (no option for it in
//!    this version).
//! 2. **Does this platform offer it, is there a local display** ([`platform_reason`],
//!    [`display_available`])? No: forwarding is skipped, the session connects, the pane says why.
//!    Windows is off until the Windows session has checked for an X server.
//! 3. **Restricted** needs no question. **Trusted** is decided after the host key is known
//!    ([`decide`]): allowed without asking only when the user once allowed trusted forwarding for
//!    *this host key*. A different key (the host was reinstalled, or is an impostor) is a new
//!    host: it asks again. An unknown key (nothing recorded) asks.
//!
//! Remembered decisions are keyed records `"x1:<tag> <host key fingerprint> <host label>"` in the
//! machine-local setting [`SETTING_KEY`] (not exported, not synced). The tag is an HMAC under the
//! same per-profile key as the keyboard-shortcut records (`binding_trust`): a record added to the
//! database by hand, or copied from another profile, is not honoured. The label is only for the
//! list in Settings; the fingerprint is what is matched.

use crate::binding_trust::TrustKey;
use nekoterm_core::ssh::{X11Refusal, X11State, X11Status};
use nekoterm_store::AppSettings;
use nekoterm_store::model::X11Mode;
use std::time::{Duration, Instant};

/// The machine-local setting that holds the remembered trusted hosts.
pub const SETTING_KEY: &str = "ui.trusted_x11_hosts";
/// More records than this are never kept (the oldest go first).
pub const MAX_RECORDS: usize = 256;
/// Marks a keyed record. Anything else (an earlier plain record) is never honoured.
const RECORD_PREFIX: &str = "x1:";
/// Separates the tags of these records from every other use of the profile key.
const TAG_DOMAIN: &[u8] = b"nekoterm-x11-trusted-host-v1\0";

/// Where the setting a connection uses came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The bookmark's own X11 setting.
    Bookmark,
    /// Quick connect (there is no option: always off).
    QuickConnect,
}

impl Source {
    pub fn text(self) -> &'static str {
        match self {
            Source::Bookmark => "this bookmark",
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
    /// Quick connect: nothing is forwarded whatever ssh_config says (no option in this version).
    pub const QUICK: Plan = Plan {
        mode: X11Mode::Off,
        source: Source::QuickConnect,
    };

    /// A bookmark's plan: its own setting, and only that. ssh_config is not consulted.
    pub fn for_bookmark(own: X11Mode) -> Plan {
        Plan {
            mode: own,
            source: Source::Bookmark,
        }
    }
}

/// Why this platform does not offer forwarding (`None`: it does). The one place the app asks;
/// the answer comes from the platform seam in `nekoterm_core::platform`.
pub fn platform_reason() -> Option<&'static str> {
    nekoterm_core::platform::x11_unavailable_reason()
}

/// Is there a local display to forward to? Whether an X server answers there is the engine's
/// question at the first request; `DISPLAY` being unset (Wayland without Xwayland, a text
/// console) is answered here, up front.
/// `NEKOTERM_TEST_NO_X11_DISPLAY=1` says "none": the end-to-end script cannot unset `DISPLAY` for
/// a window that needs it. It is read in release builds too, because the scripts run those (it is
/// listed with the other test hooks in the README); it can only ever switch forwarding off.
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
    /// Asked for, but this platform does not offer it: skipped, and the pane says why.
    Unsupported(&'static str),
    /// Asked for, but there is no local display: skipped, and the pane says why.
    NoDisplay,
    Restricted,
    Trusted,
    /// Trusted was asked for and this host key was never allowed: ask the user first.
    Ask,
}

/// The one decision. `platform`: why this platform cannot forward (`None`: it can); `remembered`:
/// the verified records of the trusted hosts; `host_key`: the fingerprint of the key the target
/// was verified with (`None` before it is known: trusted then asks). Restricted never asks and
/// never becomes trusted; a remembered decision applies only to the key it was made for.
pub fn decide(
    mode: X11Mode,
    platform: Option<&'static str>,
    display: bool,
    remembered: &[String],
    host_key: Option<&str>,
) -> Decision {
    if let (false, Some(why)) = (mode == X11Mode::Off, platform) {
        return Decision::Unsupported(why);
    }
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

/// The keyed record that allows trusted forwarding for host key `fingerprint`. `label` (the host
/// as the user knows it) is shown in the list and is made one line of plain text.
pub fn record(key: &TrustKey, fingerprint: &str, label: &str) -> String {
    let label: String = label
        .chars()
        .filter(|c| !c.is_control())
        .take(120)
        .collect();
    let (fp, label) = (fingerprint.trim(), label.trim());
    format!("{RECORD_PREFIX}{} {fp} {label}", tag(key, fp, label))
}

fn tag(key: &TrustKey, fingerprint: &str, label: &str) -> String {
    key.mac(TAG_DOMAIN, format!("{fingerprint}\0{label}").as_bytes())
}

/// The parts of a record without checking its tag: `(tag, fingerprint, label)`.
fn raw_parts(r: &str) -> Option<(&str, &str, &str)> {
    let mut it = r.splitn(3, ' ');
    let t = it.next()?.strip_prefix(RECORD_PREFIX)?;
    let fp = it.next()?;
    let label = it.next().unwrap_or("").trim();
    fp.starts_with("SHA256:").then_some((t, fp, label))
}

/// The fingerprint and label of a record, only when its tag is the one this profile's key makes
/// (`None`: not a record, or not one this profile wrote).
pub fn parse_record<'a>(key: &TrustKey, r: &'a str) -> Option<(&'a str, &'a str)> {
    let (t, fp, label) = raw_parts(r)?;
    let want = tag(key, fp, label);
    // Constant time: the tags are the same length, a different length never matches.
    let same = t.len() == want.len()
        && t.bytes()
            .zip(want.bytes())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0;
    same.then_some((fp, label))
}

/// Is `fingerprint` among `records` (which must already be verified, see [`records`])?
pub fn is_remembered(records: &[String], fingerprint: &str) -> bool {
    !fingerprint.is_empty()
        && records
            .iter()
            .any(|r| raw_parts(r).is_some_and(|(_, fp, _)| fp == fingerprint))
}

fn stored(s: &AppSettings) -> Vec<String> {
    s.extra
        .get(SETTING_KEY)
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .filter(|r| raw_parts(r).is_some())
                .take(MAX_RECORDS)
                .collect()
        })
        .unwrap_or_default()
}

/// The remembered records in the settings that this profile's key vouches for (anything that is
/// not a string, not a record, or has a wrong tag is ignored).
pub fn records(s: &AppSettings, key: &TrustKey) -> Vec<String> {
    stored(s)
        .into_iter()
        .filter(|r| parse_record(key, r).is_some())
        .collect()
}

fn store(s: &mut AppSettings, all: Vec<String>) {
    if all.is_empty() {
        s.extra.remove(SETTING_KEY);
    } else {
        s.extra.insert(SETTING_KEY.into(), serde_json::json!(all));
    }
}

/// Remember `rec` (made by [`record`]; the same host key twice keeps the newer label). Returns
/// whether the stored list changed.
pub fn remember(s: &mut AppSettings, rec: &str) -> bool {
    let Some((_, fp, _)) = raw_parts(rec) else {
        return false;
    };
    let before = stored(s);
    let mut all: Vec<String> = before
        .iter()
        .filter(|r| raw_parts(r).is_none_or(|(_, f, _)| f != fp))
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
    let before = stored(s);
    let all: Vec<String> = before
        .iter()
        .filter(|r| raw_parts(r).is_none_or(|(_, f, _)| f != fingerprint))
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

/// Does this answer put a record in the remembered list? Only "allow for this host" does:
/// "restricted this time" is never remembered, so the next trusted connection asks again.
pub fn remembers(a: Answer) -> bool {
    a == Answer::TrustedAllowed
}

/// Does answering write a record? Not when nobody waits for the answer any more (the attempt was
/// cancelled, the pane closed): allowing trusted forwarding for a connection that no longer
/// exists would be a decision the user never made about anything they can see.
pub fn allow_writes(a: Answer, request_gone: bool) -> bool {
    remembers(a) && !request_gone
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

    /// Is nobody waiting any more (answered already, the pane closed, the attempt was cancelled)?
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
    /// The bookmark's title (untrusted text: shown through the display helper).
    pub title: String,
    /// The host as the user knows it (`host:port`), for the dialog and the list.
    pub label: String,
    pub reply: AskReply,
}

/// Something that can stop X11 forwarding on its connection (the real one is `SshConnection`).
pub trait HaltForwarding {
    fn halt_forwarding(&self);
}

impl HaltForwarding for nekoterm_core::ssh::SshConnection {
    fn halt_forwarding(&self) {
        self.x11_halt();
    }
}

/// The session ended (any status): stop forwarding on its connection, which closes the open X11
/// channels and refuses later ones. The core's "ended, windows open" state is deliberately not
/// used by the app: with no chip and no Stop button in an ended tab, nothing the user cannot see
/// or stop may keep a window of theirs open on a host. Returns whether a connection was halted.
pub fn halt_on_end<T: HaltForwarding>(conn: Option<&std::sync::Weak<T>>) -> bool {
    match conn.and_then(std::sync::Weak::upgrade) {
        Some(c) => {
            c.halt_forwarding();
            true
        }
        None => false,
    }
}

/// What the pane says while its question waits behind another dialog.
pub const WAITING_TEXT: &str = "Waiting: answer the open dialog first.";

/// One queued question, as far as the order of asking is concerned.
#[derive(Debug, Clone, Copy)]
pub struct Pending<'a> {
    pub key: &'a str,
    pub gone: bool,
}

/// The next thing the root does with the queue of questions (oldest first).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Nothing is queued.
    Idle,
    /// Remove this entry: nobody waits for it any more.
    Drop(usize),
    /// Answer this entry "allowed before" without a dialog (its host key was allowed since it
    /// was queued, for instance by an earlier answer in the same queue).
    Remembered(usize),
    /// Open the dialog for this entry (the oldest).
    Show(usize),
    /// The oldest question needs a dialog but another dialog is open: it waits for it.
    Wait,
}

/// The one decision of the pump, as a pure function. Order: requests that are gone go first
/// (wherever they stand); then the oldest request is answered from the remembered list when its
/// host key is in it, else it gets a dialog, but never over another open dialog. `remembered`
/// is asked at decision time, so a revoke or an earlier answer is already seen.
pub fn next_step(
    queue: &[Pending<'_>],
    remembered: &dyn Fn(&str) -> bool,
    modal_open: bool,
) -> Step {
    if let Some(i) = queue.iter().position(|p| p.gone) {
        return Step::Drop(i);
    }
    let Some(front) = queue.first() else {
        return Step::Idle;
    };
    if remembered(front.key) {
        return Step::Remembered(0);
    }
    if modal_open {
        Step::Wait
    } else {
        Step::Show(0)
    }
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
    /// Asked for, and skipped because this platform does not offer forwarding (the reason).
    Unsupported(&'static str),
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
        !matches!(
            self,
            Outcome::Off | Outcome::NoDisplay | Outcome::Unsupported(_)
        )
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
            Outcome::Unsupported(_) => "X11 off: not available here".to_string(),
            _ => match self.status.as_ref().map(|s| s.state) {
                Some(X11State::RefusedByServer) => "X11 refused by the host".to_string(),
                Some(X11State::Unavailable) => "X11 unavailable".to_string(),
                Some(X11State::Halted) => "X11 stopped".to_string(),
                Some(X11State::Ended | X11State::Stopped) => "X11 ended".to_string(),
                Some(X11State::EndedWindowsOpen) => {
                    format!(
                        "X11 ended, {}",
                        windows_text(self.status.as_ref().map_or(0, |s| s.open_windows))
                    )
                }
                _ => match self
                    .status
                    .as_ref()
                    .map(|s| s.open_windows)
                    .filter(|n| *n > 0)
                {
                    Some(n) => format!("X11 {mode} · {}", windows_text(n)),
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
            Outcome::Unsupported(why) => {
                v.push(format!(
                    "Not forwarded: {why}. The session connected without X11."
                ));
                return v;
            }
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
                "X11 windows: {} open now, {} in total.",
                s.open_windows, s.total_windows
            ));
            if let Some(l) = refusal_line(s.refused_channels, s.last_refusal.as_ref()) {
                v.push(format!("Refused windows: {l}"));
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
                "What it lets the host do: programs there can open windows here; the X server limits them, but they can still see window titles and the clipboard, and replace what you paste."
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

/// "1 window", "2 windows".
pub fn windows_text(n: usize) -> String {
    if n == 1 {
        "1 window".to_string()
    } else {
        format!("{n} windows")
    }
}

/// The one sentence per mode that the bookmark editor shows.
pub fn mode_sentence(m: X11Mode) -> &'static str {
    match m {
        X11Mode::Off => {
            "Off: nothing is forwarded, whatever your ssh_config says for this host. Programs on the host cannot open windows on this computer."
        }
        X11Mode::Restricted => {
            "Restricted: programs on the host can open windows here, but the X server limits what they can do to your other windows (they can still see window titles and the clipboard, and replace what you paste)."
        }
        X11Mode::Trusted => {
            "Trusted: programs on the host can read the screen and the keystrokes of every X11 application here, and type for you. NekoTerm asks before the first use for each host key."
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

    fn allowed(key: &TrustKey, k: &str) -> Vec<String> {
        vec![record(key, k, "host.example")]
    }

    #[test]
    fn the_decision_table() {
        let key = TrustKey::ephemeral();
        let none: Vec<String> = Vec::new();
        let ok = allowed(&key, K1);
        // setting x platform x display x remembered x host key
        for display in [true, false] {
            assert_eq!(
                decide(X11Mode::Off, None, display, &ok, Some(K1)),
                Decision::Off
            );
            assert_eq!(
                decide(X11Mode::Off, Some("no"), display, &none, None),
                Decision::Off
            );
        }
        for m in [X11Mode::Restricted, X11Mode::Trusted] {
            assert_eq!(
                decide(m, None, false, &ok, Some(K1)),
                Decision::NoDisplay,
                "{m:?}"
            );
            // A platform that does not offer it: off with the reason, remembered or not, display or not.
            for display in [true, false] {
                assert_eq!(
                    decide(m, Some("not here"), display, &ok, Some(K1)),
                    Decision::Unsupported("not here"),
                    "{m:?}"
                );
            }
        }
        // Restricted never asks and never becomes trusted, remembered or not.
        assert_eq!(
            decide(X11Mode::Restricted, None, true, &none, Some(K1)),
            Decision::Restricted
        );
        assert_eq!(
            decide(X11Mode::Restricted, None, true, &ok, Some(K1)),
            Decision::Restricted
        );
        // Trusted: asks the first time, then not.
        assert_eq!(
            decide(X11Mode::Trusted, None, true, &none, Some(K1)),
            Decision::Ask
        );
        assert_eq!(
            decide(X11Mode::Trusted, None, true, &ok, Some(K1)),
            Decision::Trusted
        );
        // A different host key is a different host.
        assert_eq!(
            decide(X11Mode::Trusted, None, true, &ok, Some(K2)),
            Decision::Ask
        );
        // No key known: never trusted without asking.
        assert_eq!(
            decide(X11Mode::Trusted, None, true, &ok, None),
            Decision::Ask
        );
        assert_eq!(
            decide(X11Mode::Trusted, None, true, &ok, Some("")),
            Decision::Ask
        );
    }

    #[test]
    fn this_platform_reason_comes_from_the_platform_seam() {
        assert_eq!(
            platform_reason(),
            nekoterm_core::platform::x11_unavailable_reason()
        );
        // Linux and macOS offer it; the Windows backend says why not.
        #[cfg(unix)]
        assert_eq!(platform_reason(), None);
        #[cfg(windows)]
        assert_eq!(
            platform_reason(),
            Some("X11 forwarding is not available on Windows yet")
        );
    }

    #[test]
    fn a_bookmark_plan_is_its_own_setting_and_nothing_else() {
        for m in [X11Mode::Off, X11Mode::Restricted, X11Mode::Trusted] {
            assert_eq!(
                Plan::for_bookmark(m),
                Plan {
                    mode: m,
                    source: Source::Bookmark
                }
            );
        }
        assert_eq!(
            Plan::for_bookmark(X11Mode::Off),
            Plan::for_bookmark(X11Mode::Off)
        );
        assert_eq!(Plan::QUICK.mode, X11Mode::Off);
    }

    #[test]
    fn remembered_hosts_are_bound_to_the_key_and_can_be_revoked() {
        let key = TrustKey::ephemeral();
        let mut s = AppSettings::default();
        assert!(records(&s, &key).is_empty());
        assert!(remember(&mut s, &record(&key, K1, "web")));
        assert!(
            !remember(&mut s, &record(&key, K1, "web")),
            "nothing changed"
        );
        assert!(remember(&mut s, &record(&key, K2, "db\nname")));
        let r = records(&s, &key);
        assert!(is_remembered(&r, K1) && is_remembered(&r, K2));
        assert!(!is_remembered(&r, "SHA256:cccc"));
        assert!(!is_remembered(&r, ""));
        assert_eq!(
            parse_record(&key, &r[1]).map(|p| p.1),
            Some("dbname"),
            "no control characters"
        );
        // The same key again replaces its record (a new label), never adds a second one.
        assert!(remember(&mut s, &record(&key, K1, "web renamed")));
        assert_eq!(records(&s, &key).len(), 2);
        assert!(revoke(&mut s, K1));
        assert!(!revoke(&mut s, K1));
        assert!(!is_remembered(&records(&s, &key), K1));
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
        assert!(records(&s, &key).is_empty());
    }

    #[test]
    fn a_record_that_this_profile_did_not_write_is_not_honoured() {
        let key = TrustKey::ephemeral();
        let other = TrustKey::ephemeral();
        let mut s = AppSettings::default();
        let good = record(&key, K1, "web");
        let forged = [
            // Added by hand: the plain form of the earlier version, and a made-up tag.
            format!("{K1} web"),
            format!("x1:{} {K1} web", "0".repeat(64)),
            "x1: SHA256:aaaaaaaa web".to_string(),
            // Made by another profile's key.
            record(&other, K1, "web"),
            // A genuine record whose label or host key was edited afterwards.
            good.replace("web", "other"),
            good.replace(K1, K2),
        ];
        for f in &forged {
            s.extra
                .insert(SETTING_KEY.into(), serde_json::json!([f.clone()]));
            let r = records(&s, &key);
            assert!(r.is_empty(), "{f}");
            assert!(!is_remembered(&r, K1) && !is_remembered(&r, K2), "{f}");
            // A forged record cannot make trusted skip the question.
            assert_eq!(
                decide(X11Mode::Trusted, None, true, &r, Some(K1)),
                Decision::Ask,
                "{f}"
            );
        }
        // The real one is honoured, and only by the key that wrote it.
        s.extra
            .insert(SETTING_KEY.into(), serde_json::json!([good.clone()]));
        assert!(is_remembered(&records(&s, &key), K1));
        assert!(records(&s, &other).is_empty());
        // The tag covers the host key too: two records for two keys have different tags.
        assert_ne!(good, record(&key, K2, "web"));
    }

    #[test]
    fn remembered_hosts_are_never_exported() {
        // It is a key of the free-form `extra` map and not an allow-listed (exported) setting.
        assert!(!nekoterm_store::settings::PORTABLE_SETTINGS.contains(&SETTING_KEY));
        // And no record ends up in an export of the settings, even when one is stored.
        let key = TrustKey::ephemeral();
        let mut s = AppSettings::default();
        remember(&mut s, &record(&key, K1, "web"));
        assert!(s.extra.contains_key(SETTING_KEY));
        let exported = nekoterm_store::settings::PORTABLE_SETTINGS
            .iter()
            .filter(|k| s.extra.contains_key(**k))
            .count();
        assert_eq!(exported, 0);
    }

    // ---- the order of questions (the root's pump decides with `next_step`)

    /// What a run of the pump did, in order.
    #[derive(Debug, PartialEq, Eq)]
    enum Did {
        Dropped(String),
        FromList(String),
        Asked(String),
        Waited,
    }

    /// The root's loop over `next_step`, with the dialog replaced by the next of `answers`.
    /// `modal_open` is true while another dialog is up (nothing is asked then).
    fn drive(
        s: &mut AppSettings,
        key: &TrustKey,
        queue: &mut Vec<(String, bool)>,
        answers: &mut Vec<Answer>,
        modal_open: bool,
    ) -> Vec<Did> {
        let mut did = Vec::new();
        loop {
            let pending: Vec<Pending<'_>> = queue
                .iter()
                .map(|(k, g)| Pending { key: k, gone: *g })
                .collect();
            let recs = records(s, key);
            let step = next_step(&pending, &|k| is_remembered(&recs, k), modal_open);
            match step {
                Step::Idle => return did,
                Step::Wait => {
                    did.push(Did::Waited);
                    return did;
                }
                Step::Drop(i) => did.push(Did::Dropped(queue.remove(i).0)),
                Step::Remembered(i) => did.push(Did::FromList(queue.remove(i).0)),
                Step::Show(i) => {
                    let (k, _) = queue.remove(i);
                    did.push(Did::Asked(k.clone()));
                    let a = answers.remove(0);
                    if remembers(a) {
                        remember(s, &record(key, &k, "h"));
                    }
                }
            }
        }
    }

    fn q(items: &[(&str, bool)]) -> Vec<(String, bool)> {
        items.iter().map(|(k, g)| (k.to_string(), *g)).collect()
    }

    #[test]
    fn questions_are_asked_oldest_first_one_at_a_time_and_gone_ones_are_dropped() {
        let key = TrustKey::ephemeral();
        let mut s = AppSettings::default();
        let mut queue = q(&[
            ("SHA256:a", false),
            ("SHA256:gone", true),
            ("SHA256:b", false),
        ]);
        let mut answers = vec![Answer::RestrictedThisTime, Answer::Cancel];
        let did = drive(&mut s, &key, &mut queue, &mut answers, false);
        assert_eq!(
            did,
            vec![
                Did::Dropped("SHA256:gone".into()),
                Did::Asked("SHA256:a".into()),
                Did::Asked("SHA256:b".into()),
            ]
        );
        assert!(queue.is_empty() && answers.is_empty());
    }

    #[test]
    fn a_question_waits_while_another_dialog_is_open_and_says_so() {
        let key = TrustKey::ephemeral();
        let mut s = AppSettings::default();
        let mut queue = q(&[("SHA256:a", false), ("SHA256:b", false)]);
        let mut answers = vec![Answer::Cancel, Answer::Cancel];
        assert_eq!(
            drive(&mut s, &key, &mut queue, &mut answers, true),
            vec![Did::Waited]
        );
        assert_eq!(queue.len(), 2, "nothing was taken from the queue");
        assert_eq!(WAITING_TEXT, "Waiting: answer the open dialog first.");
        // The dialog closes: the oldest is asked first.
        let did = drive(&mut s, &key, &mut queue, &mut answers, false);
        assert_eq!(
            did,
            vec![Did::Asked("SHA256:a".into()), Did::Asked("SHA256:b".into())]
        );
    }

    #[test]
    fn a_host_key_allowed_by_an_earlier_answer_is_not_asked_about_again() {
        let key = TrustKey::ephemeral();
        let mut s = AppSettings::default();
        let mut queue = q(&[
            ("SHA256:a", false),
            ("SHA256:a", false),
            ("SHA256:b", false),
        ]);
        let mut answers = vec![Answer::TrustedAllowed, Answer::Cancel];
        let did = drive(&mut s, &key, &mut queue, &mut answers, false);
        assert_eq!(
            did,
            vec![
                Did::Asked("SHA256:a".into()),
                Did::FromList("SHA256:a".into()),
                Did::Asked("SHA256:b".into()),
            ]
        );
    }

    #[test]
    fn restricted_this_time_and_cancel_are_never_remembered() {
        assert!(remembers(Answer::TrustedAllowed));
        for a in [
            Answer::RestrictedThisTime,
            Answer::Cancel,
            Answer::TrustedRemembered,
        ] {
            assert!(!remembers(a), "{a:?}");
        }
        let key = TrustKey::ephemeral();
        let mut s = AppSettings::default();
        // Asked, "restricted this time"; the same host key asks AGAIN, and nothing is stored.
        let mut queue = q(&[("SHA256:a", false)]);
        let mut answers = vec![Answer::RestrictedThisTime];
        assert_eq!(
            drive(&mut s, &key, &mut queue, &mut answers, false),
            vec![Did::Asked("SHA256:a".into())]
        );
        assert!(records(&s, &key).is_empty());
        assert!(!s.extra.contains_key(SETTING_KEY));
        let mut queue = q(&[("SHA256:a", false)]);
        let mut answers = vec![Answer::TrustedAllowed];
        assert_eq!(
            drive(&mut s, &key, &mut queue, &mut answers, false),
            vec![Did::Asked("SHA256:a".into())],
            "asked again"
        );
        assert_eq!(records(&s, &key).len(), 1);
        // Now it is answered from the list, without a dialog.
        let mut queue = q(&[("SHA256:a", false)]);
        assert_eq!(
            drive(&mut s, &key, &mut queue, &mut Vec::new(), false),
            vec![Did::FromList("SHA256:a".into())]
        );
    }

    #[test]
    fn a_revoke_is_seen_by_the_very_next_decision() {
        let key = TrustKey::ephemeral();
        let mut s = AppSettings::default();
        remember(&mut s, &record(&key, K1, "web"));
        let mut queue = q(&[(K1, false)]);
        assert_eq!(
            drive(&mut s, &key, &mut queue, &mut Vec::new(), false),
            vec![Did::FromList(K1.into())]
        );
        // The list the pump reads is the settings it holds: revoked there, the same host key asks.
        assert!(revoke(&mut s, K1));
        let mut queue = q(&[(K1, false)]);
        let mut answers = vec![Answer::Cancel];
        assert_eq!(
            drive(&mut s, &key, &mut queue, &mut answers, false),
            vec![Did::Asked(K1.into())]
        );
    }

    #[test]
    fn allowing_a_request_that_is_gone_writes_nothing() {
        assert!(allow_writes(Answer::TrustedAllowed, false));
        assert!(!allow_writes(Answer::TrustedAllowed, true));
        for a in [Answer::RestrictedThisTime, Answer::Cancel] {
            assert!(!allow_writes(a, false), "{a:?}");
        }
        // A reply whose waiting side is gone says so, before and after it was answered.
        let (tx, rx) = futures::channel::oneshot::channel();
        let reply = AskReply::new(tx);
        assert!(!reply.is_gone());
        drop(rx);
        assert!(reply.is_gone(), "the attempt was cancelled");
        let (tx, _rx) = futures::channel::oneshot::channel();
        let reply = AskReply::new(tx);
        reply.send(Answer::Cancel);
        assert!(reply.is_gone(), "answered once, nobody is waiting");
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
        assert_eq!(p.chip(), ("X11 trusted · 2 windows".to_string(), true));
        p.status = Some(status(X11State::Active, 1, 5, 0));
        assert_eq!(p.chip().0, "X11 trusted · 1 window");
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
        p.outcome = Outcome::Unsupported("X11 forwarding is not available on Windows yet");
        assert_eq!(p.chip().0, "X11 off: not available here");
        assert!(!p.can_stop());
        let l = p.popover_lines();
        assert!(l.iter().any(|l| l.contains("not available on Windows yet")));
        // Off, nothing asked: no chip.
        assert!(!PaneX11::new(Plan::for_bookmark(X11Mode::Off)).shows_chip());
    }

    #[test]
    fn the_popover_counts_windows_and_names_the_refusals_in_one_line() {
        let mut p = PaneX11::new(Plan {
            mode: X11Mode::Restricted,
            source: Source::Bookmark,
        });
        p.outcome = Outcome::Restricted;
        p.display = Some(":99".into());
        p.status = Some(status(X11State::Active, 1, 7, 4000));
        let l = p.popover_lines();
        assert!(
            l[0].contains("restricted") && l[0].contains("this bookmark"),
            "{l:?}"
        );
        assert!(l.iter().any(|x| x.contains(":99")));
        assert!(l.iter().any(|x| x.contains("1 open now, 7 in total")));
        assert!(
            l.iter()
                .filter(|x| !x.contains("Last:"))
                .all(|x| !x.contains("channel")),
            "windows, not channels: {l:?}"
        );
        let refused: Vec<_> = l
            .iter()
            .filter(|x| x.starts_with("Refused windows"))
            .collect();
        assert_eq!(refused.len(), 1, "{l:?}");
        assert!(refused[0].contains("4000"));
    }

    #[test]
    fn a_session_that_ends_halts_forwarding_on_its_connection() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Fake(AtomicUsize);
        impl HaltForwarding for Fake {
            fn halt_forwarding(&self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let conn = Arc::new(Fake(AtomicUsize::new(0)));
        let weak = Arc::downgrade(&conn);
        assert!(halt_on_end(Some(&weak)));
        assert_eq!(conn.0.load(Ordering::SeqCst), 1);
        // No connection kept, or one that is gone: nothing to halt, nothing breaks.
        assert!(!halt_on_end::<Fake>(None));
        drop(conn);
        assert!(!halt_on_end(Some(&weak)));
    }

    #[test]
    fn the_sentences_say_what_is_true() {
        assert!(mode_sentence(X11Mode::Off).contains("whatever your ssh_config says"));
        assert!(mode_sentence(X11Mode::Restricted).contains("replace what you paste"));
        assert!(mode_sentence(X11Mode::Trusted).contains("each host key"));
    }
}
