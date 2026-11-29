//! Structured SSH errors. Messages never contain secrets (passwords,
//! passphrases, key material).

use std::fmt;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SshError {
    /// DNS failure, connection refused, no route, ... Carries the OS error text.
    HostUnreachable {
        host: String,
        port: u16,
        reason: String,
        /// What kind of failure it was, from the I/O error (never from its text).
        fault: crate::stream::Fault,
    },
    /// A connection stage took longer than the connect timeout.
    Timeout {
        stage: &'static str,
    },
    /// The user (or the strict-checking policy) refused an unknown host key.
    HostKeyRejected {
        host: String,
        port: u16,
        fingerprint: String,
    },
    /// The host key differs from the one in known_hosts and was not accepted.
    HostKeyChanged {
        host: String,
        port: u16,
        fingerprint: String,
    },
    /// The key is listed as revoked in known_hosts.
    HostKeyRevoked {
        host: String,
        port: u16,
    },
    /// Every authentication method was tried and the server refused them all.
    AuthFailed {
        tried: Vec<String>,
    },
    /// The user cancelled a prompt.
    Cancelled,
    /// A private key could not be loaded (wrong passphrase, unsupported format, ...).
    KeyLoad {
        path: PathBuf,
        reason: String,
    },
    /// ssh-agent problem.
    Agent(String),
    /// No algorithm in common with the server.
    NoCommonAlgorithm {
        kind: String,
        ours: Vec<String>,
        theirs: Vec<String>,
    },
    /// SOCKS5 / HTTP CONNECT / ProxyCommand failure.
    Proxy(String),
    /// A jump host failed; `hop` is zero based.
    Jump {
        hop: usize,
        host: String,
        source: Box<SshError>,
    },
    /// The server refused to open a channel, or a request on it.
    Channel(String),
    /// The established connection went away (reset, EOF, keepalive timeout, server disconnect).
    ConnectionLost(String),
    /// A forward could not be set up.
    Forward(String),
    /// Bad options or ssh_config.
    Config(String),
    /// Other protocol error.
    Protocol(String),
    Io(String),
}

impl fmt::Display for SshError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SshError::HostUnreachable {
                host, port, reason, ..
            } => {
                write!(f, "cannot reach {host}:{port}: {reason}")
            }
            SshError::Timeout { stage } => write!(f, "timed out ({stage})"),
            SshError::HostKeyRejected {
                host,
                port,
                fingerprint,
            } => {
                write!(
                    f,
                    "host key for {host}:{port} was not accepted ({fingerprint})"
                )
            }
            SshError::HostKeyChanged {
                host,
                port,
                fingerprint,
            } => write!(
                f,
                "HOST KEY CHANGED for {host}:{port} and the new key ({fingerprint}) was not accepted"
            ),
            SshError::HostKeyRevoked { host, port } => {
                write!(
                    f,
                    "the host key of {host}:{port} is marked revoked in known_hosts"
                )
            }
            SshError::AuthFailed { tried } if tried.is_empty() => {
                write!(f, "authentication failed (no usable method)")
            }
            SshError::AuthFailed { tried } => {
                write!(f, "authentication failed (tried: {})", tried.join(", "))
            }
            SshError::Cancelled => write!(f, "cancelled"),
            SshError::KeyLoad { path, reason } => {
                write!(f, "cannot use key {}: {reason}", path.display())
            }
            SshError::Agent(m) => write!(f, "ssh-agent: {m}"),
            SshError::NoCommonAlgorithm { kind, theirs, .. } => write!(
                f,
                "no common {kind} algorithm (server offers: {}). Enabling legacy algorithms may help for old devices",
                theirs.join(", ")
            ),
            SshError::Proxy(m) => write!(f, "proxy: {m}"),
            SshError::Jump { hop, host, source } => {
                write!(f, "jump host #{} ({host}): {source}", hop + 1)
            }
            SshError::Channel(m) => write!(f, "channel: {m}"),
            SshError::ConnectionLost(m) => write!(f, "connection lost: {m}"),
            SshError::Forward(m) => write!(f, "forward: {m}"),
            SshError::Config(m) => write!(f, "configuration: {m}"),
            SshError::Protocol(m) => write!(f, "protocol error: {m}"),
            SshError::Io(m) => write!(f, "i/o error: {m}"),
        }
    }
}

impl std::error::Error for SshError {}

impl From<std::io::Error> for SshError {
    fn from(e: std::io::Error) -> Self {
        SshError::Io(e.to_string())
    }
}

impl From<russh::Error> for SshError {
    fn from(e: russh::Error) -> Self {
        use russh::Error as E;
        match e {
            E::NoCommonAlgo { kind, ours, theirs } => SshError::NoCommonAlgorithm {
                kind: format!("{kind:?}"),
                ours,
                theirs,
            },
            E::ConnectionTimeout | E::InactivityTimeout => {
                SshError::ConnectionLost("timeout".into())
            }
            E::KeepaliveTimeout => {
                SshError::ConnectionLost("keepalive timeout (no reply from server)".into())
            }
            E::HUP => SshError::ConnectionLost("connection closed by the remote side".into()),
            E::Disconnect | E::SendError | E::RecvError => {
                SshError::ConnectionLost("disconnected".into())
            }
            E::IO(io) => SshError::ConnectionLost(io.to_string()),
            E::ChannelOpenFailure(f) => {
                SshError::Channel(format!("server refused to open channel: {f:?}"))
            }
            E::RequestDenied => SshError::Channel("request denied by the server".into()),
            other => SshError::Protocol(other.to_string()),
        }
    }
}
