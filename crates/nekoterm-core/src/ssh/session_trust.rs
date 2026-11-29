//! Host keys trusted for one session only (a "private" connection).
//!
//! A private connection still checks the host key against `known_hosts` exactly like any other,
//! and still asks about a new or changed key. What differs is what an accepted key does: it is
//! remembered here, in memory, and never written to `known_hosts`. The set is shared by every
//! connection made from one [`ConnectOptions`](super::ConnectOptions) (a reconnect of the same
//! tab, the Files pane of that tab), so the same question is not asked twice, and it is gone when
//! the last of them is dropped.
//!
//! What was accepted is remembered together with the circumstances it was accepted in
//! ([`SessionBasis`]): a key accepted as *new* does not silently pass later as a *changed* key
//! (someone may have written another key for the host into `known_hosts` meanwhile), and a
//! changed-key acceptance holds only while the keys on record are the same ones that were on
//! record then. In every other case the question is asked again.

use std::collections::HashMap;
use std::sync::Mutex;

/// What `known_hosts` said when the user accepted a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionBasis {
    /// Nothing was recorded for this host and key type.
    Unknown,
    /// A different key of the same type was recorded: these fingerprints, sorted.
    Changed(Vec<String>),
}

impl SessionBasis {
    /// The basis of a changed-key question over these recorded fingerprints (order does not matter).
    pub fn changed<'a>(recorded: impl IntoIterator<Item = &'a str>) -> SessionBasis {
        let mut v: Vec<String> = recorded.into_iter().map(str::to_string).collect();
        v.sort();
        v.dedup();
        SessionBasis::Changed(v)
    }
}

/// What was trusted: the name and port the key is looked up under and the key's SHA-256
/// fingerprint, with the basis it was accepted on. A different key for the same host is a
/// different entry (and is asked about).
#[derive(Debug, Default)]
pub struct SessionHostKeys {
    keys: Mutex<HashMap<(String, u16, String), Vec<SessionBasis>>>,
}

impl SessionHostKeys {
    pub fn new() -> SessionHostKeys {
        SessionHostKeys::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<(String, u16, String), Vec<SessionBasis>>> {
        self.keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn key(host: &str, port: u16, fingerprint: &str) -> (String, u16, String) {
        (host.to_lowercase(), port, fingerprint.to_string())
    }

    /// Trust `fingerprint` for `host:port` on `basis` until this set is dropped.
    pub fn trust(&self, host: &str, port: u16, fingerprint: &str, basis: SessionBasis) {
        let mut g = self.lock();
        let v = g.entry(Self::key(host, port, fingerprint)).or_default();
        if !v.contains(&basis) {
            v.push(basis);
        }
    }

    /// Was `fingerprint` accepted for `host:port` on exactly this basis?
    pub fn is_trusted(
        &self,
        host: &str,
        port: u16,
        fingerprint: &str,
        basis: &SessionBasis,
    ) -> bool {
        self.lock()
            .get(&Self::key(host, port, fingerprint))
            .is_some_and(|v| v.contains(basis))
    }

    /// Number of (host, port, key) entries.
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trust_is_per_host_port_key_and_basis() {
        let s = SessionHostKeys::new();
        assert!(s.is_empty());
        let u = SessionBasis::Unknown;
        s.trust("Example.COM", 22, "SHA256:aaa", u.clone());
        assert!(s.is_trusted("example.com", 22, "SHA256:aaa", &u));
        assert!(
            !s.is_trusted("example.com", 22, "SHA256:bbb", &u),
            "another key"
        );
        assert!(
            !s.is_trusted("example.com", 2222, "SHA256:aaa", &u),
            "another port"
        );
        assert!(
            !s.is_trusted("other.com", 22, "SHA256:aaa", &u),
            "another host"
        );
        assert_eq!(s.len(), 1);
    }

    #[test]
    fn a_key_accepted_as_new_is_not_trusted_as_changed_and_the_reverse() {
        let s = SessionHostKeys::new();
        let changed = SessionBasis::changed(["SHA256:old1", "SHA256:old2"]);
        s.trust("h", 22, "SHA256:new", SessionBasis::Unknown);
        assert!(!s.is_trusted("h", 22, "SHA256:new", &changed));
        s.trust("h", 22, "SHA256:other", changed.clone());
        assert!(!s.is_trusted("h", 22, "SHA256:other", &SessionBasis::Unknown));
        assert!(s.is_trusted("h", 22, "SHA256:other", &changed));
    }

    #[test]
    fn a_changed_key_acceptance_holds_only_for_the_same_recorded_keys() {
        let s = SessionHostKeys::new();
        s.trust(
            "h",
            22,
            "SHA256:new",
            SessionBasis::changed(["SHA256:b", "SHA256:a"]),
        );
        assert!(s.is_trusted(
            "h",
            22,
            "SHA256:new",
            &SessionBasis::changed(["SHA256:a", "SHA256:b"])
        ));
        assert!(!s.is_trusted("h", 22, "SHA256:new", &SessionBasis::changed(["SHA256:a"])));
        assert!(!s.is_trusted("h", 22, "SHA256:new", &SessionBasis::changed(["SHA256:c"])));
    }
}
