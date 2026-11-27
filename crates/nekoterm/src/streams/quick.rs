//! Quick-connect text for telnet and serial: `telnet://host[:port]` and `serial:<port>[?baud=...]`.
//!
//! Nothing secret is ever accepted here: a telnet address with a user name or a password is refused, and
//! [`redacted`] gives the text without the part before `@`, so the caller can replace what is shown in the
//! field (the text never reaches the history or a log, since only accepted text is recorded).

use super::plan::StreamPlan;
use nekoterm_store::model::{SerialSession, TelnetSession};

/// What the quick-connect bar calls itself for `text`: "Quick connect" when the text is a telnet or
/// serial address, "SSH quick connect" otherwise.
pub fn label_for(text: &str) -> &'static str {
    if is_stream_text(text) {
        "Quick connect"
    } else {
        "SSH quick connect"
    }
}

fn is_stream_text(text: &str) -> bool {
    let lower = text.trim_start().to_ascii_lowercase();
    lower.starts_with("telnet://") || lower.starts_with("serial:")
}

/// `None` when the text is not a telnet or serial address (it is SSH quick-connect text then);
/// `Some(Err(..))` when it is one but cannot be used. The error text never contains the address.
pub fn parse(text: &str) -> Option<Result<StreamPlan, String>> {
    let t = text.trim();
    let lower = t.to_ascii_lowercase();
    if lower.starts_with("telnet://") {
        return Some(telnet(&t[9..]));
    }
    if lower.starts_with("serial:") {
        return Some(serial(&t[7..]));
    }
    None
}

/// The text of a refused telnet address without its user name and password (everything before the last
/// `@` of the authority), or `None` when there is nothing to remove.
pub fn redacted(text: &str) -> Option<String> {
    let t = text.trim();
    if !t.to_ascii_lowercase().starts_with("telnet://") {
        return None;
    }
    let rest = &t[9..];
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (auth, tail) = rest.split_at(end);
    let (_, host) = auth.rsplit_once('@')?;
    Some(format!("{}{host}{tail}", &t[..9]))
}

fn clean(s: &str) -> Result<&str, String> {
    if s.chars().any(|c| c.is_control()) {
        return Err("The address must not contain control characters.".into());
    }
    Ok(s)
}

/// `%XX` escapes decoded; the result must be valid UTF-8 without control characters.
fn pct_decode(s: &str) -> Result<String, String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = s
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
                .ok_or_else(|| {
                    "A % in the address must be followed by two hex digits.".to_string()
                })?;
            out.push(hex);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    let text = String::from_utf8(out)
        .map_err(|_| "The address is not valid text after decoding % escapes.".to_string())?;
    clean(&text)?;
    Ok(text)
}

const NO_LOGIN: &str =
    "A telnet address has no user name or password: use a bookmark for a saved login.";
const NO_PASSWORD: &str = "A password cannot be part of a telnet address: it would end up in the history and on screen. Use a bookmark for a saved login.";

fn telnet(rest: &str) -> Result<StreamPlan, String> {
    let rest = clean(rest)?;
    // Authority only: one trailing slash is harmless, anything after it is not an address of a telnet host.
    let (auth, after) = match rest.find(['/', '?', '#']) {
        Some(i) => rest.split_at(i),
        None => (rest, ""),
    };
    if !(after.is_empty() || after == "/") {
        return Err("A telnet address is host and port only (telnet://host:port): no path, query or fragment.".into());
    }
    if let Some((userinfo, _)) = auth.rsplit_once('@') {
        return Err(if userinfo.contains(':') {
            NO_PASSWORD
        } else {
            NO_LOGIN
        }
        .into());
    }
    let (host, port) = match auth.strip_prefix('[') {
        Some(r) => match r.split_once(']') {
            Some((h, "")) => (h.to_string(), None),
            Some((h, after)) => match after.strip_prefix(':') {
                Some(p) => (h.to_string(), Some(p)),
                None => {
                    return Err(
                        "After the IPv6 address in brackets there can only be :port.".into(),
                    );
                }
            },
            None => return Err("The IPv6 address is missing its closing bracket.".into()),
        },
        None => match auth.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') => (h.to_string(), Some(p)),
            _ => (auth.to_string(), None),
        },
    };
    let port = match port {
        None | Some("") => 23,
        Some(p) => p
            .parse::<u16>()
            .ok()
            .filter(|p| *p > 0)
            .ok_or_else(|| "The port must be 1 to 65535.".to_string())?,
    };
    telnet_plan(host, port)
}

/// A telnet plan for a host and port that are already separated (a checked link): the host is
/// dialled as it is given.
pub fn telnet_plan(host: String, port: u16) -> Result<StreamPlan, String> {
    let s = TelnetSession {
        host,
        port,
        ..Default::default()
    };
    if let Some(why) = s.problem() {
        return Err(why.replace(
            "a telnet bookmark needs a host",
            "Enter a host name after telnet://",
        ));
    }
    let label = if port == 23 {
        format!("telnet {}", s.host)
    } else {
        format!("telnet {}:{port}", s.host)
    };
    Ok(StreamPlan::from_telnet(label, None, s, None))
}

fn serial(rest: &str) -> Result<StreamPlan, String> {
    let rest = clean(rest)?;
    let rest = rest.strip_prefix("//").unwrap_or(rest);
    let (port, query) = rest.split_once('?').unwrap_or((rest, ""));
    // `COM10`, `\\.\COM10`, `/dev/ttyUSB0`, with % escapes for anything awkward (a space, a `?`).
    let port = pct_decode(port)?;
    let mut s = SerialSession {
        port: port.trim().to_string(),
        ..Default::default()
    };
    for kv in query.split('&').filter(|kv| !kv.is_empty()) {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        let (k, v) = (pct_decode(k)?, pct_decode(v)?);
        match (k.as_str(), v.as_str()) {
            ("baud", v) => {
                s.baud = v
                    .parse::<u32>()
                    .ok()
                    .filter(|b| (1..=100_000_000).contains(b))
                    .ok_or_else(|| {
                        "The baud rate must be a number from 1 to 100000000.".to_string()
                    })?
            }
            ("data", v) => {
                s.data_bits = v
                    .parse::<u8>()
                    .ok()
                    .filter(|b| (5..=8).contains(b))
                    .ok_or_else(|| "data must be 5, 6, 7 or 8.".to_string())?
            }
            ("stop", v) => {
                s.stop_bits = v
                    .parse::<u8>()
                    .ok()
                    .filter(|b| (1..=2).contains(b))
                    .ok_or_else(|| "stop must be 1 or 2.".to_string())?
            }
            ("parity", "none") => {}
            ("parity", "odd") => s.parity = nekoterm_store::model::SerialParity::Odd,
            ("parity", "even") => s.parity = nekoterm_store::model::SerialParity::Even,
            _ => {
                return Err(
                    "Unknown option: use baud=, data=, stop= or parity=none|odd|even.".into(),
                );
            }
        }
    }
    if let Some(why) = s.problem() {
        return Err(why.replace(
            "a serial bookmark needs a port",
            "Enter a port after serial: (for example serial:/dev/ttyUSB0)",
        ));
    }
    let label = format!("serial {}", s.port);
    Ok(StreamPlan::from_serial(label, None, s, None))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tel(t: &str) -> (String, u16) {
        let p = parse(t).expect("recognised").expect("valid");
        let s = p.telnet.expect("telnet");
        (s.host, s.port)
    }

    fn ser(t: &str) -> nekoterm_store::model::SerialSession {
        parse(t)
            .expect("recognised")
            .expect("valid")
            .serial
            .expect("serial")
    }

    #[test]
    fn telnet_addresses() {
        assert_eq!(
            tel("telnet://router.example"),
            ("router.example".into(), 23)
        );
        assert_eq!(
            tel("telnet://router.example:2323"),
            ("router.example".into(), 2323)
        );
        assert_eq!(tel("TELNET://h/"), ("h".into(), 23));
        assert_eq!(tel("telnet://[::1]:2000"), ("::1".into(), 2000));
        assert_eq!(tel("telnet://[fe80::1]"), ("fe80::1".into(), 23));
        for bad in [
            "telnet://",
            "telnet://h:0",
            "telnet://h:70000",
            "telnet://u@h",
            "telnet://h\u{1b}x",
            "telnet://[::1",
            "telnet://a b",
            // Found by review: junk after the bracketed address, paths, queries.
            "telnet://[::1]junk",
            "telnet://[::1]x:23",
            "telnet://h/x",
            "telnet://h/x/",
            "telnet://h:23/path",
            "telnet://h?x=1",
            "telnet://h#frag",
        ] {
            assert!(parse(bad).expect("recognised").is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_password_in_the_address_is_refused_and_never_repeated() {
        for bad in [
            "telnet://user:hunter2@host",
            "telnet://user:hunter2@host:2323/",
            "telnet://:hunter2@host",
            "telnet://us:er:hunter2@host",
        ] {
            let e = match parse(bad).expect("recognised") {
                Err(e) => e,
                Ok(_) => panic!("{bad:?} accepted"),
            };
            assert!(e.contains("password"), "{e}");
            assert!(!e.contains("hunter2") && !e.contains("user"), "{e}");
        }
        let e = match parse("telnet://bob@host").expect("recognised") {
            Err(e) => e,
            Ok(_) => panic!("accepted"),
        };
        assert!(e.contains("no user name"), "{e}");
    }

    #[test]
    fn the_text_shown_after_a_refusal_has_no_credentials() {
        assert_eq!(
            redacted("telnet://user:hunter2@host:2323").as_deref(),
            Some("telnet://host:2323")
        );
        assert_eq!(
            redacted("TELNET://bob@host/").as_deref(),
            Some("TELNET://host/")
        );
        // An '@' after the authority is not credentials.
        assert_eq!(redacted("telnet://host/x@y"), None);
        assert_eq!(redacted("telnet://host"), None);
        assert_eq!(
            redacted("user:pw@host"),
            None,
            "SSH text is another path's business"
        );
        // What the user sees afterwards parses (or fails) without the secret.
        let shown = redacted("telnet://user:hunter2@host").expect("redacted");
        assert!(!shown.contains("hunter2") && parse(&shown).expect("telnet").is_ok());
    }

    #[test]
    fn serial_addresses() {
        let a = ser("serial:/dev/ttyUSB0");
        assert_eq!((a.port.as_str(), a.baud), ("/dev/ttyUSB0", 115_200));
        let b = ser("serial:COM3?baud=9600");
        assert_eq!((b.port.as_str(), b.baud), ("COM3", 9600));
        let c = ser("serial:///dev/ttyS1?baud=57600&data=7&stop=2&parity=even");
        assert_eq!(
            (c.port.as_str(), c.baud, c.data_bits, c.stop_bits),
            ("/dev/ttyS1", 57_600, 7, 2)
        );
        for bad in [
            "serial:",
            "serial:/dev/x?baud=0",
            "serial:/dev/x?baud=fast",
            "serial:/dev/x?speed=1",
            "serial:/dev/x\u{7}",
            "serial:/dev/x?data=9",
            "serial:/dev/x%0Ay",
            "serial:/dev/x%zz",
            "serial:/dev/x%",
            "serial:/dev/x%ff",
        ] {
            assert!(parse(bad).expect("recognised").is_err(), "{bad:?}");
        }
    }

    #[test]
    fn serial_percent_escapes_and_windows_names() {
        assert_eq!(ser("serial:/dev/tty%20X").port, "/dev/tty X");
        assert_eq!(ser("serial:%2Fdev%2FttyUSB0?baud=96%30%30").baud, 9600);
        assert_eq!(ser("serial:/dev/a%3Fb?baud=4800").port, "/dev/a?b");
        assert_eq!(ser("serial:COM10").port, "COM10");
        assert_eq!(ser("serial:COM10?baud=9600").port, "COM10");
        assert_eq!(ser("serial:\\\\.\\COM10").port, "\\\\.\\COM10");
        assert_eq!(ser("serial:\\\\.\\COM10?baud=19200").baud, 19_200);
        assert_eq!(ser("serial:%5C%5C.%5CCOM12").port, "\\\\.\\COM12");
        // The query key is decoded too.
        assert_eq!(ser("serial:COM1?b%61ud=1200").baud, 1200);
    }

    #[test]
    fn errors_never_quote_the_input() {
        for bad in ["serial:/dev/x?secret=1", "serial:/dev/x?baud=hunter2"] {
            let e = parse(bad).expect("recognised").expect_err("error");
            assert!(!e.contains("hunter2") && !e.contains("secret"), "{e}");
        }
    }

    #[test]
    fn the_bar_names_itself_after_what_is_typed() {
        assert_eq!(label_for(""), "SSH quick connect");
        assert_eq!(label_for("user@host"), "SSH quick connect");
        assert_eq!(label_for("telnet://h"), "Quick connect");
        assert_eq!(label_for("  SERIAL:COM3"), "Quick connect");
        assert_eq!(label_for("telnetx://h"), "SSH quick connect");
    }

    #[test]
    fn everything_else_is_ssh_text() {
        for t in [
            "host",
            "user@host:22",
            "telnet",
            "telnetx://h",
            "serialx:y",
            "alias",
        ] {
            assert!(parse(t).is_none(), "{t:?}");
        }
    }
}
