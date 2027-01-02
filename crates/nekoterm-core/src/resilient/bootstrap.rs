//! Starts a server on the far end over an SSH connection and reads what it prints.
//!
//! One command, without a PTY: the server detaches from it and survives the end of the SSH session. The commands are
//! built for any login shell (`sh -c` does the work), every value in them is quoted, and what comes back is read as
//! untrusted text with anything around the one line we want (a message of the day, shell start-up noise).

use super::{EtCredentials, SessionKey};
use crate::ssh::{SecretExecOutput, SshConnection, SshError, Untrusted};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use zeroize::Zeroizing;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Mosh,
    Et,
}

/// Which address `mosh-server` listens on. Without an option it listens on IPv4 only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bind {
    /// The address the SSH connection came in on.
    SshAddress,
    AnyV4,
    AnyV6,
}

#[derive(Debug)]
pub enum Started {
    Mosh { port: u16, key: SessionKey },
    Et { creds: EtCredentials },
}

#[derive(Debug)]
pub enum StartError {
    NotFound {
        program: &'static str,
    },
    NoUtf8Locale,
    /// Eternal Terminal's service does not run on the host.
    DaemonDown,
    /// It ran, but printed nothing we can use.
    BadReply,
    Exit {
        code: Option<i32>,
        stderr: Untrusted,
    },
    Ssh(SshError),
}

pub struct StartRequest<'a> {
    pub transport: Transport,
    pub server_path: Option<&'a str>,
    pub udp_ports: (u16, u16),
    pub bind: Bind,
    pub term: &'a str,
    pub env: &'a [(String, String)],
    pub command: Option<&'a str>,
}

/// How long the command may take. A server detaches at once.
const START_TIMEOUT: Duration = Duration::from_secs(30);
/// A `mosh-server` that nobody talks to for this long ends itself.
const MOSH_NETWORK_TIMEOUT_SECS: u32 = 7 * 24 * 60 * 60;
/// Where a server installed outside the system's folders usually is: an exec has a short `PATH`.
const PATH_LINE: &str = r#"PATH="$PATH:/usr/local/bin:/opt/homebrew/bin:/opt/local/bin:$HOME/.local/bin"; export PATH; "#;
const LOCALES: [&str; 2] = ["C.UTF-8", "en_US.UTF-8"];
const NO_LOCALE: &str = "needs a UTF-8 native locale";

/// Start a server. The key is as trustworthy as the connection.
pub async fn start(
    conn: &SshConnection,
    r: &StartRequest<'_>,
    cancel: Arc<AtomicBool>,
) -> Result<Started, StartError> {
    let _ = valid_server_path(r.server_path)?;
    match r.transport {
        Transport::Mosh => {
            if r.udp_ports.0 == 0 || r.udp_ports.1 < r.udp_ports.0 {
                return Err(StartError::Ssh(SshError::Io(
                    "the UDP port range is not valid".into(),
                )));
            }
            for (i, locale) in LOCALES.iter().enumerate() {
                let out = run(conn, &mosh_command(r, locale), &cancel).await?;
                match parse_mosh(&out) {
                    Err(StartError::NoUtf8Locale) if i + 1 < LOCALES.len() => continue,
                    other => return other,
                }
            }
            Err(StartError::NoUtf8Locale)
        }
        Transport::Et => {
            let placeholder = Placeholder::new()?;
            let out = run(conn, &et_command(r, &placeholder), &cancel).await?;
            parse_et(&out, &placeholder)
        }
    }
}

async fn run(
    conn: &SshConnection,
    command: &str,
    cancel: &Arc<AtomicBool>,
) -> Result<SecretExecOutput, StartError> {
    let out = conn
        .exec_secret(command, START_TIMEOUT, cancel.clone())
        .await
        .map_err(StartError::Ssh)?;
    if out.cancelled {
        return Err(StartError::Ssh(SshError::Cancelled));
    }
    if out.timed_out {
        return Err(StartError::Ssh(SshError::Timeout { stage: "command" }));
    }
    Ok(out)
}

/// A value as one word of a command line, for `sh` and for `fish` alike: both take `'…'` literally, but `fish` reads a
/// backslash inside it, so a backslash and a quote go outside, each escaped.
pub fn shell_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        match c {
            '\'' => out.push_str("'\\''"),
            '\\' => out.push_str("'\\\\'"),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

/// `script` run by `sh`, whatever the login shell is.
fn in_sh(script: &str) -> String {
    format!(
        "exec sh -c {}",
        shell_quote(&format!("{PATH_LINE}{script}"))
    )
}

/// A name that `env` takes as a variable, not as the program or an option.
fn env_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn valid_server_path(path: Option<&str>) -> Result<Option<&str>, StartError> {
    let Some(p) = path.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let bad = p.chars().any(char::is_control) || p.starts_with('-') || p.contains('=');
    if bad {
        return Err(StartError::Ssh(SshError::Io(
            "the server program path is not valid".into(),
        )));
    }
    Ok(Some(p))
}

fn mosh_command(r: &StartRequest<'_>, locale: &str) -> String {
    let mut s = format!("exec env MOSH_SERVER_NETWORK_TMOUT={MOSH_NETWORK_TIMEOUT_SECS}");
    for (name, value) in r.env.iter().filter(|(n, _)| env_name(n)) {
        s.push(' ');
        s.push_str(&shell_quote(&format!("{name}={value}")));
    }
    s.push(' ');
    match r.server_path.map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) => s.push_str(&shell_quote(p)),
        None => s.push_str("mosh-server"),
    }
    s.push_str(" new");
    match r.bind {
        Bind::SshAddress => s.push_str(" -s"),
        Bind::AnyV4 => {}
        Bind::AnyV6 => s.push_str(" -i ::"),
    }
    let (low, high) = r.udp_ports;
    s.push_str(&format!(" -c 256 -l LANG={locale} -p {low}"));
    if high != low {
        s.push_str(&format!(":{high}"));
    }
    if let Some(cmd) = r.command {
        s.push_str(" -- sh -c ");
        s.push_str(&shell_quote(cmd));
    }
    in_sh(&s)
}

/// The id and passkey we offer `etterminal`. `XXX` asks it to make its own; ours are visible in the server's process
/// list, so a reply that gives our passkey back is refused.
struct Placeholder {
    id: String,
    passkey: String,
}

impl Placeholder {
    fn new() -> Result<Placeholder, StartError> {
        const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
        let mut random = [0u8; 45];
        getrandom::fill(&mut random).map_err(|_| {
            StartError::Ssh(SshError::Io("no random numbers from the system".into()))
        })?;
        let mut chars = random
            .iter()
            .map(|b| CHARS[usize::from(*b) % CHARS.len()] as char);
        let id = format!("XXX{}", chars.by_ref().take(13).collect::<String>());
        Ok(Placeholder {
            id,
            passkey: chars.collect(),
        })
    }
}

fn term_name(term: &str) -> &str {
    let plain = !term.is_empty()
        && term
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b));
    if plain { term } else { "xterm-256color" }
}

fn et_command(r: &StartRequest<'_>, p: &Placeholder) -> String {
    let line = format!("{}/{}_{}", p.id, p.passkey, term_name(r.term));
    let program = match r.server_path.map(str::trim).filter(|s| !s.is_empty()) {
        Some(path) => shell_quote(path),
        None => "etterminal".to_string(),
    };
    in_sh(&format!(
        "printf %s {} | {program} --verbose=0",
        shell_quote(&line)
    ))
}

/// The bytes after `marker`, on every line that has it.
fn after<'a>(bytes: &'a [u8], marker: &'a [u8]) -> impl Iterator<Item = &'a [u8]> {
    bytes.split(|b| *b == b'\n').filter_map(move |line| {
        let at = line.windows(marker.len()).position(|w| w == marker)?;
        Some(&line[at + marker.len()..])
    })
}

fn contains(bytes: &[u8], needle: &str) -> bool {
    bytes.windows(needle.len()).any(|w| w == needle.as_bytes())
}

/// `MOSH CONNECT <port> <22 characters of base64>`.
fn mosh_line(rest: &[u8]) -> Option<(u16, SessionKey)> {
    let rest = rest.strip_suffix(b"\r").unwrap_or(rest);
    let mut words = rest.split(|b| *b == b' ').filter(|w| !w.is_empty());
    let port: u16 = std::str::from_utf8(words.next()?).ok()?.parse().ok()?;
    let key = base64_key(words.next()?)?;
    (port != 0 && words.next().is_none()).then(|| (port, SessionKey::new(*key)))
}

/// 16 bytes as 22 base64 characters without padding.
fn base64_key(text: &[u8]) -> Option<Zeroizing<[u8; 16]>> {
    if text.len() != 22 {
        return None;
    }
    let mut key = Zeroizing::new([0u8; 16]);
    let (mut bits, mut have, mut n) = (Zeroizing::new(0u32), 0, 0);
    for c in text {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        *bits = (*bits << 6 | u32::from(v)) & 0xffff;
        have += 6;
        if have >= 8 && n < key.len() {
            have -= 8;
            key[n] = (*bits >> have) as u8;
            n += 1;
        }
    }
    // The last four bits are padding, which a real encoder leaves clear.
    (*bits & 0xf == 0).then_some(key)
}

/// What the server said, without anything that looks like the line with the secret.
fn server_text(out: &SecretExecOutput) -> Untrusted {
    let mut text = String::new();
    for bytes in [&out.stderr, &out.stdout] {
        for line in String::from_utf8_lossy(bytes).lines() {
            let line = line.trim();
            if !line.is_empty()
                && !line.contains("MOSH CONNECT")
                && !line.contains("IDPASSKEY")
                && text.lines().count() < 3
            {
                text.push_str(line);
                text.push('\n');
            }
        }
    }
    Untrusted::text(&text, 3)
}

fn failure(out: &SecretExecOutput, program: &'static str) -> StartError {
    match out.exit_code {
        Some(127) => StartError::NotFound { program },
        Some(0) => StartError::BadReply,
        code => StartError::Exit {
            code,
            stderr: server_text(out),
        },
    }
}

fn parse_mosh(out: &SecretExecOutput) -> Result<Started, StartError> {
    if let Some((port, key)) = after(&out.stdout, b"MOSH CONNECT ").find_map(mosh_line) {
        return Ok(Started::Mosh { port, key });
    }
    if contains(&out.stderr, NO_LOCALE) || contains(&out.stdout, NO_LOCALE) {
        return Err(StartError::NoUtf8Locale);
    }
    Err(failure(out, "mosh-server"))
}

/// `IDPASSKEY:<16>/<32>`, letters and digits.
fn et_line(rest: &[u8], offered: &Placeholder) -> Option<EtCredentials> {
    let (id, rest) = rest.split_at_checked(16)?;
    let (passkey, rest) = rest.strip_prefix(b"/")?.split_at_checked(32)?;
    let word = |b: &[u8]| b.iter().all(u8::is_ascii_alphanumeric);
    if !word(id) || !word(passkey) || rest.first().is_some_and(u8::is_ascii_alphanumeric) {
        return None;
    }
    if passkey == offered.passkey.as_bytes() {
        return None;
    }
    let mut key = Zeroizing::new([0u8; 32]);
    key.copy_from_slice(passkey);
    Some(EtCredentials {
        id: String::from_utf8(id.to_vec()).ok()?,
        passkey: key,
    })
}

fn parse_et(out: &SecretExecOutput, offered: &Placeholder) -> Result<Started, StartError> {
    if let Some(creds) = after(&out.stdout, b"IDPASSKEY:").find_map(|r| et_line(r, offered)) {
        return Ok(Started::Et { creds });
    }
    // What etterminal says when etserver is not there to talk to.
    if [&out.stderr, &out.stdout]
        .iter()
        .any(|b| contains(b, "with et daemon"))
    {
        return Err(StartError::DaemonDown);
    }
    Err(failure(out, "etterminal"))
}

/// Which `-i` option fits: `direct` means the SSH connection reaches the host itself and the bookmark names no session
/// address of its own, so the address SSH came in on is the one our datagrams will reach.
pub fn bind_for(direct: bool, addr: SocketAddr) -> Bind {
    if direct {
        Bind::SshAddress
    } else if addr.is_ipv6() {
        Bind::AnyV6
    } else {
        Bind::AnyV4
    }
}

/// Where the session goes: the bookmark's own address, else the address SSH reached, else the host's name.
pub async fn session_addr(
    explicit: Option<&str>,
    peer: Option<IpAddr>,
    host: &str,
    port: u16,
) -> io::Result<SocketAddr> {
    let name = match (explicit, peer) {
        (Some(name), _) => name,
        (None, Some(ip)) => return Ok(SocketAddr::new(ip, port)),
        (None, None) => host,
    };
    let name = name
        .strip_prefix('[')
        .and_then(|n| n.strip_suffix(']'))
        .unwrap_or(name);
    tokio::net::lookup_host((name, port))
        .await?
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "the name has no address"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(transport: Transport) -> StartRequest<'static> {
        StartRequest {
            transport,
            server_path: None,
            udp_ports: (60000, 61000),
            bind: Bind::SshAddress,
            term: "xterm-256color",
            env: &[],
            command: None,
        }
    }

    fn output(code: Option<i32>, stdout: &str, stderr: &str) -> SecretExecOutput {
        SecretExecOutput {
            exit_code: code,
            stdout: Zeroizing::new(stdout.as_bytes().to_vec()),
            stderr: Zeroizing::new(stderr.as_bytes().to_vec()),
            timed_out: false,
            cancelled: false,
        }
    }

    /// What a POSIX shell makes of a quoted word.
    #[cfg(unix)]
    fn sh_words(command: &str) -> String {
        let out = std::process::Command::new("sh")
            .args(["-c", &format!("printf '%s\\n' {command}")])
            .output()
            .expect("sh");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    #[cfg(unix)]
    #[test]
    fn quoted_values_come_out_of_a_shell_as_they_went_in() {
        for value in [
            "plain",
            "",
            "a b",
            "it's",
            r"back\slash",
            r"\'",
            r"\\",
            "$(id); `x` \"q\" && | > *",
            "two\nlines",
        ] {
            assert_eq!(
                sh_words(&shell_quote(value)),
                format!("{value}\n"),
                "{value:?}"
            );
        }
    }

    #[test]
    fn the_mosh_command() {
        let mut r = request(Transport::Mosh);
        assert_eq!(
            mosh_command(&r, "C.UTF-8"),
            format!(
                "exec sh -c {}",
                shell_quote(&format!(
                    "{PATH_LINE}exec env MOSH_SERVER_NETWORK_TMOUT=604800 mosh-server new -s -c 256 -l LANG=C.UTF-8 -p 60000:61000"
                ))
            )
        );
        let env = [
            ("A_1".to_string(), "x y".to_string()),
            ("-u".to_string(), "no".to_string()),
            ("1BAD".to_string(), "no".to_string()),
            ("B=C".to_string(), "no".to_string()),
        ];
        r.env = &env;
        r.server_path = Some("/opt/m s/mosh-server");
        r.bind = Bind::AnyV6;
        r.udp_ports = (4000, 4000);
        r.command = Some("tmux new -A");
        assert_eq!(
            mosh_command(&r, "en_US.UTF-8"),
            in_sh(
                "exec env MOSH_SERVER_NETWORK_TMOUT=604800 'A_1=x y' '/opt/m s/mosh-server' new -i :: -c 256 -l LANG=en_US.UTF-8 -p 4000 -- sh -c 'tmux new -A'"
            )
        );
        r.bind = Bind::AnyV4;
        assert!(!mosh_command(&r, "C.UTF-8").contains(" -i "));
    }

    #[test]
    fn the_et_command_offers_a_fresh_placeholder_and_a_safe_term() {
        let mut r = request(Transport::Et);
        let (a, b) = (Placeholder::new().unwrap(), Placeholder::new().unwrap());
        assert!(a.id.starts_with("XXX"));
        assert_eq!((a.id.len(), a.passkey.len()), (16, 32));
        assert_ne!(a.passkey, b.passkey);
        let cmd = et_command(&r, &a);
        assert!(cmd.contains(&format!("{}/{}_xterm-256color", a.id, a.passkey)));
        assert!(cmd.contains("| etterminal --verbose=0"));
        r.term = "x'; rm -rf ~";
        assert!(!et_command(&r, &a).contains("rm -rf"));
        r.server_path = Some("/x y/etterminal");
        assert!(et_command(&r, &a).contains("/x y/etterminal"));
    }

    const KEY: &str = "MDEyMzQ1Njc4OWFiY2RlZg";

    #[test]
    fn the_mosh_line_is_found_among_noise() {
        let text = format!(
            "Welcome!\r\nMOSH CONNECT is printed below\n\n\rMOSH CONNECT 60001 {KEY}\r\nmore\n"
        );
        let Ok(Started::Mosh { port, key }) = parse_mosh(&output(Some(0), &text, "banner")) else {
            panic!("no session");
        };
        assert_eq!(port, 60001);
        assert_eq!(key.bytes(), b"0123456789abcdef");
    }

    #[test]
    fn a_mosh_line_that_is_not_exact_is_refused() {
        for line in [
            format!("MOSH CONNECT 0 {KEY}"),
            format!("MOSH CONNECT 65536 {KEY}"),
            format!("MOSH CONNECT -1 {KEY}"),
            format!("MOSH CONNECT 60001 {KEY}x"),
            format!("MOSH CONNECT 60001 {}", &KEY[1..]),
            format!("MOSH CONNECT 60001 {KEY} more"),
            // The padding bits are set.
            "MOSH CONNECT 60001 AAAAAAAAAAAAAAAAAAAAAB".into(),
            "MOSH CONNECT 60001 AAAAAAAAAAAA!AAAAAAAAA".into(),
        ] {
            assert!(
                matches!(
                    parse_mosh(&output(Some(0), &line, "")),
                    Err(StartError::BadReply)
                ),
                "{line}"
            );
        }
    }

    #[test]
    fn each_failure_is_told_apart() {
        let not_found = parse_mosh(&output(Some(127), "", "sh: 1: mosh-server: not found"));
        assert!(matches!(
            not_found,
            Err(StartError::NotFound {
                program: "mosh-server"
            })
        ));
        let locale = parse_mosh(&output(
            Some(1),
            "",
            "mosh-server needs a UTF-8 native locale to run.",
        ));
        assert!(matches!(locale, Err(StartError::NoUtf8Locale)));
        let other = parse_mosh(&output(Some(1), "", "\x1b[31mBad\x07 port\n"));
        let Err(StartError::Exit { code, stderr }) = other else {
            panic!("{other:?}");
        };
        assert_eq!(code, Some(1));
        assert!(!stderr.as_str().contains(['\x1b', '\x07']), "{stderr}");
        assert!(stderr.as_str().contains("port"));

        let p = Placeholder::new().unwrap();
        let down = parse_et(
            &output(
                Some(1),
                "",
                "Error:  Connection error communicating with et daemon: No such file or directory.",
            ),
            &p,
        );
        assert!(matches!(down, Err(StartError::DaemonDown)));
        assert!(matches!(
            parse_et(&output(Some(127), "", ""), &p),
            Err(StartError::NotFound {
                program: "etterminal"
            })
        ));
    }

    #[test]
    fn the_et_line_is_read_and_our_own_passkey_is_refused() {
        let p = Placeholder::new().unwrap();
        let (id, pass) = ("abcdefghij123456", "0123456789abcdefghij0123456789AB");
        let text = format!("noise\nIDPASSKEY:{id}/{pass}\r\n");
        let Ok(Started::Et { creds }) = parse_et(&output(Some(0), &text, ""), &p) else {
            panic!("no session");
        };
        assert_eq!(creds.id, id);
        assert_eq!(&creds.passkey[..], pass.as_bytes());
        for bad in [
            format!("IDPASSKEY:{}/{}", p.id, p.passkey),
            format!("IDPASSKEY:{id}/{pass}x"),
            format!("IDPASSKEY:{id}/{}", &pass[1..]),
            format!("IDPASSKEY:{id}{pass}"),
        ] {
            assert!(
                matches!(
                    parse_et(&output(Some(0), &bad, ""), &p),
                    Err(StartError::BadReply)
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn no_key_in_debug_output_or_error_text() {
        let text = format!("MOSH CONNECT 60001 {KEY}\n");
        let out = output(Some(1), &text, &text);
        assert!(!format!("{out:?}").contains(KEY));
        assert!(!format!("{:?}", parse_mosh(&out)).contains(KEY));
        let failed = output(Some(3), "IDPASSKEY:secretsecretsecr", "boom");
        let err = format!("{:?}", parse_et(&failed, &Placeholder::new().unwrap()));
        assert!(!err.contains("secretsecret"), "{err}");
    }

    #[tokio::test]
    async fn the_address_is_the_bookmarks_own_then_sshs_then_the_name() {
        let peer: IpAddr = [10, 1, 2, 3].into();
        let at = |e, p| session_addr(e, p, "localhost", 2022);
        assert_eq!(
            at(Some("[::1]"), Some(peer)).await.unwrap(),
            "[::1]:2022".parse().unwrap()
        );
        assert_eq!(
            at(None, Some(peer)).await.unwrap(),
            SocketAddr::new(peer, 2022)
        );
        assert!(at(None, None).await.unwrap().ip().is_loopback());
        assert_eq!(bind_for(true, "[::1]:1".parse().unwrap()), Bind::SshAddress);
        assert_eq!(bind_for(false, "[::1]:1".parse().unwrap()), Bind::AnyV6);
        assert_eq!(bind_for(false, "1.2.3.4:1".parse().unwrap()), Bind::AnyV4);
    }
}
