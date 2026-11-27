//! The working directory a program reports about itself: OSC 7 (`file://host/path`, percent
//! encoded) and OSC 9;9 (a plain path). Pure parsing, no I/O.
//!
//! The text comes from the terminal's program, which can be anything on the other end of an SSH
//! session (or a file shown with `cat`), so it is untrusted and **display only**: see the rule
//! at the top of [`super`]. [`WorkingDir`] therefore has no method that gives a filesystem path,
//! and this file uses no path or file-system types at all (a test checks that).
//!
//! The text is bounded, must be valid UTF-8, loses control and direction-changing characters, and
//! is never run, expanded or handed to a shell. Network-style paths (`\\host\share`,
//! `//host/share`, `\\?\`, `\\.\`) are refused: they are not a directory of this machine, and
//! on Windows merely naming one to the OS opens a connection to that host.
//!
//! The host in the URL says only what the program claims: an empty host, `localhost` or this
//! machine's own name mean "this machine"; any other host is kept with the path and shown as
//! `host:path`. Even "this machine" is a claim.

/// Longest path (decoded, in bytes) that is kept.
pub const MAX_PATH_BYTES: usize = 4096;
/// Longest host name that is kept.
pub const MAX_HOST_BYTES: usize = 255;

/// A working directory as reported.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkingDir {
    /// The machine the path is on: `None` for this machine (no host, `localhost`, or this
    /// machine's name).
    pub host: Option<String>,
    /// The directory text, cleaned of control characters. Absolute (starts with `/` or a drive
    /// letter), never a network path. Text to show, not a path to open.
    pub path: String,
    /// The text had control or direction characters that were removed: what is shown may not be
    /// what was sent.
    pub altered: bool,
}

impl WorkingDir {
    /// A directory on this machine.
    pub fn local(path: impl Into<String>) -> WorkingDir {
        WorkingDir {
            host: None,
            path: path.into(),
            altered: false,
        }
    }

    /// The text for a window or tab title. A local path under `home` starts with `~`; a path on
    /// another machine is `host:path` (just the path when no host was given, as in an SSH tab).
    pub fn display(&self, home: Option<&str>, local_session: bool) -> String {
        if local_session && self.host.is_none() {
            return tilde(&self.path, home);
        }
        match &self.host {
            Some(h) => format!("{h}:{}", self.path),
            None => self.path.clone(),
        }
    }

    /// The last directory name (`~` for home itself, `/` for the root), for a tab title.
    pub fn leaf(&self, home: Option<&str>, local_session: bool) -> String {
        if local_session && self.host.is_none() && is_home(&self.path, home) {
            return "~".into();
        }
        let trimmed = self.path.trim_end_matches(['/', '\\']);
        match trimmed.rsplit(['/', '\\']).next() {
            Some(l) if !l.is_empty() => l.to_string(),
            _ => "/".into(),
        }
    }
}

fn is_home(path: &str, home: Option<&str>) -> bool {
    match home.map(|h| h.trim_end_matches(['/', '\\'])) {
        Some(h) if !h.is_empty() => path.trim_end_matches(['/', '\\']) == h,
        _ => false,
    }
}

/// `path` with a leading `home` directory written as `~`.
pub fn tilde(path: &str, home: Option<&str>) -> String {
    let Some(h) = home
        .map(|h| h.trim_end_matches(['/', '\\']))
        .filter(|h| !h.is_empty())
    else {
        return path.to_string();
    };
    if path.trim_end_matches(['/', '\\']) == h {
        return "~".into();
    }
    match path.strip_prefix(h) {
        Some(rest) if rest.starts_with(['/', '\\']) => format!("~{rest}"),
        _ => path.to_string(),
    }
}

/// OSC 7: the text after `7;`, which should be `file://host/path`. `local_host` is this machine's
/// name. `None`: not a usable report (wrong scheme, a host with odd characters, over-long, not
/// UTF-8, not absolute, empty after clean-up).
pub fn parse_osc7(payload: &[u8], local_host: &str) -> Option<WorkingDir> {
    const SCHEME: &[u8] = b"file://";
    if payload.len() < SCHEME.len() || !payload[..SCHEME.len()].eq_ignore_ascii_case(SCHEME) {
        return None;
    }
    let rest = &payload[SCHEME.len()..];
    let slash = rest.iter().position(|&b| b == b'/')?;
    let (host, path) = rest.split_at(slash);
    let host = parse_host(host, local_host)?;
    // Even if every byte were escaped, a bound path cannot need more than three times its length.
    if path.len() > MAX_PATH_BYTES * 3 {
        return None;
    }
    let decoded = percent_decode(path);
    let (path, altered) = clean_path(&decoded)?;
    // `file:///C:/dir`: the slash before the drive letter is part of the URL syntax.
    let path = match path.as_bytes() {
        [b'/', d, b':', ..] if d.is_ascii_alphabetic() => path[1..].to_string(),
        _ => path,
    };
    absolute(&path).then_some(WorkingDir {
        host,
        path,
        altered,
    })
}

/// OSC 9;9: the text after `9;9;`, a path (optionally in double quotes). It has no host, so a
/// remote program that sends it cannot be told apart from a local one.
pub fn parse_osc9_9(payload: &[u8]) -> Option<WorkingDir> {
    let mut p = payload;
    if p.len() >= 2 && p[0] == b'"' && p[p.len() - 1] == b'"' {
        p = &p[1..p.len() - 1];
    }
    if p.len() > MAX_PATH_BYTES {
        return None;
    }
    let (path, altered) = clean_path(p)?;
    absolute(&path).then_some(WorkingDir {
        host: None,
        path,
        altered,
    })
}

/// An absolute path that is not a network or device path: starts with one slash (not two of any
/// kind: `//host/share`, `\\host\share`, `\\?\C:`, `\\.\pipe`, `/\host`), or with a drive
/// letter and a colon.
fn absolute(path: &str) -> bool {
    let b = path.as_bytes();
    let slash = |c: u8| c == b'/' || c == b'\\';
    match b {
        [a, c, ..] if slash(*a) && slash(*c) => false,
        [a, ..] if *a == b'/' => true,
        [d, b':', ..] => d.is_ascii_alphabetic(),
        _ => false,
    }
}

/// The host part of the URL: `Ok(None)` for this machine, `Some(Some(name))` for another one,
/// `None` when it is not a plausible host name.
fn parse_host(host: &[u8], local_host: &str) -> Option<Option<String>> {
    if host.len() > MAX_HOST_BYTES {
        return None;
    }
    if !host
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':' | b'[' | b']'))
    {
        return None;
    }
    let h = std::str::from_utf8(host).ok()?;
    let h = h.trim_end_matches('.');
    if h.is_empty()
        || h.eq_ignore_ascii_case("localhost")
        || (!local_host.is_empty() && h.eq_ignore_ascii_case(local_host.trim_end_matches('.')))
    {
        return Some(None);
    }
    Some(Some(h.to_string()))
}

fn percent_decode(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i] == b'%'
            && i + 2 < s.len()
            && let (Some(h), Some(l)) = (hex(s[i + 1]), hex(s[i + 2]))
        {
            out.push(h * 16 + l);
            i += 3;
            continue;
        }
        out.push(s[i]);
        i += 1;
    }
    out
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Valid UTF-8 only, at most [`MAX_PATH_BYTES`], controls and direction characters removed.
/// The flag says something was removed. `None` for invalid, over-long or empty text.
fn clean_path(bytes: &[u8]) -> Option<(String, bool)> {
    if bytes.len() > MAX_PATH_BYTES {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let mut out = String::with_capacity(text.len());
    let mut altered = false;
    for c in text.chars() {
        if is_unsafe_char(c) {
            altered = true;
        } else {
            out.push(c);
        }
    }
    (!out.is_empty()).then_some((out, altered))
}

/// Characters that must not reach a title: controls (C0, DEL, C1), line and paragraph
/// separators, and the characters that reorder or hide text (bidirectional controls and
/// isolates, zero-width characters, the byte order mark).
fn is_unsafe_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{206F}'
                | '\u{FEFF}'
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p7(s: &str) -> Option<WorkingDir> {
        parse_osc7(s.as_bytes(), "box")
    }

    #[test]
    fn a_plain_local_report() {
        let w = p7("file://box/home/u/src").expect("parsed");
        assert_eq!(w, WorkingDir::local("/home/u/src"));
        assert!(!w.altered);
    }

    #[test]
    fn an_empty_host_and_localhost_are_this_machine() {
        assert_eq!(p7("file:///tmp").expect("empty").host, None);
        assert_eq!(p7("file://localhost/tmp").expect("localhost").host, None);
        assert_eq!(p7("file://LOCALHOST/tmp").expect("case").host, None);
        assert_eq!(p7("file://BOX/tmp").expect("own name, any case").host, None);
        assert_eq!(p7("file://box./tmp").expect("trailing dot").host, None);
    }

    #[test]
    fn a_host_that_is_not_this_machine_keeps_its_host_and_is_never_a_local_path() {
        let w = p7("file://evil.example/etc").expect("parsed");
        assert_eq!(w.host.as_deref(), Some("evil.example"));
        assert_eq!(w.path, "/etc");
        assert_eq!(w.display(Some("/home/u"), true), "evil.example:/etc");
        // The same name as a prefix is not this machine.
        assert!(p7("file://box2/tmp").expect("other").host.is_some());
        assert!(p7("file://box.example/tmp").expect("fqdn").host.is_some());
    }

    #[test]
    fn percent_escapes_are_decoded() {
        assert_eq!(
            p7("file:///home/u/my%20dir/%C3%A9t%C3%A9")
                .expect("parsed")
                .path,
            "/home/u/my dir/été"
        );
        // Lower case hex, an escape at the very end, and a '%' that is not an escape.
        assert_eq!(p7("file:///a%2fb%41").expect("parsed").path, "/a/bA");
        assert_eq!(p7("file:///100%").expect("parsed").path, "/100%");
        assert_eq!(p7("file:///a%zzb").expect("parsed").path, "/a%zzb");
        assert_eq!(p7("file:///a%4").expect("parsed").path, "/a%4");
    }

    #[test]
    fn the_scheme_is_required_and_not_case_sensitive() {
        assert!(p7("FILE://box/tmp").is_some());
        assert!(p7("http://box/tmp").is_none());
        assert!(p7("/tmp").is_none());
        assert!(p7("file:/tmp").is_none());
        assert!(p7("file://box").is_none(), "no path");
        assert!(p7("").is_none());
    }

    #[test]
    fn a_relative_path_is_refused() {
        assert!(parse_osc9_9(b"tmp/x").is_none());
        assert!(parse_osc9_9(b"").is_none());
    }

    #[test]
    fn invalid_utf8_is_refused() {
        assert!(parse_osc7(b"file:///a/%FF%FEb", "box").is_none());
        assert!(parse_osc7(b"file:///a/\xFF", "box").is_none());
        assert!(parse_osc9_9(b"/a/\xC3(").is_none());
    }

    #[test]
    fn control_characters_are_removed_and_the_path_is_marked_altered() {
        let w = p7("file:///tmp/a%0Ab%1B%5Bc%00d%7F").expect("parsed");
        assert_eq!(w.path, "/tmp/ab[cd");
        assert!(w.altered);
        // A raw escape byte and C1 controls too.
        let w = parse_osc7(b"file:///x\x1by\xC2\x9Bz", "box").expect("parsed");
        assert_eq!(w.path, "/xyz");
        assert!(w.altered);
    }

    #[test]
    fn direction_changing_characters_are_removed() {
        // U+202E (right-to-left override) as %E2%80%AE
        let w = p7("file:///tmp/%E2%80%AEgpj.exe").expect("parsed");
        assert_eq!(w.path, "/tmp/gpj.exe");
        assert!(w.altered);
    }

    #[test]
    fn over_long_input_is_refused_without_work() {
        let long = format!("file:///{}", "a".repeat(MAX_PATH_BYTES + 1));
        assert!(p7(&long).is_none());
        let ok = format!("file:///{}", "a".repeat(MAX_PATH_BYTES - 1));
        assert!(p7(&ok).is_some());
        let mb = format!("file:///{}", "a".repeat(1 << 20));
        assert!(p7(&mb).is_none());
        let escaped = format!("file:///{}", "%41".repeat(MAX_PATH_BYTES + 1));
        assert!(p7(&escaped).is_none(), "the bound is on the decoded path");
        let host = format!("file://{}/x", "h".repeat(MAX_HOST_BYTES + 1));
        assert!(p7(&host).is_none());
        assert!(parse_osc9_9("/".repeat(MAX_PATH_BYTES + 1).as_bytes()).is_none());
    }

    #[test]
    fn a_host_with_odd_characters_is_refused() {
        assert!(p7("file://ev il/tmp").is_none());
        assert!(p7("file://a$(id)/tmp").is_none());
        assert!(p7("file://a%2Fb/tmp").is_none());
        assert!(p7("file://h\u{202e}ost/tmp").is_none());
        assert_eq!(
            p7("file://[::1]/tmp").expect("ipv6").host.as_deref(),
            Some("[::1]")
        );
    }

    #[test]
    fn shell_syntax_in_a_path_stays_text() {
        let w = p7("file://evil/$(touch%20/tmp/x)").expect("parsed");
        assert_eq!(w.path, "/$(touch /tmp/x)");
        assert_eq!(w.host.as_deref(), Some("evil"));
        let w = p7("file:///tmp/`id`;rm%20-rf").expect("parsed");
        assert_eq!(w.path, "/tmp/`id`;rm -rf");
    }

    #[test]
    fn drive_paths() {
        assert_eq!(
            p7("file:///C:/Users/me").expect("parsed").path,
            "C:/Users/me"
        );
        assert_eq!(
            parse_osc9_9(b"\"C:\\Users\\me\"").expect("parsed").path,
            "C:\\Users\\me"
        );
        assert_eq!(parse_osc9_9(b"/home/u").expect("parsed").path, "/home/u");
    }

    #[test]
    fn network_and_device_paths_are_not_local_paths() {
        // OSC 9;9 forms
        for bad in [
            r"\\attacker.example\share",
            r"\\?\C:\x",
            r"\\.\pipe\x",
            "//attacker.example/share",
            r"/\attacker.example\share",
            r"\/attacker.example/share",
            r#""\\attacker.example\share""#,
        ] {
            assert!(parse_osc9_9(bad.as_bytes()).is_none(), "{bad}");
        }
        // OSC 7 forms, with and without a host
        for bad in [
            "file:////attacker.example/share",
            "file://box////x",
            "file://evil//share/x",
            "file:///%5C%5Cattacker.example%5Cshare",
            "file:///%5Cattacker/x",
            "file://box/%2F%2Fattacker/share",
        ] {
            assert!(p7(bad).is_none(), "{bad}");
        }
        // Single slashes, drive paths and spaces are still fine.
        assert!(
            p7("file:///tmp//x").is_some(),
            "a double slash later on is only a path"
        );
        assert!(p7("file:///C:/Users").is_some());
        assert!(parse_osc9_9(br"C:\Users").is_some());
        assert!(parse_osc9_9(b"/tmp").is_some());
    }

    #[test]
    fn a_reported_directory_has_no_way_to_become_a_filesystem_path() {
        // Everything before the tests module: no `std::path`, `std::fs`, `PathBuf`, `OsStr`.
        let src = include_str!("cwd.rs");
        let production = src.split("#[cfg(test)]").next().expect("split");
        for word in [
            "PathBuf",
            "std::path",
            "std::fs",
            "OsStr",
            "Path::",
            "AsRef<Path>",
        ] {
            assert!(
                !production.contains(word),
                "cwd.rs must stay free of `{word}`: a reported directory is display text only"
            );
        }
    }

    #[test]
    fn display_and_leaf() {
        let home = Some("/home/u");
        let w = WorkingDir::local("/home/u/src/x");
        assert_eq!(w.display(home, true), "~/src/x");
        assert_eq!(w.leaf(home, true), "x");
        assert_eq!(WorkingDir::local("/home/u").display(home, true), "~");
        assert_eq!(WorkingDir::local("/home/u/").leaf(home, true), "~");
        assert_eq!(
            WorkingDir::local("/home/user2").display(home, true),
            "/home/user2",
            "a longer name is not under home"
        );
        assert_eq!(WorkingDir::local("/").leaf(home, true), "/");
        // An ssh pane never shortens a path with the local home.
        assert_eq!(w.display(home, false), "/home/u/src/x");
        let r = WorkingDir {
            host: Some("web".into()),
            path: "/home/u".into(),
            altered: false,
        };
        assert_eq!(r.display(home, true), "web:/home/u");
        assert_eq!(r.leaf(home, true), "u");
        assert_eq!(tilde("/a", None), "/a");
    }
}
