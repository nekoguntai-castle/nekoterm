//! Quick-connect text for telnet and serial: `telnet://host[:port]` and `serial:<port>[?baud=...]`.

use super::plan::StreamPlan;
use nekoterm_store::model::{SerialSession, TelnetSession};

/// `None` when the text is not a telnet or serial address (it is SSH quick-connect text then);
/// `Some(Err(..))` when it is one but cannot be used.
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

fn clean(s: &str) -> Result<&str, String> {
    if s.chars().any(|c| c.is_control()) {
        return Err("The address must not contain control characters.".into());
    }
    Ok(s)
}

fn telnet(rest: &str) -> Result<StreamPlan, String> {
    let rest = clean(rest.trim_end_matches('/'))?;
    if rest.contains('@') {
        return Err(
            "A telnet address has no user name or password: use a bookmark for a saved login."
                .into(),
        );
    }
    let (host, port) = match rest.strip_prefix('[') {
        Some(r) => match r.split_once(']') {
            Some((h, after)) => (h.to_string(), after.strip_prefix(':')),
            None => return Err("The IPv6 address is missing its closing bracket.".into()),
        },
        None => match rest.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') => (h.to_string(), Some(p)),
            _ => (rest.to_string(), None),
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
    let mut s = SerialSession {
        port: port.trim().to_string(),
        ..Default::default()
    };
    for kv in query.split('&').filter(|kv| !kv.is_empty()) {
        match kv.split_once('=') {
            Some(("baud", v)) => {
                s.baud = v
                    .parse::<u32>()
                    .ok()
                    .filter(|b| (1..=100_000_000).contains(b))
                    .ok_or_else(|| {
                        "The baud rate must be a number from 1 to 100000000.".to_string()
                    })?
            }
            Some(("data", v)) => {
                s.data_bits = v
                    .parse::<u8>()
                    .ok()
                    .filter(|b| (5..=8).contains(b))
                    .ok_or_else(|| "data must be 5, 6, 7 or 8.".to_string())?
            }
            Some(("stop", v)) => {
                s.stop_bits = v
                    .parse::<u8>()
                    .ok()
                    .filter(|b| (1..=2).contains(b))
                    .ok_or_else(|| "stop must be 1 or 2.".to_string())?
            }
            Some(("parity", "none")) => {}
            Some(("parity", "odd")) => s.parity = nekoterm_store::model::SerialParity::Odd,
            Some(("parity", "even")) => s.parity = nekoterm_store::model::SerialParity::Even,
            _ => {
                return Err(format!(
                    "Unknown option \"{kv}\": use baud=, data=, stop= or parity=none|odd|even."
                ));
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
        ] {
            assert!(parse(bad).expect("recognised").is_err(), "{bad:?}");
        }
    }

    #[test]
    fn serial_addresses() {
        let s = |t: &str| {
            parse(t)
                .expect("recognised")
                .expect("valid")
                .serial
                .expect("serial")
        };
        let a = s("serial:/dev/ttyUSB0");
        assert_eq!((a.port.as_str(), a.baud), ("/dev/ttyUSB0", 115_200));
        let b = s("serial:COM3?baud=9600");
        assert_eq!((b.port.as_str(), b.baud), ("COM3", 9600));
        let c = s("serial:///dev/ttyS1?baud=57600&data=7&stop=2&parity=even");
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
        ] {
            assert!(parse(bad).expect("recognised").is_err(), "{bad:?}");
        }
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
