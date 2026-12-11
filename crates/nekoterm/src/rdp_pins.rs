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
//! lower-cased), at most [`MAX_RECORDS`] (a full list refuses a new host; nothing is evicted).
//! Anything that cannot be read (a damaged record or list, a host that cannot be written back, a
//! store that cannot be read) refuses the connection: it never counts as "nothing pinned". The
//! pin is read once before the connection starts and written after the TLS handshake as one
//! compare and set (a record is never replaced except by the Trust button). Missing setting = nothing pinned,
//! so no schema migration is needed. A pin is not tied to the bookmark: two bookmarks for the
//! same host and port share it, and deleting a bookmark leaves it.

use nekoterm_core::remote_desktop::{CertPins, PinOutcome};
use nekoterm_store::{AppSettings, Store};
use serde_json::Value;

/// The machine-local setting that holds the pins.
pub const SETTING_KEY: &str = "ui.rdp_cert_pins";
/// At most this many records. A new host is refused when the list is full; nothing is evicted
/// (an evicted pin would let the next certificate for that host be pinned unasked).
pub const MAX_RECORDS: usize = 256;

/// `host:port` as written in a record. A host that could not be read back (empty, white space or
/// control characters) is refused: it would be "first use" on every connect.
fn target(host: &str, port: u16) -> Result<String, String> {
    let h = host.trim().to_ascii_lowercase();
    if h.is_empty() || h.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("this host name cannot be pinned".into());
    }
    Ok(format!("{h}:{port}"))
}

/// Exactly what core writes: `SHA256:` and the 43 base64 characters of a SHA-256 without
/// padding. Anything else in a record (very long text, control or bidirectional characters)
/// is damage, so it can never reach the banner.
fn valid_fingerprint(fp: &str) -> bool {
    fp.strip_prefix("SHA256:").is_some_and(|b| {
        b.len() == 43
            && b.bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'+' || c == b'/')
    })
}

/// The list as stored, every item kept as it is (unrelated or damaged items must survive a write).
/// A value that is not a list is damage: `Err`.
fn items(s: &AppSettings) -> Result<Vec<Value>, String> {
    match s.extra.get(SETTING_KEY) {
        None => Ok(Vec::new()),
        Some(Value::Array(a)) => Ok(a.clone()),
        Some(_) => Err("the stored RDP certificate pins are damaged".into()),
    }
}

/// Does `item` belong to `target`? `Some(Ok(fp))` a good record, `Some(Err)` a record for this
/// host that cannot be read (it counts as present), `None` not about this host.
fn belongs(item: &Value, t: &str) -> Option<Result<String, ()>> {
    let r = item.as_str()?;
    let (token, rest) = match r.split_once(' ') {
        Some((a, b)) => (a, Some(b)),
        None => (r, None),
    };
    if !token.eq_ignore_ascii_case(t) {
        return None;
    }
    Some(match rest {
        Some(fp) if valid_fingerprint(fp) => Ok(fp.to_string()),
        _ => Err(()),
    })
}

fn find(all: &[Value], t: &str) -> Result<Option<String>, String> {
    let mut found: Option<String> = None;
    for m in all.iter().filter_map(|i| belongs(i, t)) {
        match (m, &found) {
            (Ok(fp), None) => found = Some(fp),
            (Ok(fp), Some(first)) if fp == *first => {}
            // A damaged record, or two different ones, for the same host.
            _ => return Err("the stored pin for this host is damaged".into()),
        }
    }
    Ok(found)
}

fn save(s: &mut AppSettings, all: Vec<Value>) {
    s.extra.insert(SETTING_KEY.into(), Value::Array(all));
}

/// The fingerprint pinned for `host:port`. `Err`: it cannot be told (a damaged record, a damaged
/// list, a host that cannot be pinned): the connection is refused.
pub fn lookup(s: &AppSettings, host: &str, port: u16) -> Result<Option<String>, String> {
    let t = target(host, port)?;
    find(&items(s)?, &t)
}

/// Pin `fingerprint` for `host:port` only if nothing is there (called inside the store's write
/// transaction, so it is one compare and set). Never replaces; a damaged record is "present".
pub fn pin_if_absent(
    s: &mut AppSettings,
    host: &str,
    port: u16,
    fingerprint: &str,
) -> Result<PinOutcome, String> {
    if !valid_fingerprint(fingerprint) {
        return Err("not a certificate fingerprint".into());
    }
    let t = target(host, port)?;
    let mut all = items(s)?;
    if let Some(old) = find(&all, &t)? {
        return Ok(PinOutcome::Existing(old));
    }
    if all.len() >= MAX_RECORDS {
        return Err(format!(
            "the list of pinned RDP certificates is full ({MAX_RECORDS} hosts); remove an entry from the setting {SETTING_KEY} first"
        ));
    }
    all.push(Value::String(format!("{t} {fingerprint}")));
    save(s, all);
    Ok(PinOutcome::Pinned)
}

/// Replace the pin for `host:port` (only the "Trust the new certificate" button does this; it
/// also repairs a damaged record for the host). Other items are kept.
pub fn replace(
    s: &mut AppSettings,
    host: &str,
    port: u16,
    fingerprint: &str,
) -> Result<(), String> {
    if !valid_fingerprint(fingerprint) {
        return Err("not a certificate fingerprint".into());
    }
    let t = target(host, port)?;
    let mut all = items(s)?;
    let before = all.len();
    all.retain(|i| belongs(i, &t).is_none());
    if all.len() == before && before >= MAX_RECORDS {
        return Err(format!(
            "the list of pinned RDP certificates is full ({MAX_RECORDS} hosts); remove an entry from the setting {SETTING_KEY} first"
        ));
    }
    all.push(Value::String(format!("{t} {fingerprint}")));
    save(s, all);
    Ok(())
}

/// The engine's view of the pins for one connection. The pin for the host is read ONCE, on the
/// UI side before the connection starts, so the TLS handshake never touches the database; the
/// write after the handshake is a compare and set in the store. An unreadable store is kept as
/// an error and refuses the handshake.
pub struct SnapshotPins {
    store: Store,
    target: Result<String, String>,
    snapshot: Result<Option<String>, String>,
}

impl SnapshotPins {
    pub fn load(store: &Store, host: &str, port: u16) -> Self {
        // A row that is not valid JSON reads as "nothing stored" through the store; for a security
        // record that is damage, not first use.
        let snapshot = match store.setting_is_corrupt(SETTING_KEY) {
            Ok(false) => store
                .settings()
                .map_err(|e| format!("the settings cannot be read: {e}"))
                .and_then(|s| lookup(&s, host, port)),
            Ok(true) => Err("the stored RDP certificate pins are damaged".to_string()),
            Err(e) => Err(format!("the settings cannot be read: {e}")),
        };
        Self {
            store: store.clone(),
            target: target(host, port),
            snapshot,
        }
    }
}

impl CertPins for SnapshotPins {
    fn pinned(&self, host: &str, port: u16) -> Result<Option<String>, String> {
        if target(host, port)? != *self.target.as_ref().map_err(|e| e.clone())? {
            return Err("the pin snapshot is for another host".into());
        }
        self.snapshot.clone()
    }

    fn pin_if_absent(
        &self,
        host: &str,
        port: u16,
        fingerprint: &str,
    ) -> Result<PinOutcome, String> {
        let mut out = Err("not run".to_string());
        self.store
            .update_settings_guarded(SETTING_KEY, |s| {
                out = pin_if_absent(s, host, port, fingerprint)
            })
            .map_err(|e| format!("the settings cannot be written: {e}"))?;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    const B: &str = "SHA256:BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";
    const C: &str = "SHA256:CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC";
    const OK: &str = "SHA256:ooooooooooooooooooooooooooooooooooooooooooo";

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

    /// Review: only the exact form core produces is a fingerprint (`SHA256:` and 43 base64
    /// characters, no padding); anything else is a damaged record, never text for the banner.
    #[test]
    fn only_the_exact_no_pad_sha256_form_is_a_fingerprint() {
        let good = format!("SHA256:{}", "A".repeat(43));
        assert!(valid_fingerprint(&good));
        assert!(valid_fingerprint(&format!("SHA256:{}+/", "b".repeat(41))));
        for bad in [
            format!("SHA256:{}", "A".repeat(42)),
            format!("SHA256:{}", "A".repeat(44)),
            format!("SHA256:{}=", "A".repeat(42)),
            format!("SHA256:{}\u{202e}", "A".repeat(42)),
            format!("SHA256:{}\u{ff21}", "A".repeat(42)),
            format!("sha256:{}", "A".repeat(43)),
            format!("SHA256:{}", "A".repeat(5000)),
            String::new(),
        ] {
            assert!(!valid_fingerprint(&bad), "{bad:?}");
        }
        // A record carrying such a value is damaged for its host: refuse.
        let s = with_items(serde_json::json!([format!(
            "h:1 SHA256:{}\u{202e}",
            "A".repeat(42)
        )]));
        assert!(lookup(&s, "h", 1).is_err());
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
        let mut s = with_items(serde_json::json!([
            "h:1 not-a-fingerprint",
            format!("h:2 {OK}")
        ]));
        assert!(lookup(&s, "h", 1).is_err());
        assert!(pin_if_absent(&mut s, "h", 1, B).is_err());
        assert_eq!(items(&s)[0], serde_json::json!("h:1 not-a-fingerprint"));
        assert_eq!(lookup(&s, "h", 2), Ok(Some(OK.into())));
        // A value that is not a list at all is damaged too.
        let s = with_items(serde_json::json!("oops"));
        assert!(lookup(&s, "h", 1).is_err());
    }

    /// Unrelated junk is ignored by lookups and survives every write.
    #[test]
    fn unrelated_junk_survives_a_write() {
        let mut s = with_items(serde_json::json!(["nonsense", 5, format!("h:2 {OK}")]));
        assert_eq!(lookup(&s, "h", 1), Ok(None));
        pin_if_absent(&mut s, "h", 1, A).expect("pinned");
        let v = items(&s);
        assert!(v.contains(&serde_json::json!("nonsense")));
        assert!(v.contains(&serde_json::json!(5)));
        assert!(v.contains(&serde_json::json!(format!("h:2 {OK}"))));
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
        assert_eq!(
            lookup(&s, "many", 0),
            Ok(Some(A.into())),
            "the oldest stays"
        );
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
            pins.pin_if_absent("h", 1, C),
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
