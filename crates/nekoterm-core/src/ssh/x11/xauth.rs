//! Display names and the X authority file (`~/.Xauthority`), parsed here: no `xauth` program is
//! started and no X library is used.
//!
//! File format (libXau): a sequence of entries, each
//! `family: u16 BE`, then four length-prefixed (`u16 BE`) byte strings: `address`, `number`
//! (display number as ASCII digits), `name` (`MIT-MAGIC-COOKIE-1`) and `data` (the cookie).

use std::fmt;
use std::net::IpAddr;
use std::path::PathBuf;
use zeroize::Zeroizing;

pub(crate) const FAMILY_INTERNET: u16 = 0;
pub(crate) const FAMILY_INTERNET6: u16 = 6;
pub(crate) const FAMILY_LOCALHOST: u16 = 252;
pub(crate) const FAMILY_LOCAL: u16 = 256;
pub(crate) const FAMILY_WILD: u16 = 65535;

/// Largest authority file read; a real one is a few hundred bytes.
pub(crate) const MAX_FILE: u64 = 1024 * 1024;
const MAX_ENTRIES: usize = 4096;

// ------------------------------------------------------------------ display names

/// Where a display name says the X server is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Where {
    /// No host (`:0`, `unix:0`): a server on this machine, reached through the platform's local
    /// transport.
    Local,
    /// `host:N`: TCP to `host:6000+N`.
    Tcp(String),
    /// A path (`/private/tmp/.../org.xquartz:0`, the macOS launchd form): the Unix socket is the
    /// whole name before the screen.
    Socket(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Display {
    pub at: Where,
    pub number: u32,
    pub screen: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DisplayError {
    Empty,
    TooLong,
    /// Not of the form `host:number[.screen]`.
    Malformed,
}

impl fmt::Display for DisplayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DisplayError::Empty => f.write_str("the display name is empty"),
            DisplayError::TooLong => f.write_str("the display name is too long"),
            DisplayError::Malformed => {
                f.write_str("the display name is not of the form host:number[.screen]")
            }
        }
    }
}

/// Largest display number a TCP server can have (`6000 + n` must be a port).
const MAX_DISPLAY: u32 = 65535 - 6000;

/// Parse `[host]:number[.screen]`, `[v6]:number`, `unix:number` and `/path:number`.
pub(crate) fn parse_display(s: &str) -> Result<Display, DisplayError> {
    if s.is_empty() {
        return Err(DisplayError::Empty);
    }
    if s.len() > 1024 {
        return Err(DisplayError::TooLong);
    }
    if s.chars().any(char::is_control) {
        return Err(DisplayError::Malformed);
    }
    let (host, rest) = s.rsplit_once(':').ok_or(DisplayError::Malformed)?;
    let (num, screen) = match rest.split_once('.') {
        Some((n, sc)) => (n, sc),
        None => (rest, "0"),
    };
    let digits = |t: &str| !t.is_empty() && t.len() <= 5 && t.bytes().all(|b| b.is_ascii_digit());
    if !digits(num) || !digits(screen) {
        return Err(DisplayError::Malformed);
    }
    let number: u32 = num.parse().map_err(|_| DisplayError::Malformed)?;
    let screen: u32 = screen.parse().map_err(|_| DisplayError::Malformed)?;
    if number > MAX_DISPLAY {
        return Err(DisplayError::Malformed);
    }
    let at = if host.starts_with('/') {
        Where::Socket(PathBuf::from(format!("{host}:{number}")))
    } else {
        let h = host.trim_start_matches('[').trim_end_matches(']');
        if h.is_empty() || h.eq_ignore_ascii_case("unix") {
            Where::Local
        } else {
            Where::Tcp(h.to_string())
        }
    };
    Ok(Display { at, number, screen })
}

// ------------------------------------------------------------------ authority file

#[derive(Clone)]
pub(crate) struct Entry {
    pub family: u16,
    pub address: Vec<u8>,
    pub number: Vec<u8>,
    pub name: Vec<u8>,
    pub data: Zeroizing<Vec<u8>>,
}

impl fmt::Debug for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Entry")
            .field("family", &self.family)
            .field("address_len", &self.address.len())
            .field("number", &String::from_utf8_lossy(&self.number))
            .field("name", &String::from_utf8_lossy(&self.name))
            .field("data", &"***")
            .finish()
    }
}

/// Entries read, and why reading stopped early (a damaged file still yields what came before).
#[derive(Debug)]
pub(crate) struct Parsed {
    pub entries: Vec<Entry>,
    pub error: Option<String>,
}

/// Parse the authority file format. Never panics; stops at the first malformed entry.
pub(crate) fn parse_xauthority(bytes: &[u8]) -> Parsed {
    let mut entries = Vec::new();
    let mut at = 0usize;
    let mut error = None;
    let take = |at: &mut usize, n: usize| -> Option<&[u8]> {
        let end = at.checked_add(n)?;
        let s = bytes.get(*at..end)?;
        *at = end;
        Some(s)
    };
    let take_str = |at: &mut usize| -> Option<Vec<u8>> {
        let l = take(at, 2)?;
        let n = usize::from(u16::from_be_bytes([l[0], l[1]]));
        take(at, n).map(<[u8]>::to_vec)
    };
    while at < bytes.len() {
        if entries.len() >= MAX_ENTRIES {
            error = Some(format!("more than {MAX_ENTRIES} entries"));
            break;
        }
        let start = at;
        let parsed = (|| {
            let f = take(&mut at, 2)?;
            let family = u16::from_be_bytes([f[0], f[1]]);
            let address = take_str(&mut at)?;
            let number = take_str(&mut at)?;
            let name = take_str(&mut at)?;
            let data = Zeroizing::new(take_str(&mut at)?);
            Some(Entry {
                family,
                address,
                number,
                name,
                data,
            })
        })();
        match parsed {
            Some(e) => entries.push(e),
            None => {
                error = Some(format!("truncated entry at byte {start}"));
                break;
            }
        }
    }
    Parsed { entries, error }
}

/// What an authority entry has to match for a display.
#[derive(Debug, Clone)]
pub(crate) struct Target {
    pub number: u32,
    /// This machine's host name (family Local entries are keyed by it).
    pub hostname: Option<String>,
    pub kind: TargetKind,
}

#[derive(Debug, Clone)]
pub(crate) enum TargetKind {
    /// A server on this machine reached through a local transport.
    Local,
    /// A TCP server: the name used and the addresses it resolves to.
    Tcp { host: String, ips: Vec<IpAddr> },
}

fn is_loopback_name(h: &str) -> bool {
    let h = h.to_ascii_lowercase();
    h == "localhost"
        || h == "localhost.localdomain"
        || h.parse::<IpAddr>().is_ok_and(|a| a.is_loopback())
}

fn same_name(a: &[u8], b: &str) -> bool {
    std::str::from_utf8(a).is_ok_and(|a| a.eq_ignore_ascii_case(b))
}

/// The cookie to present for `target`: the first `MIT-MAGIC-COOKIE-1` entry whose display
/// number and address match (libXau's rule: first match wins; an empty number matches any
/// display). `None` when there is none.
pub(crate) fn find_cookie(entries: &[Entry], target: &Target) -> Option<Zeroizing<Vec<u8>>> {
    let number = target.number.to_string();
    let local_name = |e: &Entry| {
        target
            .hostname
            .as_deref()
            .is_some_and(|h| same_name(&e.address, h))
    };
    let matches = |e: &Entry| -> bool {
        if e.name != super::setup::COOKIE_PROTOCOL {
            return false;
        }
        if !e.number.is_empty() && e.number != number.as_bytes() {
            return false;
        }
        if e.family == FAMILY_WILD {
            return true;
        }
        let local = match &target.kind {
            TargetKind::Local => true,
            TargetKind::Tcp { host, .. } => is_loopback_name(host),
        };
        match e.family {
            FAMILY_LOCAL => {
                (local && local_name(e))
                    || matches!(&target.kind, TargetKind::Tcp { host, .. } if same_name(&e.address, host))
            }
            FAMILY_LOCALHOST => local,
            FAMILY_INTERNET | FAMILY_INTERNET6 => match &target.kind {
                TargetKind::Tcp { ips, .. } => ips.iter().any(|ip| match (ip, e.family) {
                    (IpAddr::V4(a), FAMILY_INTERNET) => e.address == a.octets(),
                    (IpAddr::V6(a), FAMILY_INTERNET6) => e.address == a.octets(),
                    _ => false,
                }),
                TargetKind::Local => false,
            },
            _ => false,
        }
    };
    entries.iter().find(|e| matches(e)).map(|e| e.data.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn entry(family: u16, addr: &[u8], num: &str, name: &[u8], data: &[u8]) -> Vec<u8> {
        let mut v = family.to_be_bytes().to_vec();
        for s in [addr, num.as_bytes(), name, data] {
            v.extend_from_slice(&(s.len() as u16).to_be_bytes());
            v.extend_from_slice(s);
        }
        v
    }

    const MIT: &[u8] = b"MIT-MAGIC-COOKIE-1";

    #[test]
    fn displays() {
        let d = |s: &str| parse_display(s).expect(s);
        assert_eq!(
            d(":0"),
            Display {
                at: Where::Local,
                number: 0,
                screen: 0
            }
        );
        assert_eq!(
            d(":10.2"),
            Display {
                at: Where::Local,
                number: 10,
                screen: 2
            }
        );
        assert_eq!(d("unix:1").at, Where::Local);
        assert_eq!(
            d("host.example:3.1"),
            Display {
                at: Where::Tcp("host.example".into()),
                number: 3,
                screen: 1
            }
        );
        assert_eq!(d("[::1]:0").at, Where::Tcp("::1".into()));
        assert_eq!(d("127.0.0.1:12").number, 12);
        assert_eq!(
            d("/private/tmp/com.apple.launchd.AbC/org.xquartz:0").at,
            Where::Socket(PathBuf::from(
                "/private/tmp/com.apple.launchd.AbC/org.xquartz:0"
            ))
        );
        for bad in [
            "", "host", ":", ":x", ":0.", ":0.x", "host:", ":70000", ":-1", "a\nb:0", ":0:0x",
        ] {
            assert!(parse_display(bad).is_err(), "{bad:?}");
        }
        assert_eq!(parse_display(&"a".repeat(2000)), Err(DisplayError::TooLong));
    }

    #[test]
    fn parses_entries_and_stops_at_damage() {
        let mut f = entry(FAMILY_LOCAL, b"myhost", "0", MIT, &[9; 16]);
        f.extend(entry(FAMILY_WILD, b"", "", MIT, &[8; 16]));
        let p = parse_xauthority(&f);
        assert!(p.error.is_none());
        assert_eq!(p.entries.len(), 2);
        assert_eq!(p.entries[0].family, FAMILY_LOCAL);
        assert_eq!(p.entries[0].address, b"myhost");
        assert_eq!(&p.entries[0].data[..], &[9; 16]);
        // Every truncation parses a prefix and never panics.
        for cut in 0..f.len() {
            let p = parse_xauthority(&f[..cut]);
            assert!(p.entries.len() <= 2);
            if cut > 0
                && p.entries.len() < 2
                && cut != entry(FAMILY_LOCAL, b"myhost", "0", MIT, &[9; 16]).len()
            {
                assert!(p.error.is_some(), "cut {cut}");
            }
        }
        assert!(parse_xauthority(b"").error.is_none());
        // Garbage lengths do not run past the end.
        let p = parse_xauthority(&[0, 1, 0xff, 0xff, 1]);
        assert!(p.entries.is_empty() && p.error.is_some());
    }

    #[test]
    fn entry_debug_hides_the_cookie() {
        let p = parse_xauthority(&entry(FAMILY_LOCAL, b"h", "0", MIT, b"SECRETSECRETSECR"));
        let t = format!("{:?}", p.entries[0]);
        assert!(!t.contains("SECRET") && !t.contains("83, 69"));
    }

    fn local(number: u32) -> Target {
        Target {
            number,
            hostname: Some("MyHost".into()),
            kind: TargetKind::Local,
        }
    }

    #[test]
    fn local_display_matches_hostname_wild_and_number() {
        let mut f = entry(FAMILY_LOCAL, b"other", "0", MIT, &[1; 16]);
        f.extend(entry(FAMILY_LOCAL, b"myhost", "1", MIT, &[2; 16]));
        f.extend(entry(
            FAMILY_LOCAL,
            b"myhost",
            "0",
            b"XDM-AUTHORIZATION-1",
            &[3; 16],
        ));
        f.extend(entry(FAMILY_LOCAL, b"myhost", "0", MIT, &[4; 16]));
        f.extend(entry(FAMILY_LOCAL, b"myhost", "0", MIT, &[5; 16]));
        let p = parse_xauthority(&f);
        // Right host (any case), right number, right protocol; the first of two wins.
        assert_eq!(
            &find_cookie(&p.entries, &local(0)).expect("c")[..],
            &[4; 16]
        );
        assert_eq!(
            &find_cookie(&p.entries, &local(1)).expect("c")[..],
            &[2; 16]
        );
        assert!(find_cookie(&p.entries, &local(2)).is_none());
        // Wild and number-less entries.
        let w = parse_xauthority(&entry(FAMILY_WILD, b"", "", MIT, &[6; 16]));
        assert_eq!(
            &find_cookie(&w.entries, &local(7)).expect("c")[..],
            &[6; 16]
        );
        let w = parse_xauthority(&entry(FAMILY_LOCALHOST, b"", "3", MIT, &[7; 16]));
        assert!(find_cookie(&w.entries, &local(3)).is_some());
        assert!(find_cookie(&w.entries, &local(4)).is_none());
    }

    #[test]
    fn tcp_display_matches_internet_family_and_names() {
        let t = |host: &str, ip: IpAddr| Target {
            number: 5,
            hostname: Some("me".into()),
            kind: TargetKind::Tcp {
                host: host.into(),
                ips: vec![ip],
            },
        };
        let ip = IpAddr::V4(Ipv4Addr::new(10, 1, 2, 3));
        let f = entry(FAMILY_INTERNET, &[10, 1, 2, 3], "5", MIT, &[1; 16]);
        let p = parse_xauthority(&f);
        assert!(find_cookie(&p.entries, &t("box", ip)).is_some());
        assert!(
            find_cookie(
                &p.entries,
                &t("box", IpAddr::V4(Ipv4Addr::new(10, 1, 2, 4)))
            )
            .is_none()
        );
        // A Local entry keyed by the name used.
        let p = parse_xauthority(&entry(FAMILY_LOCAL, b"box", "5", MIT, &[2; 16]));
        assert!(find_cookie(&p.entries, &t("BOX", ip)).is_some());
        assert!(find_cookie(&p.entries, &t("elsewhere", ip)).is_none());
        // localhost is this machine: its hostname entry applies.
        let p = parse_xauthority(&entry(FAMILY_LOCAL, b"me", "5", MIT, &[3; 16]));
        assert!(
            find_cookie(&p.entries, &t("localhost", IpAddr::V4(Ipv4Addr::LOCALHOST))).is_some()
        );
        assert!(find_cookie(&p.entries, &t("box", ip)).is_none());
        // A Local-family entry never matches by address bytes for a remote host.
        let p = parse_xauthority(&entry(
            FAMILY_INTERNET6,
            &Ipv4Addr::LOCALHOST.to_ipv6_mapped().octets(),
            "5",
            MIT,
            &[4; 16],
        ));
        assert!(find_cookie(&p.entries, &t("box", ip)).is_none());
    }
}
