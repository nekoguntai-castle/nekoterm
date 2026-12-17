//! The security an RDP bookmark last negotiated (NLA or plain TLS), remembered per bookmark, host
//! and port so a session that gets weaker than it was can say so once.
//!
//! Auto security asks for NLA and accepts plain TLS, where the password travels inside the Client
//! Info PDU. Connecting stays as it is; this only records what the server chose and reports a
//! change from NLA to TLS. Stored like the certificate pins ([`crate::rdp_pins`]): records in the
//! machine-local setting [`SETTING_KEY`], not exported and not synced, written in the store's own
//! write transaction. Unlike a pin this is a hint, not a gate: a damaged item is skipped, an
//! a store that cannot be written (or a damaged row, refused by the guarded write) only means no notice (logged), and a full list drops its oldest record.

use nekoterm_core::remote_desktop::NegotiatedSecurity;
use nekoterm_store::{AppSettings, Store};
use serde_json::Value;

/// The machine-local setting that holds the records.
pub const SETTING_KEY: &str = "ui.rdp_last_security";
/// At most this many records; the oldest is dropped for a new one.
pub const MAX_RECORDS: usize = 256;

/// What a connect found compared with the last one recorded for the same bookmark and host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Observation {
    /// Nothing recorded before.
    First,
    Same,
    /// NLA before, plain TLS now: the notice case.
    Downgraded,
    /// Plain TLS before, NLA now.
    Upgraded,
}

fn word(s: NegotiatedSecurity) -> &'static str {
    match s {
        NegotiatedSecurity::Nla => "nla",
        NegotiatedSecurity::Tls => "tls",
        // VNC sessions are never recorded here; the words only keep the match whole.
        NegotiatedSecurity::VeNCrypt => "vencrypt",
        NegotiatedSecurity::VncPassword => "vnc-password",
        NegotiatedSecurity::VncNone => "vnc-none",
    }
}

fn parse_word(w: &str) -> Option<NegotiatedSecurity> {
    match w {
        "nla" => Some(NegotiatedSecurity::Nla),
        "tls" => Some(NegotiatedSecurity::Tls),
        _ => None,
    }
}

/// `<bookmark id> <host>:<port>`, the host normalised as the pins do. `None`: this host cannot be
/// keyed (nothing is remembered for it).
fn key(bookmark_id: &str, host: &str, port: u16) -> Option<String> {
    if bookmark_id.is_empty()
        || bookmark_id
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    Some(format!(
        "{bookmark_id} {}",
        crate::rdp_pins::target(host, port).ok()?
    ))
}

/// One stored item as `(key, security)`; `None` for anything that is not a record.
fn parse(item: &Value) -> Option<(&str, NegotiatedSecurity)> {
    let (k, w) = item.as_str()?.rsplit_once(' ')?;
    Some((k, parse_word(w)?))
}

/// Record `now` for the bookmark and host, and say how it compares with the record before.
/// `Err`: the stored value is not a list (nothing was changed).
pub fn observe(
    s: &mut AppSettings,
    bookmark_id: &str,
    host: &str,
    port: u16,
    now: NegotiatedSecurity,
) -> Result<Observation, String> {
    let Some(k) = key(bookmark_id, host, port) else {
        return Ok(Observation::First);
    };
    let mut all = match s.extra.get(SETTING_KEY) {
        None => Vec::new(),
        Some(Value::Array(a)) => a.clone(),
        Some(_) => return Err("the stored RDP security records are damaged".into()),
    };
    let before = all.iter().rev().find_map(|i| match parse(i) {
        Some((rk, sec)) if rk == k => Some(sec),
        _ => None,
    });
    let seen = match before {
        None => Observation::First,
        Some(b) if b == now => Observation::Same,
        Some(NegotiatedSecurity::Nla) => Observation::Downgraded,
        Some(NegotiatedSecurity::Tls) => Observation::Upgraded,
        Some(_) => Observation::First,
    };
    if seen == Observation::Same {
        return Ok(seen);
    }
    all.retain(|i| !matches!(parse(i), Some((rk, _)) if rk == k));
    all.push(Value::String(format!("{k} {}", word(now))));
    while all.len() > MAX_RECORDS {
        all.remove(0);
    }
    s.extra.insert(SETTING_KEY.into(), Value::Array(all));
    Ok(seen)
}

/// [`observe`] in the store's write transaction (one compare and set, safe against another window).
pub fn observe_in_store(
    store: &Store,
    bookmark_id: &str,
    host: &str,
    port: u16,
    now: NegotiatedSecurity,
) -> Result<Observation, String> {
    let mut out = Err("not run".to_string());
    store
        .update_settings_guarded(SETTING_KEY, |s| {
            out = observe(s, bookmark_id, host, port, now)
        })
        .map_err(|e| format!("the settings cannot be written: {e}"))?;
    out
}

/// The one-time notice for a session that got plain TLS where NLA was used before.
pub fn downgrade_notice(host: &str, port: u16) -> String {
    format!(
        "{}:{port} used NLA before and now accepted plain TLS. With plain TLS the password is sent inside the session instead of being checked first. Choose \"NLA only\" in the bookmark's security setting to refuse that.",
        crate::ui::display::message_text(host)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use NegotiatedSecurity::{Nla, Tls};

    #[test]
    fn a_bookmark_that_used_nla_and_now_gets_tls_is_a_downgrade_once() {
        let mut s = AppSettings::default();
        assert_eq!(
            observe(&mut s, "bk", "win.example", 3389, Nla),
            Ok(Observation::First)
        );
        assert_eq!(
            observe(&mut s, "bk", "win.example", 3389, Nla),
            Ok(Observation::Same)
        );
        assert_eq!(
            observe(&mut s, "bk", "win.example", 3389, Tls),
            Ok(Observation::Downgraded)
        );
        // The record now says TLS: the notice is not repeated on the next connect.
        assert_eq!(
            observe(&mut s, "bk", "win.example", 3389, Tls),
            Ok(Observation::Same)
        );
        assert_eq!(
            observe(&mut s, "bk", "win.example", 3389, Nla),
            Ok(Observation::Upgraded)
        );
    }

    #[test]
    fn records_are_per_bookmark_host_and_port() {
        let mut s = AppSettings::default();
        observe(&mut s, "a", "h", 3389, Nla).unwrap();
        // Another bookmark, another host and another port have no history.
        assert_eq!(observe(&mut s, "b", "h", 3389, Tls), Ok(Observation::First));
        assert_eq!(
            observe(&mut s, "a", "other", 3389, Tls),
            Ok(Observation::First)
        );
        assert_eq!(observe(&mut s, "a", "h", 3390, Tls), Ok(Observation::First));
        // The host is normalised like a pin's.
        assert_eq!(
            observe(&mut s, "a", "H.", 3389, Tls),
            Ok(Observation::Downgraded)
        );
    }

    #[test]
    fn a_damaged_list_is_an_error_and_a_damaged_item_is_skipped() {
        let mut s = AppSettings::default();
        s.extra
            .insert(SETTING_KEY.into(), Value::String("x".into()));
        assert!(observe(&mut s, "a", "h", 1, Nla).is_err());
        s.extra.insert(
            SETTING_KEY.into(),
            serde_json::json!(["junk", 5, "a h:1 nla"]),
        );
        assert_eq!(
            observe(&mut s, "a", "h", 1, Tls),
            Ok(Observation::Downgraded)
        );
        let kept = s.extra[SETTING_KEY].as_array().unwrap().clone();
        assert!(kept.contains(&Value::String("junk".into())), "{kept:?}");
    }

    #[test]
    fn the_list_is_bounded_and_drops_the_oldest() {
        let mut s = AppSettings::default();
        for i in 0..(MAX_RECORDS + 5) {
            observe(&mut s, &format!("b{i}"), "h", 1, Nla).unwrap();
        }
        let all = s.extra[SETTING_KEY].as_array().unwrap();
        assert_eq!(all.len(), MAX_RECORDS);
        assert_eq!(observe(&mut s, "b0", "h", 1, Tls), Ok(Observation::First));
    }

    #[test]
    fn a_session_without_a_bookmark_remembers_nothing() {
        let mut s = AppSettings::default();
        assert_eq!(observe(&mut s, "", "h", 1, Nla), Ok(Observation::First));
        assert!(!s.extra.contains_key(SETTING_KEY));
    }

    #[test]
    fn the_notice_names_the_host_and_the_remedy() {
        let t = downgrade_notice("win.example", 3389);
        assert!(
            t.contains("win.example:3389") && t.contains("NLA only"),
            "{t}"
        );
    }
}
