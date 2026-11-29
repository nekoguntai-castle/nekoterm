//! Quick connect, the parts that need no window: the protocols, the form's fields and how they
//! become one address, what a typed address turns the fields into, how a history entry is shown,
//! how it becomes a bookmark, how an address becomes a connection, and what a connection writes
//! to the store (nothing, when it is private).
//!
//! The form composes the same text the bar always took (`[user@]host[:port]`, `telnet://host[:port]`,
//! `serial:<port>[?baud=N]`) and hands it to the existing parsers (`streams::quick::parse`,
//! `SshStart::from_args`), so there is one place that decides what an address means. The history
//! stores that text, so an entry made from the form is the same as one typed.

use crate::ssh_view::{
    PASSWORD_IN_TARGET, SshArgs, SshStart, strip_target_password, user_has_password,
};
use crate::streams::StreamPlan;
use nekoterm_core::ssh::{SessionHostKeys, SshConfig, parse_target};
use nekoterm_store::{Bookmark, Session, Store};
use std::sync::Arc;

/// A way to connect. RDP and VNC are added here later: a label, a default port, which fields apply,
/// and the address form `compose` and `absorb` know them by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Ssh,
    Telnet,
    Serial,
}

/// The protocols the form offers, in order.
pub const PROTOCOLS: [Protocol; 3] = [Protocol::Ssh, Protocol::Telnet, Protocol::Serial];

impl Protocol {
    pub fn label(self) -> &'static str {
        match self {
            Protocol::Ssh => "SSH",
            Protocol::Telnet => "Telnet",
            Protocol::Serial => "Serial",
        }
    }

    /// The port used when the field is empty (`None`: the protocol has no port).
    pub fn default_port(self) -> Option<u16> {
        match self {
            Protocol::Ssh => Some(22),
            Protocol::Telnet => Some(23),
            Protocol::Serial => None,
        }
    }

    /// What the first field is called and shows when empty.
    pub fn host_hint(self) -> &'static str {
        match self {
            Protocol::Ssh => "user@host:port, or an ssh_config alias",
            Protocol::Telnet => "host, or telnet://host:port",
            Protocol::Serial => "COM3 or /dev/ttyUSB0, or serial:port?baud=9600",
        }
    }

    pub fn uses_port(self) -> bool {
        self.default_port().is_some()
    }

    pub fn uses_user(self) -> bool {
        self == Protocol::Ssh
    }

    pub fn uses_baud(self) -> bool {
        self == Protocol::Serial
    }

    /// The protocol an address in the history belongs to.
    pub fn of_text(text: &str) -> Protocol {
        let l = text.trim_start().to_ascii_lowercase();
        if l.starts_with("telnet://") {
            Protocol::Telnet
        } else if l.starts_with("serial:") {
            Protocol::Serial
        } else {
            Protocol::Ssh
        }
    }
}

/// What the form holds. Strings as typed: `compose` checks them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fields {
    pub protocol: Protocol,
    /// The host, alias or serial port, or a whole address.
    pub host: String,
    pub port: String,
    pub user: String,
    pub baud: String,
}

impl Default for Fields {
    fn default() -> Fields {
        Fields {
            protocol: Protocol::Ssh,
            host: String::new(),
            port: String::new(),
            user: String::new(),
            baud: String::new(),
        }
    }
}

const BAUD_ERR: &str = "The baud rate must be a number from 1 to 100000000.";
const PORT_ERR: &str = "The port must be 1 to 65535.";

fn port_of(s: &str) -> Result<Option<u16>, String> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(None);
    }
    s.parse::<u16>()
        .ok()
        .filter(|p| *p > 0)
        .map(Some)
        .ok_or_else(|| PORT_ERR.to_string())
}

/// `host`, `host:port` or `[v6]:port` as a host and the port text, when it is a plain one. Anything
/// with a user, a path or a query is not split (the parser says what is wrong with it).
fn split_host_port(s: &str) -> (String, Option<String>) {
    if s.contains(['@', '/', '?', '#']) {
        return (s.to_string(), None);
    }
    if let Some(r) = s.strip_prefix('[')
        && let Some((h, tail)) = r.split_once(']')
    {
        return match tail.strip_prefix(':') {
            Some(p) => (h.to_string(), Some(p.to_string())),
            None if tail.is_empty() => (h.to_string(), None),
            None => (s.to_string(), None),
        };
    }
    match s.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => (h.to_string(), Some(p.to_string())),
        _ => (s.to_string(), None),
    }
}

/// A device name for `serial:`: a `%` that is not already an escape (`%XX`) becomes `%25`, so
/// a typed `serial:My%20Port` stays as it is and a name with a literal `%` survives.
fn escape_percent(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    for (pos, c) in s.char_indices() {
        if c == '%'
            && !(b.get(pos + 1).is_some_and(u8::is_ascii_hexdigit)
                && b.get(pos + 2).is_some_and(u8::is_ascii_hexdigit))
        {
            out.push_str("%25");
        } else {
            out.push(c);
        }
    }
    out
}

fn bracketed(h: &str) -> String {
    if h.contains(':') && !h.starts_with('[') {
        format!("[{h}]")
    } else {
        h.to_string()
    }
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> &'a str {
    if s.len() >= prefix.len()
        && s.is_char_boundary(prefix.len())
        && s[..prefix.len()].eq_ignore_ascii_case(prefix)
    {
        &s[prefix.len()..]
    } else {
        s
    }
}

/// The address text the fields stand for, or what is wrong with them. A full address typed in the
/// host field (`user@host:port`) wins over the separate user and port fields for what it names.
pub fn compose(f: &Fields) -> Result<String, String> {
    let host = f.host.trim();
    match f.protocol {
        Protocol::Ssh => {
            if host.is_empty() {
                return Err("Enter a host name, an address or an ssh_config alias.".into());
            }
            let (u, h, p) = parse_target(host);
            if h.is_empty() {
                return Err("Enter a host name, an address or an ssh_config alias.".into());
            }
            // A password typed in the User field is refused (the view clears the field).
            if user_has_password(f.user.trim()) {
                return Err(PASSWORD_IN_TARGET.into());
            }
            let user = u.or_else(|| Some(f.user.trim().to_string()).filter(|u| !u.is_empty()));
            let port = match p {
                Some(p) => Some(p),
                None => port_of(&f.port)?,
            };
            let mut out = String::new();
            if let Some(u) = user {
                out.push_str(&u);
                out.push('@');
            }
            match port {
                Some(p) => out.push_str(&format!("{}:{p}", bracketed(&h))),
                None => out.push_str(&h),
            }
            Ok(out)
        }
        Protocol::Telnet => {
            let host = strip_prefix_ci(host, "telnet://");
            if host.is_empty() {
                return Err("Enter a host name or an address.".into());
            }
            if host.contains(['@', '/', '?', '#']) {
                // Not a plain host: the telnet parser names the problem.
                return Ok(format!("telnet://{host}"));
            }
            let (h, p) = split_host_port(host);
            let port = match p {
                Some(p) => port_of(&p)?,
                None => port_of(&f.port)?,
            };
            Ok(match port {
                Some(p) => format!("telnet://{}:{p}", bracketed(&h)),
                None => format!("telnet://{}", bracketed(&h)),
            })
        }
        Protocol::Serial => {
            let dev = strip_prefix_ci(host, "serial:");
            let dev = dev.strip_prefix("//").unwrap_or(dev);
            if dev.trim().is_empty() {
                return Err("Enter a serial port, for example COM3 or /dev/ttyUSB0.".into());
            }
            let baud = f.baud.trim();
            if !baud.is_empty()
                && !baud
                    .parse::<u32>()
                    .is_ok_and(|b| (1..=100_000_000).contains(&b))
            {
                return Err(BAUD_ERR.into());
            }
            if dev.contains('?') {
                // A whole `port?baud=...` address: as typed.
                return Ok(format!("serial:{dev}"));
            }
            let dev = escape_percent(dev.trim());
            Ok(if baud.is_empty() {
                format!("serial:{dev}")
            } else {
                format!("serial:{dev}?baud={baud}")
            })
        }
    }
}

/// What typing `text` into the host field turns the form into, when it is an address of another
/// protocol (`telnet://...`, `serial:...`): the protocol follows and the parts go to their fields.
/// `None` for anything else (including SSH text, which stays where it was typed).
pub fn absorb(text: &str, current: &Fields) -> Option<Fields> {
    let t = text.trim();
    let mut f = current.clone();
    match Protocol::of_text(t) {
        Protocol::Telnet => {
            let rest = &t["telnet://".len()..];
            let (h, p) = split_host_port(rest);
            f.protocol = Protocol::Telnet;
            f.host = h;
            f.port = p.unwrap_or_default();
            f.user.clear();
            Some(f)
        }
        Protocol::Serial => {
            let rest = &t["serial:".len()..];
            let rest = rest.strip_prefix("//").unwrap_or(rest);
            f.protocol = Protocol::Serial;
            match rest.split_once('?') {
                Some((dev, q))
                    if q.strip_prefix("baud=").is_some_and(|b| {
                        !b.is_empty() && b.bytes().all(|c| c.is_ascii_digit())
                    }) =>
                {
                    f.host = dev.to_string();
                    f.baud = q["baud=".len()..].to_string();
                }
                Some(_) => {
                    f.host = rest.to_string();
                    f.baud.clear();
                }
                None => {
                    f.host = rest.to_string();
                    f.baud.clear();
                }
            }
            f.user.clear();
            f.port.clear();
            Some(f)
        }
        Protocol::Ssh => None,
    }
}

/// A history entry as a list shows it: its protocol and its target (no scheme).
pub fn describe(text: &str) -> (Protocol, String) {
    let t = text.trim();
    let p = Protocol::of_text(t);
    let target = match p {
        Protocol::Ssh => t.to_string(),
        Protocol::Telnet => t["telnet://".len()..].trim_end_matches('/').to_string(),
        Protocol::Serial => {
            let rest = &t["serial:".len()..];
            let rest = rest.strip_prefix("//").unwrap_or(rest);
            match rest.split_once('?') {
                Some((dev, q)) => match q.strip_prefix("baud=") {
                    Some(b) => format!("{dev} @ {b}"),
                    None => rest.to_string(),
                },
                None => rest.to_string(),
            }
        }
    };
    (p, target)
}

/// "just now", "5 min ago", "3 h ago", "2 days ago", from two millisecond clocks.
pub fn ago(now_ms: i64, then_ms: i64) -> String {
    let s = (now_ms - then_ms).max(0) / 1000;
    match s {
        0..=44 => "just now".to_string(),
        45..=3_599 => format!("{} min ago", (s + 30) / 60),
        3_600..=86_399 => format!("{} h ago", s / 3_600),
        _ => {
            let d = s / 86_400;
            if d == 1 {
                "1 day ago".to_string()
            } else {
                format!("{d} days ago")
            }
        }
    }
}

/// The bookmark the editor opens with when a quick connect is saved: the same host, port, user (or
/// telnet / serial settings) the address names. Nothing secret ever: a password in the address is
/// refused here as it is everywhere.
pub fn bookmark_for(text: &str) -> Result<Bookmark, String> {
    if let Some(r) = crate::streams::quick::parse(text) {
        let plan = r?;
        let title = plan.host();
        return Ok(match (plan.telnet, plan.serial) {
            (Some(t), _) => {
                let title = if t.port == 23 {
                    t.host.clone()
                } else {
                    format!("{}:{}", t.host, t.port)
                };
                Bookmark::new(title, Session::Telnet(t))
            }
            (_, Some(s)) => Bookmark::new(title, Session::Serial(s)),
            _ => return Err("This address cannot be saved.".into()),
        });
    }
    let (u, host, p) = parse_target(text.trim());
    if host.is_empty() {
        return Err("Enter a host first.".into());
    }
    if u.as_deref().is_some_and(user_has_password) {
        return Err(PASSWORD_IN_TARGET.into());
    }
    let mut b = Bookmark::ssh(host.clone(), host, u.unwrap_or_default());
    if let (Some(port), Session::Ssh(s)) = (p, &mut b.session) {
        s.port = port;
    }
    Ok(b)
}

/// A connection ready to open.
pub enum Prepared {
    Ssh(Box<SshStart>),
    Stream(Box<StreamPlan>),
}

/// Why an address was not accepted, and what to show in the field instead (the address without a
/// password or user name that must not stay on screen).
#[derive(Debug, PartialEq, Eq)]
pub struct Refusal {
    pub replace_text: Option<String>,
    pub message: String,
}

/// The address as a connection. `private`: the connection says so and keeps host keys it is told to
/// trust in memory only.
pub fn prepare(text: &str, private: bool) -> Result<Prepared, Refusal> {
    prepare_in(text, private, || {
        SshConfig::load_default_cached().map_err(|e| e.to_string())
    })
}

/// [`prepare`] with the ssh_config supplied by `load`.
pub fn prepare_in(
    text: &str,
    private: bool,
    load: impl FnOnce() -> Result<Arc<SshConfig>, String>,
) -> Result<Prepared, Refusal> {
    // `telnet://host[:port]` and `serial:<port>[?baud=...]` are not SSH addresses.
    if let Some(r) = crate::streams::quick::parse(text) {
        return match r {
            Ok(mut plan) => {
                plan.private = private;
                Ok(Prepared::Stream(Box::new(plan)))
            }
            // A refused address does not stay on screen with its credentials.
            Err(message) => Err(Refusal {
                replace_text: crate::streams::quick::redacted(text),
                message,
            }),
        };
    }
    // A password in the address is refused before anything (history, title, log) sees it.
    if text
        .rsplit_once('@')
        .is_some_and(|(u, _)| user_has_password(u))
    {
        return Err(Refusal {
            replace_text: Some(strip_target_password(text)),
            message: PASSWORD_IN_TARGET.to_string(),
        });
    }
    let args = SshArgs {
        target: text.to_string(),
        ..SshArgs::default()
    };
    match SshStart::from_args_in(&args, load) {
        Ok(mut start) => {
            if private {
                start.private = true;
                start.opts.session_trust = Some(Arc::new(SessionHostKeys::new()));
            }
            Ok(Prepared::Ssh(Box::new(start)))
        }
        Err(message) => Err(Refusal {
            replace_text: None,
            message,
        }),
    }
}

/// What a connection leaves in the store: one history entry (which the Recent list and the
/// suggestions read), and only when it is not private. The only way to get one is from the
/// prepared connection itself, so the window cannot record a private connection by passing the
/// wrong flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryWrite {
    text: String,
}

impl HistoryWrite {
    /// Write it (a no-op when history is off in the settings). True when the call succeeded.
    pub fn run(&self, store: &Store) -> bool {
        store.record_quick_connect(&self.text).is_ok()
    }

    /// The same entry once the user name is known (an address that names a user is unchanged).
    pub fn with_user(&self, user: &str) -> HistoryWrite {
        HistoryWrite {
            text: crate::host_question::address_with_user(&self.text, user),
        }
    }
}

impl Prepared {
    pub fn is_private(&self) -> bool {
        match self {
            Prepared::Ssh(s) => s.private,
            Prepared::Stream(p) => p.private,
        }
    }

    /// The history entry for this connection made from `text`: `None` for a private one.
    pub fn history_write(&self, text: &str) -> Option<HistoryWrite> {
        (!self.is_private()).then(|| HistoryWrite {
            text: text.to_string(),
        })
    }
}

/// The port field after the protocol changed: what was the old protocol's default (or nothing)
/// goes back to "default" (empty); anything the user typed stays.
pub fn port_after_protocol_change(old: Protocol, port: &str) -> String {
    let t = port.trim();
    if t.is_empty() || old.default_port().is_some_and(|d| t == d.to_string()) {
        String::new()
    } else {
        port.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(p: Protocol, host: &str) -> Fields {
        Fields {
            protocol: p,
            host: host.into(),
            ..Fields::default()
        }
    }

    #[test]
    fn protocols_are_listed_with_their_defaults() {
        assert_eq!(
            PROTOCOLS.map(|p| (p.label(), p.default_port())),
            [("SSH", Some(22)), ("Telnet", Some(23)), ("Serial", None)]
        );
        assert!(Protocol::Ssh.uses_user() && !Protocol::Telnet.uses_user());
        assert!(Protocol::Serial.uses_baud() && !Protocol::Serial.uses_port());
    }

    #[test]
    fn ssh_fields_compose_into_the_address() {
        let mut x = f(Protocol::Ssh, "example.com");
        assert_eq!(compose(&x).unwrap(), "example.com");
        x.user = "alice".into();
        x.port = "2222".into();
        assert_eq!(compose(&x).unwrap(), "alice@example.com:2222");
        // IPv6 needs its brackets once there is a port.
        x.host = "::1".into();
        assert_eq!(compose(&x).unwrap(), "alice@[::1]:2222");
        x.port.clear();
        assert_eq!(compose(&x).unwrap(), "alice@::1");
    }

    #[test]
    fn a_full_ssh_address_in_the_host_field_wins_for_what_it_names() {
        let mut x = f(Protocol::Ssh, "bob@db.example.com:2200");
        x.user = "alice".into();
        x.port = "22".into();
        assert_eq!(compose(&x).unwrap(), "bob@db.example.com:2200");
        // What it leaves out comes from the fields.
        let mut y = f(Protocol::Ssh, "db.example.com");
        y.user = "carol".into();
        assert_eq!(compose(&y).unwrap(), "carol@db.example.com");
        let mut z = f(Protocol::Ssh, "dave@db.example.com");
        z.port = "2201".into();
        assert_eq!(compose(&z).unwrap(), "dave@db.example.com:2201");
        // An alias stays an alias.
        assert_eq!(
            compose(&f(Protocol::Ssh, "web-staging")).unwrap(),
            "web-staging"
        );
    }

    #[test]
    fn bad_fields_are_named() {
        assert!(compose(&f(Protocol::Ssh, "  ")).is_err());
        let mut x = f(Protocol::Ssh, "h");
        x.port = "0".into();
        assert_eq!(compose(&x).unwrap_err(), PORT_ERR);
        x.port = "70000".into();
        assert_eq!(compose(&x).unwrap_err(), PORT_ERR);
        x.port = "abc".into();
        assert_eq!(compose(&x).unwrap_err(), PORT_ERR);
        assert!(compose(&f(Protocol::Telnet, "")).is_err());
        assert!(compose(&f(Protocol::Serial, "")).is_err());
        let mut s = f(Protocol::Serial, "COM3");
        s.baud = "fast".into();
        assert_eq!(compose(&s).unwrap_err(), BAUD_ERR);
        s.baud = "0".into();
        assert_eq!(compose(&s).unwrap_err(), BAUD_ERR);
    }

    #[test]
    fn telnet_and_serial_fields_compose_into_their_addresses() {
        let mut t = f(Protocol::Telnet, "router.example");
        assert_eq!(compose(&t).unwrap(), "telnet://router.example");
        t.port = "2323".into();
        assert_eq!(compose(&t).unwrap(), "telnet://router.example:2323");
        t.host = "router.example:2000".into();
        assert_eq!(compose(&t).unwrap(), "telnet://router.example:2000");
        t.host = "fe80::1".into();
        assert_eq!(compose(&t).unwrap(), "telnet://[fe80::1]:2323");
        // A user name is refused by the telnet parser, not dropped here.
        t.host = "me@router".into();
        assert_eq!(compose(&t).unwrap(), "telnet://me@router");
        let mut s = f(Protocol::Serial, "/dev/ttyUSB0");
        assert_eq!(compose(&s).unwrap(), "serial:/dev/ttyUSB0");
        s.baud = "115200".into();
        assert_eq!(compose(&s).unwrap(), "serial:/dev/ttyUSB0?baud=115200");
        s.host = "serial:COM10?baud=57600&parity=even".into();
        assert_eq!(compose(&s).unwrap(), "serial:COM10?baud=57600&parity=even");
    }

    #[test]
    fn composed_addresses_are_accepted_by_the_parsers() {
        let mut t = f(Protocol::Telnet, "router.example");
        t.port = "2323".into();
        let plan = crate::streams::quick::parse(&compose(&t).unwrap())
            .unwrap()
            .unwrap();
        let tel = plan.telnet.unwrap();
        assert_eq!((tel.host.as_str(), tel.port), ("router.example", 2323));
        let mut s = f(Protocol::Serial, "/dev/ttyUSB0");
        s.baud = "115200".into();
        let plan = crate::streams::quick::parse(&compose(&s).unwrap())
            .unwrap()
            .unwrap();
        let ser = plan.serial.unwrap();
        assert_eq!((ser.port.as_str(), ser.baud), ("/dev/ttyUSB0", 115200));
        // A device name with a % survives the round trip.
        let p = f(Protocol::Serial, "odd%name");
        let ser = crate::streams::quick::parse(&compose(&p).unwrap())
            .unwrap()
            .unwrap()
            .serial
            .unwrap();
        assert_eq!(ser.port, "odd%name");
    }

    #[test]
    fn a_typed_address_of_another_protocol_moves_the_protocol() {
        let cur = Fields {
            user: "alice".into(),
            port: "22".into(),
            ..Fields::default()
        };
        let t = absorb("telnet://router.example:2323", &cur).unwrap();
        assert_eq!(
            (
                t.protocol,
                t.host.as_str(),
                t.port.as_str(),
                t.user.as_str()
            ),
            (Protocol::Telnet, "router.example", "2323", "")
        );
        let t = absorb("TELNET://[::1]:2000", &cur).unwrap();
        assert_eq!((t.host.as_str(), t.port.as_str()), ("::1", "2000"));
        // A user name stays in the host so the parser can refuse it.
        let t = absorb("telnet://me@router", &cur).unwrap();
        assert_eq!(t.host, "me@router");
        let s = absorb("serial:/dev/ttyUSB0?baud=115200", &cur).unwrap();
        assert_eq!(
            (s.protocol, s.host.as_str(), s.baud.as_str()),
            (Protocol::Serial, "/dev/ttyUSB0", "115200")
        );
        let s = absorb("serial:COM3?parity=even", &cur).unwrap();
        assert_eq!(
            s.host, "COM3?parity=even",
            "other options stay in the address"
        );
        let s = absorb("serial://COM4", &cur).unwrap();
        assert_eq!(s.host, "COM4");
        // SSH text, a host and anything else stay as typed.
        assert_eq!(absorb("alice@host:22", &cur), None);
        assert_eq!(absorb("telnetx://h", &cur), None);
        // Round trip: absorbing and composing gives the address back.
        for a in [
            "telnet://router.example:2323",
            "telnet://router.example",
            "serial:/dev/ttyUSB0?baud=115200",
            "serial:COM3",
        ] {
            let x = absorb(a, &Fields::default()).unwrap();
            assert_eq!(compose(&x).unwrap(), a, "{a}");
        }
    }

    #[test]
    fn history_entries_are_described_by_protocol_and_target() {
        assert_eq!(
            describe("alice@web:2222"),
            (Protocol::Ssh, "alice@web:2222".into())
        );
        assert_eq!(
            describe("telnet://router:2323"),
            (Protocol::Telnet, "router:2323".into())
        );
        assert_eq!(
            describe("serial:/dev/ttyUSB0?baud=9600"),
            (Protocol::Serial, "/dev/ttyUSB0 @ 9600".into())
        );
        assert_eq!(describe("serial:COM3"), (Protocol::Serial, "COM3".into()));
    }

    #[test]
    fn ages_are_short_and_never_negative() {
        let now = 10_000_000_000;
        assert_eq!(ago(now, now - 10_000), "just now");
        assert_eq!(ago(now, now + 5_000), "just now");
        assert_eq!(ago(now, now - 5 * 60_000), "5 min ago");
        assert_eq!(ago(now, now - 3 * 3_600_000), "3 h ago");
        assert_eq!(ago(now, now - 86_400_000), "1 day ago");
        assert_eq!(ago(now, now - 5 * 86_400_000), "5 days ago");
    }

    #[test]
    fn saving_an_entry_as_a_bookmark_prefills_by_protocol() {
        let b = bookmark_for("alice@web.example:2222").unwrap();
        match &b.session {
            Session::Ssh(s) => assert_eq!(
                (s.host.as_str(), s.username.as_str(), s.port),
                ("web.example", "alice", 2222)
            ),
            _ => panic!("ssh"),
        }
        assert_eq!(b.title, "web.example");
        let b = bookmark_for("web-staging").unwrap();
        assert!(
            matches!(&b.session, Session::Ssh(s) if s.host == "web-staging" && s.username.is_empty())
        );
        let b = bookmark_for("telnet://router:2323").unwrap();
        assert!(matches!(&b.session, Session::Telnet(t) if t.host == "router" && t.port == 2323));
        assert_eq!(b.title, "router:2323");
        let b = bookmark_for("serial:/dev/ttyUSB0?baud=115200").unwrap();
        assert!(
            matches!(&b.session, Session::Serial(s) if s.port == "/dev/ttyUSB0" && s.baud == 115200)
        );
        // No secret is ever saved, and a bad address is not turned into a bookmark.
        assert!(bookmark_for("bob:hunter2@host").is_err());
        assert!(bookmark_for("telnet://me:pw@router").is_err());
        assert!(bookmark_for("   ").is_err());
    }

    fn no_config() -> Result<Arc<SshConfig>, String> {
        Ok(Arc::new(SshConfig::default()))
    }

    #[test]
    fn private_marks_the_connection_and_gives_ssh_session_only_host_keys() {
        let Ok(Prepared::Ssh(s)) = prepare_in("alice@h.example:2222", true, no_config) else {
            panic!("ssh");
        };
        assert!(s.private);
        assert!(s.opts.session_trust.is_some());
        assert_eq!(s.bookmark_id, None, "never a bookmark");
        let Ok(Prepared::Ssh(s)) = prepare_in("alice@h.example:2222", false, no_config) else {
            panic!("ssh");
        };
        assert!(!s.private);
        assert!(
            s.opts.session_trust.is_none(),
            "an ordinary connection writes known_hosts"
        );
        let Ok(Prepared::Stream(p)) = prepare_in("telnet://router", true, no_config) else {
            panic!("telnet");
        };
        assert!(p.private);
        let Ok(Prepared::Stream(p)) = prepare_in("serial:COM3", false, no_config) else {
            panic!("serial");
        };
        assert!(!p.private);
    }

    #[test]
    fn refusals_name_the_problem_and_clean_the_field() {
        let Err(r) = prepare_in("bob:hunter2@h", false, no_config) else {
            panic!("refused");
        };
        assert_eq!(r.replace_text.as_deref(), Some("bob@h"));
        assert_eq!(r.message, PASSWORD_IN_TARGET);
        assert!(!format!("{r:?}").contains("hunter2"));
        let Err(r) = prepare_in("telnet://me:pw@router", true, no_config) else {
            panic!("refused");
        };
        assert_eq!(r.replace_text.as_deref(), Some("telnet://router"));
        assert!(!r.message.contains("pw@"));
        assert!(prepare_in("serial:", true, no_config).is_err());
    }

    #[test]
    fn a_private_connection_writes_nothing_to_the_store() {
        // The window gets its history write from the prepared connection, so this is the path it
        // takes: a private one yields none, whatever the text.
        let s = Store::open_in_memory().unwrap();
        for t in ["alice@host", "telnet://router", "serial:COM3?baud=9600"] {
            let p = prepare_in(t, true, no_config).expect("prepared");
            assert!(p.is_private());
            assert_eq!(p.history_write(t), None, "{t}");
        }
        assert!(s.recent_quick_connects(10).unwrap().is_empty());
        assert!(s.recent_connections(10).unwrap().is_empty());
        assert!(s.tree().unwrap().bookmarks.is_empty(), "never a bookmark");
        assert_eq!(s.recent_bookmarks(10).unwrap().len(), 0);
        // The same text, not private, is recorded.
        let p = prepare_in("alice@host", false, no_config).expect("prepared");
        assert!(!p.is_private());
        assert!(p.history_write("alice@host").expect("write").run(&s));
        assert_eq!(s.recent_quick_connects(10).unwrap()[0].text, "alice@host");
        assert!(s.recent_connections(10).unwrap().is_empty());
    }

    #[test]
    fn two_private_connections_never_share_trusted_host_keys() {
        let (Ok(Prepared::Ssh(a)), Ok(Prepared::Ssh(b))) = (
            prepare_in("u@h.example", true, no_config),
            prepare_in("u@h.example", true, no_config),
        ) else {
            panic!("ssh");
        };
        let (sa, sb) = (
            a.opts.session_trust.expect("set"),
            b.opts.session_trust.expect("set"),
        );
        assert!(!Arc::ptr_eq(&sa, &sb));
        sa.trust(
            "h.example",
            22,
            "SHA256:x",
            nekoterm_core::ssh::SessionBasis::Unknown,
        );
        assert!(sb.is_empty());
    }

    #[test]
    fn a_password_in_the_user_field_is_refused() {
        let mut x = f(Protocol::Ssh, "h");
        x.user = "bob:hunter2".into();
        let e = compose(&x).unwrap_err();
        assert_eq!(e, PASSWORD_IN_TARGET);
        assert!(!e.contains("hunter2"));
    }

    #[test]
    fn escaped_serial_names_round_trip() {
        let x = absorb("serial:My%20Port?baud=9600", &Fields::default()).unwrap();
        let text = compose(&x).unwrap();
        assert_eq!(text, "serial:My%20Port?baud=9600");
        let ser = crate::streams::quick::parse(&text)
            .unwrap()
            .unwrap()
            .serial
            .unwrap();
        assert_eq!((ser.port.as_str(), ser.baud), ("My Port", 9600));
        let x = absorb("serial:My%20Port", &Fields::default()).unwrap();
        assert_eq!(compose(&x).unwrap(), "serial:My%20Port");
        // A literal percent that is not an escape is still protected.
        assert_eq!(
            compose(&f(Protocol::Serial, "100%")).unwrap(),
            "serial:100%25"
        );
    }

    #[test]
    fn the_port_follows_a_protocol_change_only_when_it_was_the_default() {
        assert_eq!(port_after_protocol_change(Protocol::Ssh, "22"), "");
        assert_eq!(port_after_protocol_change(Protocol::Telnet, "23"), "");
        assert_eq!(port_after_protocol_change(Protocol::Ssh, ""), "");
        assert_eq!(port_after_protocol_change(Protocol::Ssh, "2222"), "2222");
        assert_eq!(port_after_protocol_change(Protocol::Telnet, "22"), "22");
    }

    #[test]
    fn the_recent_list_is_newest_first_deduplicated_capped_and_off_with_history() {
        let s = Store::open_in_memory().unwrap();
        s.update_settings(|c| c.history_max_quick_connect = 3)
            .unwrap();
        for t in ["a@one", "telnet://two", "serial:COM3", "a@one", "b@four"] {
            prepare_in(t, false, no_config)
                .ok()
                .and_then(|p| p.history_write(t))
                .expect("write")
                .run(&s);
        }
        let texts: Vec<String> = s
            .recent_quick_connects(10)
            .unwrap()
            .into_iter()
            .map(|e| e.text)
            .collect();
        assert_eq!(
            texts,
            ["b@four", "a@one", "serial:COM3"],
            "newest first, no duplicates, capped"
        );
        // Removing one entry removes only that one.
        s.remove_quick_connect("a@one").unwrap();
        assert_eq!(s.recent_quick_connects(10).unwrap().len(), 2);
        // History off: nothing is recorded, though the call succeeds.
        s.update_settings(|c| c.history_enabled = false).unwrap();
        let p = prepare_in("c@five", false, no_config).expect("prepared");
        p.history_write("c@five").expect("write").run(&s);
        assert!(
            s.recent_quick_connects(10)
                .unwrap()
                .iter()
                .all(|e| e.text != "c@five")
        );
    }
}
