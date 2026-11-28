//! Host keys trusted for one session only (a "private" connection).
//!
//! A private connection still checks the host key against `known_hosts` exactly like any other,
//! and still asks about a new or changed key. What differs is what an accepted key does: it is
//! remembered here, in memory, and never written to `known_hosts`. The set is shared by every
//! connection made from one [`ConnectOptions`](super::ConnectOptions) (a reconnect of the same
//! tab, the Files pane of that tab), so the question is not asked twice for the same key, and it is
//! gone when the last of them is dropped.

use std::collections::HashSet;
use std::sync::Mutex;

/// What was trusted: the name and port the key is looked up under, and the key's SHA-256
/// fingerprint. A different key for the same host is a different entry (and is asked about).
#[derive(Debug, Default)]
pub struct SessionHostKeys {
    keys: Mutex<HashSet<(String, u16, String)>>,
}

impl SessionHostKeys {
    pub fn new() -> SessionHostKeys {
        SessionHostKeys::default()
    }

    fn norm(host: &str) -> String {
        host.to_lowercase()
    }

    /// Trust `fingerprint` for `host:port` until this set is dropped.
    pub fn trust(&self, host: &str, port: u16, fingerprint: &str) {
        self.keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert((Self::norm(host), port, fingerprint.to_string()));
    }

    pub fn is_trusted(&self, host: &str, port: u16, fingerprint: &str) -> bool {
        self.keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&(Self::norm(host), port, fingerprint.to_string()))
    }

    pub fn len(&self) -> usize {
        self.keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trust_is_per_host_port_and_key() {
        let s = SessionHostKeys::new();
        assert!(s.is_empty());
        s.trust("Example.COM", 22, "SHA256:aaa");
        assert!(s.is_trusted("example.com", 22, "SHA256:aaa"));
        assert!(
            !s.is_trusted("example.com", 22, "SHA256:bbb"),
            "another key"
        );
        assert!(
            !s.is_trusted("example.com", 2222, "SHA256:aaa"),
            "another port"
        );
        assert!(!s.is_trusted("other.com", 22, "SHA256:aaa"), "another host");
        assert_eq!(s.len(), 1);
    }
}
