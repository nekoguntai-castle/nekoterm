//! Redaction for the problem report: pure functions on text, no I/O.
//!
//! The report is meant to be pasted into a public issue, so every line that did not come from
//! this code's own fixed text goes through [`Redactor::line`]. What it removes:
//!
//! * host names and addresses: IPv4, IPv6 (also in brackets, with a port or prefix), any dotted
//!   name whose last label is alphabetic (2 to 24 letters, not a file extension such as `rs`),
//!   the host of any URL (except the app's own update host, GitHub), the host part of
//!   `user@host[:port]`, the machine's own name, saved bookmarks' hosts and every host the app
//!   was asked to connect to since start-up (`seen`, memory only);
//! * user names: the operating-system user, the user part of `user@host` and of URL user info,
//!   saved bookmarks' user names; names of one or two characters only next to `\`, `/` or `@`;
//! * bookmark titles;
//! * paths under the user's profile (`C:\Users\<name>`, `/home/<name>`, `/Users/<name>`, `/root`,
//!   the real home folder), which become `%USERPROFILE%` or `~`; UNC server and share names;
//!   any other absolute path (`D:\clients\acme\data\app.db`) keeps only its file name
//!   (`<path>\app.db`);
//! * secrets: the value after `password`, `token`, `secret` and the like (`=`, `:` or a space
//!   after a bare keyword), `Bearer` / `Basic` credentials, long runs of base64 or hex (32 or
//!   more characters containing a letter and a digit), private key lines;
//! * URL paths, queries and fragments (they carry tokens and names).
//!
//! Decision on fingerprints: an SSH host key fingerprint in the form `SHA256:<43 characters>` is
//! kept. It is a public hash of a public key (no secret value) and is what a host key bug report
//! needs to compare. It does identify a server to someone who already has that server's key, so
//! the dialog shows the text before it is copied, like everything else. The app does not log
//! fingerprints today, so nothing normally hits this rule.
//!
//! The rules are deliberately greedy: over-removing is cheap, a leak is not. The tests at the
//! bottom are the list of what must never survive.

use std::net::{Ipv4Addr, Ipv6Addr};

/// What a removed secret becomes.
pub const REDACTED: &str = "<redacted>";
/// Longest line the report keeps (the diagnostic buffer cuts at the same length).
pub const MAX_LINE_CHARS: usize = 400;

/// Hosts the app itself talks to for updates: kept in URLs so a failed update check can be read.
const PUBLIC_HOSTS: &[&str] = &[
    "github.com",
    "api.github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// File name endings that are not host names. A dotted word is a host when its last label is
/// alphabetic, 2 to 24 characters long and not one of these; words such as `main.rs`,
/// `nekoterm.exe` or `lib.so` stay readable. The cost: a real host whose last label is one of
/// these (`nas.sh`, `box.md`) is not caught. Version strings never match (their last label has
/// digits).
const FILE_EXTENSIONS: &[&str] = &[
    "rs", "log", "txt", "md", "toml", "json", "yaml", "yml", "xml", "ini", "cfg", "conf", "csv",
    "tsv", "html", "htm", "css", "js", "mjs", "ts", "tsx", "jsx", "py", "rb", "go", "java", "kt",
    "cs", "cc", "cpp", "hpp", "sh", "bash", "zsh", "ps1", "bat", "cmd", "exe", "dll", "sys", "msi",
    "lnk", "pdb", "obj", "lib", "so", "dylib", "rlib", "wasm", "lock", "db", "sqlite", "sqlite3",
    "png", "jpg", "jpeg", "gif", "bmp", "ico", "svg", "webp", "pdf", "doc", "docx", "xls", "xlsx",
    "ppt", "pem", "pub", "key", "crt", "cer", "pfx", "der", "ttf", "otf", "woff", "woff2", "mp3",
    "mp4", "wav", "zip", "gz", "tgz", "bz2", "xz", "zst", "tar", "rar", "tmp", "bak", "old",
    "orig", "swp", "dat", "bin", "img", "iso", "app", "deb", "rpm", "pkg", "dmg", "apk", "jar",
    "class", "pyc",
];

/// Words the placeholders are made of: a name equal to one of these is never replaced as a
/// literal (it would garble the placeholders).
const PLACEHOLDER_WORDS: &[&str] = &[
    "user",
    "host",
    "ip",
    "ipv6",
    "redacted",
    "bookmark",
    "userprofile",
];

/// What the redactor must know about this machine and this profile.
#[derive(Clone, Debug, Default)]
pub struct Context {
    /// Account names: the operating-system user and the user names saved in bookmarks.
    pub user_names: Vec<String>,
    /// The user's home folder (any slash style).
    pub home_dirs: Vec<String>,
    /// Host names: this machine's and the hosts saved in bookmarks.
    pub hosts: Vec<String>,
    /// Titles of saved bookmarks.
    pub bookmark_titles: Vec<String>,
}

pub struct Redactor {
    /// One or two characters long: replaced only next to a path separator or an at sign.
    short_users: Vec<String>,
    short_hosts: Vec<String>,
    users: Vec<String>,
    homes: Vec<(String, &'static str)>,
    hosts: Vec<String>,
    titles: Vec<String>,
}

fn is_placeholder(s: &str) -> bool {
    let t = s.trim();
    PLACEHOLDER_WORDS.iter().any(|w| w.eq_ignore_ascii_case(t))
}

fn usable_literal(s: &str) -> bool {
    s.trim().chars().count() >= 3 && !is_placeholder(s)
}

fn dedup(mut v: Vec<String>) -> Vec<String> {
    // Longest first, so a name that contains another is replaced whole.
    v.sort_by_key(|s| std::cmp::Reverse(s.len()));
    v.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    v
}

impl Redactor {
    pub fn new(c: Context) -> Redactor {
        let short = |v: &[String]| -> Vec<String> {
            let mut o: Vec<String> = v
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| (1..=2).contains(&s.chars().count()) && !is_placeholder(s))
                .collect();
            o.sort();
            o.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
            o
        };
        let short_users = short(&c.user_names);
        let short_hosts = short(&c.hosts);
        let clean = |v: Vec<String>| {
            dedup(
                v.into_iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| usable_literal(s))
                    .collect(),
            )
        };
        let mut homes = Vec::new();
        for h in c.home_dirs {
            let h = h.trim().trim_end_matches(['/', '\\']).to_string();
            if h.chars().count() < 4 {
                continue;
            }
            let repl = if h.chars().nth(1) == Some(':') || h.starts_with("\\\\") {
                "%USERPROFILE%"
            } else {
                "~"
            };
            // The text may show the path in any slash style, and Debug output doubles backslashes.
            homes.push((h.replace('\\', "/"), repl));
            homes.push((h.replace('/', "\\"), repl));
            homes.push((h.replace('/', "\\").replace('\\', "\\\\"), repl));
            homes.push((h.clone(), repl));
        }
        homes.sort_by_key(|(s, _)| std::cmp::Reverse(s.len()));
        homes.dedup();
        Redactor {
            short_users,
            short_hosts,
            users: clean(c.user_names),
            homes,
            hosts: clean(c.hosts),
            titles: clean(c.bookmark_titles),
        }
    }

    /// One line of the report, redacted. Never longer than [`MAX_LINE_CHARS`] plus a mark.
    pub fn line(&self, input: &str) -> String {
        let s = sanitize(input);
        let mut s = s;
        for (home, repl) in &self.homes {
            s = replace_word_ci(&s, home, repl);
        }
        let s = scrub_profile_paths(&s);
        let s = scrub_unc(&s);
        let mut s = scrub_absolute_paths(&s);
        for t in &self.titles {
            s = replace_word_ci(&s, t, "<bookmark>");
        }
        for h in &self.hosts {
            s = replace_word_ci(&s, h, "<host>");
        }
        for u in &self.users {
            s = replace_word_ci(&s, u, "<user>");
        }
        for u in &self.short_users {
            s = replace_word_next_to_separator(&s, u, "<user>");
        }
        for h in &self.short_hosts {
            s = replace_word_next_to_separator(&s, h, "<host>");
        }
        tokens(&s)
    }
}

/// Control characters become spaces; the line is cut at [`MAX_LINE_CHARS`].
fn sanitize(s: &str) -> String {
    let mut out: String = s
        .chars()
        .take(MAX_LINE_CHARS)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if s.chars().count() > MAX_LINE_CHARS {
        out.push('…');
    }
    out
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Replace `needle` (ASCII case-insensitive) where no word character touches it on either side.
fn replace_word_ci(s: &str, needle: &str, repl: &str) -> String {
    if needle.is_empty() {
        return s.to_string();
    }
    let sb = s.as_bytes();
    let nb = needle.as_bytes();
    let mut out = String::with_capacity(s.len());
    let (mut i, mut last) = (0, 0);
    while i + nb.len() <= sb.len() {
        if sb[i..i + nb.len()].eq_ignore_ascii_case(nb)
            && s.is_char_boundary(i)
            && s.is_char_boundary(i + nb.len())
        {
            let before = s[..i].chars().next_back();
            let after = s[i + nb.len()..].chars().next();
            if !before.is_some_and(is_word_char) && !after.is_some_and(is_word_char) {
                out.push_str(&s[last..i]);
                out.push_str(repl);
                i += nb.len();
                last = i;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&s[last..]);
    out
}

// ------------------------------------------------------------------ profile paths

/// A separator: `/`, `\` or the doubled `\\` that Debug output prints. Returns the index after it.
fn skip_sep(ch: &[char], j: usize) -> Option<usize> {
    match ch.get(j) {
        Some('/') => Some(j + 1),
        Some('\\') => Some(if ch.get(j + 1) == Some(&'\\') {
            j + 2
        } else {
            j + 1
        }),
        _ => None,
    }
}

fn starts_with_ci(ch: &[char], j: usize, word: &str) -> bool {
    let w: Vec<char> = word.chars().collect();
    j + w.len() <= ch.len()
        && ch[j..j + w.len()]
            .iter()
            .zip(&w)
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
}

fn is_name_stop(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '\\' | '/' | '"' | '\'' | '<' | '>' | '|' | ':' | '*' | '?' | '`' | ',' | ';'
        )
}

/// The end of a user-name path element starting at `k`, when it is one worth replacing.
fn name_end(ch: &[char], k: usize) -> Option<usize> {
    let first = *ch.get(k)?;
    if matches!(first, '%' | '~' | '<' | '$' | '.') || is_name_stop(first) {
        return None;
    }
    let mut e = k;
    while e < ch.len() && !is_name_stop(ch[e]) {
        e += 1;
    }
    Some(e)
}

fn match_profile(ch: &[char], i: usize) -> Option<(usize, &'static str)> {
    let prev = if i > 0 { Some(ch[i - 1]) } else { None };
    if ch[i].is_ascii_alphabetic()
        && !prev.is_some_and(|p| p.is_alphanumeric())
        && ch.get(i + 1) == Some(&':')
        && let Some(j) = skip_sep(ch, i + 2)
    {
        for dir in ["users", "documents and settings"] {
            if starts_with_ci(ch, j, dir) {
                let k = j + dir.chars().count();
                if let Some(k2) = skip_sep(ch, k)
                    && let Some(e) = name_end(ch, k2)
                {
                    return Some((e, "%USERPROFILE%"));
                }
            }
        }
    }
    if ch[i] == '/'
        && !prev.is_some_and(|p| p.is_alphanumeric() || matches!(p, '.' | '_' | '-' | '~'))
    {
        let rest = |word: &str, ci: bool| -> bool {
            let w: Vec<char> = word.chars().collect();
            i + 1 + w.len() <= ch.len()
                && ch[i + 1..i + 1 + w.len()].iter().zip(&w).all(|(a, b)| {
                    if ci {
                        a.eq_ignore_ascii_case(b)
                    } else {
                        a == b
                    }
                })
        };
        for (dir, ci) in [("home/", false), ("Users/", false), ("var/home/", false)] {
            if rest(dir, ci) {
                let k = i + 1 + dir.chars().count();
                if let Some(e) = name_end(ch, k) {
                    return Some((e, "~"));
                }
            }
        }
        // WSL: /mnt/c/Users/name
        if rest("mnt/", true)
            && ch.get(i + 5).is_some_and(|c| c.is_ascii_alphabetic())
            && ch.get(i + 6) == Some(&'/')
            && starts_with_ci(ch, i + 7, "users/")
            && let Some(e) = name_end(ch, i + 13)
        {
            return Some((e, "~"));
        }
        if rest("root", false) {
            let e = i + 5;
            if ch.get(e).is_none_or(|c| !is_word_char(*c)) {
                return Some((e, "~"));
            }
        }
    }
    None
}

/// `C:\Users\<name>` (any drive, any slash style, also doubled), `/home/<name>`,
/// `/Users/<name>`, `/var/home/<name>`, `/mnt/<d>/Users/<name>` and `/root` become
/// `%USERPROFILE%` or `~`. The rest of the path is kept.
fn scrub_profile_paths(s: &str) -> String {
    let ch: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < ch.len() {
        if let Some((end, repl)) = match_profile(&ch, i) {
            out.push_str(repl);
            i = end;
        } else {
            out.push(ch[i]);
            i += 1;
        }
    }
    out
}

/// `\\server\share\rest` becomes `\\<host>\<share>\rest` (device paths `\\?\` and `\\.\` stay).
fn scrub_unc(s: &str) -> String {
    let ch: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < ch.len() {
        if ch[i] == '\\'
            && !(i > 0 && (ch[i - 1] == '\\' || ch[i - 1] == ':' || ch[i - 1].is_alphanumeric()))
        {
            let mut n = 0;
            while ch.get(i + n) == Some(&'\\') {
                n += 1;
            }
            if (n == 2 || n == 4)
                && ch
                    .get(i + n)
                    .is_some_and(|c| !is_name_stop(*c) && !matches!(c, '%' | '<' | '$' | '.'))
            {
                let mut e = i + n;
                while e < ch.len() && !is_name_stop(ch[e]) {
                    e += 1;
                }
                out.push_str("\\\\<host>");
                i = e;
                let mut m = 0;
                while ch.get(i + m) == Some(&'\\') {
                    m += 1;
                }
                if m == n / 2 && ch.get(i + m).is_some_and(|c| !is_name_stop(*c)) {
                    let mut e2 = i + m;
                    while e2 < ch.len() && !is_name_stop(ch[e2]) {
                        e2 += 1;
                    }
                    out.push_str("\\<share>");
                    i = e2;
                }
                continue;
            }
            for _ in 0..n.max(1) {
                out.push('\\');
            }
            i += n.max(1);
            continue;
        }
        out.push(ch[i]);
        i += 1;
    }
    out
}

/// Like [`replace_word_ci`], but only where the word touches `\`, `/` or `@` (a path part or the
/// two sides of `user@host`). Names of one or two characters are too common as plain words to
/// replace everywhere.
fn replace_word_next_to_separator(s: &str, needle: &str, repl: &str) -> String {
    if needle.is_empty() {
        return s.to_string();
    }
    let is_sep = |c: char| matches!(c, '\\' | '/' | '@');
    let sb = s.as_bytes();
    let nb = needle.as_bytes();
    let mut out = String::with_capacity(s.len());
    let (mut i, mut last) = (0, 0);
    while i + nb.len() <= sb.len() {
        if sb[i..i + nb.len()].eq_ignore_ascii_case(nb)
            && s.is_char_boundary(i)
            && s.is_char_boundary(i + nb.len())
        {
            let before = s[..i].chars().next_back();
            let after = s[i + nb.len()..].chars().next();
            let touches = before.is_some_and(is_sep) || after.is_some_and(is_sep);
            if touches && !before.is_some_and(is_word_char) && !after.is_some_and(is_word_char) {
                out.push_str(&s[last..i]);
                out.push_str(repl);
                i += nb.len();
                last = i;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&s[last..]);
    out
}

// ------------------------------------------------------------------ other absolute paths

fn is_path_sep(c: char) -> bool {
    c == '/' || c == '\\'
}

/// The position after the root of an absolute path starting at `i`: `X:` and a separator, or a
/// lone `/` (not `//`, which is a URL or a UNC path).
fn path_root(ch: &[char], i: usize) -> Option<usize> {
    let prev = if i > 0 { Some(ch[i - 1]) } else { None };
    let c = *ch.get(i)?;
    if c.is_ascii_alphabetic()
        && !prev.is_some_and(|p| p.is_alphanumeric() || matches!(p, '%' | '_' | '-' | '.'))
        && ch.get(i + 1) == Some(&':')
        && ch.get(i + 2).is_some_and(|c| is_path_sep(*c))
    {
        return Some(i + 3);
    }
    if c == '/'
        && prev.is_none_or(|p| {
            p.is_whitespace() || matches!(p, '"' | '\'' | '`' | '(' | '[' | '{' | '=' | ',' | ';')
        })
        && ch
            .get(i + 1)
            .is_some_and(|n| !n.is_whitespace() && *n != '/')
    {
        return Some(i + 1);
    }
    None
}

/// Does a whole word (up to the next space) look like the start of another path or contain no
/// separator at all? Used to decide whether a path continues after a space.
fn continues_after_space(ch: &[char], mut j: usize) -> Option<usize> {
    while ch.get(j).is_some_and(|c| c.is_whitespace()) {
        j += 1;
    }
    let mut e = j;
    while e < ch.len() && !ch[e].is_whitespace() {
        e += 1;
    }
    let word = &ch[j..e];
    let has_sep = word.iter().any(|c| is_path_sep(*c));
    let starts_path = word.first().is_some_and(|c| is_path_sep(*c))
        || path_root(ch, j).is_some()
        || word.first().is_some_and(|c| matches!(c, '"' | '\'' | '`'));
    let stops = word.iter().any(|c| {
        matches!(
            c,
            '"' | '\'' | '`' | '<' | '>' | '|' | '*' | '?' | ',' | ';' | ':'
        )
    });
    (has_sep && !starts_path && !stops).then_some(e)
}

/// Absolute paths that no other rule rewrote (`D:\clients\acme\data\app.db`, `/srv/acme/x`):
/// the directory goes, the file name stays (`<path>\app.db`). A path with a single part
/// (`/tmp`, `C:\temp`) names nothing private and stays. A path holding spaces is cut at the
/// closing quote when quoted, else continues over words that hold a separator.
fn scrub_absolute_paths(s: &str) -> String {
    let ch: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < ch.len() {
        let Some(root_end) = path_root(&ch, i) else {
            out.push(ch[i]);
            i += 1;
            continue;
        };
        let quote = (i > 0)
            .then(|| ch[i - 1])
            .filter(|c| matches!(c, '"' | '\'' | '`'));
        let mut e = root_end;
        let mut closed = false;
        while e < ch.len() {
            let c = ch[e];
            if let Some(q) = quote {
                if c == q {
                    closed = true;
                    break;
                }
                e += 1;
                continue;
            }
            if c.is_whitespace() {
                match continues_after_space(&ch, e) {
                    Some(next) => {
                        e = next;
                        continue;
                    }
                    None => break,
                }
            }
            if matches!(
                c,
                '"' | '\'' | '`' | '<' | '>' | '|' | '*' | '?' | ',' | ';' | ':'
            ) {
                break;
            }
            e += 1;
        }
        if quote.is_some() && !closed {
            // No closing quote: treat it like an unquoted path ending at the first space.
            e = root_end;
            while e < ch.len() && !ch[e].is_whitespace() && !matches!(ch[e], '"' | '\'' | '`') {
                e += 1;
            }
        }
        // Trailing punctuation belongs to the sentence, not to the path.
        if quote.is_none() {
            while e > root_end && matches!(ch[e - 1], '.' | ')' | ']' | '}' | '!') {
                e -= 1;
            }
        }
        let path = &ch[i..e];
        let rest = &ch[root_end..e];
        // Parts after the root, split on runs of separators; the last run is kept as it was.
        let mut parts = 0;
        let mut last_start = 0;
        let mut k = 0;
        let mut in_part = false;
        while k < rest.len() {
            if is_path_sep(rest[k]) {
                in_part = false;
            } else if !in_part {
                in_part = true;
                parts += 1;
                last_start = k;
            }
            k += 1;
        }
        if parts < 2 {
            out.extend(path.iter());
            i = e;
            continue;
        }
        // The separator run before the last part (or the trailing run when the path ends in one).
        let ends_in_sep = rest.last().is_some_and(|c| is_path_sep(*c));
        out.push_str("<path>");
        if ends_in_sep {
            let mut b = rest.len();
            while b > 0 && is_path_sep(rest[b - 1]) {
                b -= 1;
            }
            out.extend(rest[b..].iter());
        } else {
            let mut b = last_start;
            while b > 0 && is_path_sep(rest[b - 1]) {
                b -= 1;
            }
            out.extend(rest[b..].iter());
        }
        i = e;
    }
    out
}

// ------------------------------------------------------------------ tokens

fn is_sep(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '"' | '\'' | '`' | '(' | ')' | '{' | '}' | '<' | '>' | ',' | ';' | '|'
        )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// The value after the key.
    Value,
    /// The rest of the line (a password may hold spaces).
    Rest,
}

fn secret_kind(key: &str) -> Option<Kind> {
    let k: String = key
        .trim_matches(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-'))
        .trim_start_matches('-')
        .to_ascii_lowercase()
        .replace('-', "_");
    if k.is_empty() {
        return None;
    }
    const REST: &[&str] = &[
        "password",
        "passwd",
        "passphrase",
        "pwd",
        "authorization",
        "cookie",
    ];
    const VALUE: &[&str] = &[
        "secret",
        "token",
        "apikey",
        "api_key",
        "auth",
        "credential",
        "credentials",
        "sessionid",
        "session_id",
        "private_key",
        "access_key",
        "secret_key",
        "otp",
    ];
    if REST.contains(&k.as_str())
        || ["password", "passphrase", "authorization", "cookie"]
            .iter()
            .any(|s| k.ends_with(s))
    {
        return Some(Kind::Rest);
    }
    if VALUE.contains(&k.as_str()) || ["token", "secret", "_key"].iter().any(|s| k.ends_with(s)) {
        return Some(Kind::Value);
    }
    None
}

/// `(sep, token)` pieces of a line, in order. A separator may be empty at the start.
fn segments(s: &str) -> Vec<(bool, &str)> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut in_sep = None;
    for (i, c) in s.char_indices() {
        let sep = is_sep(c);
        match in_sep {
            None => in_sep = Some(sep),
            Some(prev) if prev != sep => {
                out.push((prev, &s[start..i]));
                start = i;
                in_sep = Some(sep);
            }
            _ => {}
        }
    }
    if let Some(prev) = in_sep {
        out.push((prev, &s[start..]));
    }
    out
}

fn tokens(s: &str) -> String {
    let low = s.to_ascii_lowercase();
    if low.contains("-----begin") || low.contains("-----end") {
        return REDACTED.to_string();
    }
    let segs = segments(s);
    let mut out = String::with_capacity(s.len());
    // The next token is a secret value.
    let mut armed: Option<Kind> = None;
    // The previous token was a secret key written without `=` or `:`.
    let mut key_seen: Option<Kind> = None;
    let mut idx = 0;
    while idx < segs.len() {
        let (is_sep_seg, text) = segs[idx];
        idx += 1;
        if is_sep_seg {
            out.push_str(text);
            continue;
        }
        if let Some(kind) = armed.take() {
            // Already redacted (`<redacted>`): keep it, so a second pass changes nothing.
            if text == "redacted" {
                out.push_str(text);
                continue;
            }
            // A quoted value runs to the closing quote.
            let quote = out
                .chars()
                .next_back()
                .filter(|c| matches!(c, '"' | '\'' | '`'));
            out.push_str(REDACTED);
            if kind == Kind::Rest && quote.is_none() {
                return out;
            }
            if let Some(q) = quote {
                while idx < segs.len() {
                    let (sp, t) = segs[idx];
                    idx += 1;
                    if sp && let Some(p) = t.find(q) {
                        out.push_str(&t[p..]);
                        break;
                    }
                }
            }
            continue;
        }
        if let Some(kind) = key_seen.take()
            && (text == "=" || text == ":")
        {
            out.push_str(text);
            armed = Some(kind);
            continue;
        }
        let (rendered, next) = token(text);
        out.push_str(&rendered);
        match next {
            Next::Nothing => {}
            Next::Arm(k) => armed = Some(k),
            Next::Key(k) => key_seen = Some(k),
            Next::RestRedacted => return out,
        }
    }
    out
}

enum Next {
    Nothing,
    /// The following token is the secret.
    Arm(Kind),
    /// The token was a bare secret keyword; a following `=` or `:` arms it.
    Key(Kind),
    /// The token itself ended the line's useful content (`password=...` with a Rest value).
    RestRedacted,
}

/// One token: its replacement and what it means for the tokens after it.
fn token(t: &str) -> (String, Next) {
    if t.is_empty() {
        return (String::new(), Next::Nothing);
    }
    let bare_auth = t.trim_end_matches([':', '=']);
    if bare_auth.eq_ignore_ascii_case("bearer") || bare_auth.eq_ignore_ascii_case("basic") {
        return (t.to_string(), Next::Arm(Kind::Value));
    }
    if let Some(p) = t.find("://") {
        return (url_token(t, p), Next::Nothing);
    }
    // `key=value` and `key:value`
    if let Some(p) = t.find(['=', ':']) {
        let (k, v) = (&t[..p], &t[p + 1..]);
        if let Some(kind) = secret_kind(k) {
            if v.is_empty() {
                return (t.to_string(), Next::Arm(kind));
            }
            let sep = &t[p..p + 1];
            return (
                format!("{k}{sep}{REDACTED}"),
                if kind == Kind::Rest {
                    Next::RestRedacted
                } else {
                    Next::Nothing
                },
            );
        }
    }
    if let Some(kind) = secret_kind(t) {
        // `password:` and `--password` take the next token as the value.
        if t.ends_with([':', '=']) || t.starts_with("--") {
            return (t.to_string(), Next::Arm(kind));
        }
        return (t.to_string(), Next::Key(kind));
    }
    (word_eq(t), Next::Nothing)
}

/// A word that may hold `=` between parts (`host=10.0.0.1`).
fn word_eq(w: &str) -> String {
    if w.contains('=') {
        return w.split('=').map(word).collect::<Vec<_>>().join("=");
    }
    word(w)
}

/// One word, with trailing punctuation set aside when the whole does not match.
fn word(w: &str) -> String {
    if let Some(r) = classify(w) {
        return r;
    }
    let core = w.trim_end_matches(['.', ',', ':', '!', '?', '…', '*']);
    if core.len() != w.len()
        && !core.is_empty()
        && let Some(r) = classify(core)
    {
        return format!("{r}{}", &w[core.len()..]);
    }
    w.to_string()
}

/// A URL inside a token. The part before the scheme is processed as a word.
fn url_token(t: &str, p: usize) -> String {
    let start = t[..p]
        .char_indices()
        .rev()
        .find(|&(_, c)| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
        .map_or(0, |(i, c)| i + c.len_utf8());
    let (prefix, scheme) = (&t[..start], &t[start..p]);
    if let Some(pe) = prefix.strip_suffix('=')
        && secret_kind(pe).is_some()
    {
        return format!("{pe}={REDACTED}");
    }
    let prefix = if prefix.is_empty() {
        String::new()
    } else {
        word_eq(prefix)
    };
    if scheme.is_empty() || scheme.eq_ignore_ascii_case("file") {
        // A file URL holds a path, handled by the path rules and the word rules.
        return format!("{prefix}{}", word(&t[start..]));
    }
    let rest = &t[p + 3..];
    if rest.is_empty() {
        // Only the scheme (a redacted URL is split into pieces by its brackets).
        return format!("{prefix}{}", &t[start..]);
    }
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (auth, tail) = rest.split_at(auth_end);
    let (user, hostport) = match auth.rfind('@') {
        Some(a) => ("<user>@", &auth[a + 1..]),
        None => ("", auth),
    };
    let (host, port) = split_host_port(hostport);
    let public = PUBLIC_HOSTS.iter().any(|h| h.eq_ignore_ascii_case(host));
    let host_out = if public { host } else { "<host>" };
    let path_out = if public {
        let end = tail.find(['?', '#']).unwrap_or(tail.len());
        // A long path piece is still checked.
        word(&tail[..end])
    } else {
        String::new()
    };
    format!("{prefix}{scheme}://{user}{host_out}{port}{path_out}")
}

/// `host`, `host:port`, `[v6]`, `[v6]:port` -> (host, ":port" or "").
fn split_host_port(hp: &str) -> (&str, &str) {
    if hp.starts_with('[')
        && let Some(e) = hp.find(']')
    {
        let rest = &hp[e + 1..];
        let port = if is_port(rest.strip_prefix(':').unwrap_or("x")) {
            rest
        } else {
            ""
        };
        return (&hp[..e + 1], port);
    }
    match hp.rfind(':') {
        Some(c) if is_port(&hp[c + 1..]) => (&hp[..c], &hp[c..]),
        _ => (hp, ""),
    }
}

fn is_port(s: &str) -> bool {
    !s.is_empty() && s.len() <= 5 && s.bytes().all(|b| b.is_ascii_digit())
}

/// The replacement for a word, or `None` when no rule applies.
fn classify(w: &str) -> Option<String> {
    if is_fingerprint(w) {
        return Some(w.to_string());
    }
    // user[:password]@host[:port], also an e-mail address
    if let Some(a) = w.find('@') {
        let (u, h) = (&w[..a], &w[a + 1..]);
        let user_ok = !u.is_empty()
            && u.chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '+' | '%' | ':'));
        if user_ok && !h.is_empty() && !h.contains('@') {
            let hostpart = h.split(['/']).next().unwrap_or("");
            let (_, port) = split_host_port(hostpart);
            return Some(format!("<user>@<host>{port}"));
        }
    }
    if let Some(r) = ipv6(w) {
        return Some(r);
    }
    if let Some(r) = ipv4(w) {
        return Some(r);
    }
    if let Some(r) = fqdn(w) {
        return Some(r);
    }
    // OpenSSH bracketed non-default-port notation: `[host.example]:2222`, `[10.0.0.5]:2222`,
    // or `[user@host]`.
    if let Some(inner) = w.strip_prefix('[')
        && let Some(e) = inner.find(']')
    {
        let inside = &inner[..e];
        let tail = &inner[e + 1..];
        let tail_ok = tail.is_empty() || (tail.starts_with(':') && is_port(&tail[1..]));
        if tail_ok
            && !inside.is_empty()
            && let Some(r) = classify(inside)
        {
            return Some(format!("[{r}]{tail}"));
        }
    }
    long_token(w)
}

/// `SHA256:` and 43 base64 characters (the form OpenSSH prints), nothing else.
fn is_fingerprint(w: &str) -> bool {
    w.strip_prefix("SHA256:").is_some_and(|b| {
        b.len() == 43
            && b.bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'+' || c == b'/')
    })
}

fn ipv4(w: &str) -> Option<String> {
    let (addr, tail) = match w.find([':', '/']) {
        Some(p) => (&w[..p], &w[p..]),
        None => (w, ""),
    };
    addr.parse::<Ipv4Addr>().ok()?;
    let tail_ok = tail.is_empty()
        || (tail.starts_with(':') && is_port(&tail[1..]))
        || (tail.starts_with('/') && tail[1..].bytes().all(|b| b.is_ascii_digit()));
    if !tail_ok {
        return None;
    }
    Some(format!("<ip>{tail}"))
}

fn ipv6(w: &str) -> Option<String> {
    let (addr, tail) = if let Some(inner) = w.strip_prefix('[') {
        let e = inner.find(']')?;
        let tail = &inner[e + 1..];
        let keep = if tail.starts_with(':') && is_port(&tail[1..]) {
            tail
        } else if tail.is_empty() {
            ""
        } else {
            return None;
        };
        (&inner[..e], keep)
    } else {
        match w.find('/') {
            Some(p) if w[p + 1..].bytes().all(|b| b.is_ascii_digit()) => (&w[..p], &w[p..]),
            Some(_) => return None,
            None => (w, ""),
        }
    };
    let addr = addr.split('%').next().unwrap_or(addr);
    addr.parse::<Ipv6Addr>().ok()?;
    Some(format!("<ipv6>{tail}"))
}

fn fqdn(w: &str) -> Option<String> {
    let (host, port) = match w.rfind(':') {
        Some(c) if is_port(&w[c + 1..]) => (&w[..c], &w[c..]),
        _ => (w, ""),
    };
    let host = host.strip_suffix('.').unwrap_or(host);
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2 {
        return None;
    }
    let label_ok = |l: &&str| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    };
    if !labels.iter().all(label_ok) {
        return None;
    }
    let tld = labels.last()?;
    let is_host_tld = (2..=24).contains(&tld.len())
        && tld.bytes().all(|b| b.is_ascii_alphabetic())
        && !FILE_EXTENSIONS.iter().any(|e| e.eq_ignore_ascii_case(tld));
    is_host_tld.then(|| format!("<host>{port}"))
}

fn looks_secret(s: &str) -> bool {
    s.len() >= 32
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'_' | b'-'))
        && s.bytes().any(|b| b.is_ascii_digit())
        && s.bytes().any(|b| b.is_ascii_alphabetic())
}

fn long_token(w: &str) -> Option<String> {
    let path_like = w.starts_with(['/', '~', '%', '.']) || w.contains(['\\', ':']);
    if !path_like && looks_secret(w) {
        return Some(REDACTED.to_string());
    }
    if w.contains(['/', '\\', ':']) {
        let mut changed = false;
        let mut out = String::with_capacity(w.len());
        let mut start = 0;
        let bytes = w.as_bytes();
        let mut flush = |end: usize, out: &mut String, start: usize| {
            let seg = &w[start..end];
            if looks_secret(seg) && !is_fingerprint_tail(w, start) {
                out.push_str(REDACTED);
                changed = true;
            } else {
                out.push_str(seg);
            }
        };
        for (i, b) in bytes.iter().enumerate() {
            if matches!(b, b'/' | b'\\' | b':') {
                flush(i, &mut out, start);
                out.push(*b as char);
                start = i + 1;
            }
        }
        flush(w.len(), &mut out, start);
        return changed.then_some(out);
    }
    None
}

/// The piece after `SHA256:` in a fingerprint stays (it is only 43 characters, below the
/// threshold; this guards a future change of the threshold).
fn is_fingerprint_tail(w: &str, start: usize) -> bool {
    start >= 7 && w.get(start - 7..).is_some_and(is_fingerprint)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r() -> Redactor {
        Redactor::new(Context {
            user_names: vec!["alice".into(), "deploy-bot".into()],
            home_dirs: vec!["C:\\Users\\alice".into()],
            hosts: vec!["buildbox".into(), "db1.corp.example".into()],
            bookmark_titles: vec!["Acme Production".into(), "Home NAS".into()],
        })
    }

    fn clean(s: &str) -> String {
        r().line(s)
    }

    fn absent(out: &str, bad: &[&str]) {
        for b in bad {
            assert!(!out.contains(b), "{b:?} survived in {out:?}");
        }
    }

    #[test]
    fn ipv4_with_port_and_prefix() {
        let o = clean("connect to 192.168.1.20:22 failed, route 10.0.0.0/8 and 8.8.8.8.");
        absent(&o, &["192.168", "10.0.0", "8.8.8"]);
        assert!(o.contains("<ip>:22"));
        assert!(o.contains("<ip>/8"));
    }

    #[test]
    fn ipv6_every_shape() {
        let o = clean(
            "peer [2001:db8::1]:2222 and fe80::1%eth0 and ::1 and 2001:0db8:85a3:0000:0000:8a2e:0370:7334 and ::ffff:192.0.2.1",
        );
        absent(&o, &["2001", "fe80", "8a2e", "192.0.2.1", "::1"]);
        assert!(o.contains("<ipv6>:2222"));
    }

    #[test]
    fn hostnames_inside_urls_and_bare() {
        let o = clean(
            "fetch https://internal.corp.example:8443/api/v1?token=abc and ssh://git@gitlab.mycompany.com/team/repo.git",
        );
        absent(
            &o,
            &[
                "internal",
                "corp",
                "mycompany",
                "token=abc",
                "team/repo",
                "api/v1",
            ],
        );
        assert!(o.contains("https://<host>:8443"));
        assert!(o.contains("ssh://<user>@<host>"));
        let o = clean("could not resolve server.example.org and web01.lan:2200");
        absent(&o, &["server.example", "web01"]);
        assert!(o.contains("<host>:2200"));
    }

    #[test]
    fn url_user_info_is_dropped() {
        let o = clean("proxy http://bob:hunter2@proxy.example.net:3128/");
        absent(&o, &["bob", "hunter2", "proxy.example"]);
        assert!(o.contains("http://<user>@<host>:3128"));
    }

    #[test]
    fn update_host_is_kept_but_not_its_query() {
        let o = clean(
            "GET https://api.github.com/repos/nekoguntai-castle/nekoterm/releases/latest?access_token=ABCD",
        );
        assert!(
            o.contains("https://api.github.com/repos/nekoguntai-castle/nekoterm/releases/latest")
        );
        absent(&o, &["ABCD", "access_token"]);
    }

    #[test]
    fn user_at_host_and_port() {
        let o = clean("login carol@10.1.2.3:2222 and dave@files.example.com and erin@fileserver");
        absent(
            &o,
            &[
                "carol",
                "dave",
                "erin",
                "10.1.2",
                "fileserver",
                "files.example",
            ],
        );
        assert!(o.contains("<user>@<host>:2222"));
        let o = clean("scp git@github.com:owner/repo.git");
        absent(&o, &["owner/repo"]);
    }

    #[test]
    fn windows_paths_with_the_user_name() {
        let o = clean(
            r"could not read C:\Users\Bob\AppData\Roaming\nekoterm\db and D:/Users/bob/x and c:\users\Carol Smith\y",
        );
        absent(&o, &["Bob", "bob", "Carol"]);
        assert!(o.contains(r"%USERPROFILE%\AppData\Roaming\nekoterm\db"));
        assert!(o.contains("%USERPROFILE%/x"));
        // Debug output doubles the backslashes.
        let o = clean(r#"error: "C:\\Users\\Dora\\AppData""#);
        absent(&o, &["Dora"]);
        assert!(o.contains("%USERPROFILE%"));
    }

    #[test]
    fn known_home_with_spaces_is_replaced_whole() {
        let red = Redactor::new(Context {
            home_dirs: vec![r"C:\Users\Mary Jane".into()],
            ..Default::default()
        });
        let o = red.line(r"open C:\Users\Mary Jane\notes.txt now");
        absent(&o, &["Mary", "Jane"]);
        assert_eq!(o, r"open %USERPROFILE%\notes.txt now");
    }

    #[test]
    fn unix_and_wsl_home_paths() {
        let o = clean(
            "open /home/frank/.ssh/id_ed25519 and /Users/gina/Library and /root/x and /mnt/c/Users/hank/y and /var/home/ivy/z",
        );
        absent(&o, &["frank", "gina", "hank", "ivy"]);
        assert!(o.contains("~/.ssh/id_ed25519"));
        assert!(o.contains("~/x"));
        // Not a profile: other paths keep only the file name.
        let o = clean("see /usr/share/nekoterm and /etc/hosts and /rootfs/x");
        assert!(
            o.contains("<path>/nekoterm") && o.contains("<path>/hosts"),
            "{o}"
        );
        assert!(
            o.contains("<path>/x") && !o.contains("/usr") && !o.contains("rootfs"),
            "{o}"
        );
    }

    #[test]
    fn unc_paths_lose_server_and_share() {
        let o = clean(r"read \\fileserver01\finance$\2025\plan.xlsx and \\10.0.0.9\c$\x");
        absent(&o, &["fileserver01", "finance", "10.0.0.9", "c$"]);
        assert!(o.contains(r"\\<host>\<share>\2025\plan.xlsx"));
        // Device paths are not servers.
        let o = clean(r"pipe \\.\pipe\openssh-ssh-agent and \\?\C:\temp");
        assert!(o.contains(r"\\.\pipe\openssh-ssh-agent"));
        assert!(o.contains(r"\\?\C:\temp"));
    }

    #[test]
    fn secrets_by_keyword() {
        for (input, secret) in [
            ("password=hunter2 next", "hunter2"),
            ("password: correct horse battery staple", "horse"),
            ("passphrase = \"my long phrase\" ok", "long"),
            ("token=abcdef", "abcdef"),
            ("api_key: K9x8y7", "K9x8y7"),
            ("--password s3cr3t", "s3cr3t"),
            ("db_password=zzz", "zzz"),
            ("Authorization: Bearer abc.def.ghi", "abc.def"),
            (
                "curl -H 'Authorization: Basic dXNlcjpwYXNz'",
                "dXNlcjpwYXNz",
            ),
            ("secret:topsecretvalue", "topsecretvalue"),
            ("client_secret = Zm9vYmFy", "Zm9vYmFy"),
        ] {
            let o = clean(input);
            assert!(
                !o.contains(secret),
                "{secret:?} survived in {o:?} (from {input:?})"
            );
            assert!(o.contains(REDACTED), "{o:?}");
        }
        // Keywords without a value stay readable.
        let o = clean("the password was wrong; token expired");
        assert_eq!(o, "the password was wrong; token expired");
    }

    #[test]
    fn long_base64_and_hex_tokens() {
        let key = "AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl";
        let o = clean(&format!("ssh-ed25519 {key} comment"));
        absent(&o, &[key, "AAAAC3"]);
        let hex = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
        absent(&clean(&format!("sha {hex}")), &[hex]);
        let b64 = "dGhpcyBpcyBhIHNlY3JldCB0aGF0IGlzIGxvbmcgZW5vdWdoPT0=";
        absent(&clean(&format!("blob={b64}")), &[b64]);
        absent(&clean(&format!("x:{b64}")), &[b64]);
        // A base64 string with slashes and no path prefix.
        let slashy = "ab/cd+ef12/gh34+ij56/kl78+mn90/opqrstuv";
        absent(&clean(slashy), &[slashy]);
        // A long segment inside a path.
        let o = clean(&format!("/var/cache/{hex}/file"));
        absent(&o, &[hex]);
        assert!(o.contains("<path>/file"), "{o}");
    }

    #[test]
    fn private_key_lines_go() {
        let o = clean("-----BEGIN OPENSSH PRIVATE KEY-----");
        assert_eq!(o, REDACTED);
        assert_eq!(clean("-----END RSA PRIVATE KEY-----"), REDACTED);
    }

    #[test]
    fn fingerprint_is_kept_and_decided() {
        let fp = "SHA256:nThbg6kXUpJWGl7E1IGOCspRomTxdCARLviKw6E5SY8";
        assert_eq!(fp.len() - 7, 43);
        let o = clean(&format!("host key {fp} changed"));
        assert!(o.contains(fp), "{o}");
        // With trailing punctuation too.
        assert!(clean(&format!("saw {fp}.")).contains(fp));
        // But the same shape with other lengths is not a fingerprint.
        let long = "SHA256:nThbg6kXUpJWGl7E1IGOCspRomTxdCARLviKw6E5SY8AAAAAAAAAAAAAAAAAAAA";
        let o = clean(long);
        assert!(!o.contains("AAAAAAAA"), "{o}");
    }

    #[test]
    fn literals_known_to_the_machine_and_profile() {
        let o = clean(
            "Alice opened buildbox, then Acme Production and home nas; deploy-bot ran on DB1.corp.example",
        );
        absent(&o, &["Alice", "buildbox", "Acme", "deploy-bot", "DB1"]);
        assert!(o.contains("<bookmark>"));
        // A literal is replaced as a whole word only.
        let o = clean("alicetown is not the user, but alice is");
        assert!(o.contains("alicetown") && !o.contains("but alice"));
    }

    #[test]
    fn home_dir_literal_in_every_slash_style() {
        let o = clean(r"x C:\Users\alice\a C:/Users/alice/b C:\\Users\\alice\\c");
        absent(&o, &["alice"]);
        assert_eq!(o.matches("%USERPROFILE%").count(), 3);
        let red = Redactor::new(Context {
            home_dirs: vec!["/srv/people/zed".into()],
            ..Default::default()
        });
        assert_eq!(red.line("at /srv/people/zed/work"), "at ~/work");
    }

    #[test]
    fn placeholder_names_are_not_literals() {
        let red = Redactor::new(Context {
            user_names: vec!["user".into(), "host".into()],
            hosts: vec!["redacted".into()],
            ..Default::default()
        });
        assert_eq!(red.line("the user and the host"), "the user and the host");
    }

    #[test]
    fn ordinary_text_is_left_alone() {
        for s in [
            "nekoterm: update: check started (automatic)",
            "nekoterm: update: found 0.1.0-rc.3 (announced: true, installer: true)",
            "nekoterm: window backdrop set, but it may not be visible",
            "main.rs:145 nekoterm.exe lib.so NekoTerm.app 0.1.0 10:42:17",
            "nekoterm: could not open a window: no adapter",
        ] {
            assert_eq!(clean(s), s);
        }
    }

    #[test]
    fn control_characters_and_length() {
        let o = clean("a\u{1b}[31mred\u{7}\tb");
        assert!(!o.chars().any(|c| c.is_control()));
        let o = clean(&"x ".repeat(1000));
        assert!(o.chars().count() <= MAX_LINE_CHARS + 1);
    }

    #[test]
    fn redaction_is_idempotent() {
        for s in [
            "login carol@10.1.2.3:2222 token=abc C:\\Users\\Bob\\x \\\\srv\\share\\f https://h.example.com/p?q=1",
            "password: a b c",
            "[2001:db8::1]:22 fe80::1",
        ] {
            let once = clean(s);
            assert_eq!(clean(&once), once, "from {s:?}");
        }
    }

    #[test]
    fn hostile_inputs_do_not_panic() {
        for s in [
            "",
            "@",
            "://",
            "a://",
            "[",
            "[]",
            "[::",
            "\\\\",
            "\\\\\\\\\\",
            "C:",
            "C:\\Users",
            "C:\\Users\\",
            "/home/",
            "/root",
            "=",
            "==",
            "password=",
            "password",
            "token: ",
            "ünïcödé üser@höst.example.com 日本語 /home/ユーザー/x",
            "::::::",
            "1.2.3.4.5",
            "999.999.999.999",
            "http://[::1",
            "http://@",
            "Bearer",
            "\"password=\"",
        ] {
            let _ = clean(s);
        }
        let big = "a:".repeat(5000);
        let _ = clean(&big);
    }

    #[test]
    fn non_ascii_user_path_names_go() {
        let o = clean("/home/ユーザー/x and C:\\Users\\Zoë\\y");
        absent(&o, &["ユーザー", "Zoë"]);
    }

    #[test]
    fn any_dotted_name_with_an_alphabetic_last_label_is_a_host() {
        for h in [
            "db01.prod.acme",
            "x.eu",
            "x.ai",
            "files.corp.example",
            "nas.fritz.box",
            "git.company",
            "a.b.museum",
            "mail.example.technology",
        ] {
            let o = clean(&format!("connecting to {h} now"));
            assert!(!o.contains(h), "{h} survived in {o:?}");
            assert!(o.contains("<host>"), "{o:?}");
            let o = clean(&format!("connecting to {h}:2222."));
            assert!(!o.contains(h) && o.contains("<host>:2222"), "{o:?}");
        }
    }

    #[test]
    fn file_names_and_versions_are_not_hosts() {
        for s in [
            "main.rs:145",
            "nekoterm.exe",
            "nekoterm.log",
            "settings.json and Cargo.toml",
            "icon.png, shell32.dll, libfoo.so, nekoterm.db, notes.txt, README.md",
            "NekoTerm.app 0.1.0 v1.2.3 0.1.0-rc.3 1.2.3-beta.4 10:42:17",
            "e.g. this, i.e. that, etc.",
            "a.b",
        ] {
            assert_eq!(clean(s), s);
        }
    }

    #[test]
    fn absolute_paths_outside_the_profile_keep_only_the_file_name() {
        let o = clean(r"storage unavailable: D:\clients\acme\data\nekoterm.db (locked)");
        absent(&o, &["clients", "acme", r"D:\"]);
        assert!(o.contains(r"<path>\nekoterm.db"), "{o:?}");
        let o = clean("open /srv/customers/acme/data/app.sqlite failed; see /var/log/x.log.");
        absent(&o, &["customers", "acme", "/srv", "/var/log"]);
        assert!(o.contains("<path>/app.sqlite") && o.contains("<path>/x.log."));
        // Forward slashes on a drive, doubled backslashes (Debug), quotes with spaces.
        let o = clean(r#"a E:/work/secret client/f.txt b "F:\\big co\\sub\\g.bin" c"#);
        absent(&o, &["work", "secret", "client", "big co", "sub"]);
        assert!(
            o.contains("<path>/f.txt") && o.contains(r"<path>\\g.bin"),
            "{o:?}"
        );
        // A path with spaces and no quotes: the directory words do not leak.
        let o = clean(r"read D:\clients\acme corp\data\f.db now");
        absent(&o, &["clients", "acme", "corp", "data"]);
        // Already rewritten paths stay as they are, and so do single names and switches.
        let o =
            clean(r"C:\Users\Bob\AppData\x.db and /home/u1/y and dir /s /b and /tmp and C:\temp");
        assert!(
            o.contains(r"%USERPROFILE%\AppData\x.db") && o.contains("~/y"),
            "{o:?}"
        );
        assert!(
            o.contains("/s /b") && o.contains("/tmp") && o.contains(r"C:\temp"),
            "{o:?}"
        );
        // URLs keep their shape and a second pass changes nothing.
        let o = clean("see https://api.github.com/repos/o/r/releases/latest");
        assert!(o.contains("/repos/o/r/releases/latest"), "{o:?}");
        assert_eq!(clean(&clean(r"D:\a\b\c.txt")), clean(r"D:\a\b\c.txt"));
    }

    #[test]
    fn short_machine_names_go_in_user_host_and_path_forms() {
        let red = Redactor::new(Context {
            user_names: vec!["al".into(), "x".into()],
            hosts: vec!["pc".into()],
            ..Default::default()
        });
        for (input, bad) in [
            (r"read proj\al\notes.txt", r"\al\"),
            ("see ../pc/share/y", "/pc/"),
            ("copy ~/pc/share/y", "/pc/"),
            ("login al@build failed", "al@"),
            ("login bob@pc failed", "@pc"),
            (r"share \\pc\data", "pc"),
        ] {
            let o = red.line(input);
            assert!(
                !o.contains(bad),
                "{bad:?} survived in {o:?} (from {input:?})"
            );
        }
        // A short name inside ordinary words and text stays.
        assert_eq!(red.line("alpha pc-less al x ax"), "alpha pc-less al x ax");
        // Placeholders are not mangled by a second pass.
        let once = red.line("al@pc and /pc/al/z");
        assert_eq!(red.line(&once), once);
    }

    #[test]
    fn multibyte_char_before_url_does_not_panic() {
        let red = Redactor::new(Context::default());
        for s in [
            "—https://secret.example.com/path",
            "→ssh://alice@prod.internal:2222",
            "接続先https://corp.example/api",
            "日://x",
        ] {
            let out = red.line(s);
            assert!(!out.contains("secret.example.com"), "{out:?}");
            assert!(!out.contains("prod.internal"), "{out:?}");
            assert!(!out.contains("corp.example"), "{out:?}");
        }
    }

    #[test]
    fn redacts_bracketed_hosts_userinfo_password_proxy_auth_and_set_cookie() {
        let red = Redactor::new(Context::default());
        let b = red.line("known_hosts [prod.corp.internal]:2222 and [10.0.0.5]:2222");
        assert!(
            !b.contains("prod.corp.internal") && !b.contains("10.0.0.5"),
            "{b:?}"
        );
        let u = red.line("connect alice:hunter2@db.example.com:5432");
        assert!(
            !u.contains("alice") && !u.contains("hunter2") && !u.contains("db.example.com"),
            "{u:?}"
        );
        let pa = red.line("Proxy-Authorization: Basic dXNlcjpwYXNz");
        assert!(!pa.contains("dXNlcjpwYXNz"), "{pa:?}");
        let sc = red.line("Set-Cookie: session=abc123; HttpOnly");
        assert!(!sc.contains("abc123"), "{sc:?}");
        let bas = red.line("auth Basic dXNlcjpwYXNz ok");
        assert!(!bas.contains("dXNlcjpwYXNz"), "{bas:?}");
    }
}

/// Kani proofs (`cargo kani -p nekoterm-report`, nightly CI job `kani`; see specs/README.md).
#[cfg(kani)]
mod proofs {
    use super::*;

    /// `is_port` is true exactly for 1 to 5 ASCII digits.
    #[kani::proof]
    #[kani::unwind(8)]
    fn is_port_means_one_to_five_digits() {
        let raw: [u8; 7] = kani::any();
        kani::assume(raw.iter().all(|b| b.is_ascii()));
        let n: usize = kani::any();
        kani::assume(n <= 7);
        let s = std::str::from_utf8(&raw[..n]).unwrap_or_default();
        let digits = (1..=5).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit());
        assert_eq!(is_port(s), digits);
    }
}
