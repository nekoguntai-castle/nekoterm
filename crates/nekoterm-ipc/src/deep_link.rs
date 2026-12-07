//! Links and command-line destinations: `ssh://[user@]host[:port]`, `sftp://[user@]host[:port]`,
//! `telnet://[host]...`, `rdp://[user@]host[:port]`, `vnc://host[:port]` and the
//! `user@host[:port]` of `--connect`.
//!
//! A link is **external input**: it comes from a web page, a chat message or another program.
//! These parsers are pure, strict and refuse instead of ignoring. Everything that is not plainly
//! `scheme://[user@]host[:port]` (optionally one trailing `/`) is an error: a path, a query, a
//! fragment, a password, control characters, a host or user that starts with `-` (it would be read
//! as an option by anything downstream), a name that is not plain ASCII.
//!
//! Decisions:
//! * **Internationalised host names are refused**, not converted. Converting needs a Unicode
//!   table and would still let a look-alike name through unseen. The error says to write the
//!   name in its ASCII (`xn--`) form, which is also what the confirmation shows, so what the
//!   user reads is exactly what is dialled.
//! * `%XX` escapes are decoded for the user name and the host; the decoded text is then held to
//!   the same rules as raw text (so `%00`, `%0a`, `%2d` at the start, `%3a` in a user name, and
//!   `%2f` in a host are all refused).
//! * Errors never contain the rejected text: callers may log them.

use std::fmt;

/// The longest link or `--connect` text accepted, in bytes.
pub const MAX_LINK_LEN: usize = 512;
const MAX_HOST_LEN: usize = 253;
const MAX_LABEL_LEN: usize = 63;
const MAX_USER_LEN: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scheme {
    Ssh,
    Sftp,
    Telnet,
    Rdp,
    Vnc,
}

impl Scheme {
    pub fn default_port(self) -> u16 {
        match self {
            Scheme::Ssh | Scheme::Sftp => 22,
            Scheme::Telnet => 23,
            Scheme::Rdp => 3389,
            Scheme::Vnc => 5900,
        }
    }
}

/// Why a link was refused. `Display` text never repeats the input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkError {
    TooLong,
    Empty,
    NotPlainAscii,
    UnknownScheme,
    PasswordInLink,
    PathQueryOrFragment,
    BadEscape,
    BadUser,
    BadHost,
    HostIsAnOption,
    NonAsciiHost,
    BadPort,
    BadIpv6,
    TelnetUser,
    VncUser,
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            LinkError::TooLong => "the address is too long",
            LinkError::Empty => "the address is empty",
            LinkError::NotPlainAscii => {
                "the address has spaces, control characters or characters outside plain ASCII"
            }
            LinkError::UnknownScheme => {
                "only ssh://, sftp://, telnet://, rdp:// and vnc:// addresses are accepted"
            }
            LinkError::PasswordInLink => {
                "passwords in links are not accepted (NekoTerm asks for the password itself)"
            }
            LinkError::PathQueryOrFragment => {
                "the address has a path, query or fragment; only scheme://[user@]host[:port] is accepted"
            }
            LinkError::BadEscape => "the address has a broken or unacceptable % escape",
            LinkError::BadUser => "the user name is not acceptable",
            LinkError::BadHost => "the host name is not acceptable",
            LinkError::HostIsAnOption => "a host or user name cannot start with '-'",
            LinkError::NonAsciiHost => {
                "internationalised host names are not accepted; write the name in its ASCII (xn--) form"
            }
            LinkError::BadPort => "the port must be a number from 1 to 65535",
            LinkError::BadIpv6 => "the IPv6 address in brackets is not valid",
            LinkError::TelnetUser => {
                "a telnet address has no user name: the login is typed in the session, or use a bookmark"
            }
            LinkError::VncUser => "a vnc:// address does not carry a user name",
        })
    }
}

/// A destination taken from a link or from `--connect`, checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub scheme: Scheme,
    pub user: Option<String>,
    /// ASCII; an IPv6 literal is kept without brackets in its canonical form.
    pub host: String,
    pub port: Option<u16>,
}

impl Target {
    pub fn port_or_default(&self) -> u16 {
        self.port.unwrap_or(self.scheme.default_port())
    }

    pub fn host_for_display(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        }
    }

    /// `user@host:port` (port always shown), the exact ASCII destination the confirmation shows.
    pub fn display(&self) -> String {
        let user = self
            .user
            .as_ref()
            .map(|u| format!("{u}@"))
            .unwrap_or_default();
        format!(
            "{user}{}:{}",
            self.host_for_display(),
            self.port_or_default()
        )
    }

    /// The text kept in the quick-connect history (`[user@]host[:port]` for SSH, the port only
    /// when the link gave one; `telnet://host:port` for telnet). Built from the checked parts.
    /// It is never parsed again to connect: the connect path takes the [`Target`] itself.
    pub fn quick_text(&self) -> String {
        match self.scheme {
            Scheme::Ssh => {
                let user = self
                    .user
                    .as_ref()
                    .map(|u| format!("{u}@"))
                    .unwrap_or_default();
                match self.port {
                    Some(p) => format!("{user}{}:{p}", self.host_for_display()),
                    None => format!("{user}{}", self.host_for_display()),
                }
            }
            Scheme::Sftp => {
                let user = self
                    .user
                    .as_ref()
                    .map(|u| format!("{u}@"))
                    .unwrap_or_default();
                format!(
                    "sftp://{user}{}:{}",
                    self.host_for_display(),
                    self.port_or_default()
                )
            }
            Scheme::Telnet => format!(
                "telnet://{}:{}",
                self.host_for_display(),
                self.port_or_default()
            ),
            Scheme::Rdp => {
                let user = self
                    .user
                    .as_ref()
                    .map(|u| format!("{u}@"))
                    .unwrap_or_default();
                format!(
                    "rdp://{user}{}:{}",
                    self.host_for_display(),
                    self.port_or_default()
                )
            }
            Scheme::Vnc => format!(
                "vnc://{}:{}",
                self.host_for_display(),
                self.port_or_default()
            ),
        }
    }
}

fn plain_ascii(s: &str) -> bool {
    s.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

fn pct_decode(s: &str) -> Result<String, LinkError> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = s
                .get(i + 1..i + 3)
                .filter(|h| h.bytes().all(|c| c.is_ascii_hexdigit()))
                .and_then(|h| u8::from_str_radix(h, 16).ok())
                .ok_or(LinkError::BadEscape)?;
            out.push(hex);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| LinkError::BadEscape)
}

fn check_user(u: &str) -> Result<(), LinkError> {
    if u.is_empty() || u.len() > MAX_USER_LEN {
        return Err(LinkError::BadUser);
    }
    if u.starts_with('-') {
        return Err(LinkError::HostIsAnOption);
    }
    if u.contains(':') {
        return Err(LinkError::PasswordInLink);
    }
    if !u
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+'))
    {
        return Err(if u.is_ascii() {
            LinkError::BadUser
        } else {
            LinkError::NotPlainAscii
        });
    }
    Ok(())
}

fn check_host(h: &str) -> Result<String, LinkError> {
    if h.is_empty() || h.len() > MAX_HOST_LEN {
        return Err(LinkError::BadHost);
    }
    if h.starts_with('-') {
        return Err(LinkError::HostIsAnOption);
    }
    if !h.is_ascii() {
        return Err(LinkError::NonAsciiHost);
    }
    for label in h.split('.') {
        if label.is_empty()
            || label.len() > MAX_LABEL_LEN
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(LinkError::BadHost);
        }
    }
    // A name whose labels are all numbers (`127.1`, `2130706433`, `0x7f.1`, `010.0.0.1`) is read
    // as an address by the system resolver in ways that differ from the dotted form a person
    // reads (short forms, hex, octal). Only a strict dotted quad is accepted, shown as the
    // canonical address it is.
    if h.split('.').all(numeric_label) {
        let addr: std::net::Ipv4Addr = h.parse().map_err(|_| LinkError::BadHost)?;
        return Ok(addr.to_string());
    }
    Ok(h.to_ascii_lowercase())
}

/// A label made only of digits, or of the `0x` prefix and hex digits.
fn numeric_label(l: &str) -> bool {
    l.bytes().all(|b| b.is_ascii_digit())
        || l.get(..2).is_some_and(|p| p.eq_ignore_ascii_case("0x"))
            && l[2..].bytes().all(|b| b.is_ascii_hexdigit())
}

fn parse_port(p: &str) -> Result<u16, LinkError> {
    if p.is_empty() || p.len() > 5 || !p.bytes().all(|b| b.is_ascii_digit()) {
        return Err(LinkError::BadPort);
    }
    p.parse::<u16>()
        .ok()
        .filter(|p| *p > 0)
        .ok_or(LinkError::BadPort)
}

/// `host`, `host:port`, `[v6]` or `[v6]:port` (already without user and without any path).
fn parse_hostport(hp: &str) -> Result<(String, Option<u16>), LinkError> {
    if let Some(r) = hp.strip_prefix('[') {
        let (inner, tail) = r.split_once(']').ok_or(LinkError::BadIpv6)?;
        let addr: std::net::Ipv6Addr = inner.parse().map_err(|_| LinkError::BadIpv6)?;
        let port = match tail {
            "" => None,
            t => Some(parse_port(t.strip_prefix(':').ok_or(LinkError::BadPort)?)?),
        };
        return Ok((addr.to_string(), port));
    }
    let (h, p) = match hp.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (hp, None),
    };
    let port = p.map(parse_port).transpose()?;
    let host = pct_decode(h)?;
    Ok((check_host(&host)?, port))
}

/// The part after the scheme, with an optional single trailing `/`.
fn parse_authority(scheme: Scheme, rest: &str) -> Result<Target, LinkError> {
    let auth = rest.strip_suffix('/').unwrap_or(rest);
    if auth.contains(['/', '?', '#', '\\']) {
        return Err(LinkError::PathQueryOrFragment);
    }
    if auth.matches('@').count() > 1 {
        return Err(LinkError::BadUser);
    }
    let (user, hostport) = match auth.split_once('@') {
        Some((u, hp)) => {
            if u.contains(':') {
                return Err(LinkError::PasswordInLink);
            }
            let user = pct_decode(u)?;
            check_user(&user)?;
            (Some(user), hp)
        }
        None => (None, auth),
    };
    if hostport.is_empty() {
        return Err(LinkError::BadHost);
    }
    let (host, port) = parse_hostport(hostport)?;
    if scheme == Scheme::Telnet && user.is_some() {
        return Err(LinkError::TelnetUser);
    }
    if scheme == Scheme::Vnc && user.is_some() {
        return Err(LinkError::VncUser);
    }
    Ok(Target {
        scheme,
        user,
        host,
        port,
    })
}

fn precheck(text: &str) -> Result<(), LinkError> {
    if text.is_empty() {
        return Err(LinkError::Empty);
    }
    if text.len() > MAX_LINK_LEN {
        return Err(LinkError::TooLong);
    }
    if !plain_ascii(text) {
        return Err(LinkError::NotPlainAscii);
    }
    Ok(())
}

/// Parse `ssh://[user@]host[:port][/]`, `sftp://[user@]host[:port][/]`,
/// `telnet://host[:port][/]`, `rdp://[user@]host[:port][/]`, or `vnc://host[:port][/]`.
pub fn parse_url(text: &str) -> Result<Target, LinkError> {
    precheck(text)?;
    let (scheme, rest) = match text.split_once("://") {
        Some((s, rest)) if s.eq_ignore_ascii_case("ssh") => (Scheme::Ssh, rest),
        Some((s, rest)) if s.eq_ignore_ascii_case("sftp") => (Scheme::Sftp, rest),
        Some((s, rest)) if s.eq_ignore_ascii_case("telnet") => (Scheme::Telnet, rest),
        Some((s, rest)) if s.eq_ignore_ascii_case("rdp") => (Scheme::Rdp, rest),
        Some((s, rest)) if s.eq_ignore_ascii_case("vnc") => (Scheme::Vnc, rest),
        _ => return Err(LinkError::UnknownScheme),
    };
    parse_authority(scheme, rest)
}

/// Parse the `user@host[:port]` of `--connect` (SSH). No scheme, no path.
pub fn parse_connect(text: &str) -> Result<Target, LinkError> {
    precheck(text)?;
    if text.contains("://") {
        return Err(LinkError::UnknownScheme);
    }
    // Here a trailing '/' is not forgiven: it is not part of the form.
    if text.ends_with('/') {
        return Err(LinkError::PathQueryOrFragment);
    }
    parse_authority(Scheme::Ssh, text)
}

/// One thing a launch (or a hand-over) asks the running window to open. Carried as text and
/// parsed again by the receiver with the parsers above: nothing is trusted because it arrived.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", content = "text", rename_all = "snake_case")]
pub enum Open {
    /// `ssh://` or `telnet://` link: external input, always confirmed.
    Url(String),
    /// A saved bookmark by title or id (typed by the user on the command line).
    Bookmark(String),
    /// `user@host[:port]` over SSH (typed by the user on the command line).
    Connect(String),
    /// A local directory (`--dir <path>`).
    Dir(String),
}

/// The longest bookmark name accepted from the command line.
pub const MAX_BOOKMARK_NAME: usize = 200;
/// The longest directory path accepted from `--dir` or hand-over, in bytes.
pub const MAX_DIR_LEN: usize = 4096;

impl Open {
    /// Bounds a hand-over must meet; the receiver parses the text itself when it handles the item.
    pub fn within_bounds(&self) -> bool {
        match self {
            Open::Url(t) | Open::Connect(t) => t.len() <= MAX_LINK_LEN,
            Open::Bookmark(n) => n.len() <= MAX_BOOKMARK_NAME,
            Open::Dir(d) => d.len() <= MAX_DIR_LEN,
        }
    }
}

fn is_bare_unc_server(prefix: &str) -> bool {
    let Some(rest) = prefix
        .strip_prefix(r"\\")
        .or_else(|| prefix.strip_prefix("//"))
    else {
        return false;
    };
    if rest.starts_with(r"?\") || rest.starts_with("?/") {
        return false;
    }
    rest.split(['\\', '/']).filter(|s| !s.is_empty()).count() < 2
}

fn is_verbatim_drive_prefix(prefix: &str) -> bool {
    let b = prefix.as_bytes();
    b.len() == 6
        && (prefix.starts_with(r"\\?\") || prefix.starts_with("//?/"))
        && b[4].is_ascii_alphabetic()
        && b[5] == b':'
}

/// Strip trailing `/.` or `\.` components (such as Windows Explorer's `"%V\."` on a drive root
/// `C:\\.` or `C:\.`) without breaking root paths like `/`, `C:\`, `\\?\C:\`, or bare `\\server\.`.
pub fn normalize_dir_path(raw: &str) -> String {
    let mut s = raw.to_string();
    loop {
        if s == "/." {
            return "/".to_string();
        }
        if s == r"\." {
            return r"\".to_string();
        }
        let Some((prefix, sep)) = s
            .strip_suffix("/.")
            .map(|p| (p, '/'))
            .or_else(|| s.strip_suffix(r"\.").map(|p| (p, '\\')))
        else {
            break;
        };
        if prefix.is_empty() {
            break;
        }
        if prefix.len() == 2 {
            let b = prefix.as_bytes();
            if b[0].is_ascii_alphabetic() && b[1] == b':' {
                s = format!("{prefix}{sep}");
                break;
            }
        }
        if is_verbatim_drive_prefix(prefix) {
            s = format!("{prefix}{sep}");
            break;
        }
        if prefix.len() == 3 {
            let b = prefix.as_bytes();
            if b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/') {
                return prefix.to_string();
            }
        }
        if prefix.len() == 7
            && prefix.get(..6).is_some_and(is_verbatim_drive_prefix)
            && matches!(prefix.as_bytes()[6], b'\\' | b'/')
        {
            return prefix.to_string();
        }
        if prefix == "/" {
            return "/".to_string();
        }
        if is_bare_unc_server(prefix) {
            break;
        }
        s = prefix.to_string();
    }
    s
}

/// A local directory path from `--dir`: non-empty, bounded, no NUL or control characters,
/// with trailing `/.` / `\.` components normalized. Error messages never repeat the input.
pub fn check_dir_path(raw: &str) -> Result<String, &'static str> {
    if raw.trim().is_empty() {
        return Err("the directory path is empty");
    }
    if raw.len() > MAX_DIR_LEN {
        return Err("the directory path is too long");
    }
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) || raw.chars().any(char::is_control) {
        return Err("the directory path has control characters");
    }
    Ok(normalize_dir_path(raw))
}

/// A bookmark name from the command line: non-empty, bounded, no control characters.
pub fn check_bookmark_name(n: &str) -> Result<(), &'static str> {
    if n.trim().is_empty() {
        Err("the bookmark name is empty")
    } else if n.len() > MAX_BOOKMARK_NAME {
        Err("the bookmark name is too long")
    } else if n.chars().any(char::is_control) {
        Err("the bookmark name has control characters")
    } else {
        Ok(())
    }
}

/// The saved bookmark that is exactly this destination (same kind, host ignoring case, port and
/// user), most recently used first. SSH matches only when the link's user is the bookmark's user
/// (no user matches a bookmark with none).
pub fn matching_bookmark(
    bookmarks: &[nekoterm_store::Bookmark],
    t: &Target,
) -> Option<(String, String)> {
    use nekoterm_store::Session;
    let mut hits: Vec<&nekoterm_store::Bookmark> = bookmarks
        .iter()
        .filter(|b| match (&b.session, t.scheme) {
            (Session::Ssh(s), Scheme::Ssh | Scheme::Sftp) => {
                s.host.trim().eq_ignore_ascii_case(&t.host)
                    && s.port == t.port_or_default()
                    && s.username.trim() == t.user.as_deref().unwrap_or("")
            }
            (Session::Telnet(s), Scheme::Telnet) => {
                s.host.trim().eq_ignore_ascii_case(&t.host)
                    && s.port == t.port_or_default()
                    && s.login.is_none()
            }
            (Session::Rdp(s), Scheme::Rdp) => {
                s.host.trim().eq_ignore_ascii_case(&t.host)
                    && s.port == t.port_or_default()
                    && s.username.trim() == t.user.as_deref().unwrap_or("")
            }
            (Session::Vnc(s), Scheme::Vnc) => {
                s.host.trim().eq_ignore_ascii_case(&t.host) && s.port == t.port_or_default()
            }
            _ => false,
        })
        .collect();
    hits.sort_by_key(|b| std::cmp::Reverse(b.last_used_at.unwrap_or(0)));
    hits.first().map(|b| (b.id.clone(), b.title.clone()))
}

#[derive(Debug, PartialEq, Eq)]
pub enum NameLookup {
    One(String, String),
    NotFound,
    Ambiguous,
}

/// `--bookmark <name-or-id>`: an exact id wins; else an exact title (ignoring case) that is
/// unique. Never a partial match: a typo must not open something else.
pub fn find_bookmark_by_name(bookmarks: &[nekoterm_store::Bookmark], name: &str) -> NameLookup {
    let name = name.trim();
    if let Some(b) = bookmarks.iter().find(|b| b.id == name) {
        return NameLookup::One(b.id.clone(), b.title.clone());
    }
    let hits: Vec<_> = bookmarks
        .iter()
        .filter(|b| b.title.trim().eq_ignore_ascii_case(name))
        .collect();
    match hits.as_slice() {
        [] => NameLookup::NotFound,
        [b] => NameLookup::One(b.id.clone(), b.title.clone()),
        _ => NameLookup::Ambiguous,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(s: &str) -> Target {
        match parse_url(s) {
            Ok(t) => t,
            Err(e) => panic!("{s:?} should parse: {e}"),
        }
    }
    fn refused(s: &str) -> LinkError {
        match parse_url(s) {
            Ok(t) => panic!("{s:?} should be refused, got {t:?}"),
            Err(e) => e,
        }
    }

    #[test]
    fn accepted_forms() {
        let t = ok("ssh://host.example");
        assert_eq!(
            (t.scheme, t.user.as_deref(), t.host.as_str(), t.port),
            (Scheme::Ssh, None, "host.example", None)
        );
        assert_eq!(t.display(), "host.example:22");
        let t = ok("ssh://alice@Host.Example:2222/");
        assert_eq!(t.display(), "alice@host.example:2222");
        assert_eq!(t.quick_text(), "alice@host.example:2222");
        assert_eq!(ok("SSH://h").scheme, Scheme::Ssh);
        let t = ok("telnet://router.lan:2323");
        assert_eq!(t.display(), "router.lan:2323");
        assert_eq!(t.quick_text(), "telnet://router.lan:2323");
        assert_eq!(ok("telnet://r").port_or_default(), 23);
        let t = ok("ssh://bob@[::1]:22");
        assert_eq!(t.host, "::1");
        assert_eq!(t.display(), "bob@[::1]:22");
        assert_eq!(
            ok("ssh://[2001:DB8:0:0:0:0:0:1]").host,
            "2001:db8::1",
            "canonical form"
        );
        assert_eq!(ok("ssh://a%2Eb").host, "a.b", "escapes are decoded");
        assert_eq!(ok("ssh://al%69ce@h").user.as_deref(), Some("alice"));
        assert_eq!(ok("ssh://127.0.0.1:65535").port, Some(65535));
        assert_eq!(ok("ssh://u.ser_1+x@h").user.as_deref(), Some("u.ser_1+x"));
        assert_eq!(
            ok("ssh://xn--bcher-kva.example").host,
            "xn--bcher-kva.example"
        );
    }

    #[test]
    fn numeric_host_forms_are_refused_not_reinterpreted() {
        for h in [
            "010.0.0.1",
            "0x7f.1",
            "2130706433",
            "0177.0.0.1",
            "127.1",
            "0",
            "0x7f000001",
            "1.2.3",
            "1.2.3.4.5",
            "256.1.1.1",
        ] {
            assert!(parse_url(&format!("ssh://{h}")).is_err(), "{h} on ssh");
            assert!(
                parse_url(&format!("telnet://{h}")).is_err(),
                "{h} on telnet"
            );
            assert!(
                parse_connect(&format!("u@{h}:22")).is_err(),
                "{h} on --connect"
            );
        }
        assert_eq!(ok("ssh://127.0.0.1").host, "127.0.0.1");
        assert_eq!(ok("ssh://10.0.0.1:22").host, "10.0.0.1");
        // Names that merely contain digits are names.
        assert_eq!(ok("ssh://1host").host, "1host");
        assert_eq!(ok("ssh://10.example").host, "10.example");
    }

    #[test]
    fn refused_forms() {
        use LinkError::*;
        let table: &[(&str, LinkError)] = &[
            ("", Empty),
            ("ssh://", BadHost),
            ("ssh:///", BadHost),
            ("ssh://@host", BadUser),
            ("http://host", UnknownScheme),
            ("ftp://host", UnknownScheme),
            ("ssh:host", UnknownScheme),
            ("host", UnknownScheme),
            // Passwords never.
            ("ssh://user:secret@host", PasswordInLink),
            ("ssh://user:@host", PasswordInLink),
            ("ssh://user%3Asecret@host", PasswordInLink),
            ("ssh://:secret@host", PasswordInLink),
            // Path, query, fragment: refused, not ignored.
            ("ssh://host/;rm -rf", NotPlainAscii),
            ("ssh://host/;rm%20-rf", PathQueryOrFragment),
            ("ssh://host/path", PathQueryOrFragment),
            ("ssh://host//", PathQueryOrFragment),
            ("ssh://host?cmd=ls", PathQueryOrFragment),
            ("ssh://host#frag", PathQueryOrFragment),
            ("ssh://host:22/x", PathQueryOrFragment),
            ("ssh://host\\x", PathQueryOrFragment),
            // Option injection.
            ("ssh://-oProxyCommand=x/", HostIsAnOption),
            ("ssh://-host", HostIsAnOption),
            ("ssh://%2Dhost", HostIsAnOption),
            ("ssh://-u@host", HostIsAnOption),
            ("ssh://%2du@host", HostIsAnOption),
            ("ssh://user@-host", HostIsAnOption),
            // Control and odd characters.
            ("ssh://ho\nst", NotPlainAscii),
            ("ssh://ho\u{0}st", NotPlainAscii),
            ("ssh://ho st", NotPlainAscii),
            ("ssh://host\u{7f}", NotPlainAscii),
            ("ssh://ho%00st", BadHost),
            ("ssh://ho%0ast", BadHost),
            ("ssh://ho%2Fst", BadHost),
            ("ssh://ho%20st", BadHost),
            ("ssh://us%0aer@host", BadUser),
            ("ssh://%zz@host", BadEscape),
            ("ssh://ho%2", BadEscape),
            ("ssh://ho%", BadEscape),
            ("ssh://ho%ff", BadEscape),
            ("ssh://a@b@host", BadUser),
            // Names.
            ("ssh://bücher.example", NotPlainAscii),
            ("ssh://b%C3%BCcher.example", NonAsciiHost),
            ("ssh://\u{430}pple.com", NotPlainAscii),
            ("ssh://host..example", BadHost),
            (".example", UnknownScheme),
            ("ssh://.example", BadHost),
            ("ssh://host.", BadHost),
            ("ssh://ho$t", BadHost),
            ("ssh://ho;st", BadHost),
            ("ssh://ho`st", BadHost),
            ("ssh://us;er@host", BadUser),
            ("ssh://us|er@host", BadUser),
            // Ports.
            ("ssh://host:", BadPort),
            ("ssh://host:0", BadPort),
            ("ssh://host:65536", BadPort),
            ("ssh://host:99999", BadPort),
            ("ssh://host:123456", BadPort),
            ("ssh://host:-1", BadPort),
            ("ssh://host:+22", BadPort),
            ("ssh://host:22:22", BadPort),
            ("ssh://host:ab", BadPort),
            // IPv6.
            ("ssh://[::1", BadIpv6),
            ("ssh://[::1]x", BadPort),
            ("ssh://[]", BadIpv6),
            ("ssh://[::g]", BadIpv6),
            ("ssh://[fe80::1%25eth0]", BadIpv6),
            ("ssh://[::1]:", BadPort),
            ("ssh://::1", BadPort),
            // Telnet has no user.
            ("telnet://user@host", TelnetUser),
            ("telnet://user:pw@host", PasswordInLink),
            ("telnet://host/x", PathQueryOrFragment),
        ];
        for (input, want) in table {
            assert_eq!(refused(input), *want, "{input:?}");
        }
    }

    fn ssh_bookmark(title: &str, host: &str, port: u16, user: &str) -> nekoterm_store::Bookmark {
        let mut b = nekoterm_store::Bookmark::ssh(title, host, user);
        if let nekoterm_store::Session::Ssh(s) = &mut b.session {
            s.port = port;
        }
        b
    }

    #[test]
    fn a_bookmark_is_offered_only_for_the_exact_host_port_and_user() {
        let list = vec![
            ssh_bookmark("Prod", "Host.Example", 22, "alice"),
            ssh_bookmark("Other port", "host.example", 2222, "alice"),
            ssh_bookmark("Other user", "host.example", 22, "bob"),
            ssh_bookmark("No user", "plain.example", 22, ""),
        ];
        let m = |u: &str| matching_bookmark(&list, &ok(u)).map(|(_, t)| t);
        assert_eq!(m("ssh://alice@host.example").as_deref(), Some("Prod"));
        assert_eq!(m("sftp://alice@host.example").as_deref(), Some("Prod"));
        assert_eq!(m("sftp://alice@host.example:22").as_deref(), Some("Prod"));
        assert_eq!(
            m("sftp://alice@host.example:2222").as_deref(),
            Some("Other port")
        );
        assert_eq!(m("sftp://host.example"), None);
        assert_eq!(m("ssh://alice@host.example:22").as_deref(), Some("Prod"));
        assert_eq!(
            m("ssh://alice@host.example:2222").as_deref(),
            Some("Other port")
        );
        assert_eq!(m("ssh://bob@host.example").as_deref(), Some("Other user"));
        assert_eq!(
            m("ssh://host.example"),
            None,
            "no user does not match a bookmark with one"
        );
        assert_eq!(m("ssh://carol@host.example"), None);
        assert_eq!(m("ssh://plain.example").as_deref(), Some("No user"));
        assert_eq!(m("ssh://alice@plain.example"), None);
        assert_eq!(m("ssh://alice@host.example:23"), None);
        assert_eq!(
            m("telnet://host.example:22"),
            None,
            "another kind never matches"
        );
    }

    #[test]
    fn a_telnet_link_matches_only_a_telnet_bookmark_without_a_login() {
        use nekoterm_store::model::{TelnetLogin, TelnetSession};
        let mk = |title: &str, login: bool| {
            nekoterm_store::Bookmark::new(
                title,
                nekoterm_store::Session::Telnet(TelnetSession {
                    host: "r.lan".into(),
                    port: 23,
                    login: login.then(|| TelnetLogin {
                        username: "tester".into(),
                        require_remote_echo: true,
                        extra: Default::default(),
                    }),
                    ..Default::default()
                }),
            )
        };
        let list = vec![mk("With login", true), mk("Plain", false)];
        assert_eq!(
            matching_bookmark(&list, &ok("telnet://r.lan")).map(|(_, t)| t),
            Some("Plain".into())
        );
        assert_eq!(matching_bookmark(&list[..1], &ok("telnet://r.lan")), None);
    }

    #[test]
    fn a_bookmark_is_found_by_exact_id_or_unique_exact_title_only() {
        let a = ssh_bookmark("Alpha", "a", 22, "u");
        let b = ssh_bookmark("Beta", "b", 22, "u");
        let b2 = ssh_bookmark("beta", "c", 22, "u");
        let list = vec![a.clone(), b, b2];
        assert_eq!(
            find_bookmark_by_name(&list, "alpha"),
            NameLookup::One(a.id.clone(), "Alpha".into())
        );
        assert_eq!(
            find_bookmark_by_name(&list, &a.id),
            NameLookup::One(a.id.clone(), "Alpha".into())
        );
        assert_eq!(
            find_bookmark_by_name(&list, "Alph"),
            NameLookup::NotFound,
            "no partial match"
        );
        assert_eq!(find_bookmark_by_name(&list, "Beta"), NameLookup::Ambiguous);
        assert_eq!(find_bookmark_by_name(&list, ""), NameLookup::NotFound);
    }

    #[test]
    fn hand_over_items_have_bounds() {
        assert!(Open::Url("ssh://h".into()).within_bounds());
        assert!(!Open::Url("x".repeat(MAX_LINK_LEN + 1)).within_bounds());
        assert!(!Open::Bookmark("x".repeat(MAX_BOOKMARK_NAME + 1)).within_bounds());
        assert!(Open::Dir("x".repeat(MAX_DIR_LEN)).within_bounds());
        assert!(!Open::Dir("x".repeat(MAX_DIR_LEN + 1)).within_bounds());
        assert!(check_bookmark_name("ok name").is_ok());
        assert!(check_bookmark_name("bad\nname").is_err());
    }

    #[test]
    fn dir_path_accepts_valid_and_normalizes_explorer_dot_components() {
        assert_eq!(check_dir_path(r"C:\").as_deref(), Ok(r"C:\"));
        assert_eq!(check_dir_path(r"C:\.").as_deref(), Ok(r"C:\"));
        assert_eq!(check_dir_path("C:/.").as_deref(), Ok("C:/"));
        assert_eq!(check_dir_path(r"C:\\.").as_deref(), Ok(r"C:\"));
        assert_eq!(check_dir_path(r"C:\foo\.").as_deref(), Ok(r"C:\foo"));
        assert_eq!(check_dir_path(r"C:\foo\").as_deref(), Ok(r"C:\foo\"));
        assert_eq!(check_dir_path(r"C:\foo\.\.").as_deref(), Ok(r"C:\foo"));
        assert_eq!(check_dir_path("C:/foo/.").as_deref(), Ok("C:/foo"));
        assert_eq!(check_dir_path(r"\\?\C:\.").as_deref(), Ok(r"\\?\C:\"));
        assert_eq!(check_dir_path(r"\\?\C:\\.").as_deref(), Ok(r"\\?\C:\"));
        assert_eq!(
            check_dir_path(r"\\?\C:\foo\.").as_deref(),
            Ok(r"\\?\C:\foo")
        );
        assert_eq!(check_dir_path("/").as_deref(), Ok("/"));
        assert_eq!(check_dir_path("/.").as_deref(), Ok("/"));
        assert_eq!(check_dir_path("//.").as_deref(), Ok("/"));
        assert_eq!(check_dir_path("/tmp/dir/.").as_deref(), Ok("/tmp/dir"));
        assert_eq!(check_dir_path(".").as_deref(), Ok("."));
        assert_eq!(check_dir_path("..").as_deref(), Ok(".."));
        assert_eq!(check_dir_path("sub/..").as_deref(), Ok("sub/.."));
        assert_eq!(
            check_dir_path(r"\\server\share\.").as_deref(),
            Ok(r"\\server\share")
        );
        assert_eq!(
            check_dir_path(r"\\server\.").as_deref(),
            Ok(r"\\server\."),
            "bare UNC server prefix must not be stripped to \\\\server"
        );
        assert_eq!(
            check_dir_path(r"C:\Users\my folder\.").as_deref(),
            Ok(r"C:\Users\my folder")
        );
        assert_eq!(
            check_dir_path(r"C:\Users\my folder").as_deref(),
            Ok(r"C:\Users\my folder")
        );
        assert_eq!(check_dir_path(r"aaaa中\.").as_deref(), Ok(r"aaaa中"));
        assert_eq!(check_dir_path("éé中/.").as_deref(), Ok("éé中"));
    }

    #[test]
    fn dir_path_refuses_bad_inputs_without_echoing() {
        for bad in [
            "",
            "   ",
            "\t",
            "hunter2\0b",
            "hunter2\nb",
            "hunter2\rb",
            "hunter2\tb",
            "hunter2\x1bb",
            "hunter2\x7fb",
            "hunter2\u{0085}b",
            &"hunter2".repeat(600),
        ] {
            let err = check_dir_path(bad).expect_err("refused");
            assert!(!err.contains("hunter2"), "{err}");
        }
        let secret = format!("secret-token\0{}", "y".repeat(10));
        let err = check_dir_path(&secret).expect_err("refused");
        assert!(!err.contains("secret-token"), "{err}");
    }

    #[test]
    fn length_bounds() {
        let long_host = format!("ssh://{}.example", "a".repeat(64));
        assert_eq!(refused(&long_host), LinkError::BadHost, "label over 63");
        let many = format!("ssh://{}", vec!["a"; 130].join("."));
        assert_eq!(refused(&many), LinkError::BadHost, "host over 253");
        let huge = format!("ssh://{}", "a".repeat(MAX_LINK_LEN));
        assert_eq!(refused(&huge), LinkError::TooLong);
        let long_user = format!("ssh://{}@h", "u".repeat(65));
        assert_eq!(refused(&long_user), LinkError::BadUser);
        assert!(parse_url(&format!("ssh://{}@h", "u".repeat(64))).is_ok());
        assert_eq!(parse_url(&"x".repeat(100_000)), Err(LinkError::TooLong));
    }

    #[test]
    fn errors_never_repeat_the_input() {
        for input in [
            "ssh://user:hunter2@host",
            "ssh://hunter2/;x",
            "ssh://-hunter2",
            "ssh://b\u{fc}hunter2",
        ] {
            let e = parse_url(input).expect_err("refused").to_string();
            assert!(!e.contains("hunter2"), "{e}");
        }
        assert!(
            LinkError::PasswordInLink
                .to_string()
                .contains("passwords in links are not accepted")
        );
    }

    #[test]
    fn connect_form() {
        let t = parse_connect("alice@host:2200").expect("ok");
        assert_eq!(t.display(), "alice@host:2200");
        assert_eq!(parse_connect("host").expect("ok").user, None);
        assert_eq!(parse_connect("u@[::1]:22").expect("ok").host, "::1");
        for bad in [
            "",
            "ssh://u@h",
            "u:pw@h",
            "-u@h",
            "u@-h",
            "u@h/",
            "u@h/x",
            "u@h;ls",
            "u@h -oProxyCommand=x",
            "u@h:0",
            "u@bücher",
        ] {
            assert!(parse_connect(bad).is_err(), "{bad:?}");
        }
    }

    /// Everything printable that the parser accepts must come back as a clean destination: no
    /// character outside the safe set can survive into `quick_text` or `display`.
    #[test]
    fn nothing_hostile_survives_into_the_destination() {
        let alphabet: Vec<char> = "ab-.:@[]%/?#;\\ 0192Ff_+\n\u{0}\u{e9}".chars().collect();
        let mut state = 0x2545_f491u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut accepted = 0;
        for _ in 0..200_000 {
            let len = (next() % 14) as usize;
            let body: String = (0..len)
                .map(|_| alphabet[(next() % alphabet.len() as u64) as usize])
                .collect();
            for prefix in ["ssh://", "sftp://", "telnet://", "rdp://", "vnc://", ""] {
                let s = format!("{prefix}{body}");
                for t in [parse_url(&s), parse_connect(&s)].into_iter().flatten() {
                    accepted += 1;
                    for text in [t.display(), t.quick_text()] {
                        assert!(
                            text.bytes().all(|b| b.is_ascii_graphic()),
                            "{s:?} -> {text:?}"
                        );
                        assert!(!text.starts_with('-'), "{s:?} -> {text:?}");
                        assert!(
                            !text.contains([';', '\\', '?', '#', '/'])
                                || text.starts_with("sftp://")
                                || text.starts_with("telnet://")
                                || text.starts_with("rdp://")
                                || text.starts_with("vnc://"),
                            "{s:?} -> {text:?}"
                        );
                    }
                    assert!(t.host.is_ascii() && !t.host.starts_with('-'));
                    assert!(t.user.as_deref().is_none_or(|u| !u.starts_with('-')));
                }
            }
        }
        assert!(
            accepted > 100,
            "the fuzz reached accepted inputs: {accepted}"
        );
    }

    #[test]
    fn rdp_and_vnc_links_are_parsed_strictly() {
        let r = ok("rdp://alice@win.example:3390/");
        assert_eq!(r.scheme, Scheme::Rdp);
        assert_eq!(r.user.as_deref(), Some("alice"));
        assert_eq!(r.host, "win.example");
        assert_eq!(r.port_or_default(), 3390);
        assert_eq!(r.quick_text(), "rdp://alice@win.example:3390");

        let r_def = ok("RDP://host.example");
        assert_eq!(r_def.port_or_default(), 3389);
        assert_eq!(r_def.quick_text(), "rdp://host.example:3389");

        let v = ok("vnc://[fe80::1]:5901");
        assert_eq!(v.scheme, Scheme::Vnc);
        assert_eq!(v.host, "fe80::1");
        assert_eq!(v.port_or_default(), 5901);
        assert_eq!(v.quick_text(), "vnc://[fe80::1]:5901");

        let v_def = ok("vnc://mac.local");
        assert_eq!(v_def.port_or_default(), 5900);

        // Embedded passwords and hostile forms are always refused.
        assert_eq!(
            refused("rdp://alice:pw@win.example"),
            LinkError::PasswordInLink
        );
        assert_eq!(
            refused("vnc://bob:pw@mac.example"),
            LinkError::PasswordInLink
        );
        assert_eq!(refused("vnc://bob@mac.example"), LinkError::VncUser);
        assert_eq!(refused("rdp://-host"), LinkError::HostIsAnOption);
        assert_eq!(
            refused("vnc://host/path?a=1"),
            LinkError::PathQueryOrFragment
        );
        assert_eq!(
            refused("rdp://b\u{fc}cher.example"),
            LinkError::NotPlainAscii
        );
    }

    #[test]
    fn sftp_links_are_parsed_strictly() {
        let s = ok("sftp://alice@files.example:2222/");
        assert_eq!(s.scheme, Scheme::Sftp);
        assert_eq!(s.user.as_deref(), Some("alice"));
        assert_eq!(s.host, "files.example");
        assert_eq!(s.port_or_default(), 2222);
        assert_eq!(s.display(), "alice@files.example:2222");
        assert_eq!(s.quick_text(), "sftp://alice@files.example:2222");

        let s_def = ok("SFTP://files.example");
        assert_eq!(s_def.scheme, Scheme::Sftp);
        assert_eq!(s_def.user, None);
        assert_eq!(s_def.port_or_default(), 22);
        assert_eq!(s_def.quick_text(), "sftp://files.example:22");

        let v6 = ok("sftp://bob@[::1]:2200");
        assert_eq!(v6.scheme, Scheme::Sftp);
        assert_eq!(v6.host, "::1");
        assert_eq!(v6.display(), "bob@[::1]:2200");

        // Hostile forms are strictly refused.
        assert_eq!(
            refused("sftp://alice:pw@files.example"),
            LinkError::PasswordInLink
        );
        assert_eq!(
            refused("sftp://files.example/etc/passwd"),
            LinkError::PathQueryOrFragment
        );
        assert_eq!(
            refused("sftp://files.example?cmd=ls"),
            LinkError::PathQueryOrFragment
        );
        assert_eq!(
            refused("sftp://files.example#frag"),
            LinkError::PathQueryOrFragment
        );
        assert_eq!(refused("sftp://-host"), LinkError::HostIsAnOption);
        assert_eq!(refused("sftp://-u@host"), LinkError::HostIsAnOption);
        assert_eq!(
            refused("sftp://b%C3%BCcher.example"),
            LinkError::NonAsciiHost
        );
    }
}
