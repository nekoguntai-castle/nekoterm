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
//! compare and set (a record is never replaced except by the Trust button, as a compare and set against the pin the review showed, written only when a connection to that host and port really starts). Missing setting = nothing pinned,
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

/// What [`replace_if`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Replaced {
    /// The stored pin was the expected one; it is now the new certificate.
    Done,
    /// The new certificate is already the stored pin (another tab trusted it): nothing to write.
    Already,
    /// The stored pin is not the one the review showed (`None`: no record any more). Nothing was
    /// written; the caller re-reads and shows the stored value.
    Changed(Option<String>),
}

/// Compare and set: replace the pin for `host:port` with `fingerprint` only if it is still
/// `expected_old` (the "Trusted before" the user saw). Only the "Trust the new certificate"
/// button does this. A damaged record or list is an error (nothing is written; it is never read
/// as "empty"). Other items are kept.
pub fn replace_if(
    s: &mut AppSettings,
    host: &str,
    port: u16,
    expected_old: &str,
    fingerprint: &str,
) -> Result<Replaced, String> {
    if !valid_fingerprint(fingerprint) || !valid_fingerprint(expected_old) {
        return Err("not a certificate fingerprint".into());
    }
    let t = target(host, port)?;
    let mut all = items(s)?;
    match find(&all, &t)? {
        Some(cur) if cur == fingerprint => Ok(Replaced::Already),
        Some(cur) if cur == expected_old => {
            all.retain(|i| belongs(i, &t).is_none());
            all.push(Value::String(format!("{t} {fingerprint}")));
            save(s, all);
            Ok(Replaced::Done)
        }
        other => Ok(Replaced::Changed(other)),
    }
}

/// [`replace_if`] in the store's write transaction, refused (nothing written) when the setting's
/// row cannot be parsed, like [`SnapshotPins::pin_if_absent`].
pub fn replace_if_in_store(
    store: &Store,
    host: &str,
    port: u16,
    expected_old: &str,
    fingerprint: &str,
) -> Result<Replaced, String> {
    let mut out = Err("not run".to_string());
    store
        .update_settings_guarded(SETTING_KEY, |s| {
            out = replace_if(s, host, port, expected_old, fingerprint)
        })
        .map_err(|e| format!("the settings cannot be written: {e}"))?;
    out
}

/// The pin stored for `host:port` right now (a damaged row is an error, never "nothing").
pub fn stored(store: &Store, host: &str, port: u16) -> Result<Option<String>, String> {
    match store.setting_is_corrupt(SETTING_KEY) {
        Ok(false) => store
            .settings()
            .map_err(|e| format!("the settings cannot be read: {e}"))
            .and_then(|s| lookup(&s, host, port)),
        Ok(true) => Err("the stored RDP certificate pins are damaged".to_string()),
        Err(e) => Err(format!("the settings cannot be read: {e}")),
    }
}

/// What opening the certificate Review should do, from the pin stored now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReviewState {
    /// Nothing to review any more (the shown certificate is already the pin, or no pin is
    /// stored): connect.
    Connect,
    /// Show this as "Trusted before".
    Show { old: String },
    /// The pin cannot be read: say so, open nothing.
    Unreadable(String),
}

pub fn review_state(stored: Result<Option<String>, String>, shown_now: &str) -> ReviewState {
    match stored {
        Ok(Some(cur)) if cur == shown_now => ReviewState::Connect,
        Ok(Some(cur)) => ReviewState::Show { old: cur },
        Ok(None) => ReviewState::Connect,
        Err(e) => ReviewState::Unreadable(e),
    }
}

/// The user clicked Trust for `old` -> `new` on `host:port`. Nothing is written then: the pin is
/// written by [`use_grant`] when a connection to that same host and port really starts, so a
/// reconnect that goes elsewhere (bookmark edited, unlock cancelled) leaves the stored pin alone.
#[derive(Clone, Debug)]
pub struct TrustGrant {
    pub host: String,
    pub port: u16,
    pub old: String,
    pub new: String,
    pub at: std::time::Instant,
}

/// What [`use_grant`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GrantUse {
    /// No grant, an expired one, or one for another host and port: nothing was written.
    Unused,
    Applied(Replaced),
    Failed(String),
}

/// Apply `grant` for the connection about to start to `host:port`. The grant is good only for
/// the same host and port and only as long as a requested reconnect is awaited
/// ([`crate::disconnect::RECONNECT_WAIT`]).
pub fn use_grant(
    store: &Store,
    grant: Option<&TrustGrant>,
    host: &str,
    port: u16,
    now: std::time::Instant,
) -> GrantUse {
    let Some(g) = grant else {
        return GrantUse::Unused;
    };
    let same = matches!((target(&g.host, g.port), target(host, port)), (Ok(a), Ok(b)) if a == b);
    if !same || !crate::disconnect::reconnect_pending(Some(g.at), now) {
        return GrantUse::Unused;
    }
    match replace_if_in_store(store, host, port, &g.old, &g.new) {
        Ok(r) => GrantUse::Applied(r),
        Err(e) => GrantUse::Failed(e),
    }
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
        replace_if(&mut s, "many", 0, A, B).expect("replace in place");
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
            assert!(replace_if(&mut s, host, 1, B, A).is_err(), "{host:?}");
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
        assert!(replace_if(&mut s, "h", 1, A, "SHA256:a b").is_err());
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
                replace_if(s, "h", 1, A, B).expect("replace");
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

    /// C1: Trust is a compare and set against the pin the review showed.
    #[test]
    fn trust_refuses_when_the_pin_changed_since_the_review_opened() {
        let mut s = AppSettings::default();
        pin_if_absent(&mut s, "h", 1, B).expect("another tab trusted B meanwhile");
        // The review was opened against A, for the certificate C.
        assert_eq!(
            replace_if(&mut s, "h", 1, A, C),
            Ok(Replaced::Changed(Some(B.into())))
        );
        assert_eq!(lookup(&s, "h", 1), Ok(Some(B.into())), "B must survive");
        // The same pin as the review showed: replaced, other records kept.
        pin_if_absent(&mut s, "other", 2, A).expect("pin");
        assert_eq!(replace_if(&mut s, "h", 1, B, C), Ok(Replaced::Done));
        assert_eq!(lookup(&s, "h", 1), Ok(Some(C.into())));
        assert_eq!(lookup(&s, "other", 2), Ok(Some(A.into())));
        // Another tab already trusted this very certificate: nothing to write.
        assert_eq!(replace_if(&mut s, "h", 1, A, C), Ok(Replaced::Already));
        // The record is gone: refused, not written.
        let mut empty = AppSettings::default();
        assert_eq!(
            replace_if(&mut empty, "h", 1, A, C),
            Ok(Replaced::Changed(None))
        );
        assert!(items(&empty).is_empty());
    }

    /// C1: opening the Review re-reads the pin.
    #[test]
    fn the_review_shows_the_stored_pin_and_skips_itself_when_already_trusted() {
        assert_eq!(
            review_state(Ok(Some(B.into())), C),
            ReviewState::Show { old: B.into() }
        );
        assert_eq!(review_state(Ok(Some(C.into())), C), ReviewState::Connect);
        assert_eq!(review_state(Ok(None), C), ReviewState::Connect);
        assert!(matches!(
            review_state(Err("damaged".into()), C),
            ReviewState::Unreadable(_)
        ));
    }

    /// C2: a grant for one host never writes the pin of another (the bookmark was edited).
    #[test]
    fn trust_then_bookmark_host_changed_does_not_write_the_old_hosts_pin() {
        use std::time::{Duration, Instant};
        let store = Store::open_in_memory().expect("store");
        store
            .update_settings(|s| {
                pin_if_absent(s, "old.example", 3389, A).expect("pin");
            })
            .expect("write");
        let t0 = Instant::now();
        let grant = TrustGrant {
            host: "Old.Example".into(),
            port: 3389,
            old: A.into(),
            new: B.into(),
            at: t0,
        };
        let soon = t0 + Duration::from_secs(1);
        // The reconnect goes to another host or port: nothing is written anywhere.
        for (h, p) in [("new.example", 3389), ("old.example", 3390)] {
            assert_eq!(
                use_grant(&store, Some(&grant), h, p, soon),
                GrantUse::Unused
            );
        }
        let s = store.settings().expect("settings");
        assert_eq!(lookup(&s, "old.example", 3389), Ok(Some(A.into())));
        assert_eq!(lookup(&s, "new.example", 3389), Ok(None));
        // An expired grant (the unlock was cancelled) writes nothing either.
        let late = t0 + crate::disconnect::RECONNECT_WAIT;
        assert_eq!(
            use_grant(&store, Some(&grant), "old.example", 3389, late),
            GrantUse::Unused
        );
        assert_eq!(
            use_grant(&store, None, "old.example", 3389, soon),
            GrantUse::Unused
        );
        let s = store.settings().expect("settings");
        assert_eq!(lookup(&s, "old.example", 3389), Ok(Some(A.into())));
        // The same host and port, in time: written.
        assert_eq!(
            use_grant(&store, Some(&grant), "OLD.example", 3389, soon),
            GrantUse::Applied(Replaced::Done)
        );
        let s = store.settings().expect("settings");
        assert_eq!(lookup(&s, "old.example", 3389), Ok(Some(B.into())));
        // And a pin another tab changed in the meantime is not overwritten.
        let other = TrustGrant {
            old: A.into(),
            new: C.into(),
            ..grant
        };
        assert_eq!(
            use_grant(&store, Some(&other), "old.example", 3389, soon),
            GrantUse::Applied(Replaced::Changed(Some(B.into())))
        );
    }

    /// C6: a damaged list is never read as empty and never rewritten by Trust.
    #[test]
    fn trust_with_a_corrupt_pins_row_writes_nothing() {
        // A value that is not a list.
        let mut s = with_items(serde_json::json!("{not a list"));
        let before = s.extra.get(SETTING_KEY).cloned();
        assert!(replace_if(&mut s, "h", 1, A, B).is_err());
        assert_eq!(s.extra.get(SETTING_KEY).cloned(), before);
        // A damaged record for the host, and two different records for it.
        for list in [
            serde_json::json!(["h:1 garbage", format!("x:2 {C}")]),
            serde_json::json!([format!("h:1 {A}"), format!("h:1 {B}")]),
        ] {
            let mut s = with_items(list.clone());
            assert!(replace_if(&mut s, "h", 1, A, C).is_err());
            assert_eq!(s.extra.get(SETTING_KEY), Some(&list));
        }
        // Through the store, with a pin present: the write goes through the guarded update.
        let store = Store::open_in_memory().expect("store");
        store
            .update_settings(|s| {
                pin_if_absent(s, "h", 1, A).expect("pin");
                pin_if_absent(s, "k", 1, B).expect("pin");
            })
            .expect("write");
        assert_eq!(
            replace_if_in_store(&store, "h", 1, A, C),
            Ok(Replaced::Done)
        );
        let s = store.settings().expect("settings");
        assert_eq!(lookup(&s, "k", 1), Ok(Some(B.into())), "others survive");
    }
}
