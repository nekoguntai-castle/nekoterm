//! SSH agent forwarding in the app: what a connection asks for, whether it may have it, and
//! what the pane shows about it. The engine (`nekoterm_core::ssh::agent_forward`) does the
//! forwarding; this file holds the pure decisions and host-key-bound trust store.
//!
//! Rules:
//! 1. **What is asked for** ([`Plan`]): the bookmark's own `agent_forwarding` setting and nothing
//!    else. `false` stays off whatever `ssh_config` says (`Host * / ForwardAgent yes` is ignored).
//!    Quick connect never forwards agent.
//! 2. **Local agent available** ([`endpoint_available`])? If no usable stream endpoint is
//!    available (e.g. `SSH_AUTH_SOCK` unset on Unix, or Pageant on Windows), forwarding is skipped,
//!    the session connects, and the pane chip says why.
//! 3. **Host-key consent** ([`decide`]): before forwarding on a host for the first time, ask with a
//!    danger dialog bound to the target host's verified key fingerprint (`SHA256:...`). Remembered
//!    decisions are HMAC-keyed records `"a1:<tag> <host key fingerprint> <host label>"` stored in
//!    the machine-local setting [`SETTING_KEY`] (never exported/imported). A changed host key asks
//!    again.

use crate::binding_trust::TrustKey;
use nekoterm_core::platform::AgentEndpoint;
use nekoterm_core::ssh::{AgentForwardState, AgentForwardStatus};
use nekoterm_store::AppSettings;
use std::path::Path;
use std::time::{Duration, Instant};

/// The machine-local setting that holds hosts allowed to receive SSH agent forwarding.
pub const SETTING_KEY: &str = "ui.trusted_agent_hosts";
/// Maximum remembered host records kept (oldest dropped first).
pub const MAX_RECORDS: usize = 256;
/// Prefix marking a keyed record.
const RECORD_PREFIX: &str = "a1:";
/// Separates these HMAC tags from every other use of the profile key.
const TAG_DOMAIN: &[u8] = b"nekoterm-agent-trusted-host-v1\0";

/// Security note shown in the bookmark editor next to the Agent forwarding toggle.
pub const EDITOR_NOTE: &str = "Lets programs on this server use your local SSH agent keys; asks before forwarding to a new host";

/// What the pane says while its consent dialog waits behind another open dialog.
pub const WAITING_TEXT: &str = "Waiting: answer the open dialog first.";

/// Where the agent forwarding plan came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Bookmark,
    QuickConnect,
}

impl Source {
    pub fn text(self) -> &'static str {
        match self {
            Source::Bookmark => "this bookmark",
            Source::QuickConnect => "quick connect (agent forwarding is always off)",
        }
    }
}

/// What a connection asks for before the local agent and host key are inspected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    pub enabled: bool,
    pub source: Source,
}

impl Plan {
    /// Quick connect never forwards the SSH agent.
    pub const QUICK: Plan = Plan {
        enabled: false,
        source: Source::QuickConnect,
    };

    /// A bookmark's plan: its own setting only (`ssh_config` `ForwardAgent` never enables it).
    pub fn for_bookmark(own: bool) -> Plan {
        Plan {
            enabled: own,
            source: Source::Bookmark,
        }
    }
}

/// Check whether a local stream-capable SSH agent endpoint is available, returning its sanitized
/// display text or a clear reason why forwarding cannot run.
pub fn endpoint_available(explicit: Option<&Path>) -> Result<String, String> {
    match nekoterm_core::platform::agent_choice(explicit) {
        Ok(Some(choice)) => match choice.endpoint {
            AgentEndpoint::Pageant => Err(
                "Pageant does not support SSH agent forwarding; use OpenSSH ssh-agent or a named pipe"
                    .to_string(),
            ),
            other => Ok(nekoterm_core::platform::sanitize_agent_endpoint(&other)),
        },
        Ok(None) => Err("no local SSH agent is available (SSH_AUTH_SOCK is not set)".into()),
        Err(e) => Err(e),
    }
}

/// Pure decision before opening the shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Agent forwarding is off for this bookmark/session.
    Off,
    /// Enabled, but no usable local agent endpoint exists: connect without forwarding.
    NoAgent,
    /// Host key is already remembered for agent forwarding.
    Allowed,
    /// Host key is unknown or not yet remembered: ask the user first.
    Ask,
}

pub fn decide(
    enabled: bool,
    has_endpoint: bool,
    remembered: &[String],
    host_key: Option<&str>,
) -> Decision {
    if !enabled {
        return Decision::Off;
    }
    if !has_endpoint {
        return Decision::NoAgent;
    }
    match host_key {
        Some(k) if is_remembered(remembered, k) => Decision::Allowed,
        _ => Decision::Ask,
    }
}

/// Build an HMAC-keyed record allowing agent forwarding for `fingerprint`.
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

fn raw_parts(r: &str) -> Option<(&str, &str, &str)> {
    let mut it = r.splitn(3, ' ');
    let t = it.next()?.strip_prefix(RECORD_PREFIX)?;
    let fp = it.next()?;
    let label = it.next().unwrap_or("").trim();
    fp.starts_with("SHA256:").then_some((t, fp, label))
}

/// Verify and parse a record under this profile's `TrustKey` (constant-time tag compare).
pub fn parse_record<'a>(key: &TrustKey, r: &'a str) -> Option<(&'a str, &'a str)> {
    let (t, fp, label) = raw_parts(r)?;
    let want = tag(key, fp, label);
    let same = t.len() == want.len()
        && t.bytes()
            .zip(want.bytes())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0;
    same.then_some((fp, label))
}

/// Check whether `fingerprint` is in the already-verified `records` list.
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

/// Verified remembered records in `s` under `key`.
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

/// Store a new host-key-bound record (replacing any existing record for the same host key).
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

// ---------------------------------------------------------------- consent prompt queue

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// Previously remembered for this host key; no dialog was shown.
    Remembered,
    /// Allow agent forwarding for this session only.
    AllowOnce,
    /// Allow and remember for this host key.
    RememberForHost,
    /// Connect the shell without agent forwarding.
    SkipForwarding,
    /// Cancel the connection.
    Cancel,
}

pub fn remembers(a: Answer) -> bool {
    a == Answer::RememberForHost
}

pub fn allow_writes(a: Answer, request_gone: bool) -> bool {
    remembers(a) && !request_gone
}

#[derive(Clone)]
pub struct AskReply(
    std::sync::Arc<std::sync::Mutex<Option<futures::channel::oneshot::Sender<Answer>>>>,
);

impl AskReply {
    pub fn new(tx: futures::channel::oneshot::Sender<Answer>) -> AskReply {
        AskReply(std::sync::Arc::new(std::sync::Mutex::new(Some(tx))))
    }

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

    pub fn is_gone(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_none_or(|tx| tx.is_canceled())
    }
}

#[derive(Clone)]
pub struct AskRequest {
    pub key: String,
    pub title: String,
    pub label: String,
    pub endpoint: String,
    pub reply: AskReply,
}

/// Trait abstracting connection-level stop for unit tests and `SshConnection`.
pub trait StopAgentForwarding {
    fn stop_agent_forwarding(&self);
    fn agent_forward_status(&self) -> Option<AgentForwardStatus> {
        None
    }
}

impl StopAgentForwarding for nekoterm_core::ssh::SshConnection {
    fn stop_agent_forwarding(&self) {
        self.stop_agent_forward();
    }

    fn agent_forward_status(&self) -> Option<AgentForwardStatus> {
        Some(self.agent_forward_status())
    }
}

/// Stop agent forwarding on `conn` when a session ends. Returns whether a connection was halted.
pub fn stop_on_end<T: StopAgentForwarding + ?Sized>(conn: Option<&std::sync::Weak<T>>) -> bool {
    match conn.and_then(std::sync::Weak::upgrade) {
        Some(c) => {
            c.stop_agent_forwarding();
            true
        }
        None => false,
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Pending<'a> {
    pub key: &'a str,
    pub gone: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Idle,
    Drop(usize),
    Remembered(usize),
    Show(usize),
    Wait,
}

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

// ---------------------------------------------------------------- pane chip & popover

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Off,
    NoAgent,
    AllowOnce,
    Remembered,
    RememberForHost,
    Skipped,
}

impl Outcome {
    pub fn is_forwarding(self) -> bool {
        matches!(
            self,
            Outcome::AllowOnce | Outcome::Remembered | Outcome::RememberForHost
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PaneAgentFwd {
    pub plan: Plan,
    pub endpoint: Option<String>,
    pub no_agent_reason: Option<String>,
    pub outcome: Outcome,
    pub status: Option<AgentForwardStatus>,
}

impl PaneAgentFwd {
    pub fn new(plan: Plan) -> PaneAgentFwd {
        PaneAgentFwd {
            plan,
            endpoint: None,
            no_agent_reason: None,
            outcome: Outcome::Off,
            status: None,
        }
    }

    /// Show the chip while the bookmark enabled agent forwarding (or it is active/stopped/skipped).
    pub fn shows_chip(&self) -> bool {
        self.plan.enabled
    }

    /// Chip label and whether it uses the attention colour (active agent forwarding).
    pub fn chip(&self) -> (String, bool) {
        if !self.plan.enabled {
            return (String::new(), false);
        }
        let text = match self.outcome {
            Outcome::Off => String::new(),
            Outcome::NoAgent => "Agent off: no agent".to_string(),
            Outcome::Skipped => "Agent skipped".to_string(),
            Outcome::AllowOnce | Outcome::Remembered | Outcome::RememberForHost => {
                match self.status.as_ref().map(|s| s.state) {
                    Some(AgentForwardState::RefusedByServer) => {
                        "Agent refused by the host".to_string()
                    }
                    Some(AgentForwardState::Unavailable) => "Agent unavailable".to_string(),
                    Some(AgentForwardState::Stopped) => "Agent stopped".to_string(),
                    Some(AgentForwardState::Off) => "Agent off".to_string(),
                    _ => match self
                        .status
                        .as_ref()
                        .map(|s| s.open_channels)
                        .filter(|n| *n > 0)
                    {
                        Some(n) => format!("Agent · {}", channels_text(n)),
                        None => "Agent".to_string(),
                    },
                }
            }
        };
        let attention = self.outcome.is_forwarding()
            && !matches!(
                self.status.as_ref().map(|s| s.state),
                Some(
                    AgentForwardState::Stopped
                        | AgentForwardState::RefusedByServer
                        | AgentForwardState::Unavailable
                        | AgentForwardState::Off
                )
            );
        (text, attention)
    }

    /// Plain-text popover lines (sanitized by the caller's display helper).
    pub fn popover_lines(&self) -> Vec<String> {
        let mut v = Vec::new();
        let setting = if self.plan.enabled { "on" } else { "off" };
        v.push(format!(
            "Setting: {setting}, from {}.",
            self.plan.source.text()
        ));
        match self.outcome {
            Outcome::NoAgent => {
                let why = self
                    .no_agent_reason
                    .as_deref()
                    .unwrap_or("no local SSH agent is available");
                v.push(format!(
                    "Not forwarded: {why}. The session connected without agent forwarding."
                ));
                return v;
            }
            Outcome::Skipped => {
                v.push(
                    "Skipped for this session: you chose to connect without agent forwarding."
                        .into(),
                );
                return v;
            }
            Outcome::Remembered => {
                v.push("Allowed: you allowed this host key before.".into());
            }
            Outcome::RememberForHost => {
                v.push("Allowed: you allowed and remembered it for this host key.".into());
            }
            Outcome::AllowOnce => {
                v.push("Allowed for this session only.".into());
            }
            Outcome::Off => {}
        }
        let ep = self
            .status
            .as_ref()
            .and_then(|s| s.endpoint.as_deref())
            .or(self.endpoint.as_deref());
        match ep {
            Some(e) => v.push(format!("Local agent endpoint: {e}.")),
            None => v.push("Local agent endpoint: none.".into()),
        }
        if let Some(s) = &self.status {
            v.push(format!(
                "Agent channels: {} open now, {} in total.",
                s.open_channels, s.total_channels
            ));
            if let Some(l) = refusal_line(s.refused_channels, s.last_refusal.as_deref()) {
                v.push(format!("Refused requests: {l}"));
            } else if let Some(r) = s
                .last_refusal
                .as_deref()
                .filter(|_| s.state == AgentForwardState::Unavailable)
            {
                v.push(format!("Notice: {r}."));
            }
            match s.state {
                AgentForwardState::RefusedByServer => v.push(
                    "The host refused SSH agent forwarding (AllowAgentForwarding may be off in its sshd_config). The session runs without it."
                        .into(),
                ),
                AgentForwardState::Stopped => v.push(
                    "Agent forwarding was stopped for this session. Reconnect to use it again."
                        .into(),
                ),
                _ => {}
            }
        }
        v.push(
            "What it lets the host do: programs (and root) there can sign with every key in your local SSH agent while this session is active."
                .into(),
        );
        v
    }

    pub fn can_stop(&self) -> bool {
        self.outcome.is_forwarding()
            && self.status.as_ref().is_some_and(|s| {
                (s.enabled
                    && !matches!(
                        s.state,
                        AgentForwardState::Stopped
                            | AgentForwardState::RefusedByServer
                            | AgentForwardState::Unavailable
                            | AgentForwardState::Off
                    ))
                    || s.open_channels > 0
            })
    }
}

pub fn channels_text(n: usize) -> String {
    if n == 1 {
        "1 channel".to_string()
    } else {
        format!("{n} channels")
    }
}

pub fn refusal_line(count: u64, last: Option<&str>) -> Option<String> {
    if count == 0 {
        return None;
    }
    Some(match last {
        Some(r) => format!("{count} refused. Last: {r}."),
        None => format!("{count} refused."),
    })
}

/// Folds bursts of agent-forwarding status events into at most one UI snapshot per `every`.
#[derive(Debug)]
pub struct Throttle {
    every: Duration,
    last: Option<Instant>,
}

impl Throttle {
    pub fn new(every: Duration) -> Throttle {
        Throttle { every, last: None }
    }

    pub fn wait(&mut self, now: Instant) -> Duration {
        let wait = match self.last {
            Some(t) => (t + self.every).saturating_duration_since(now),
            None => Duration::ZERO,
        };
        self.last = Some(now + wait);
        wait
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const K1: &str = "SHA256:aaaaaaaa";
    const K2: &str = "SHA256:bbbbbbbb";

    #[test]
    fn decision_table_respects_off_endpoint_and_host_key() {
        let key = TrustKey::ephemeral();
        let ok = vec![record(&key, K1, "web")];
        let none: Vec<String> = Vec::new();

        for has_ep in [true, false] {
            assert_eq!(decide(false, has_ep, &ok, Some(K1)), Decision::Off);
        }
        assert_eq!(decide(true, false, &ok, Some(K1)), Decision::NoAgent);
        assert_eq!(decide(true, true, &none, Some(K1)), Decision::Ask);
        assert_eq!(decide(true, true, &ok, Some(K1)), Decision::Allowed);
        // Host key change invalidates trust and asks again.
        assert_eq!(decide(true, true, &ok, Some(K2)), Decision::Ask);
        assert_eq!(decide(true, true, &ok, None), Decision::Ask);
        assert_eq!(decide(true, true, &ok, Some("")), Decision::Ask);
    }

    #[test]
    fn remembered_hosts_are_hmac_keyed_and_revocable() {
        let key = TrustKey::ephemeral();
        let other = TrustKey::ephemeral();
        let mut s = AppSettings::default();

        let rec = record(&key, K1, "prod.example:22");
        assert!(remember(&mut s, &rec));
        assert!(!remember(&mut s, &rec), "duplicate identical record");
        assert!(is_remembered(&records(&s, &key), K1));
        assert!(
            records(&s, &other).is_empty(),
            "record from another profile key must not verify"
        );

        // Tampered or forged records are ignored.
        s.extra.insert(
            SETTING_KEY.into(),
            serde_json::json!([
                format!("a1:{} {K1} prod", "0".repeat(64)),
                rec.replace(K1, K2),
                rec.replace("prod.example:22", "evil.example:22"),
                "plain SHA256:aaaa"
            ]),
        );
        assert!(records(&s, &key).is_empty());

        // Real record + revoke.
        assert!(remember(&mut s, &rec));
        assert!(remember(&mut s, &record(&key, K2, "db")));
        assert_eq!(records(&s, &key).len(), 2);
        assert!(revoke(&mut s, K1));
        assert!(!is_remembered(&records(&s, &key), K1));
        assert!(is_remembered(&records(&s, &key), K2));
        assert!(revoke(&mut s, K2));
        assert!(!s.extra.contains_key(SETTING_KEY));
    }

    #[test]
    fn remembered_hosts_are_never_exported() {
        assert!(!nekoterm_store::settings::PORTABLE_SETTINGS.contains(&SETTING_KEY));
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

    #[test]
    fn allow_once_and_skip_and_cancel_never_remember() {
        assert!(remembers(Answer::RememberForHost));
        for a in [
            Answer::AllowOnce,
            Answer::SkipForwarding,
            Answer::Cancel,
            Answer::Remembered,
        ] {
            assert!(!remembers(a), "{a:?}");
        }
        assert!(allow_writes(Answer::RememberForHost, false));
        assert!(!allow_writes(Answer::RememberForHost, true));
    }

    #[test]
    fn session_end_stops_agent_forwarding_on_connection() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Fake(AtomicUsize);
        impl StopAgentForwarding for Fake {
            fn stop_agent_forwarding(&self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let conn = Arc::new(Fake(AtomicUsize::new(0)));
        let weak = Arc::downgrade(&conn);
        assert!(stop_on_end(Some(&weak)));
        assert_eq!(conn.0.load(Ordering::SeqCst), 1);
        assert!(!stop_on_end::<Fake>(None));
        drop(conn);
        assert!(!stop_on_end(Some(&weak)));
    }

    #[test]
    fn chip_and_popover_show_sanitized_endpoint_channels_and_refusals() {
        let mut p = PaneAgentFwd::new(Plan::for_bookmark(true));
        p.endpoint = Some("\"/tmp/agent.sock\"".into());
        p.outcome = Outcome::AllowOnce;
        p.status = Some(AgentForwardStatus {
            state: AgentForwardState::Active,
            enabled: true,
            open_channels: 2,
            total_channels: 5,
            refused_channels: 3,
            last_refusal: Some("more than 16 agent forwarding channels are open".into()),
            endpoint: Some("\"/tmp/agent.sock\"".into()),
            bytes_to_agent: 0,
            bytes_from_agent: 0,
        });
        assert_eq!(p.chip(), ("Agent · 2 channels".into(), true));
        assert!(p.can_stop());
        let lines = p.popover_lines();
        assert!(lines.iter().any(|l| l.contains("/tmp/agent.sock")));
        assert!(lines.iter().any(|l| l.contains("2 open now, 5 in total")));
        assert!(lines.iter().any(|l| l.contains("3 refused. Last:")));

        p.status.as_mut().unwrap().state = AgentForwardState::Stopped;
        p.status.as_mut().unwrap().enabled = false;
        p.status.as_mut().unwrap().open_channels = 0;
        assert_eq!(p.chip(), ("Agent stopped".into(), false));
        assert!(!p.can_stop());
    }

    #[test]
    fn refused_by_server_prints_refusal_sentence_once_without_duplicate_notice() {
        let mut p = PaneAgentFwd::new(Plan::for_bookmark(true));
        p.endpoint = Some("\"/tmp/agent.sock\"".into());
        p.outcome = Outcome::AllowOnce;
        p.status = Some(AgentForwardStatus {
            state: AgentForwardState::RefusedByServer,
            enabled: true,
            open_channels: 0,
            total_channels: 0,
            refused_channels: 0,
            last_refusal: Some(
                "the host refused SSH agent forwarding (AllowAgentForwarding may be off in its sshd_config)".into(),
            ),
            endpoint: Some("\"/tmp/agent.sock\"".into()),
            bytes_to_agent: 0,
            bytes_from_agent: 0,
        });
        let lines = p.popover_lines();
        assert!(
            !lines.iter().any(|l| l.starts_with("Notice:")),
            "RefusedByServer must not print a duplicate Notice line: {lines:?}"
        );
        let refusal_mentions = lines
            .iter()
            .filter(|l| l.contains("AllowAgentForwarding"))
            .count();
        assert_eq!(refusal_mentions, 1, "{lines:?}");
    }
}
