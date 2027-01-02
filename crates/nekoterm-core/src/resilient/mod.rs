//! Sessions that survive sleep, a changed network and a lost connection: Mosh (UDP) and Eternal Terminal (TCP).
//!
//! Both are started by a command over an ordinary SSH connection (`bootstrap`), which then plays no part any more:
//! **a running session here has no SSH connection behind it**. The servers are the unmodified `mosh-server` and `etserver`.
//!
//! The Mosh part is written from its published paper, its man page and observation of a real server, never from its source
//! (GPL-3). Do not read or copy that source to change it.
//!
//! [`handle`] is the half both share: one session handle, one place that says how input is bounded, when a session is
//! closing and that [`SessionEvent::End`] is sent once and last.

pub mod bootstrap;
pub mod et;
#[allow(dead_code)] // until both engines are built
mod handle;
pub mod mosh;
mod pb;

use crate::stream::{ByteSession, SessionEnd, SessionPair};
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

pub use handle::ResilientSession;

/// Where the link of a session is. Set by its engine only; a view shows it and never works it out from timers of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkPhase {
    /// Nothing authentic has arrived from the server yet.
    AwaitingFirstContact {
        since: Instant,
    },
    Connected,
    /// Mosh: nothing authentic for a while. The session may well be alive.
    NoContact {
        since: Instant,
    },
    /// Eternal Terminal: the TCP connection is gone and is being made again.
    Reconnecting {
        since: Instant,
        attempt: u32,
    },
    /// The server was told that we are leaving.
    Closing {
        deadline: Instant,
    },
    Ended(SessionEnd),
}

/// The key of one Mosh session. Never written to disk, logs or errors.
pub struct SessionKey(Zeroizing<[u8; 16]>);

impl SessionKey {
    pub fn new(key: [u8; 16]) -> Self {
        SessionKey(Zeroizing::new(key))
    }

    #[allow(dead_code)] // the Mosh engine
    pub(crate) fn bytes(&self) -> &[u8; 16] {
        &self.0
    }
}

impl std::fmt::Debug for SessionKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SessionKey([redacted])")
    }
}

/// What `etterminal` printed: who we are to the server, and the secret that proves it.
pub struct EtCredentials {
    pub id: String,
    pub passkey: Zeroizing<[u8; 32]>,
}

impl std::fmt::Debug for EtCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EtCredentials([redacted])")
    }
}

#[derive(Debug)]
pub struct MoshOptions {
    pub addr: SocketAddr,
    pub key: SessionKey,
    pub cols: u16,
    pub rows: u16,
}

pub struct EtOptions {
    pub addr: SocketAddr,
    pub creds: EtCredentials,
    pub cols: u16,
    pub rows: u16,
    pub env: Vec<(String, String)>,
    pub keepalive: Duration,
}

/// Without the values of the environment variables: they may hold secrets.
impl std::fmt::Debug for EtOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EtOptions")
            .field("addr", &self.addr)
            .field("creds", &self.creds)
            .field("size", &(self.cols, self.rows))
            .field("env", &self.env.len())
            .field("keepalive", &self.keepalive)
            .finish()
    }
}

/// Talk to a `mosh-server` that [`bootstrap`] started. Never blocks or fails: a failure is the final event.
pub fn connect_mosh(o: MoshOptions) -> SessionPair {
    mosh::connect(o)
}

/// Talk to an `etserver` session that [`bootstrap`] started. Never blocks or fails: a failure is the final event.
pub fn connect_et(o: EtOptions) -> SessionPair {
    et::connect(o)
}

/// The link phase of a Mosh or Eternal Terminal session; `None` for every other kind, and for one that never started.
pub fn link_phase(s: &dyn ByteSession) -> Option<LinkPhase> {
    s.downcast_ref::<ResilientSession>().map(|r| r.phase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_do_not_show_in_debug_output() {
        let key = SessionKey::new(*b"0123456789abcdef");
        assert_eq!(key.bytes(), b"0123456789abcdef");
        let o = EtOptions {
            addr: ([127, 0, 0, 1], 2022).into(),
            creds: EtCredentials {
                id: "ident-ident-ident".into(),
                passkey: Zeroizing::new([b'k'; 32]),
            },
            cols: 80,
            rows: 24,
            env: vec![("TOKEN".into(), "hunter2".into())],
            keepalive: Duration::from_secs(5),
        };
        let m = MoshOptions {
            addr: ([127, 0, 0, 1], 60001).into(),
            key,
            cols: 80,
            rows: 24,
        };
        let text = format!("{o:?} {m:?}");
        for secret in ["012345", "ident", "kkkk", "107, 107", "hunter2"] {
            assert!(!text.contains(secret), "{secret} shows in {text}");
        }
    }
}
