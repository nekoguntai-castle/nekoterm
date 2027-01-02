//! Mosh and Eternal Terminal in the app: what a bookmark asks for, how the session is started over SSH, and what the
//! tab says about it.
//!
//! **A running session here has no SSH connection behind it.** The connection that started the server is dropped as
//! soon as the server answered, so a tab with a [`Plan`] holds no connection, shares nothing, has no forwards and no
//! resource bar.

use crate::disconnect::{Reason, Transport};
use crate::streams::adapter::{self, Flavour};
use crate::tmux_ui::TmuxCcMode;
use nekoterm_core::resilient::bootstrap::{self, StartError, StartRequest, Started};
use nekoterm_core::resilient::{self, EtOptions, LinkPhase, MoshOptions};
use nekoterm_core::ssh::{ConnectOptions, SharedSshLease, SshError};
use nekoterm_store::model::{DEFAULT_ET_PORT, DEFAULT_MOSH_PORTS, SshTransport, TransportOptions};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

pub use nekoterm_core::resilient::bootstrap::Transport as Kind;

/// A bookmark whose transport this version does not know.
pub const NEEDS_NEWER: &str = "This bookmark needs a newer NekoTerm.";

/// A Mosh session with no contact for this long may be over (a server that is gone cannot be told from a lost
/// network).
pub const OFFER_NEW_SESSION_AFTER: Duration = Duration::from_secs(60);

/// How long a Mosh tab waits for a first answer before it says a firewall may be in the way. The client keeps
/// trying, so the session still starts when the answer comes late.
pub const NO_ANSWER_AFTER: Duration = Duration::from_secs(10);

/// How often an Eternal Terminal connection that is quiet is checked.
const ET_KEEPALIVE: Duration = Duration::from_secs(5);

/// What a tab that is not plain SSH asks for.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub kind: Kind,
    pub options: TransportOptions,
}

impl Plan {
    /// `Ok(None)` for plain SSH. A transport of a newer version refuses: connecting with plain SSH instead would not
    /// be what the bookmark says.
    pub fn new(
        transport: &SshTransport,
        options: &TransportOptions,
    ) -> Result<Option<Plan>, &'static str> {
        let kind = match transport {
            SshTransport::Ssh => return Ok(None),
            SshTransport::Mosh => Kind::Mosh,
            SshTransport::EternalTerminal => Kind::Et,
            SshTransport::Unknown(_) => return Err(NEEDS_NEWER),
        };
        Ok(Some(Plan {
            kind,
            options: options.clone(),
        }))
    }
}

/// The name on screen.
pub fn name(kind: Kind) -> &'static str {
    match kind {
        Kind::Mosh => "Mosh",
        Kind::Et => "Eternal Terminal",
    }
}

/// The program the login has to find on the host.
fn program(kind: Kind) -> &'static str {
    match kind {
        Kind::Mosh => "mosh-server",
        Kind::Et => "etterminal",
    }
}

pub fn disconnect_transport(kind: Kind) -> Transport {
    match kind {
        Kind::Mosh => Transport::Mosh,
        Kind::Et => Transport::Et,
    }
}

/// The notice for a session that does not go the way the SSH connection went.
pub fn jump_notice(kind: Kind, host: &str) -> String {
    let protocol = match kind {
        Kind::Mosh => "UDP",
        Kind::Et => "TCP",
    };
    format!(
        "The session goes straight to {} over {protocol}; it does not use the jump host.",
        shown(host)
    )
}

/// One notice for what a bookmark asks for that this kind of session has not.
pub fn dropped_notice(kind: Kind, x11: bool, agent: bool) -> Option<String> {
    let what = match (x11, agent) {
        (true, true) => "X11 and agent forwarding are",
        (true, false) => "X11 forwarding is",
        (false, true) => "Agent forwarding is",
        (false, false) => return None,
    };
    let article = match kind {
        Kind::Mosh => "a",
        Kind::Et => "an",
    };
    Some(format!("{what} off in {article} {} session.", name(kind)))
}

fn shown(host: &str) -> String {
    crate::ui::display::title_text(host, "the host")
}

/// A session that started: the byte stream for the terminal, and where it goes.
pub struct Opened {
    pub connected: crate::session::Connected,
    pub addr: SocketAddr,
    /// Typed into the shell at the first contact (an ET session has no command of its own to run).
    pub typed: Option<String>,
}

impl std::fmt::Debug for Opened {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Opened")
            .field("addr", &self.addr)
            .finish_non_exhaustive()
    }
}

/// Why a session did not start. SSH's own failures are shown as for any SSH tab.
#[derive(Debug)]
pub enum OpenError {
    Ssh(SshError),
    Other(Box<Reason>),
}

/// Where and how to start a session.
pub struct Request<'a> {
    pub plan: &'a Plan,
    pub opts: &'a ConnectOptions,
    pub post_login: Option<&'a str>,
    pub detect_inband: bool,
    pub tmux_mode: TmuxCcMode,
}

/// Start the server over the logged-in connection of `lease`, let go of the connection, and attach.
pub async fn open(lease: SharedSshLease, r: Request<'_>) -> Result<Opened, OpenError> {
    struct CancelOnDrop(Arc<AtomicBool>);
    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::Release);
        }
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let _cancel_guard = CancelOnDrop(cancel.clone());
    let conn = lease.conn().clone();
    let opts = r.opts;
    let o = &r.plan.options;
    let kind = r.plan.kind;
    let host = &opts.target.host;
    let direct = opts.jumps.is_empty() && opts.proxy.is_none();
    let explicit = o
        .session_address
        .as_deref()
        .map(str::trim)
        .filter(|a| !a.is_empty());
    let server_path = o
        .server_path
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty());
    let port = match kind {
        Kind::Mosh => 0,
        Kind::Et => o.et_port.unwrap_or(DEFAULT_ET_PORT),
    };
    let mut addr = bootstrap::session_addr(explicit, conn.peer_ip(), host, port)
        .await
        .map_err(|_| other(no_address_reason(explicit.unwrap_or(host))))?;
    let started = bootstrap::start(
        &conn,
        &StartRequest {
            transport: kind,
            server_path,
            udp_ports: o.udp_ports.unwrap_or(DEFAULT_MOSH_PORTS),
            bind: bootstrap::bind_for(direct && explicit.is_none(), addr),
            term: &opts.term,
            env: &opts.env,
            command: match kind {
                Kind::Mosh => opts.startup_command.as_deref(),
                Kind::Et => None,
            },
        },
        cancel,
    )
    .await
    .map_err(|e| match e {
        StartError::Ssh(e) => OpenError::Ssh(e),
        e => other(start_reason(kind, host, &e)),
    })?;
    // The connection has done its work.
    drop(conn);
    drop(lease);
    let (cols, rows) = (opts.cols, opts.rows);
    let (byte, events) = match started {
        Started::Mosh { port, key } => {
            addr.set_port(port);
            resilient::connect_mosh(MoshOptions {
                addr,
                key,
                cols,
                rows,
            })
        }
        Started::Et { creds } => resilient::connect_et(EtOptions {
            addr,
            creds,
            cols,
            rows,
            env: opts.env.clone(),
            keepalive: ET_KEEPALIVE,
        }),
    };
    let (flavour, detect, tmux) = match kind {
        Kind::Mosh => (Flavour::Mosh, false, TmuxCcMode::Off),
        Kind::Et => (Flavour::Et, r.detect_inband, r.tmux_mode),
    };
    let connected = adapter::connected_with_options(byte, events, flavour, detect, tmux)
        .map_err(|e| other(Reason::Other(e)))?;
    Ok(Opened {
        connected,
        addr,
        typed: typed_at_first_contact(kind, opts.startup_command.as_deref(), r.post_login),
    })
}

/// What is typed into the new shell: a Mosh server was given the command, an ET shell has to be told.
fn typed_at_first_contact(
    kind: Kind,
    command: Option<&str>,
    post_login: Option<&str>,
) -> Option<String> {
    let mut typed = String::new();
    if kind == Kind::Et
        && let Some(c) = command.filter(|c| !c.is_empty())
    {
        typed.push_str(c);
        typed.push('\r');
    }
    typed.push_str(post_login.unwrap_or_default());
    (!typed.is_empty()).then_some(typed)
}

fn other(r: Reason) -> OpenError {
    OpenError::Other(Box::new(r))
}

fn no_address_reason(name: &str) -> Reason {
    Reason::Session {
        headline: format!("No address for {}.", shown(name)),
        explain: vec![
            "The name could not be looked up on this computer. Set a session address in the bookmark.".into(),
        ],
        server: None,
    }
}

/// Why the server on the host did not start.
fn start_reason(kind: Kind, host: &str, e: &StartError) -> Reason {
    let host = shown(host);
    let (headline, explain, server) = match e {
        StartError::NotFound { .. } => {
            let program = program(kind);
            let what = match kind {
                Kind::Mosh => "mosh",
                Kind::Et => "Eternal Terminal",
            };
            (
                format!("{program} was not found on {host}."),
                Some(format!(
                    "Install {what} there, or set its path in the bookmark."
                )),
                None,
            )
        }
        StartError::NoUtf8Locale => (
            format!("{host} has no UTF-8 locale, which mosh needs."),
            None,
            None,
        ),
        StartError::DaemonDown => (
            format!("The Eternal Terminal service is not running on {host}."),
            None,
            None,
        ),
        StartError::BadReply => (
            format!("{} on {host} did not answer as expected.", program(kind)),
            None,
            None,
        ),
        StartError::Exit { code, stderr } => (
            match code {
                Some(c) => format!("{} failed on {host} (status {c}).", program(kind)),
                None => format!("{} failed on {host}.", program(kind)),
            },
            None,
            (!stderr.is_empty()).then(|| stderr.as_str().to_string()),
        ),
        StartError::Ssh(e) => return Reason::from_ssh(e),
    };
    Reason::Session {
        headline,
        explain: explain.into_iter().collect(),
        server,
    }
}

/// The session ended before anything came back from the server.
pub fn no_contact_reason(
    kind: Kind,
    host: &str,
    addr: SocketAddr,
    end: &crate::session::SessionEnd,
    ports: (u16, u16),
) -> Reason {
    use crate::session::SessionEnd;
    use nekoterm_core::stream::Fault;
    // The Mosh client gives up with a plain failure: before an answer, it has no other reason to fail.
    let unanswered = match end {
        SessionEnd::Faulted { fault, .. } => matches!(
            fault,
            Fault::TimedOut | Fault::Refused | Fault::NetworkUnreachable
        ),
        SessionEnd::Failed(_) => kind == Kind::Mosh,
        _ => false,
    };
    let detail = match end {
        // Our own words, not the server's.
        _ if unanswered => None,
        SessionEnd::Failed(why) | SessionEnd::Lost(why) => Some(why.clone()),
        SessionEnd::Faulted { why, .. } => Some(why.clone()),
        _ => None,
    };
    if !unanswered {
        return Reason::Session {
            headline: format!("The {} session did not start.", name(kind)),
            explain: Vec::new(),
            server: detail,
        };
    }
    let (protocol, block) = match kind {
        Kind::Mosh => (
            "UDP",
            if ports.0 == ports.1 {
                format!("A firewall may block UDP port {}.", ports.0)
            } else {
                format!("A firewall may block UDP ports {}–{}.", ports.0, ports.1)
            },
        ),
        Kind::Et => (
            "TCP",
            format!("A firewall may block TCP port {}.", addr.port()),
        ),
    };
    Reason::Session {
        headline: format!(
            "Logged in over SSH, but no answer on {protocol} {}:{}.",
            shown(host),
            addr.port()
        ),
        explain: vec![block],
        server: detail,
    }
}

/// What the tab says about the link while its terminal is shown; `None` while all is well.
pub fn status_line(phase: &LinkPhase, now: Instant) -> Option<String> {
    let secs = |since: &Instant| now.saturating_duration_since(*since).as_secs();
    Some(match phase {
        LinkPhase::NoContact { since } => format!(
            "No contact for {} s. Keys you type are sent when it returns.",
            secs(since)
        ),
        LinkPhase::Reconnecting { since, attempt } => format!(
            "Connection lost {} s ago. Reconnecting (attempt {attempt}). Keys you type are sent when it returns.",
            secs(since)
        ),
        LinkPhase::Closing { .. } => "Closing...".to_string(),
        LinkPhase::AwaitingFirstContact { .. } | LinkPhase::Connected | LinkPhase::Ended(_) => {
            return None;
        }
    })
}

/// Whether the status line offers a new session beside waiting.
pub fn offers_new_session(kind: Kind, phase: &LinkPhase, now: Instant) -> bool {
    kind == Kind::Mosh
        && matches!(phase, LinkPhase::NoContact { since }
            if now.saturating_duration_since(*since) >= OFFER_NEW_SESSION_AFTER)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionEnd;
    use nekoterm_core::ssh::Untrusted;
    use nekoterm_core::stream::Fault;

    #[test]
    fn the_plan_follows_the_bookmark_and_refuses_what_it_does_not_know() {
        let o = TransportOptions {
            et_port: Some(7),
            ..Default::default()
        };
        assert_eq!(Plan::new(&SshTransport::Ssh, &o), Ok(None));
        let p = Plan::new(&SshTransport::EternalTerminal, &o)
            .unwrap()
            .unwrap();
        assert_eq!((p.kind, p.options.et_port), (Kind::Et, Some(7)));
        assert_eq!(
            Plan::new(&SshTransport::Unknown("quic".into()), &o),
            Err(NEEDS_NEWER)
        );
    }

    #[test]
    fn only_eternal_terminal_types_the_command() {
        assert_eq!(
            typed_at_first_contact(Kind::Et, Some("top"), Some("cd /x\r")),
            Some("top\rcd /x\r".into())
        );
        assert_eq!(
            typed_at_first_contact(Kind::Mosh, Some("top"), Some("cd /x\r")),
            Some("cd /x\r".into())
        );
        assert_eq!(typed_at_first_contact(Kind::Mosh, Some("top"), None), None);
    }

    #[test]
    fn a_missing_server_and_a_server_that_says_why_are_told_apart() {
        let r = start_reason(
            Kind::Mosh,
            "box",
            &StartError::NotFound {
                program: "mosh-server",
            },
        );
        assert_eq!(r.headline(), "mosh-server was not found on box.");
        assert_eq!(
            r.explain(),
            ["Install mosh there, or set its path in the bookmark."]
        );
        let r = start_reason(
            Kind::Mosh,
            "box",
            &StartError::Exit {
                code: Some(1),
                stderr: Untrusted::text("port in use", 3),
            },
        );
        assert_eq!(r.headline(), "mosh-server failed on box (status 1).");
        assert_eq!(r.shown().detail.as_deref(), Some("port in use"));
    }

    #[test]
    fn no_answer_is_said_only_when_nothing_answered() {
        let addr: SocketAddr = "192.0.2.1:60001".parse().unwrap();
        let quiet = SessionEnd::Faulted {
            fault: Fault::TimedOut,
            why: "no reply".into(),
        };
        let r = no_contact_reason(Kind::Mosh, "box", addr, &quiet, (60000, 61000));
        assert_eq!(
            r.headline(),
            "Logged in over SSH, but no answer on UDP box:60001."
        );
        assert_eq!(r.explain(), ["A firewall may block UDP ports 60000–61000."]);
        let gave_up = SessionEnd::Failed("the server never answered".into());
        let r = no_contact_reason(Kind::Mosh, "box", addr, &gave_up, (60000, 61000));
        assert!(r.headline().contains("no answer on UDP"));
        assert_eq!(r.shown().detail, None);
        let other = SessionEnd::Failed("the key was not accepted".into());
        let r = no_contact_reason(Kind::Et, "box", addr, &other, (60000, 61000));
        assert_eq!(r.headline(), "The Eternal Terminal session did not start.");
        assert_eq!(
            r.shown().detail.as_deref(),
            Some("the key was not accepted")
        );
    }

    #[test]
    fn the_status_line_counts_and_offers_a_new_session_only_after_a_minute() {
        let since = Instant::now();
        let quiet = LinkPhase::NoContact { since };
        let at = |s| since + Duration::from_secs(s);
        assert_eq!(status_line(&LinkPhase::Connected, at(0)), None);
        assert_eq!(
            status_line(&quiet, at(12)).as_deref(),
            Some("No contact for 12 s. Keys you type are sent when it returns.")
        );
        assert!(!offers_new_session(Kind::Mosh, &quiet, at(59)));
        assert!(offers_new_session(Kind::Mosh, &quiet, at(60)));
        assert!(!offers_new_session(Kind::Et, &quiet, at(600)));
    }

    #[test]
    fn what_a_bookmark_asks_for_and_cannot_have_is_said_once() {
        assert_eq!(dropped_notice(Kind::Mosh, false, false), None);
        assert_eq!(
            dropped_notice(Kind::Mosh, true, true).as_deref(),
            Some("X11 and agent forwarding are off in a Mosh session.")
        );
        assert_eq!(
            dropped_notice(Kind::Et, false, true).as_deref(),
            Some("Agent forwarding is off in an Eternal Terminal session.")
        );
    }
}
