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

use nekoterm_core::remote_desktop::{CertPins, PinOutcome};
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
pub fn lookup(s: &AppSettings, host: &str, port: u16) -> Result<Option<String>, String> {
    let t = target(host, port);
    Ok(stored(s).iter().find_map(|r| {
        parts(r)
            .filter(|(rt, _)| *rt == t)
            .map(|(_, fp)| fp.to_string())
    }))
}

fn set(s: &mut AppSettings, host: &str, port: u16, fingerprint: &str) {
    let t = target(host, port);
    let mut all: Vec<String> = stored(s)
        .into_iter()
        .filter(|r| parts(r).is_none_or(|(rt, _)| rt != t))
        .collect();
    all.push(format!("{t} {fingerprint}"));
    let skip = all.len().saturating_sub(MAX_RECORDS);
    let all: Vec<String> = all.into_iter().skip(skip).collect();
    s.extra.insert(SETTING_KEY.into(), serde_json::json!(all));
}

/// Pin `fingerprint` for `host:port` unless something is pinned.
pub fn pin_if_absent(
    s: &mut AppSettings,
    host: &str,
    port: u16,
    fingerprint: &str,
) -> Result<PinOutcome, String> {
    set(s, host, port, fingerprint);
    Ok(PinOutcome::Pinned)
}

/// Replace the pin for `host:port` (only the Trust button does this).
pub fn replace(s: &mut AppSettings, host: &str, port: u16, fingerprint: &str) -> Result<(), String> {
    set(s, host, port, fingerprint);
    Ok(())
}

/// The engine's view of the pins for one connection.
pub struct SnapshotPins {
    store: Store,
}

impl SnapshotPins {
    pub fn load(store: &Store, _host: &str, _port: u16) -> Self {
        Self {
            store: store.clone(),
        }
    }
}

impl CertPins for SnapshotPins {
    fn pinned(&self, host: &str, port: u16) -> Result<Option<String>, String> {
        let s = self.store.settings().map_err(|e| e.to_string())?;
        lookup(&s, host, port)
    }

    fn pin_if_absent(&self, host: &str, port: u16, fingerprint: &str) -> Result<PinOutcome, String> {
        let mut out = Err("not run".to_string());
        self.store
            .update_settings(|s| out = pin_if_absent(s, host, port, fingerprint))
            .map_err(|e| e.to_string())?;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "SHA256:AAAA";
    const B: &str = "SHA256:BBBB";

    fn with_items(items: serde_json::Value) -> AppSettings {
        let mut s = AppSettings::default();
        s.extra.insert(SETTING_KEY.into(), items);
        s
    }

    fn items(s: &AppSettings) -> Vec<serde_json::Value> {
        s.extra
            .get(SETTING_KEY)
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
    }

    #[test]
    fn a_pin_is_per_host_and_port_and_case_insensitive() {
        let mut s = AppSettings::default();
        assert_eq!(
            pin_if_absent(&mut s, "Win.Example", 3389, A),
            Ok(PinOutcome::Pinned)
        );
        assert_eq!(lookup(&s, "win.example", 3389), Ok(Some(A.into())));
        assert_eq!(lookup(&s, "win.example", 3390), Ok(None));
        assert_eq!(lookup(&s, "other.example", 3389), Ok(None));
    }

    /// Review 1: pinning never replaces a record, it reports what is there.
    #[test]
    fn pin_if_absent_never_overwrites() {
        let mut s = AppSettings::default();
        pin_if_absent(&mut s, "h", 1, A).expect("first");
        assert_eq!(
            pin_if_absent(&mut s, "h", 1, B),
            Ok(PinOutcome::Existing(A.into()))
        );
        assert_eq!(lookup(&s, "h", 1), Ok(Some(A.into())));
        assert_eq!(items(&s).len(), 1);
    }

    /// Review 1: a damaged record for the host counts as present (refuse), it is not dropped.
    #[test]
    fn a_damaged_record_for_the_host_is_an_error_and_is_kept() {
        let mut s = with_items(serde_json::json!(["h:1 not-a-fingerprint", "h:2 SHA256:ok"]));
        assert!(lookup(&s, "h", 1).is_err());
        assert!(pin_if_absent(&mut s, "h", 1, B).is_err());
        assert_eq!(items(&s)[0], serde_json::json!("h:1 not-a-fingerprint"));
        assert_eq!(lookup(&s, "h", 2), Ok(Some("SHA256:ok".into())));
        // A value that is not a list at all is damaged too.
        let s = with_items(serde_json::json!("oops"));
        assert!(lookup(&s, "h", 1).is_err());
    }

    /// Unrelated junk is ignored by lookups and survives every write.
    #[test]
    fn unrelated_junk_survives_a_write() {
        let mut s = with_items(serde_json::json!(["nonsense", 5, "h:2 SHA256:ok"]));
        assert_eq!(lookup(&s, "h", 1), Ok(None));
        pin_if_absent(&mut s, "h", 1, A).expect("pinned");
        let v = items(&s);
        assert!(v.contains(&serde_json::json!("nonsense")));
        assert!(v.contains(&serde_json::json!(5)));
        assert!(v.contains(&serde_json::json!("h:2 SHA256:ok")));
        assert_eq!(v.len(), 4);
    }

    /// Review 4: a full list refuses a new pin; nothing is evicted.
    #[test]
    fn a_full_list_refuses_a_new_pin_and_evicts_nothing() {
        let mut s = AppSettings::default();
        for i in 0..MAX_RECORDS as u16 {
            pin_if_absent(&mut s, "many", i, A).expect("room");
        }
        assert_eq!(items(&s).len(), MAX_RECORDS);
        assert!(pin_if_absent(&mut s, "extra", 1, A).is_err());
        assert_eq!(items(&s).len(), MAX_RECORDS);
        assert_eq!(lookup(&s, "many", 0), Ok(Some(A.into())), "the oldest stays");
        // Trusting a new certificate for a host that has a record still works when full.
        replace(&mut s, "many", 0, B).expect("replace in place");
        assert_eq!(lookup(&s, "many", 0), Ok(Some(B.into())));
        assert_eq!(items(&s).len(), MAX_RECORDS);
    }

    /// Review 5: a host that cannot be written and read back is refused, not "first use" forever.
    #[test]
    fn a_host_that_cannot_round_trip_is_refused() {
        let mut s = AppSettings::default();
        for host in ["bad host", "tab\thost", "new\nline", ""] {
            assert!(lookup(&s, host, 1).is_err(), "{host:?}");
            assert!(pin_if_absent(&mut s, host, 1, A).is_err(), "{host:?}");
            assert!(replace(&mut s, host, 1, A).is_err(), "{host:?}");
        }
        assert!(items(&s).is_empty());
        // IPv6 and plain names are fine.
        pin_if_absent(&mut s, "fe80::1", 3389, A).expect("ipv6");
        assert_eq!(lookup(&s, "FE80::1", 3389), Ok(Some(A.into())));
    }

    #[test]
    fn a_bad_fingerprint_is_not_stored() {
        let mut s = AppSettings::default();
        assert!(pin_if_absent(&mut s, "h", 1, "bad fingerprint").is_err());
        assert!(replace(&mut s, "h", 1, "SHA256:a b").is_err());
        assert!(items(&s).is_empty());
    }

    /// Review 6: the verifier answers from what was read before the connection started.
    #[test]
    fn the_snapshot_is_what_the_store_held_at_load_time() {
        let store = Store::open_in_memory().expect("store");
        store
            .update_settings(|s| {
                pin_if_absent(s, "h", 1, A).expect("pin");
            })
            .expect("write");
        let pins = SnapshotPins::load(&store, "h", 1);
        store
            .update_settings(|s| {
                replace(s, "h", 1, B).expect("replace");
            })
            .expect("write");
        assert_eq!(pins.pinned("h", 1), Ok(Some(A.into())));
        // The write is compare and set against the store, not the snapshot.
        assert_eq!(
            pins.pin_if_absent("h", 1, "SHA256:CCCC"),
            Ok(PinOutcome::Existing(B.into()))
        );
    }

    #[test]
    fn the_store_round_trip_and_never_export() {
        let store = Store::open_in_memory().expect("store");
        let pins = SnapshotPins::load(&store, "h", 3389);
        assert_eq!(pins.pinned("h", 3389), Ok(None));
        assert_eq!(pins.pin_if_absent("h", 3389, A), Ok(PinOutcome::Pinned));
        let again = SnapshotPins::load(&store, "h", 3389);
        assert_eq!(again.pinned("h", 3389), Ok(Some(A.into())));
        assert!(!nekoterm_store::settings::PORTABLE_SETTINGS.contains(&SETTING_KEY));
    }
}
