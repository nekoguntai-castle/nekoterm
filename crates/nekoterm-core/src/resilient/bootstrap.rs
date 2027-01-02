//! Starts a server on the far end over an SSH connection and reads what it prints.

use super::{EtCredentials, SessionKey};
use crate::ssh::{SshConnection, SshError, Untrusted};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Mosh,
    Et,
}

/// Which address `mosh-server` listens on. Without an option it listens on IPv4 only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bind {
    /// The address the SSH connection came in on.
    SshAddress,
    AnyV4,
    AnyV6,
}

#[derive(Debug)]
pub enum Started {
    Mosh { port: u16, key: SessionKey },
    Et { creds: EtCredentials },
}

#[derive(Debug)]
pub enum StartError {
    NotFound {
        program: &'static str,
    },
    NoUtf8Locale,
    /// Eternal Terminal's service does not run on the host.
    DaemonDown,
    /// It ran, but printed nothing we can use.
    BadReply,
    Exit {
        code: Option<i32>,
        stderr: Untrusted,
    },
    Ssh(SshError),
}

pub struct StartRequest<'a> {
    pub transport: Transport,
    pub server_path: Option<&'a str>,
    pub udp_ports: (u16, u16),
    pub bind: Bind,
    pub term: &'a str,
    pub env: &'a [(String, String)],
    pub command: Option<&'a str>,
}

/// Start a server. The key is as trustworthy as the connection.
pub async fn start(
    _conn: &SshConnection,
    _r: &StartRequest<'_>,
    _cancel: Arc<AtomicBool>,
) -> Result<Started, StartError> {
    Err(StartError::BadReply)
}

/// Where the session goes: the bookmark's own address, else the address SSH reached, else the host's name.
pub async fn session_addr(
    _explicit: Option<&str>,
    _peer: Option<IpAddr>,
    _host: &str,
    _port: u16,
) -> io::Result<SocketAddr> {
    Err(io::Error::other("not built yet"))
}
