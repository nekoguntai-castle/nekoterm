//! Pinned certificates (RDP, VNC) (trust on first use).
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
//! compare and set. A record is never replaced except by the Trust button: a compare and set
//! against the pin the review showed, written only when a connection to that host and port really
//! starts. Missing setting = nothing pinned,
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
/// Where the user manages the pins: named in every error that can be fixed there.
pub const LIST_NAME: &str = "Settings > Security > Advanced > Pinned certificates (RDP, VNC)";

/// The host as the pin key has it: trimmed, lower-cased, without the brackets of an IPv6 literal
/// and without one trailing dot (`win.example.` is `win.example`, `[fe80::1]` is `fe80::1`). The
/// pin is for the name as typed after that: `win`, `win.corp` and `10.0.0.5` are three hosts.
/// A host that could not be read back (empty, white space or control characters) is refused: it
/// would be "first use" on every connect.
fn normalize_host(host: &str) -> Result<String, String> {
    let mut h = host.trim().to_ascii_lowercase();
    if let Some(inner) = h.strip_prefix('[').and_then(|x| x.strip_suffix(']')) {
        h = inner.to_string();
    }
    if let Some(x) = h.strip_suffix('.') {
        h = x.to_string();
    }
    if h.is_empty() || h.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("this host name cannot be pinned".into());
    }
    Ok(h)
}

/// `host:port` as written in a record, with the host normalised ([`normalize_host`]).
pub(crate) fn target(host: &str, port: u16) -> Result<String, String> {
    Ok(format!("{}:{port}", normalize_host(host)?))
}

/// A stored record's `host:port` token in the form [`target`] writes, so records written before
/// the host was normalised (a trailing dot, brackets) still match.
fn normalized_token(token: &str) -> Option<String> {
    let (h, port) = token.rsplit_once(':')?;
    Some(format!("{}:{port}", normalize_host(h).ok()?))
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

fn damaged_list() -> String {
    format!("the stored certificate pins are damaged. Forget the damaged entries under {LIST_NAME}")
}

/// The list as stored, every item kept as it is (unrelated or damaged items must survive a write).
/// A value that is not a list is damage: `Err`.
fn items(s: &AppSettings) -> Result<Vec<Value>, String> {
    match s.extra.get(SETTING_KEY) {
        None => Ok(Vec::new()),
        Some(Value::Array(a)) => Ok(a.clone()),
        Some(_) => Err(damaged_list()),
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
    if normalized_token(token).as_deref() != Some(t) {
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
            (Ok(_), Some(_)) => {
                return Err(format!(
                    "two different pins are stored for this host. Forget one under {LIST_NAME}"
                ));
            }
            // A damaged record for the same host.
            (Err(()), _) => {
                return Err(format!(
                    "the stored pin for this host is damaged. Forget it under {LIST_NAME}"
                ));
            }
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
            "the list of pinned certificates (RDP, VNC) is full ({MAX_RECORDS} hosts); Remove an entry under {LIST_NAME} first"
        ));
    }
    all.push(Value::String(format!("{t} {fingerprint}")));
    save(s, all);
    Ok(PinOutcome::Pinned)
}

/// [`pin_if_absent`] in the store's write transaction, refused (nothing written) when the
/// setting's row cannot be parsed. The "Trust and reconnect" button pins the certificate it showed.
pub fn pin_in_store(
    store: &Store,
    host: &str,
    port: u16,
    fingerprint: &str,
) -> Result<PinOutcome, String> {
    SnapshotPins::load(store, host, port).pin_if_absent(host, port, fingerprint)
}

/// One entry of the stored list, for the Settings list. A damaged one (not a record, or a
/// fingerprint that is not one) has `fingerprint: None` and still has a row, so it can be forgotten.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PinRow {
    /// The stored item exactly as it is: what Forget removes.
    pub item: Value,
    /// `host:port` as stored (empty when the item is not even text).
    pub target: String,
    pub fingerprint: Option<String>,
    /// Another entry for the same host and port (the key is normalised: `win.example.` and
    /// `win.example` are one) holds a different fingerprint. Both are refused until one is
    /// forgotten.
    pub conflict: bool,
}

/// Every stored entry, in order. A stored value that is not a list is an error (it cannot be
/// shown; see [`damaged_list`]).
pub fn rows(s: &AppSettings) -> Result<Vec<PinRow>, String> {
    let mut out: Vec<PinRow> = items(s)?
        .into_iter()
        .map(|item| {
            let parsed = item.as_str().map(|r| match r.split_once(' ') {
                Some((t, fp)) if valid_fingerprint(fp) => (t.to_string(), Some(fp.to_string())),
                Some((t, _)) => (t.to_string(), None),
                None => (r.to_string(), None),
            });
            let (target, fingerprint) = parsed.unwrap_or_default();
            PinRow {
                item,
                target,
                fingerprint,
                conflict: false,
            }
        })
        .collect();
    // Entries that are one host once normalised but hold different fingerprints.
    let keys: Vec<Option<(String, String)>> = out
        .iter()
        .map(|r| Some((normalized_token(&r.target)?, r.fingerprint.clone()?)))
        .collect();
    for (i, row) in out.iter_mut().enumerate() {
        if let Some((key, fp)) = &keys[i] {
            row.conflict = keys
                .iter()
                .flatten()
                .any(|(k, other)| k == key && other != fp);
        }
    }
    Ok(out)
}

/// The fingerprint as the list shows it: the start of the base64 part, the full text being on
/// hover and in the copy.
pub fn short_fingerprint(fp: &str) -> String {
    let head: String = fp.chars().take("SHA256:".len() + 12).collect();
    if head.len() < fp.len() {
        format!("{head}...")
    } else {
        head
    }
}

/// Forget exactly this stored item (compare and remove: an item that is no longer there, because
/// another window forgot or replaced it, removes nothing). `Ok(true)`: it was removed. Every
/// other item is kept.
pub fn forget(s: &mut AppSettings, item: &Value) -> Result<bool, String> {
    let mut all = items(s)?;
    let before = all.len();
    all.retain(|i| i != item);
    if all.len() == before {
        return Ok(false);
    }
    save(s, all);
    Ok(true)
}

/// [`forget`] in the store's write transaction, refused (nothing written) when the setting's row
/// cannot be parsed.
pub fn forget_in_store(store: &Store, item: &Value) -> Result<bool, String> {
    let mut out = Err("not run".to_string());
    store
        .update_settings_guarded(SETTING_KEY, |s| out = forget(s, item))
        .map_err(|e| format!("the settings cannot be written: {e}"))?;
    out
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
        Ok(true) => Err(damaged_list()),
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
/// reconnect that goes elsewhere (bookmark edited) leaves the stored pin alone. The grant has no
/// timer: the view drops it when the attempt dies (prompt or unlock cancelled, Review or Edit
/// opened).
#[derive(Clone, Debug)]
pub struct TrustGrant {
    pub host: String,
    pub port: u16,
    pub old: String,
    pub new: String,
}

/// What [`use_grant`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GrantUse {
    /// No grant, or one for another host and port: nothing was written.
    Unused,
    Applied(Replaced),
    Failed(String),
}

/// Apply `grant` for the connection about to start to `host:port`. The grant is good only for
/// the same host and port.
pub fn use_grant(store: &Store, grant: Option<&TrustGrant>, host: &str, port: u16) -> GrantUse {
    let Some(g) = grant else {
        return GrantUse::Unused;
    };
    let same = matches!((target(&g.host, g.port), target(host, port)), (Ok(a), Ok(b)) if a == b);
    if !same {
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
            Ok(true) => Err(damaged_list()),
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
        let store = Store::open_in_memory().expect("store");
        store
            .update_settings(|s| {
                pin_if_absent(s, "old.example", 3389, A).expect("pin");
            })
            .expect("write");
        let grant = TrustGrant {
            host: "Old.Example".into(),
            port: 3389,
            old: A.into(),
            new: B.into(),
        };
        // The reconnect goes to another host or port: nothing is written anywhere.
        for (h, p) in [("new.example", 3389), ("old.example", 3390)] {
            assert_eq!(use_grant(&store, Some(&grant), h, p), GrantUse::Unused);
        }
        let s = store.settings().expect("settings");
        assert_eq!(lookup(&s, "old.example", 3389), Ok(Some(A.into())));
        assert_eq!(lookup(&s, "new.example", 3389), Ok(None));
        assert_eq!(
            use_grant(&store, None, "old.example", 3389),
            GrantUse::Unused
        );
        let s = store.settings().expect("settings");
        assert_eq!(lookup(&s, "old.example", 3389), Ok(Some(A.into())));
        // The same host and port, written.
        assert_eq!(
            use_grant(&store, Some(&grant), "OLD.example", 3389),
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
            use_grant(&store, Some(&other), "old.example", 3389),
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

    /// C5: a trailing dot and IPv6 brackets are the same name; records written with them still
    /// match.
    #[test]
    fn trailing_dot_and_brackets_share_the_pin() {
        let mut s = AppSettings::default();
        pin_if_absent(&mut s, "Win.Example.", 3389, A).expect("pin");
        assert_eq!(lookup(&s, "win.example", 3389), Ok(Some(A.into())));
        assert_eq!(lookup(&s, "WIN.example.", 3389), Ok(Some(A.into())));
        assert_eq!(
            pin_if_absent(&mut s, "win.example", 3389, B),
            Ok(PinOutcome::Existing(A.into()))
        );
        assert_eq!(items(&s).len(), 1);
        // IPv6: the bracketed form and the bare one are one pin.
        pin_if_absent(&mut s, "[fe80::1]", 3389, B).expect("pin");
        assert_eq!(lookup(&s, "fe80::1", 3389), Ok(Some(B.into())));
        assert_eq!(lookup(&s, "[FE80::1]", 3389), Ok(Some(B.into())));
        // Records stored before this rule, with a dot or brackets, are still found and replaced.
        let mut old = with_items(serde_json::json!([
            format!("host.example.:1 {A}"),
            format!("[fe80::2]:1 {B}")
        ]));
        assert_eq!(lookup(&old, "host.example", 1), Ok(Some(A.into())));
        assert_eq!(lookup(&old, "fe80::2", 1), Ok(Some(B.into())));
        assert_eq!(
            replace_if(&mut old, "host.example", 1, A, C),
            Ok(Replaced::Done)
        );
        assert_eq!(
            items(&old).len(),
            2,
            "the old record was replaced, not kept"
        );
        assert_eq!(lookup(&old, "host.example.", 1), Ok(Some(C.into())));
        // A name that is only a dot is not a host.
        assert!(lookup(&s, ".", 1).is_err());
        assert!(lookup(&s, "[]", 1).is_err());
    }

    /// C4: Forget removes exactly the record the user clicked, not its neighbours, and a record
    /// that is already gone removes nothing.
    #[test]
    fn forget_removes_only_that_record() {
        let mut s = AppSettings::default();
        pin_if_absent(&mut s, "a", 1, A).expect("pin");
        pin_if_absent(&mut s, "b", 1, B).expect("pin");
        pin_if_absent(&mut s, "c", 1, C).expect("pin");
        let rows = rows(&s).expect("rows");
        assert_eq!(rows.len(), 3);
        assert_eq!(forget(&mut s, &rows[1].item), Ok(true));
        assert_eq!(lookup(&s, "a", 1), Ok(Some(A.into())));
        assert_eq!(lookup(&s, "b", 1), Ok(None));
        assert_eq!(lookup(&s, "c", 1), Ok(Some(C.into())));
        // The same row again (another window forgot it first): nothing else goes.
        assert_eq!(forget(&mut s, &rows[1].item), Ok(false));
        assert_eq!(items(&s).len(), 2);
        // A record another tab replaced in the meantime is not the one the row showed.
        let shown = super::rows(&s).expect("rows")[0].item.clone();
        assert_eq!(replace_if(&mut s, "a", 1, A, B), Ok(Replaced::Done));
        assert_eq!(forget(&mut s, &shown), Ok(false));
        assert_eq!(lookup(&s, "a", 1), Ok(Some(B.into())));
    }

    /// C4: the list shows damaged entries as rows that can be forgotten, and the list's name is
    /// in the errors that point to it.
    #[test]
    fn the_list_shows_damaged_entries_and_can_forget_them() {
        let mut s = with_items(serde_json::json!([
            format!("good:1 {A}"),
            "bad:2 not-a-fingerprint",
            "nospace",
            5
        ]));
        let rs = rows(&s).expect("rows");
        assert_eq!(rs.len(), 4);
        assert_eq!(rs[0].fingerprint.as_deref(), Some(A));
        assert!(rs[1..].iter().all(|r| r.fingerprint.is_none()));
        assert_eq!(rs[1].target, "bad:2");
        // A damaged record for a host is an error that names the list, and Forget repairs it.
        let err = lookup(&s, "bad", 2).expect_err("damaged");
        assert!(err.contains(LIST_NAME), "{err}");
        assert_eq!(forget(&mut s, &rs[1].item), Ok(true));
        assert_eq!(lookup(&s, "bad", 2), Ok(None));
        assert_eq!(lookup(&s, "good", 1), Ok(Some(A.into())));
        // A stored value that is not a list cannot be shown.
        let bad = with_items(serde_json::json!("{not a list"));
        let err = rows(&bad).expect_err("not a list");
        assert!(err.contains(LIST_NAME), "{err}");
        // The full-list error points there too.
        let mut full = AppSettings::default();
        for i in 0..MAX_RECORDS as u16 {
            pin_if_absent(&mut full, "many", i, A).expect("room");
        }
        let err = pin_if_absent(&mut full, "extra", 1, A).expect_err("full");
        assert!(err.contains(LIST_NAME), "{err}");
        // Shortened for the row; the full text is for hover.
        assert_eq!(short_fingerprint(A), "SHA256:AAAAAAAAAAAA...");
        assert_eq!(short_fingerprint("SHA256:abc"), "SHA256:abc");
    }

    #[test]
    fn forget_in_the_store_is_guarded_and_keeps_the_rest() {
        let store = Store::open_in_memory().expect("store");
        store
            .update_settings(|s| {
                pin_if_absent(s, "a", 1, A).expect("pin");
                pin_if_absent(s, "b", 1, B).expect("pin");
            })
            .expect("write");
        let item = rows(&store.settings().expect("settings")).expect("rows")[0]
            .item
            .clone();
        assert_eq!(forget_in_store(&store, &item), Ok(true));
        let s = store.settings().expect("settings");
        assert_eq!(lookup(&s, "a", 1), Ok(None));
        assert_eq!(lookup(&s, "b", 1), Ok(Some(B.into())));
    }

    /// Upgrade: records written before the key was normalised (`win.example.:1`) next to a new
    /// one (`win.example:1`) are one host. The same fingerprint is one pin; two different ones
    /// are said so (and refused), not called damaged.
    #[test]
    fn old_form_and_new_form_records_for_one_host() {
        let same = with_items(serde_json::json!([
            format!("win.example.:1 {A}"),
            format!("win.example:1 {A}")
        ]));
        assert_eq!(lookup(&same, "win.example", 1), Ok(Some(A.into())));
        let two = with_items(serde_json::json!([
            format!("win.example.:1 {A}"),
            format!("win.example:1 {B}")
        ]));
        let err = lookup(&two, "win.example", 1).expect_err("two pins");
        assert!(err.contains("two different pins"), "{err}");
        assert!(err.contains(LIST_NAME), "{err}");
        let rs = rows(&two).expect("rows");
        assert!(rs.iter().all(|r| r.conflict), "{rs:?}");
        assert!(rows(&same).expect("rows").iter().all(|r| !r.conflict));
        // Forgetting one of the two leaves a single, working pin.
        let mut two = two;
        assert_eq!(forget(&mut two, &rs[0].item), Ok(true));
        assert_eq!(lookup(&two, "win.example", 1), Ok(Some(B.into())));
        // A damaged record keeps its own wording.
        let bad = with_items(serde_json::json!(["win.example:1 junk"]));
        let err = lookup(&bad, "win.example", 1).expect_err("damaged");
        assert!(err.contains("damaged"), "{err}");
    }
}
