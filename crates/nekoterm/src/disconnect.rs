//! The disconnect banner, as plain data: why a remote session is down (in plain words), which
//! letter does what, and the values of the "edit and retry" form. No window, no gpui: every rule
//! here is unit tested. `banner.rs` draws it; `ssh_view.rs` and `streams/view.rs` own the state.
//!
//! The banner has no state of its own that can go stale: it exists exactly while the view's
//! session state says "down" ([`letters_active`] and the views' `down()`), and the edit form is
//! dropped by the same step that starts a new connection attempt.

use crate::confirm::{GateButton, QuietGate};
use crate::session::SessionEnd;
use nekoterm_core::remote_desktop::CertFault;
use nekoterm_core::ssh::SshError;
use nekoterm_core::stream::Fault;
use std::time::{Duration, Instant};

/// Which kind of tab a banner belongs to (the same fault means different things on a serial line).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    Ssh,
    Telnet,
    Serial,
    Mosh,
    Et,
}

/// How the banner is coloured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    /// Something went wrong: the error colour.
    Failure,
    /// A normal end (the server closed the connection, the remote program ended): a calmer colour.
    Calm,
    /// The server is not provably the one trusted before (a changed or revoked host key, a changed
    /// certificate): the error colour as a fill, a "Security" tag and a heavier edge, so it is told
    /// apart from an ordinary failure by more than its colour.
    Security,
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
    /// The server's host key is not the one on record. The text is the fingerprint of the key it
    /// showed (NekoTerm-made, `SHA256:...`), empty when not known.
    HostKeyChanged(String),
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
    /// A connection attempt that the other end closed before login (a stopped server behind a
    /// port that still answers, a proxy with nothing behind it). It was never up, so it is not
    /// "lost" (scrub 3 A2-6).
    ClosedBeforeLogin,
    SerialUnplugged,
    SerialNotFound,
    SerialBusy,
    RdpNlaRequired,
    /// The RDP server sent a graphics pipeline codec NekoTerm cannot decode (for example H.264).
    /// The primary banner action reconnects this tab with the graphics pipeline disabled.
    RdpGraphicsUnsupported {
        codec: u16,
    },
    /// A remote desktop server did not accept the user name and password.
    PasswordRejected,
    /// The server's TLS certificate has no trusted issuer (a self-made certificate). The
    /// fingerprint is NekoTerm's (`SHA256:...`); `why` is the TLS library's text and is untrusted.
    /// The banner offers to trust exactly this certificate for this tab.
    CertUntrusted {
        fingerprint: String,
        why: String,
    },
    /// The system refused the certificate for a reason trusting cannot fix (expired, made for
    /// another name, revoked, broken). `why` is the TLS library's text.
    CertRefused {
        fault: CertFault,
        why: String,
    },
    /// Setting up a remote desktop connection failed for a reason NekoTerm knows: `headline` is
    /// one of its own sentences (`known_setup_sentence`), `text` the full message under Details.
    SetupFailed {
        headline: &'static str,
        text: String,
    },
    /// The RDP server shows another certificate than the one pinned for it; nothing was sent.
    /// Both are NekoTerm-made fingerprints (`SHA256:...`).
    RdpCertChanged {
        old: String,
        new: String,
    },
    /// The pin stored for this RDP host and port cannot be read (a damaged record or list, an
    /// unreadable store); nothing was sent. The text is NekoTerm-made.
    RdpPinDamaged(String),
    /// The remote program ended; the text says how (exit status, signal), made by NekoTerm.
    ProgramEnded(String),
    /// The user cancelled the attempt.
    Cancelled,
    /// A failure NekoTerm has no plain words for; the text is untrusted.
    Other(String),
    /// A Mosh or Eternal Terminal session: the words are NekoTerm's, `server` is the host's or engine's own text.
    Session {
        headline: String,
        explain: Vec<String>,
        server: Option<String>,
    },
}

/// What the banner shows for a reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
    /// A few words: what happened. The banner's one line.
    pub headline: String,
    /// NekoTerm's own longer explanation, shown only when the user opens Details.
    pub explain: Vec<String>,
    /// Technical text from the system or the server (sanitised), also behind Details.
    pub detail: Option<String>,
    pub tone: Tone,
    /// The first button trusts the server's certificate for this tab instead of just retrying.
    pub accept_cert: bool,
    /// The first button reconnects this tab with the RDP graphics pipeline disabled.
    pub reconnect_without_gfx: bool,
}

/// NekoTerm's own sentence for a setup failure it knows by its message. Messages are matched by
/// their fixed start; a message it does not know (the server's own reason text, for one) gets
/// none and is shown as the server's, under Details, never as the headline.
pub fn known_setup_sentence(msg: &str) -> Option<&'static str> {
    const KNOWN: &[(&str, &str)] = &[
        (
            "the server needs a user name",
            "The server needs a user name. Set it in the bookmark.",
        ),
        (
            "the server does not offer TLS",
            "The server does not offer TLS, which the bookmark asks for.",
        ),
        (
            "a user name and password are not sent without TLS",
            "A login is not sent without TLS.",
        ),
        (
            "the server offers the VNC security types",
            "NekoTerm supports none of the server's VNC security types.",
        ),
        (
            "the server's VeNCrypt offers",
            "The server's VeNCrypt has no sub-type NekoTerm uses.",
        ),
    ];
    KNOWN
        .iter()
        .find(|(start, _)| msg.starts_with(start))
        .map(|(_, s)| *s)
}

/// The longest sentence that is the headline itself; a longer one goes under Details.
const HEADLINE_SENTENCE_MAX: usize = 80;

impl Reason {
    pub fn tone(&self) -> Tone {
        match self {
            Reason::ServerClosed | Reason::ProgramEnded(_) | Reason::Cancelled => Tone::Calm,
            Reason::HostKeyChanged(_)
            | Reason::HostKeyRevoked
            | Reason::RdpCertChanged { .. }
            | Reason::CertUntrusted { .. }
            | Reason::CertRefused { .. } => Tone::Security,
            Reason::JumpHost { why, .. } => why.tone(),
            _ => Tone::Failure,
        }
    }

    /// The reason in a few plain words: the banner's one line. Anything longer is
    /// [`Reason::explain`], behind Details.
    pub fn headline(&self) -> String {
        match self {
            Reason::AuthRejected => "Password or key not accepted".into(),
            Reason::KeyUnusable => "Private key could not be used".into(),
            Reason::AgentProblem => "SSH agent could not be used".into(),
            Reason::HostNotFound => "Host not found".into(),
            Reason::Refused => "Connection refused".into(),
            Reason::TimedOut => "Connection timed out".into(),
            Reason::Unreachable => "Host unreachable".into(),
            Reason::HostKeyChanged(_) => "Host key does not match. Not connected.".into(),
            Reason::HostKeyRefused => "Host key not accepted".into(),
            Reason::HostKeyRevoked => "Host key is revoked. Not connected.".into(),
            Reason::NoCommonAlgorithm => "No shared encryption method".into(),
            Reason::ProxyFailed => "Proxy could not connect".into(),
            Reason::JumpHost { hop, why } => {
                format!("Jump host {}: {}", hop + 1, why.headline())
            }
            Reason::ServerRefusedSession => "Server refused the session".into(),
            Reason::ServerClosed => "Server closed the connection".into(),
            Reason::ConnectionLost(_) => "Connection lost".into(),
            Reason::ClosedBeforeLogin => "Server unreachable: closed before login".into(),
            Reason::SerialUnplugged => "Serial port unplugged".into(),
            Reason::SerialNotFound => "Serial port not found".into(),
            Reason::SerialBusy => "Serial port busy or access denied".into(),
            Reason::RdpNlaRequired => "Server requires NLA sign-in".into(),
            Reason::RdpGraphicsUnsupported { .. } => {
                "This server uses a picture format NekoTerm cannot show".into()
            }
            Reason::PasswordRejected => "Password not accepted".into(),
            Reason::CertUntrusted { .. } => "Server certificate not trusted".into(),
            Reason::CertRefused { fault, .. } => match fault {
                CertFault::Expired => "Server certificate has expired",
                CertFault::WrongName => "Server certificate is for another name",
                CertFault::Revoked => "Server certificate is revoked",
                CertFault::NotTrusted | CertFault::Invalid => "Server certificate is not valid",
            }
            .into(),
            Reason::SetupFailed { headline, .. } => (*headline).into(),
            Reason::RdpCertChanged { .. } => "Certificate does not match. Not connected.".into(),
            Reason::RdpPinDamaged(_) => {
                "Stored certificate pin cannot be used. Not connected.".into()
            }
            // The text can carry a signal name the server chose: sanitised here, and Details says
            // it is the server's word.
            Reason::ProgramEnded(how) => format!(
                "Remote program ended ({})",
                crate::ui::display::message_text(how)
            ),
            Reason::Cancelled => "Cancelled".into(),
            Reason::Other(_) => "Connection failed".into(),
            Reason::Session { headline, .. } => headline.clone(),
        }
    }

    /// NekoTerm's own longer explanation of the reason, shown only when Details is open.
    pub fn explain(&self) -> Vec<String> {
        let lines: &[&str] = match self {
            Reason::KeyUnusable => &["Wrong passphrase, or a key type that cannot be used."],
            Reason::HostNotFound => &[
                "No computer with that name was found. Check the host name for typing mistakes, and that your network or VPN is up.",
                "Edit and retry lets you correct the host name.",
            ],
            Reason::Refused => &[
                "The computer answered, but nothing accepts connections on that port. Check that the SSH server is running there and that the port number is right.",
                "Edit and retry lets you correct the host or port.",
            ],
            Reason::TimedOut => &[
                "The computer did not answer in time. Check the address and port, that the server is switched on, and whether a firewall or VPN is in the way.",
                "Edit and retry lets you correct the host or port.",
            ],
            Reason::AuthRejected => &[
                "The server did not accept your login. Check the user name, then the password or key you used.",
                "Edit and retry lets you correct the user name; Reconnect tries again.",
            ],
            Reason::ClosedBeforeLogin => &[
                "Something answered at that address but closed the connection before login. Check that the SSH server is running there, and that a proxy or port forward in front of it has a server behind it.",
                "Reconnect tries again; Edit and retry lets you correct the host or port.",
            ],
            Reason::Unreachable => &[
                "No route to the host, or the network is down. Check your network connection or VPN.",
            ],
            Reason::HostKeyChanged(fp) => {
                let mut v = vec![
                    "The server sent a different host key from the one saved for this host. This happens after a reinstall, but it can also mean someone is intercepting the connection. Check with the server's administrator before accepting it.".to_string(),
                ];
                let fp = crate::ui::display::message_text(fp);
                if !fp.is_empty() {
                    v.push(format!("Key shown now: {fp}"));
                }
                v.push(
                    "Reconnect checks the key again and asks before accepting a new one.".into(),
                );
                return v;
            }
            Reason::HostKeyRevoked => &[
                "Your list of trusted servers marks this key as revoked. NekoTerm does not connect to a server that shows it.",
            ],
            Reason::NoCommonAlgorithm => &["An old server may need legacy algorithms."],
            Reason::RdpNlaRequired => &[
                "The server needs CredSSP/NLA. Set RDP Security to Auto or NLA-only (it is TLS-only now).",
            ],
            Reason::RdpGraphicsUnsupported { codec } => {
                return vec![
                    format!(
                        "The server sent a graphics pipeline codec NekoTerm does not support (0x{codec:04X})."
                    ),
                    "Reconnect without the graphics pipeline uses standard RDP bitmap updates for this tab without changing the bookmark.".into(),
                ];
            }
            Reason::PasswordRejected => &[
                "The server did not accept the sign-in. Check the user name and the password.",
                "Edit and retry lets you correct the user name; Reconnect asks for the password again.",
            ],
            Reason::CertUntrusted { fingerprint, .. } => {
                return vec![
                    "The server's certificate is not signed by an authority this computer trusts. A server that made its own certificate shows this.".into(),
                    format!(
                        "Its fingerprint is {}. Compare it with the one the server's own settings show before you trust it.",
                        crate::ui::display::message_text(fingerprint)
                    ),
                    "Trust and reconnect remembers exactly this certificate for this host and connects without the bookmark's link: this tab stays unlinked, and the bookmark is unchanged. A different certificate later is refused. To keep the trust, turn on Accept self-signed certificates in the bookmark.".into(),
                ];
            }
            Reason::CertRefused { fault, .. } => match fault {
                CertFault::Expired => &[
                    "The server's certificate is out of date (or not valid yet). The server's administrator has to renew it, or check this computer's clock. NekoTerm does not offer to trust it.",
                ],
                CertFault::WrongName => &[
                    "The certificate was made for another name than the one you connected to. Connect with the name the certificate carries, or ask the administrator for a certificate for this name. NekoTerm does not offer to trust it.",
                ],
                CertFault::Revoked => &[
                    "The certificate was withdrawn by whoever issued it. NekoTerm does not connect.",
                ],
                CertFault::NotTrusted | CertFault::Invalid => &[
                    "The certificate is damaged or its chain does not hold. NekoTerm does not offer to trust it.",
                ],
            },
            Reason::SetupFailed { text, .. } => {
                let s = crate::ui::display::message_text(text);
                return if s.chars().count() > HEADLINE_SENTENCE_MAX {
                    vec![s]
                } else {
                    Vec::new()
                };
            }
            Reason::RdpCertChanged { .. } => &[
                "The server shows a different certificate from the one you trusted. This happens after a reinstall or renewal, but it can also mean someone is intercepting the connection. No password was sent (the user name goes out before TLS).",
                "Review shows both fingerprints.",
            ],
            Reason::RdpPinDamaged(_) => &[
                "NekoTerm will not connect while it cannot tell which certificate this host is pinned to, or cannot save a new pin (a damaged entry, two different pins for one host, a full list). Nothing was sent.",
                "Open the list of pinned certificates (RDP, VNC) (Settings > Security > Advanced), remove the damaged entry, or one of the two entries for the host (any entry, if the list is full), and connect again: the next certificate the server shows is pinned.",
            ],
            Reason::ProgramEnded(_) => &["The exit status or signal is as reported by the server."],
            Reason::JumpHost { why, .. } => return why.explain(),
            Reason::Session { explain, .. } => return explain.clone(),
            _ => &[],
        };
        lines.iter().map(|l| l.to_string()).collect()
    }

    /// Untrusted technical text worth showing under the headline.
    fn detail(&self) -> Option<String> {
        let raw = match self {
            Reason::ConnectionLost(t)
            | Reason::Other(t)
            | Reason::RdpPinDamaged(t)
            | Reason::CertUntrusted { why: t, .. }
            | Reason::CertRefused { why: t, .. } => t,
            Reason::JumpHost { why, .. } => return why.detail(),
            Reason::Session { server, .. } => server.as_ref()?,
            _ => return None,
        };
        let clean = crate::ui::display::message_text(raw);
        (!clean.is_empty()).then_some(clean)
    }

    pub fn shown(&self) -> Shown {
        Shown {
            headline: self.headline(),
            explain: self.explain(),
            detail: self.detail(),
            tone: self.tone(),
            accept_cert: matches!(self, Reason::CertUntrusted { .. }),
            reconnect_without_gfx: matches!(self, Reason::RdpGraphicsUnsupported { .. }),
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
            SshError::HostKeyChanged { fingerprint, .. } => {
                Reason::HostKeyChanged(fingerprint.clone())
            }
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
            // Only a failed connection attempt comes here (a session that was up ends through
            // `from_end`): it was never "lost", the server did not stay to log in.
            SshError::ConnectionLost(_) => Reason::ClosedBeforeLogin,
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
            Action::Edit => "Edit and retry...",
            Action::Close => "Close",
        }
    }

    /// The letter that runs the action while the session is down, pressed with Alt. A bare letter
    /// never does (scrub 3 A5-1): text typed as the link dropped must not press a button, open the
    /// form and land in its Host field. Close has no key at all: it drops the pane with the
    /// scrollback of the dead session, which a stray key press (while reading it, say) must not
    /// do. Its button, and the pane's own close shortcut, do.
    pub fn alt_key(self) -> Option<char> {
        match self {
            Action::Reconnect | Action::Edit => Some(self.letter()),
            Action::Close => None,
        }
    }

    /// The key as the button shows it: `Alt+R`.
    pub fn key_hint(self) -> Option<String> {
        self.alt_key().map(|k| format!("Alt+{k}"))
    }

    /// The button's text: the key that works, then the label. A button without a key shows only
    /// its label, so it does not promise one.
    pub fn button_text(self) -> String {
        match self.key_hint() {
            Some(k) => format!("{k}  {}", self.label()),
            None => self.label().to_string(),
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

/// Do the banner keys (Alt+R, Alt+E, Enter) apply? Not while the find bar's field has the
/// keyboard: Alt+R is its regex switch there and Enter its "next match".
pub fn banner_takes_keys(find_has_focus: bool) -> bool {
    !find_has_focus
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
pub const TOO_SOON: &str = "Wait a second, then press it again.";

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
/// Only Alt plus the letter acts (scrub 3 A5-1): a plain letter is what the user is typing, and the
/// session being down must not turn it into a button press. Shift is accepted (caps lock, a held
/// shift); Ctrl and the platform key never are, so every shortcut keeps working. `held`: the press
/// is key repeat.
pub fn key_outcome(key: &str, mods: Mods, held: bool) -> KeyOutcome {
    if mods.control || mods.platform || !mods.alt {
        return KeyOutcome::Pass;
    }
    let action = match key {
        "r" => Action::Reconnect,
        "e" => Action::Edit,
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
            FormKind::Ssh | FormKind::Rdp => &["Host", "Port", "User name"],
            FormKind::Telnet { has_user: true } => &["Host", "Port", "User name"],
            FormKind::Telnet { has_user: false } | FormKind::Vnc => &["Host", "Port"],
            FormKind::Serial => &["Serial port"],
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
            FormError::HostEmpty => "Enter a host name.",
            FormError::HostInvalid => {
                "This is not a valid host name or address (no spaces or control characters)."
            }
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

/// The lines under the title of the "Edit and retry" window: what an edited retry keeps and
/// drops. Short, one fact a line.
pub fn form_hint(has_bookmark: bool, private: bool) -> &'static [&'static str] {
    // What an edited retry keeps: the keys and the route. Everything else of the bookmark is dropped.
    match (has_bookmark, private) {
        (true, _) => &[
            "Retries in this tab with the same keys and route. The bookmark is not changed.",
            "Not used: the saved password, startup input, port forwards and X11.",
        ],
        (false, true) => &[
            "Retries in this tab with the same keys and route.",
            "Nothing is saved for a private tab.",
        ],
        (false, false) => &["Retries in this tab with the same keys and route."],
    }
}

/// The same for a Remote Desktop tab.
pub fn form_hint_rdp(has_bookmark: bool, private: bool) -> &'static [&'static str] {
    const DOMAIN: &str = "The domain is the one the user field shows.";
    const NEW_TARGET: &str = "A new host or port drops the accepted self-signed certificate and the password typed in this tab, and sets Bidirectional clipboard to Manual.";
    match (has_bookmark, private) {
        (true, _) => &[
            "Retries in this tab with the same security, clipboard and resize choices. No saved password. The bookmark is not changed.",
            DOMAIN,
            NEW_TARGET,
        ],
        (false, true) => &[
            "Retries in this tab with the same security, clipboard and resize choices. Nothing is saved for a private tab.",
            DOMAIN,
            NEW_TARGET,
        ],
        (false, false) => &[
            "Retries in this tab with the same security, clipboard and resize choices.",
            DOMAIN,
            NEW_TARGET,
        ],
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

    /// Scrub 3 A2-6: a connection attempt that is closed before login is a server that did not
    /// answer, not a connection that was "lost" (it was never up).
    #[test]
    fn a_connect_that_the_server_closes_before_login_says_unreachable_not_lost() {
        for m in ["disconnected", "connection closed by the remote side"] {
            let r = Reason::from_ssh(&SshError::ConnectionLost(m.into()));
            assert_eq!(
                r.headline(),
                "Server unreachable: closed before login",
                "{m}"
            );
            assert!(
                r.explain()
                    .iter()
                    .any(|l| l.contains("SSH server is running"))
            );
            // Nothing from the system or server is shown as the detail: there is none.
            assert_eq!(r.detail(), None);
        }
        // Through a jump host it names the hop.
        let j = Reason::from_ssh(&SshError::Jump {
            hop: 0,
            host: "j".into(),
            source: Box::new(SshError::ConnectionLost("disconnected".into())),
        });
        assert_eq!(
            j.headline(),
            "Jump host 1: Server unreachable: closed before login"
        );
        // A session that was up and then broke is still "lost".
        let up = Reason::from_end(Transport::Ssh, &SessionEnd::Lost("reset".into()), true);
        assert_eq!(up.headline(), "Connection lost");
        // Refused, no route and timed out keep their own words.
        assert_eq!(
            Reason::from_ssh(&ssh_fail(Fault::Refused)).headline(),
            "Connection refused"
        );
    }

    /// Words that mean something only to a person who knows OpenSSH or the protocol.
    const JARGON: [&str; 6] = [
        "known_hosts",
        "ECONNREFUSED",
        "errno",
        "SSH_MSG",
        "CredSSP",
        "man-in-the-middle",
    ];

    #[test]
    fn the_common_failures_say_what_to_check_in_plain_words() {
        for (reason, hint) in [
            (Reason::HostNotFound, "host name"),
            (Reason::Refused, "server is running"),
            (Reason::TimedOut, "firewall"),
            (Reason::AuthRejected, "user name"),
        ] {
            let lines = reason.explain();
            assert!(!lines.is_empty(), "{reason:?} explains nothing");
            let text = lines.join(" ");
            assert!(
                text.contains(hint),
                "{reason:?} should mention {hint:?}: {text}"
            );
            assert!(
                text.contains("Edit and retry"),
                "{reason:?} should point at Edit and retry: {text}"
            );
            for j in JARGON {
                assert!(!text.contains(j), "{reason:?} uses {j:?}: {text}");
            }
            // Details of a banner shows them.
            assert_eq!(reason.shown().explain, lines);
        }
        // Behind a jump host the same advice applies.
        let hop = Reason::JumpHost {
            hop: 0,
            why: Box::new(Reason::Refused),
        };
        assert_eq!(hop.explain(), Reason::Refused.explain());
    }

    #[test]
    fn a_revoked_key_is_not_explained_with_the_file_name() {
        let text = Reason::HostKeyRevoked.explain().join(" ");
        assert!(!text.contains("known_hosts"), "{text}");
        assert!(text.contains("revoked"), "{text}");
    }

    #[test]
    fn ssh_errors_map_by_type() {
        let r = |e: SshError| Reason::from_ssh(&e).headline();
        assert_eq!(r(ssh_fail(Fault::NameNotResolved)), "Host not found");
        assert_eq!(r(ssh_fail(Fault::Refused)), "Connection refused");
        assert_eq!(r(ssh_fail(Fault::TimedOut)), "Connection timed out");
        assert_eq!(
            r(SshError::Timeout { stage: "handshake" }),
            "Connection timed out"
        );
        assert_eq!(
            r(SshError::AuthFailed { tried: vec![] }),
            "Password or key not accepted"
        );
        let changed = Reason::from_ssh(&SshError::HostKeyChanged {
            host: "h".into(),
            port: 22,
            fingerprint: "SHA256:abc".into(),
        });
        assert_eq!(changed, Reason::HostKeyChanged("SHA256:abc".into()));
        assert!(changed.headline().starts_with("Host key does not match"));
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
        assert_eq!(s.headline, "Connection failed");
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
    fn the_find_bar_keeps_its_keys_while_it_has_the_keyboard() {
        assert!(!banner_takes_keys(true));
        assert!(banner_takes_keys(false));
    }

    #[test]
    fn only_alt_and_a_letter_press_a_banner_button() {
        let none = Mods::default();
        let alt = Mods { alt: true, ..none };
        // Scrub 3 A5-1: text typed as the link drops (or a minute later) must not press a button,
        // open the form and fill its Host field.
        for ch in "restart the editor, then reconnect".chars() {
            let key = ch.to_ascii_lowercase().to_string();
            assert_eq!(key_outcome(&key, none, false), KeyOutcome::Pass, "{ch}");
        }
        assert_eq!(
            key_outcome("r", alt, false),
            KeyOutcome::Run(Action::Reconnect)
        );
        assert_eq!(key_outcome("e", alt, false), KeyOutcome::Run(Action::Edit));
        // Close has no key: a stray one must not drop the scrollback of the dead session.
        assert_eq!(key_outcome("c", alt, false), KeyOutcome::Pass);
        assert_eq!(
            key_outcome("r", alt, true),
            KeyOutcome::Swallow,
            "key repeat"
        );
        assert_eq!(key_outcome("x", alt, false), KeyOutcome::Pass);
        // Every other shortcut keeps working: Ctrl or the platform key is not ours.
        for m in [
            Mods {
                control: true,
                ..alt
            },
            Mods {
                platform: true,
                ..alt
            },
            Mods {
                control: true,
                ..none
            },
            Mods {
                platform: true,
                ..none
            },
        ] {
            assert_eq!(key_outcome("r", m, false), KeyOutcome::Pass, "{m:?}");
        }
        // The buttons say what works, and the Close button does not promise a key.
        assert_eq!(Action::Close.button_text(), "Close");
        assert_eq!(Action::Edit.button_text(), "Alt+E  Edit and retry...");
        assert_eq!(Action::Reconnect.button_text(), "Alt+R  Reconnect");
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
        let said = r.explain().join(" ");
        assert!(said.contains("reported by the server"), "{said:?}");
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
        let all = |h: &[&str]| h.join(" ");
        assert!(all(form_hint(true, false)).contains("bookmark is not changed"));
        assert!(all(form_hint(true, false)).contains("same keys and route"));
        assert!(all(form_hint(true, false)).contains("saved password"));
        assert!(all(form_hint(false, true)).contains("Nothing is saved"));
        for (b, p) in [(true, false), (false, true), (false, false)] {
            let h = all(form_hint_rdp(b, p));
            assert!(!h.contains("keys and route"), "{h}");
            assert!(h.contains("self-signed") && h.contains("domain"), "{h}");
        }
    }

    #[test]
    fn every_headline_is_one_short_line() {
        // The banner is one line: a few words, the rest behind Details (owner, rc.6 testing).
        let reasons = [
            Reason::AuthRejected,
            Reason::KeyUnusable,
            Reason::AgentProblem,
            Reason::HostNotFound,
            Reason::Refused,
            Reason::TimedOut,
            Reason::Unreachable,
            Reason::HostKeyChanged("SHA256:abc".into()),
            Reason::HostKeyRefused,
            Reason::HostKeyRevoked,
            Reason::NoCommonAlgorithm,
            Reason::ProxyFailed,
            Reason::ServerRefusedSession,
            Reason::ServerClosed,
            Reason::ConnectionLost("reset by peer".into()),
            Reason::SerialUnplugged,
            Reason::SerialNotFound,
            Reason::SerialBusy,
            Reason::RdpNlaRequired,
            Reason::RdpCertChanged {
                old: "SHA256:old".into(),
                new: "SHA256:new".into(),
            },
            Reason::ProgramEnded("exit status 1".into()),
            Reason::Cancelled,
            Reason::Other("x".into()),
        ];
        for r in reasons {
            let h = r.headline();
            assert!(h.split_whitespace().count() <= 8, "{h}");
            assert!(h.chars().count() <= 48, "{h}");
        }
    }

    #[test]
    fn a_server_that_is_not_the_trusted_one_is_a_security_warning_with_its_reasons_in_details() {
        let changed = Reason::HostKeyChanged("SHA256:new".into());
        assert_eq!(changed.tone(), Tone::Security);
        let said = changed.explain().join(" ");
        assert!(said.contains("SHA256:new"), "{said}");
        assert!(said.contains("intercepting"), "{said}");
        assert_eq!(Reason::HostKeyRevoked.tone(), Tone::Security);
        let cert = Reason::RdpCertChanged {
            old: "SHA256:old".into(),
            new: "SHA256:new".into(),
        };
        assert_eq!(cert.tone(), Tone::Security);
        assert!(cert.explain().join(" ").contains("No password was sent"));
        // Through a jump host too.
        let hop = Reason::JumpHost {
            hop: 0,
            why: Box::new(Reason::HostKeyChanged(String::new())),
        };
        assert_eq!(hop.tone(), Tone::Security);
        // An ordinary failure is not one, and a refused key is the user's own answer.
        assert_eq!(Reason::Refused.tone(), Tone::Failure);
        assert_eq!(Reason::HostKeyRefused.tone(), Tone::Failure);
        // A hostile fingerprint text is cleaned before it is shown.
        let hostile = Reason::HostKeyChanged("SHA256:\u{1b}[31mx\ny".into())
            .explain()
            .join(" ");
        assert!(
            !hostile.contains('\u{1b}') && !hostile.contains('\n'),
            "{hostile:?}"
        );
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
        assert!(shown.headline.contains("NLA"));
        let said = shown.explain.join(" ");
        assert!(said.contains("CredSSP/NLA"), "{said}");
        assert!(said.contains("Auto"), "{said}");
        assert!(said.contains("TLS-only"), "{said}");
    }

    #[test]
    fn rdp_graphics_unsupported_reason_uses_plain_headline_and_flags_fallback() {
        let shown = Reason::RdpGraphicsUnsupported { codec: 0x000B }.shown();
        assert_eq!(shown.tone, Tone::Failure);
        assert_eq!(shown.detail, None);
        assert_eq!(
            shown.headline,
            "This server uses a picture format NekoTerm cannot show"
        );
        assert!(shown.reconnect_without_gfx);
        assert!(!shown.accept_cert);
        let said = shown.explain.join(" ");
        assert!(said.contains("0x000B"), "{said}");
        assert!(said.contains("without changing the bookmark"), "{said}");
    }
}
