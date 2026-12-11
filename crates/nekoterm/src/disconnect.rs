//! The disconnect banner, as plain data: why a remote session is down (in plain words), which
//! letter does what, and the values of the "edit and retry" form. No window, no gpui: every rule
//! here is unit tested. `banner.rs` draws it; `ssh_view.rs` and `streams/view.rs` own the state.
//!
//! The banner has no state of its own that can go stale: it exists exactly while the view's
//! session state says "down" ([`letters_active`] and the views' `down()`), and the edit form is
//! dropped by the same step that starts a new connection attempt.

use crate::confirm::{GateButton, QuietGate};
use crate::session::SessionEnd;
use nekoterm_core::ssh::SshError;
use nekoterm_core::stream::Fault;
use std::time::{Duration, Instant};

/// Which kind of tab a banner belongs to (the same fault means different things on a serial line).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    Ssh,
    Telnet,
    Serial,
}

/// How the banner is coloured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    /// Something went wrong: the error colour.
    Failure,
    /// A normal end (the server closed the connection, the remote program ended): a calmer colour.
    Calm,
}

/// Why a remote session is down.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reason {
    AuthRejected,
    KeyUnusable,
    AgentProblem,
    HostNotFound,
    Refused,
    TimedOut,
    Unreachable,
    HostKeyChanged,
    HostKeyRefused,
    HostKeyRevoked,
    NoCommonAlgorithm,
    ProxyFailed,
    /// A jump host failed (zero based hop) for this reason.
    JumpHost {
        hop: usize,
        why: Box<Reason>,
    },
    ServerRefusedSession,
    /// The server (or the other end) closed the connection in the normal way.
    ServerClosed,
    /// An established connection broke; the text is the system's or server's and is untrusted.
    ConnectionLost(String),
    SerialUnplugged,
    SerialNotFound,
    SerialBusy,
    RdpNlaRequired,
    /// The RDP server shows another certificate than the one pinned for it; nothing was sent.
    /// Both are NekoTerm-made fingerprints (`SHA256:...`).
    RdpCertChanged {
        old: String,
        new: String,
    },
    /// The remote program ended; the text says how (exit status, signal), made by NekoTerm.
    ProgramEnded(String),
    /// The user cancelled the attempt.
    Cancelled,
    /// A failure NekoTerm has no plain words for; the text is untrusted.
    Other(String),
}

/// What the banner shows for a reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
    pub headline: String,
    /// Technical text under the headline (sanitised; it came from the system or the server).
    pub detail: Option<String>,
    pub tone: Tone,
}

impl Reason {
    pub fn tone(&self) -> Tone {
        match self {
            Reason::ServerClosed | Reason::ProgramEnded(_) | Reason::Cancelled => Tone::Calm,
            Reason::JumpHost { why, .. } => why.tone(),
            _ => Tone::Failure,
        }
    }

    /// The reason in plain words, without the detail.
    pub fn headline(&self) -> String {
        match self {
            Reason::AuthRejected => "Wrong password or key not accepted".into(),
            Reason::KeyUnusable => {
                "The private key could not be used (wrong passphrase or unsupported key)".into()
            }
            Reason::AgentProblem => "The SSH agent could not be used".into(),
            Reason::HostNotFound => "Host not found".into(),
            Reason::Refused => "Connection refused".into(),
            Reason::TimedOut => "Timed out".into(),
            Reason::Unreachable => "The host cannot be reached (no route or the network is down)".into(),
            Reason::HostKeyChanged => {
                "Host key changed. The server is not the one you connected to before; NekoTerm did not connect"
                    .into()
            }
            Reason::HostKeyRefused => "The host key was not accepted".into(),
            Reason::HostKeyRevoked => "The host key is marked as revoked".into(),
            Reason::NoCommonAlgorithm => {
                "No encryption method in common with the server (an old server may need legacy algorithms)"
                    .into()
            }
            Reason::ProxyFailed => "The proxy could not connect".into(),
            Reason::JumpHost { hop, why } => {
                format!("Jump host {}: {}", hop + 1, why.headline())
            }
            Reason::ServerRefusedSession => "The server refused to open a session".into(),
            Reason::ServerClosed => "The server closed the connection".into(),
            Reason::ConnectionLost(_) => "The connection was lost".into(),
            Reason::SerialUnplugged => "Serial port unplugged".into(),
            Reason::SerialNotFound => "Serial port not found".into(),
            Reason::SerialBusy => "The serial port is in use or access was denied".into(),
            Reason::RdpNlaRequired => {
                "The host requires CredSSP/NLA authentication (switch RDP Security from TLS-only to Auto or NLA-only)"
                    .into()
            }
            Reason::RdpCertChanged { old, new } => format!(
                "The RDP server's certificate changed since you trusted it. NekoTerm did not connect and no password was sent (the user name goes out in the connection request, before TLS). Pinned: {old}. Now presented: {new}. Trust it only if you know the server was reinstalled or its certificate renewed"
            ),
            // The text can carry a signal name the server chose: sanitised, and said to be its word.
            Reason::ProgramEnded(how) => format!(
                "The remote program ended ({}, as reported by the server)",
                crate::ui::display::message_text(how)
            ),
            Reason::Cancelled => "Cancelled".into(),
            Reason::Other(_) => "The connection failed".into(),
        }
    }

    /// Untrusted technical text worth showing under the headline.
    fn detail(&self) -> Option<String> {
        let raw = match self {
            Reason::ConnectionLost(t) | Reason::Other(t) => t,
            Reason::JumpHost { why, .. } => return why.detail(),
            _ => return None,
        };
        let clean = crate::ui::display::message_text(raw);
        (!clean.is_empty()).then_some(clean)
    }

    pub fn shown(&self) -> Shown {
        Shown {
            headline: self.headline(),
            detail: self.detail(),
            tone: self.tone(),
        }
    }

    /// The reason of an SSH error, from its type.
    pub fn from_ssh(e: &SshError) -> Reason {
        match e {
            SshError::HostUnreachable { fault, reason, .. } => match fault {
                Fault::NameNotResolved => Reason::HostNotFound,
                Fault::Refused => Reason::Refused,
                Fault::TimedOut => Reason::TimedOut,
                Fault::NetworkUnreachable => Reason::Unreachable,
                _ => Reason::Other(reason.clone()),
            },
            SshError::Timeout { .. } => Reason::TimedOut,
            SshError::HostKeyRejected { .. } => Reason::HostKeyRefused,
            SshError::HostKeyChanged { .. } => Reason::HostKeyChanged,
            SshError::HostKeyRevoked { .. } => Reason::HostKeyRevoked,
            SshError::AuthFailed { .. } => Reason::AuthRejected,
            SshError::Cancelled => Reason::Cancelled,
            SshError::KeyLoad { .. } => Reason::KeyUnusable,
            SshError::Agent(_) => Reason::AgentProblem,
            SshError::NoCommonAlgorithm { .. } => Reason::NoCommonAlgorithm,
            SshError::Proxy(_) => Reason::ProxyFailed,
            SshError::Jump { hop, source, .. } => Reason::JumpHost {
                hop: *hop,
                why: Box::new(Reason::from_ssh(source)),
            },
            SshError::Channel(_) => Reason::ServerRefusedSession,
            SshError::ConnectionLost(m) => Reason::ConnectionLost(m.clone()),
            other => Reason::Other(other.to_string()),
        }
    }

    /// The reason a session that ran (or tried to) ended with. `connected`: it was up before the
    /// end (a failure before that is a failed connection, not a lost one).
    pub fn from_end(transport: Transport, end: &SessionEnd, connected: bool) -> Reason {
        match end {
            SessionEnd::Exited(_) | SessionEnd::Signaled(_) | SessionEnd::Terminated(_) => {
                Reason::ProgramEnded(end.describe())
            }
            SessionEnd::ClosedLocally => Reason::Cancelled,
            SessionEnd::ClosedByRemote if transport == Transport::Serial => Reason::SerialUnplugged,
            SessionEnd::ClosedByRemote => Reason::ServerClosed,
            SessionEnd::Lost(why) => Reason::ConnectionLost(why.clone()),
            SessionEnd::Failed(why) => Reason::Other(why.clone()),
            SessionEnd::Faulted { fault, why } => {
                Reason::from_fault(transport, *fault, connected, why)
            }
        }
    }

    pub fn from_fault(transport: Transport, fault: Fault, connected: bool, why: &str) -> Reason {
        if transport == Transport::Serial {
            return match (fault, connected) {
                (Fault::NotFound, false) => Reason::SerialNotFound,
                (Fault::AccessDenied | Fault::Busy, false) => Reason::SerialBusy,
                (Fault::Dropped | Fault::NotFound, _) | (_, true) => Reason::SerialUnplugged,
                _ => Reason::Other(why.to_string()),
            };
        }
        match fault {
            Fault::NameNotResolved => Reason::HostNotFound,
            Fault::Refused => Reason::Refused,
            Fault::TimedOut => Reason::TimedOut,
            Fault::NetworkUnreachable => Reason::Unreachable,
            Fault::Dropped => Reason::ConnectionLost(why.to_string()),
            _ => Reason::Other(why.to_string()),
        }
    }
}

// ------------------------------------------------------------------- letters

/// What a banner letter does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Reconnect,
    Edit,
    Close,
}

impl Action {
    pub const ALL: [Action; 3] = [Action::Reconnect, Action::Edit, Action::Close];

    pub fn letter(self) -> char {
        match self {
            Action::Reconnect => 'R',
            Action::Edit => 'E',
            Action::Close => 'C',
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Action::Reconnect => "Reconnect",
            Action::Edit => "Edit and retry",
            Action::Close => "Close",
        }
    }
}

/// The modifiers of a key press that matter here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mods {
    pub control: bool,
    pub alt: bool,
    pub platform: bool,
}

/// What a key press means to a banner that is up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyOutcome {
    /// Run this action.
    Run(Action),
    /// A letter of the banner pressed by key repeat: swallowed, nothing runs.
    Swallow,
    /// Not the banner's key.
    Pass,
}

/// Does this key press reconnect a down session the old way, with Enter? Not when held (key repeat),
/// and not with a modifier.
pub fn enter_reconnects(key: &str, shift: bool, mods: Mods, held: bool) -> bool {
    key == "enter" && !shift && !held && !mods.control && !mods.alt && !mods.platform
}

/// Do the letters work? Only while the session is down and the edit form is not open (the form's
/// fields take every key then). A session that is connecting, authenticating or live never has
/// them: no key is taken from a live session, and a reconnect in progress cannot be started twice.
pub fn letters_active(down: bool, form_open: bool, reconnecting: bool) -> bool {
    down && !form_open && !reconnecting
}

/// How long the letters stay inert after a reconnect was asked for through the root (which loads
/// secrets and may wait for an unlock) when nothing starts the attempt: a cancelled unlock gives the
/// banner back after this.
pub const RECONNECT_WAIT: Duration = Duration::from_secs(10);

/// Is a reconnect asked for at `asked` still being waited for at `now`? The mark is also dropped
/// by the view when a new attempt starts, so this only has to bound a request that never arrives.
pub fn reconnect_pending(asked: Option<Instant>, now: Instant) -> bool {
    asked.is_some_and(|t| now.saturating_duration_since(t) < RECONNECT_WAIT)
}

/// How long the "too soon" note stays.
const NOTE_FOR: Duration = Duration::from_millis(1500);

/// The quiet rule for the letters (and Enter): a letter counts only when the banner has been up for
/// [`crate::confirm::QUIET_PERIOD`] and no key arrived in that time, so "cd" or "clear" typed as
/// the link dropped cannot close the pane or open the form. The same gate the host-key question
/// uses ([`crate::confirm::QuietGate`]); a too-soon letter shows a note instead.
pub struct LetterGate {
    /// When the banner came up, then when the last key arrived.
    last: Instant,
    note_until: Option<Instant>,
}

impl LetterGate {
    /// The banner came up at `opened`.
    pub fn new(opened: Instant) -> LetterGate {
        LetterGate {
            last: opened,
            note_until: None,
        }
    }

    /// A key arrived at `now` (any key, key repeat included). Does it count as a deliberate press?
    pub fn press(&mut self, now: Instant) -> bool {
        // Each press is judged on its own: a fresh gate whose last key is the one before this.
        let ok = QuietGate::new(true, self.last).allows(GateButton::Confirm, now);
        self.last = now.max(self.last);
        if !ok {
            self.note_until = Some(now + NOTE_FOR);
        }
        ok
    }

    /// The banner is shown again at `now` (moved into the window's dialog, or back from "not
    /// now"): the quiet period counts from here, as for a banner that just came up.
    pub fn restart(&mut self, now: Instant) {
        self.last = now.max(self.last);
        self.note_until = None;
    }

    /// Show the "wait a moment" note at `now`?
    pub fn note_visible(&self, now: Instant) -> bool {
        self.note_until.is_some_and(|t| now < t)
    }
}

/// The note shown for a too-soon letter.
pub const TOO_SOON: &str = "Wait a moment: a letter counts only after a second without typing, so a command you were typing does not act on this banner.";

/// The echo of the key that opened the form: the character event that follows a key press can land
/// in the focused field. True when `current` is `initial` with only `opener` inserted (any case),
/// shortly after opening; the form then puts `initial` back.
pub fn opening_key_echo(initial: &str, current: &str, opener: char) -> bool {
    let n = initial.chars().count();
    if current.chars().count() != n + 1 {
        return false;
    }
    let chars: Vec<char> = current.chars().collect();
    (0..=n).any(|i| {
        chars[i].eq_ignore_ascii_case(&opener)
            && chars[..i]
                .iter()
                .chain(&chars[i + 1..])
                .copied()
                .eq(initial.chars())
    })
}

/// `host:port`, or the device, as the Reconnect button names it.
pub fn target_label(host: &str, port: u16) -> String {
    if port == 0 {
        crate::ui::display::message_text(host)
    } else {
        format!("{}:{port}", crate::ui::display::message_text(host))
    }
}

/// Map a key press (the key name as the UI reports it, lower case) to what the banner does with it.
/// Shift is accepted (caps lock, a held shift); Ctrl, Alt and the platform key never are, so every
/// shortcut keeps working. `held`: the press is key repeat.
pub fn key_outcome(key: &str, mods: Mods, held: bool) -> KeyOutcome {
    if mods.control || mods.alt || mods.platform {
        return KeyOutcome::Pass;
    }
    let action = match key {
        "r" => Action::Reconnect,
        "e" => Action::Edit,
        "c" => Action::Close,
        _ => return KeyOutcome::Pass,
    };
    if held {
        KeyOutcome::Swallow
    } else {
        KeyOutcome::Run(action)
    }
}

// ----------------------------------------------------------------- edit form

/// What the form edits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormKind {
    /// Host, port and user name.
    Ssh,
    /// Host and port, and the login user name when the tab has a login automation.
    Telnet { has_user: bool },
    /// The device name.
    Serial,
    /// RDP host, port and user name.
    Rdp,
    /// VNC host and port.
    Vnc,
}

impl FormKind {
    pub fn labels(self) -> &'static [&'static str] {
        match self {
            FormKind::Ssh | FormKind::Rdp => &["Host", "Port", "User"],
            FormKind::Telnet { has_user: true } => &["Host", "Port", "User"],
            FormKind::Telnet { has_user: false } | FormKind::Vnc => &["Host", "Port"],
            FormKind::Serial => &["Device"],
        }
    }
}

/// A validated edit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub host: String,
    pub port: u16,
    pub user: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormError {
    HostEmpty,
    HostInvalid,
    PortInvalid,
    UserEmpty,
    UserInvalid,
}

impl FormError {
    pub fn message(self) -> &'static str {
        match self {
            FormError::HostEmpty => "Enter a host.",
            FormError::HostInvalid => "The host must not contain spaces, control characters or @.",
            FormError::PortInvalid => "The port is a number from 1 to 65535.",
            FormError::UserEmpty => "Enter a user name.",
            FormError::UserInvalid => {
                "The user name must not contain spaces, control characters or @."
            }
        }
    }
}

fn plain(s: &str) -> bool {
    // A leading dash would be read as an option by a ProxyCommand given the host (%h) or user (%r).
    !s.starts_with('-')
        && !s
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '@')
}

/// Check the values typed in the form. `values` are in the order of [`FormKind::labels`]; a missing
/// value is empty. SSH needs a user name; telnet's is optional (empty: the login automation has none).
pub fn validate(kind: FormKind, values: &[String]) -> Result<Target, FormError> {
    let v = |i: usize| values.get(i).map_or("", |s| s.trim());
    if kind == FormKind::Serial {
        let dev = v(0);
        if dev.is_empty() {
            return Err(FormError::HostEmpty);
        }
        if dev.len() > 4096 || dev.starts_with('-') || dev.chars().any(char::is_control) {
            return Err(FormError::HostInvalid);
        }
        return Ok(Target {
            host: dev.into(),
            port: 0,
            user: String::new(),
        });
    }
    let host = v(0);
    if host.is_empty() {
        return Err(FormError::HostEmpty);
    }
    if host.len() > 253 || !plain(host) {
        return Err(FormError::HostInvalid);
    }
    let port = match v(1).parse::<u16>() {
        Ok(p) if p != 0 => p,
        _ => return Err(FormError::PortInvalid),
    };
    let user = v(2);
    let wants_user = matches!(kind, FormKind::Ssh);
    if wants_user && user.is_empty() {
        return Err(FormError::UserEmpty);
    }
    if !matches!(kind, FormKind::Vnc) && (user.len() > 128 || !plain(user)) {
        return Err(FormError::UserInvalid);
    }
    Ok(Target {
        host: host.into(),
        port,
        user: if matches!(kind, FormKind::Vnc) {
            String::new()
        } else {
            user.into()
        },
    })
}

/// The hint under the form: what an edit does and does not change.
pub fn form_hint(has_bookmark: bool, private: bool) -> &'static str {
    // What an edited retry keeps: the keys and the route. Everything else of the bookmark is dropped.
    match (has_bookmark, private) {
        (true, _) => {
            "Enter retries in this tab. Uses the same keys and route; nothing else from the bookmark (no saved password, startup command, forwards or X11). The bookmark is not changed. R retries this edited target. Esc goes back."
        }
        (false, true) => {
            "Enter retries in this tab. Uses the same keys and route; nothing else is carried over. Nothing is saved for a private tab. R retries this edited target. Esc goes back."
        }
        (false, false) => {
            "Enter retries in this tab. Uses the same keys and route; nothing else is carried over. R retries this edited target. Esc goes back."
        }
    }
}

/// The hint under the Remote Desktop form: what an edited retry keeps and drops.
pub fn form_hint_rdp(has_bookmark: bool, private: bool) -> &'static str {
    match (has_bookmark, private) {
        (true, _) => {
            "Enter retries in this tab. Keeps the security, clipboard and resize choices. The domain is the one the user field shows. The same host and port also keep an accepted self-signed certificate and a password typed in this tab; a new host or port drops those and sets Bidirectional clipboard to Manual. No saved password. The bookmark is not changed. R retries this edited target. Esc goes back."
        }
        (false, true) => {
            "Enter retries in this tab. Keeps the security, clipboard and resize choices. The domain is the one the user field shows. The same host and port also keep an accepted self-signed certificate and a password typed in this tab; a new host or port drops those and sets Bidirectional clipboard to Manual. Nothing is saved for a private tab. R retries this edited target. Esc goes back."
        }
        (false, false) => {
            "Enter retries in this tab. Keeps the security, clipboard and resize choices. The domain is the one the user field shows. The same host and port also keep an accepted self-signed certificate and a password typed in this tab; a new host or port drops those and sets Bidirectional clipboard to Manual. R retries this edited target. Esc goes back."
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    fn ssh_fail(fault: Fault) -> SshError {
        SshError::HostUnreachable {
            host: "h".into(),
            port: 22,
            reason: "os text".into(),
            fault,
        }
    }

    #[test]
    fn ssh_errors_map_by_type() {
        let r = |e: SshError| Reason::from_ssh(&e).headline();
        assert_eq!(r(ssh_fail(Fault::NameNotResolved)), "Host not found");
        assert_eq!(r(ssh_fail(Fault::Refused)), "Connection refused");
        assert_eq!(r(ssh_fail(Fault::TimedOut)), "Timed out");
        assert_eq!(r(SshError::Timeout { stage: "handshake" }), "Timed out");
        assert_eq!(
            r(SshError::AuthFailed { tried: vec![] }),
            "Wrong password or key not accepted"
        );
        assert!(
            r(SshError::HostKeyChanged {
                host: "h".into(),
                port: 22,
                fingerprint: "f".into()
            })
            .starts_with("Host key changed")
        );
        assert_eq!(Reason::from_ssh(&SshError::Cancelled).tone(), Tone::Calm);
        assert_eq!(
            Reason::from_ssh(&SshError::AuthFailed { tried: vec![] }).tone(),
            Tone::Failure
        );
    }

    #[test]
    fn a_jump_host_failure_names_the_hop_and_keeps_the_cause() {
        let e = SshError::Jump {
            hop: 1,
            host: "j".into(),
            source: Box::new(ssh_fail(Fault::Refused)),
        };
        assert_eq!(
            Reason::from_ssh(&e).headline(),
            "Jump host 2: Connection refused"
        );
    }

    #[test]
    fn an_unknown_error_is_a_short_line_plus_sanitised_detail() {
        let s =
            Reason::from_ssh(&SshError::Protocol("bad \u{1b}[31mmac\nsecond line".into())).shown();
        assert_eq!(s.headline, "The connection failed");
        let d = s.detail.expect("detail");
        assert!(!d.contains('\u{1b}') && !d.contains('\n'), "{d:?}");
        assert!(d.contains("bad"), "{d:?}");
        assert_eq!(s.tone, Tone::Failure);
        // A known reason shows no detail.
        assert_eq!(Reason::Refused.shown().detail, None);
    }

    #[test]
    fn ends_map_to_reasons_and_tones() {
        let t = Transport::Ssh;
        let r = |e: SessionEnd, c| Reason::from_end(t, &e, c);
        assert_eq!(r(SessionEnd::ClosedByRemote, true), Reason::ServerClosed);
        assert_eq!(Reason::ServerClosed.tone(), Tone::Calm);
        assert_eq!(
            r(SessionEnd::Lost("reset".into()), true).tone(),
            Tone::Failure
        );
        let exited = r(SessionEnd::Exited(3), true);
        assert_eq!(exited.tone(), Tone::Calm);
        assert!(
            exited.headline().contains("status 3"),
            "{}",
            exited.headline()
        );
    }

    #[test]
    fn telnet_faults_map_by_kind() {
        let f = |fault, c| Reason::from_fault(Transport::Telnet, fault, c, "why");
        assert_eq!(f(Fault::NameNotResolved, false), Reason::HostNotFound);
        assert_eq!(f(Fault::Refused, false), Reason::Refused);
        assert_eq!(f(Fault::TimedOut, false), Reason::TimedOut);
        assert_eq!(
            f(Fault::Dropped, true),
            Reason::ConnectionLost("why".into())
        );
        assert_eq!(f(Fault::Other, false), Reason::Other("why".into()));
    }

    #[test]
    fn serial_faults_say_unplugged_once_the_port_was_open() {
        let f = |fault, c| Reason::from_fault(Transport::Serial, fault, c, "why");
        assert_eq!(f(Fault::Dropped, true), Reason::SerialUnplugged);
        assert_eq!(f(Fault::Other, true), Reason::SerialUnplugged);
        assert_eq!(f(Fault::NotFound, false), Reason::SerialNotFound);
        assert_eq!(f(Fault::AccessDenied, false), Reason::SerialBusy);
        assert_eq!(f(Fault::Busy, false), Reason::SerialBusy);
        assert_eq!(f(Fault::Other, false), Reason::Other("why".into()));
        assert_eq!(
            Reason::from_end(Transport::Serial, &SessionEnd::ClosedByRemote, true),
            Reason::SerialUnplugged
        );
    }

    #[test]
    fn the_core_classifies_the_real_io_error() {
        let e = io::Error::new(io::ErrorKind::ConnectionRefused, "x");
        let end = SessionEnd::Faulted {
            fault: Fault::of(&e),
            why: e.to_string(),
        };
        assert_eq!(
            Reason::from_end(Transport::Telnet, &end, false),
            Reason::Refused
        );
    }

    #[test]
    fn letters_work_only_while_down_and_not_while_editing() {
        assert!(letters_active(true, false, false));
        assert!(
            !letters_active(false, false, false),
            "a live or connecting session keeps every key"
        );
        assert!(
            !letters_active(true, true, false),
            "the form's fields take the keys"
        );
    }

    #[test]
    fn enter_reconnects_once_per_press_and_never_with_a_modifier() {
        let none = Mods::default();
        assert!(enter_reconnects("enter", false, none, false));
        assert!(!enter_reconnects("enter", false, none, true), "key repeat");
        assert!(!enter_reconnects("enter", true, none, false));
        assert!(!enter_reconnects(
            "enter",
            false,
            Mods {
                control: true,
                ..none
            },
            false
        ));
        assert!(!enter_reconnects("r", false, none, false));
    }

    #[test]
    fn plain_letters_run_actions_and_repeat_or_modifiers_do_not() {
        let none = Mods::default();
        assert_eq!(
            key_outcome("r", none, false),
            KeyOutcome::Run(Action::Reconnect)
        );
        assert_eq!(key_outcome("e", none, false), KeyOutcome::Run(Action::Edit));
        assert_eq!(
            key_outcome("c", none, false),
            KeyOutcome::Run(Action::Close)
        );
        assert_eq!(
            key_outcome("r", none, true),
            KeyOutcome::Swallow,
            "key repeat"
        );
        assert_eq!(key_outcome("x", none, false), KeyOutcome::Pass);
        for m in [
            Mods {
                control: true,
                ..none
            },
            Mods { alt: true, ..none },
            Mods {
                platform: true,
                ..none
            },
        ] {
            assert_eq!(key_outcome("c", m, false), KeyOutcome::Pass, "{m:?}");
        }
        for a in Action::ALL {
            assert!(a.letter().is_ascii_uppercase());
        }
    }

    fn vals(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_form_checks_its_values() {
        let ok = validate(FormKind::Ssh, &vals(&[" example.org ", "2222", "root"])).unwrap();
        assert_eq!(ok.host, "example.org");
        assert_eq!(ok.port, 2222);
        assert_eq!(ok.user, "root");
        let e = |v: &[&str]| validate(FormKind::Ssh, &vals(v)).unwrap_err();
        assert_eq!(e(&["", "22", "u"]), FormError::HostEmpty);
        assert_eq!(e(&["a b", "22", "u"]), FormError::HostInvalid);
        assert_eq!(e(&["a@b", "22", "u"]), FormError::HostInvalid);
        assert_eq!(e(&["h", "0", "u"]), FormError::PortInvalid);
        assert_eq!(e(&["h", "70000", "u"]), FormError::PortInvalid);
        assert_eq!(e(&["h", "x", "u"]), FormError::PortInvalid);
        assert_eq!(e(&["h", "22", ""]), FormError::UserEmpty);
        assert_eq!(e(&["h", "22", "a b"]), FormError::UserInvalid);
        // Telnet's user may be empty; serial takes a device only.
        let t = validate(FormKind::Telnet { has_user: true }, &vals(&["h", "23", ""])).unwrap();
        assert_eq!(t.user, "");
        let s = validate(FormKind::Serial, &vals(&["COM3"])).unwrap();
        assert_eq!(s.host, "COM3");
        assert_eq!(
            validate(FormKind::Serial, &vals(&["  "])).unwrap_err(),
            FormError::HostEmpty
        );
    }

    #[test]
    fn a_leading_dash_is_refused_everywhere_it_could_become_an_option() {
        let ssh = |v: &[&str]| validate(FormKind::Ssh, &vals(v));
        assert_eq!(
            ssh(&["-oProxyCommand=x", "22", "u"]),
            Err(FormError::HostInvalid)
        );
        assert_eq!(ssh(&["h", "22", "-l"]), Err(FormError::UserInvalid));
        assert_eq!(
            validate(
                FormKind::Telnet { has_user: true },
                &vals(&["-h", "23", ""])
            ),
            Err(FormError::HostInvalid)
        );
        assert_eq!(
            validate(FormKind::Serial, &vals(&["-dev"])),
            Err(FormError::HostInvalid)
        );
        assert!(ssh(&["a-b.example", "22", "u-v"]).is_ok());
    }

    #[test]
    fn the_program_ended_text_is_sanitised_and_said_to_be_the_servers() {
        let hostile = SessionEnd::Signaled("\u{1b}[31mSEGV\nbad".into());
        let r = Reason::from_end(Transport::Ssh, &hostile, true);
        let h = r.headline();
        assert!(!h.contains('\u{1b}') && !h.contains('\n'), "{h:?}");
        assert!(h.contains("reported by the server"), "{h:?}");
    }

    #[test]
    fn a_letter_right_after_typing_or_a_fresh_banner_does_not_count() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        // Typing as the link drops: every key is within a second of the last.
        let mut g = LetterGate::new(t0);
        assert!(!g.press(ms(100)), "banner just came up");
        assert!(!g.press(ms(300)));
        assert!(g.note_visible(ms(400)));
        assert!(!g.note_visible(ms(3000)));
        // A pause of a second, then a key: it counts.
        let mut g = LetterGate::new(t0);
        assert!(g.press(ms(1500)), "banner up long enough and no key before");
        // But a second key right after the first typed one does not.
        let mut g = LetterGate::new(t0);
        assert!(g.press(ms(2000)));
        assert!(!g.press(ms(2100)), "typing again at once");
    }

    #[test]
    fn a_reconnect_ask_blocks_the_letters_until_it_expires() {
        let t0 = Instant::now();
        assert!(!reconnect_pending(None, t0));
        assert!(reconnect_pending(Some(t0), t0 + Duration::from_secs(1)));
        assert!(!reconnect_pending(Some(t0), t0 + RECONNECT_WAIT));
        assert!(!letters_active(true, false, true));
    }

    #[test]
    fn the_key_that_opened_the_form_is_not_kept_in_the_field() {
        assert!(opening_key_echo("example.org", "example.orge", 'e'));
        assert!(opening_key_echo("example.org", "eexample.org", 'e'));
        assert!(opening_key_echo("host", "hoEst", 'e'));
        assert!(!opening_key_echo("host", "hostx", 'e'));
        assert!(!opening_key_echo("host", "host", 'e'));
        assert!(!opening_key_echo("host", "hostee", 'e'));
    }

    #[test]
    fn the_reconnect_button_names_its_target() {
        assert_eq!(target_label("example.org", 2222), "example.org:2222");
        assert_eq!(target_label("COM3", 0), "COM3");
    }

    #[test]
    fn the_hint_says_the_bookmark_is_not_changed() {
        assert!(form_hint(true, false).contains("bookmark is not changed"));
        assert!(form_hint(true, false).contains("same keys and route"));
        assert!(form_hint(false, true).contains("Nothing is saved"));
        for (b, p) in [(true, false), (false, true), (false, false)] {
            let h = form_hint_rdp(b, p);
            assert!(!h.contains("keys and route"), "{h}");
            assert!(h.contains("self-signed") && h.contains("domain"), "{h}");
        }
    }

    #[test]
    fn the_quiet_rule_starts_again_when_the_banner_is_shown_again() {
        // Review F3: a banner that moves into the window's dialog, or comes back after "not now",
        // is new to the user: a letter right then must not count, however long it was down.
        let t0 = Instant::now();
        let mut g = LetterGate::new(t0);
        let later = t0 + Duration::from_secs(30);
        g.restart(later);
        assert!(
            !g.press(later + Duration::from_millis(100)),
            "too soon after it was shown again"
        );
        assert!(g.press(later + Duration::from_secs(5)));
    }

    #[test]
    fn rdp_nla_required_reason_explains_switching_to_auto_or_nla() {
        let shown = Reason::RdpNlaRequired.shown();
        assert_eq!(shown.tone, Tone::Failure);
        assert_eq!(shown.detail, None);
        assert!(shown.headline.contains("CredSSP/NLA"));
        assert!(shown.headline.contains("Auto"));
        assert!(shown.headline.contains("TLS-only"));
    }
}
