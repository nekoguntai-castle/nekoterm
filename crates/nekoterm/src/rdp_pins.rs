//! Pinned RDP certificates (trust on first use).
//!
//! Once a bookmark says "accept self-signed", the first certificate the server shows is pinned
//! (SHA-256 of the leaf, as `SHA256:<base64>`) for that host and port. Later connects accept only
//! that certificate; a different one is refused during the TLS handshake, before any credential is
//! sent, and the pane asks the user whether to trust the new one (like OpenSSH's changed-host-key
//! warning). The engine (`nekoterm_core::remote_desktop::CertPins`) asks, this file stores.
//!
//! The pins are records `"<host>:<port> SHA256:<base64>"` in the machine-local setting
//! [`SETTING_KEY`]: not exported, not synced, one record per host and port (the host is
//! lower-cased), at most [`MAX_RECORDS`] (the oldest go first). Missing setting = nothing pinned,
//! so no schema migration is needed. A pin is not tied to the bookmark: two bookmarks for the
//! same host and port share it, and deleting a bookmark leaves it.

use nekoterm_core::remote_desktop::CertPins;
use nekoterm_store::{AppSettings, Store};

/// The machine-local setting that holds the pins.
pub const SETTING_KEY: &str = "ui.rdp_cert_pins";
/// More records than this are never kept (the oldest go first).
pub const MAX_RECORDS: usize = 256;

fn target(host: &str, port: u16) -> String {
    format!("{}:{port}", host.trim().to_ascii_lowercase())
}

fn valid_fingerprint(fp: &str) -> bool {
    fp.starts_with("SHA256:") && !fp.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn parts(record: &str) -> Option<(&str, &str)> {
    let (t, fp) = record.split_once(' ')?;
    (t.rsplit_once(':').is_some() && valid_fingerprint(fp)).then_some((t, fp))
}

fn stored(s: &AppSettings) -> Vec<String> {
    s.extra
        .get(SETTING_KEY)
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str())
                .filter(|r| parts(r).is_some())
                .map(str::to_string)
                .take(MAX_RECORDS)
                .collect()
        })
        .unwrap_or_default()
}

/// The fingerprint pinned for `host:port`.
pub fn lookup(s: &AppSettings, host: &str, port: u16) -> Option<String> {
    let t = target(host, port);
    stored(s).iter().find_map(|r| {
        parts(r)
            .filter(|(rt, _)| *rt == t)
            .map(|(_, fp)| fp.to_string())
    })
}

/// Pin `fingerprint` for `host:port`, replacing an earlier pin. Returns whether anything changed.
pub fn set(s: &mut AppSettings, host: &str, port: u16, fingerprint: &str) -> bool {
    if !valid_fingerprint(fingerprint) {
        return false;
    }
    let t = target(host, port);
    let before = stored(s);
    let mut all: Vec<String> = before
        .iter()
        .filter(|r| parts(r).is_none_or(|(rt, _)| rt != t))
        .cloned()
        .collect();
    all.push(format!("{t} {fingerprint}"));
    let skip = all.len().saturating_sub(MAX_RECORDS);
    let all: Vec<String> = all.into_iter().skip(skip).collect();
    let changed = all != before;
    s.extra.insert(SETTING_KEY.into(), serde_json::json!(all));
    changed
}

/// Forget the pin for `host:port`. Returns whether one was removed.
pub fn forget(s: &mut AppSettings, host: &str, port: u16) -> bool {
    let t = target(host, port);
    let before = stored(s);
    let all: Vec<String> = before
        .iter()
        .filter(|r| parts(r).is_none_or(|(rt, _)| rt != t))
        .cloned()
        .collect();
    let changed = all.len() != before.len();
    if all.is_empty() {
        s.extra.remove(SETTING_KEY);
    } else {
        s.extra.insert(SETTING_KEY.into(), serde_json::json!(all));
    }
    changed
}

/// The engine's view of the pins, backed by the store (short blocking SQLite calls, made on the
/// connection's task).
pub struct StorePins(pub Store);

impl CertPins for StorePins {
    fn pinned(&self, host: &str, port: u16) -> Option<String> {
        // A store that cannot be read pins nothing new and matches nothing: the first-use path
        // then pins again, which cannot succeed either. Never a silent accept of a changed
        // certificate, because a readable pin always wins.
        let s = self.0.settings().ok()?;
        lookup(&s, host, port)
    }

    fn pin(&self, host: &str, port: u16, fingerprint: &str) {
        let _ = self.0.update_settings(|s| {
            set(s, host, port, fingerprint);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "SHA256:AAAA";
    const B: &str = "SHA256:BBBB";

    #[test]
    fn a_pin_is_per_host_and_port_and_case_insensitive() {
        let mut s = AppSettings::default();
        assert!(set(&mut s, "Win.Example", 3389, A));
        assert_eq!(lookup(&s, "win.example", 3389).as_deref(), Some(A));
        assert_eq!(lookup(&s, "win.example", 3390), None);
        assert_eq!(lookup(&s, "other.example", 3389), None);
    }

    #[test]
    fn setting_again_replaces_and_forget_removes() {
        let mut s = AppSettings::default();
        set(&mut s, "h", 1, A);
        set(&mut s, "h", 1, B);
        assert_eq!(lookup(&s, "h", 1).as_deref(), Some(B));
        assert_eq!(stored(&s).len(), 1);
        assert!(forget(&mut s, "h", 1));
        assert!(!s.extra.contains_key(SETTING_KEY));
        assert!(!forget(&mut s, "h", 1));
    }

    #[test]
    fn junk_records_are_ignored_and_the_list_is_capped() {
        let mut s = AppSettings::default();
        s.extra.insert(
            SETTING_KEY.into(),
            serde_json::json!(["nonsense", 5, "h:1 not-a-fingerprint", "h:2 SHA256:ok"]),
        );
        assert_eq!(lookup(&s, "h", 1), None);
        assert_eq!(lookup(&s, "h", 2).as_deref(), Some("SHA256:ok"));
        assert!(!set(&mut s, "h", 3, "bad fingerprint"));
        for i in 0..(MAX_RECORDS as u16 + 10) {
            set(&mut s, "many", i, A);
        }
        assert_eq!(stored(&s).len(), MAX_RECORDS);
        assert_eq!(lookup(&s, "many", 0), None, "the oldest went first");
    }

    #[test]
    fn the_store_round_trip_and_never_export() {
        let store = Store::open_in_memory().expect("store");
        let pins = StorePins(store.clone());
        assert_eq!(pins.pinned("h", 3389), None);
        pins.pin("h", 3389, A);
        assert_eq!(pins.pinned("h", 3389).as_deref(), Some(A));
        assert!(!nekoterm_store::settings::PORTABLE_SETTINGS.contains(&SETTING_KEY));
    }
}
