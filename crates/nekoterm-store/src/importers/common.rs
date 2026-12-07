//! Shared helpers, bounds, sanitisation and deterministic IDs for competitor importers.

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;

use serde_json::Map;
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};
use crate::theme::{Appearance, Color, Theme};
use crate::util::is_unsafe_id_char;

/// Maximum size of a competitor export or theme file read from disk (16 MiB).
pub const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum number of bookmarks accepted from one competitor import.
pub const MAX_BOOKMARKS: usize = 5_000;
/// Maximum number of groups accepted from one competitor import.
pub const MAX_GROUPS: usize = 1_000;
/// Maximum number of themes accepted from one competitor import.
pub const MAX_THEMES: usize = 500;
/// Maximum nesting depth for folder trees and YAML documents.
pub const MAX_DEPTH: usize = 32;
/// Maximum length (in Unicode scalar values) of an imported string field.
pub const MAX_FIELD_LEN: usize = 4_096;

/// Read a regular file up to `max_bytes` bytes using `.take(max_bytes + 1)`.
pub fn read_bounded_file(path: &Path, max_bytes: u64) -> Result<Vec<u8>> {
    let file = std::fs::File::open(path).map_err(|e| Error::io(path, e))?;
    let meta = file.metadata().map_err(|e| Error::io(path, e))?;
    if !meta.is_file() {
        return Err(Error::Invalid(format!(
            "{}: not a regular file",
            path.display()
        )));
    }
    if meta.len() > max_bytes {
        return Err(Error::Invalid(format!(
            "{}: file exceeds {} bytes",
            path.display(),
            max_bytes
        )));
    }
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(1024 * 1024));
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| Error::io(path, e))?;
    if bytes.len() as u64 > max_bytes {
        return Err(Error::Invalid(format!(
            "{}: file exceeds {} bytes",
            path.display(),
            max_bytes
        )));
    }
    Ok(bytes)
}

/// Deterministic ID (`imp-<fmt>-<sha256_hex32>`), guaranteed valid per [`crate::util::valid_id`]
/// and never starting with `builtin:`.
pub fn deterministic_id(fmt: &str, kind: &str, natural_key: &str) -> String {
    let mut h = Sha256::new();
    h.update(fmt.as_bytes());
    h.update(b"\0");
    h.update(kind.as_bytes());
    h.update(b"\0");
    h.update(natural_key.as_bytes());
    let digest = h.finalize();
    let mut out = String::with_capacity(4 + fmt.len() + 1 + 32);
    out.push_str("imp-");
    out.push_str(fmt);
    out.push('-');
    for b in &digest[..16] {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Deterministic ID minter with intra-file duplicate ordinal disambiguation so `exchange::apply`'s
/// `seen_bookmark_ids` never silently drops a second entry that happens to share a natural key.
pub struct IdMint {
    fmt: &'static str,
    seen: HashMap<(String, String), usize>,
}

impl IdMint {
    pub fn new(fmt: &'static str) -> Self {
        Self {
            fmt,
            seen: HashMap::new(),
        }
    }

    pub fn mint(&mut self, kind: &str, natural_key: &str) -> String {
        let entry = self
            .seen
            .entry((kind.to_string(), natural_key.to_string()))
            .or_insert(0);
        let ordinal = *entry;
        *entry += 1;
        if ordinal == 0 {
            deterministic_id(self.fmt, kind, natural_key)
        } else {
            deterministic_id(self.fmt, kind, &format!("{natural_key}\0#{ordinal}"))
        }
    }
}

/// Windows-1252 code points for 0x80..=0x9F (all other bytes 0x00..=0xFF match Latin-1 / Unicode).
const CP1252_80_9F: [char; 32] = [
    '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}', '\u{017D}', '\u{008F}',
    '\u{0090}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
];

/// Decode text from UTF-16LE/BE (with BOM), UTF-8 (with optional BOM), or CP1252/Latin-1 fallback.
pub fn decode_text(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let units = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c));
        return char::decode_utf16(units)
            .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect();
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let units = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_be_bytes(c));
        return char::decode_utf16(units)
            .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect();
    }
    let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    if let Ok(s) = std::str::from_utf8(body) {
        return s.to_string();
    }
    body.iter()
        .map(|&b| {
            if (0x80..=0x9F).contains(&b) {
                CP1252_80_9F[(b - 0x80) as usize]
            } else {
                char::from(b)
            }
        })
        .collect()
}

/// Strip JSONC comments (`// ...`, `/* ... */`) and trailing commas before `]` / `}`,
/// preserving string literals verbatim.
pub fn strip_jsonc(input: &str) -> String {
    // Pass 1: remove line and block comments while preserving string literals and newlines.
    let bytes = input.as_bytes();
    let mut no_comments = String::with_capacity(input.len());
    let mut i = 0;
    let mut in_str = false;
    while i < bytes.len() {
        if in_str {
            let b = bytes[i];
            if b == b'\\' && i + 1 < bytes.len() {
                // Copy the escape sequence intact (ASCII backslash + next UTF-8 char).
                no_comments.push('\\');
                let rest = &input[i + 1..];
                if let Some(ch) = rest.chars().next() {
                    no_comments.push(ch);
                    i += 1 + ch.len_utf8();
                } else {
                    i += 1;
                }
                continue;
            }
            if b == b'"' {
                in_str = false;
                no_comments.push('"');
                i += 1;
                continue;
            }
            let ch = input[i..].chars().next().unwrap_or('\0');
            no_comments.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if bytes[i] == b'"' {
            in_str = true;
            no_comments.push('"');
            i += 1;
            continue;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    no_comments.push('\n');
                }
                i += 1;
            }
            if i + 1 < bytes.len() {
                i += 2;
            } else {
                i = bytes.len();
            }
            continue;
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        no_comments.push(ch);
        i += ch.len_utf8();
    }

    // Pass 2: remove trailing commas before `]` or `}` outside string literals.
    let b2 = no_comments.as_bytes();
    let mut out = String::with_capacity(no_comments.len());
    let mut j = 0;
    let mut in_str2 = false;
    while j < b2.len() {
        if in_str2 {
            if b2[j] == b'\\' && j + 1 < b2.len() {
                out.push('\\');
                if let Some(ch) = no_comments[j + 1..].chars().next() {
                    out.push(ch);
                    j += 1 + ch.len_utf8();
                } else {
                    j += 1;
                }
                continue;
            }
            if b2[j] == b'"' {
                in_str2 = false;
                out.push('"');
                j += 1;
                continue;
            }
            let ch = no_comments[j..].chars().next().unwrap_or('\0');
            out.push(ch);
            j += ch.len_utf8();
            continue;
        }
        if b2[j] == b'"' {
            in_str2 = true;
            out.push('"');
            j += 1;
            continue;
        }
        if b2[j] == b',' {
            let mut k = j + 1;
            while k < b2.len() && b2[k].is_ascii_whitespace() {
                k += 1;
            }
            if k < b2.len() && (b2[k] == b']' || b2[k] == b'}') {
                j += 1;
                continue;
            }
        }
        let ch = no_comments[j..].chars().next().unwrap_or('\0');
        out.push(ch);
        j += ch.len_utf8();
    }
    out
}

/// Sanitize an untrusted single-line field (title, group name, username, theme name, path):
/// strips C0 controls, DEL, and all [`is_unsafe_id_char`] characters (bidi, zero-width, BOM,
/// Unicode format/tag chars), turns tabs into spaces, trims and caps at `max_len` chars.
pub fn sanitize_line(s: &str, max_len: usize) -> String {
    let limit = max_len.min(MAX_FIELD_LEN);
    let mut out = String::with_capacity(s.len().min(limit));
    let mut count = 0;
    for c in s.chars() {
        if count >= limit {
            break;
        }
        if c == '\t' {
            out.push(' ');
            count += 1;
            continue;
        }
        if (c as u32) < 0x20 || c as u32 == 0x7f || is_unsafe_id_char(c) {
            continue;
        }
        out.push(c);
        count += 1;
    }
    out.trim().to_string()
}

/// Sanitize an optional single-line field; returns `None` when empty after sanitisation.
pub fn sanitize_optional_line(s: &str, max_len: usize) -> Option<String> {
    let clean = sanitize_line(s, max_len);
    if clean.is_empty() {
        None
    } else {
        Some(clean)
    }
}

/// Strip an optional leading URI scheme (`ssh://`, `socks5://`, `http://`, etc.) when valid ASCII.
fn strip_uri_scheme(s: &str) -> &str {
    if let Some(pos) = s.find("://") {
        let scheme = &s[..pos];
        if !scheme.is_empty()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        {
            return &s[pos + 3..];
        }
    }
    s
}

/// Sanitize a host field: strip an optional URI scheme, split at the last `@` to separate
/// userinfo from host, discard any `:password` portion (even when the password contains `/`
/// or spaces), remove whitespace and unsafe/control characters, and cap length.
/// Returns `(host, extracted_user, dropped_secret)`.
pub fn sanitize_host_and_user(raw: &str) -> (String, Option<String>, bool) {
    let trimmed = raw.trim();
    let without_scheme = strip_uri_scheme(trimmed);
    let (user, host_part, dropped) = match without_scheme.rfind('@') {
        Some(at) => {
            let userinfo = &without_scheme[..at];
            let host_tail = &without_scheme[at + 1..];
            match userinfo.split_once(':') {
                Some((u, _pw)) => (sanitize_optional_line(u, 256), host_tail, true),
                None => (sanitize_optional_line(userinfo, 256), host_tail, false),
            }
        }
        None => (None, without_scheme, false),
    };
    let clean_host = sanitize_line(host_part, MAX_FIELD_LEN);
    let host: String = clean_host
        .chars()
        .filter(|c| !c.is_whitespace())
        .take(MAX_FIELD_LEN)
        .collect();
    (host, user, dropped)
}

/// Sanitize a proxy host field (`ProxyHost`, `socksProxyHost`, `proxyIp`, ...), stripping any
/// embedded `user:password@` credentials. Returns `(host, extracted_user, dropped_secret)`.
pub fn sanitize_proxy_host(raw: &str) -> (Option<String>, Option<String>, bool) {
    let (host, user, dropped) = sanitize_host_and_user(raw);
    let host = if host.is_empty() { None } else { Some(host) };
    (host, user, dropped)
}

/// Sanitize an SSH private key path. Rejects inline PEM key material (`-----BEGIN ...`)
/// so private keys are never stored in `key_path`. Returns `(key_path, dropped_secret)`.
pub fn sanitize_key_path(raw: &str) -> (Option<String>, bool) {
    if raw.to_ascii_uppercase().contains("-----BEGIN ") {
        return (None, true);
    }
    (sanitize_optional_line(raw, MAX_FIELD_LEN), false)
}

/// Parse a port number from a string, returning `None` if 0 or invalid.
pub fn parse_port(s: &str) -> Option<u16> {
    let p: u16 = s.trim().parse().ok()?;
    (p > 0).then_some(p)
}

/// True when a port-forward bind address exposes the port beyond loopback.
pub fn is_non_loopback_bind(host: &str) -> bool {
    let h = host.trim();
    if h.is_empty() {
        return false;
    }
    !(h == "127.0.0.1" || h.eq_ignore_ascii_case("localhost") || h == "::1" || h == "[::1]")
}

/// Parse flexible CSS/hex colour strings (`#rrggbb`, `#rgb`, `#rrggbbaa`, `rgb(r,g,b)`, `rgba(...)`).
pub fn parse_color_flexible(s: &str) -> Option<Color> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if let Ok(c) = Color::parse(t) {
        return Some(c);
    }
    let hex = t.trim_start_matches('#');
    if hex.len() == 8 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
        let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
        let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
        return Some(Color::new(r, g, b));
    }
    let lower = t.to_ascii_lowercase();
    let inner = lower
        .strip_prefix("rgba(")
        .or_else(|| lower.strip_prefix("rgb("))
        .and_then(|rest| rest.strip_suffix(')'))?;
    let parts: Vec<&str> = inner.split(',').collect();
    if parts.len() == 3 || parts.len() == 4 {
        let r: u8 = parts[0].trim().parse().ok()?;
        let g: u8 = parts[1].trim().parse().ok()?;
        let b: u8 = parts[2].trim().parse().ok()?;
        return Some(Color::new(r, g, b));
    }
    None
}

/// Construct a [`Theme`] with sensible defaults for optional cursor/selection colours and appearance.
#[allow(clippy::too_many_arguments)]
pub fn build_theme(
    id: String,
    name: String,
    source: String,
    foreground: Color,
    background: Color,
    cursor: Option<Color>,
    cursor_text: Option<Color>,
    selection_bg: Option<Color>,
    selection_fg: Option<Color>,
    ansi: [Color; 16],
) -> Theme {
    let appearance = if background.luma() < 0.5 {
        Appearance::Dark
    } else {
        Appearance::Light
    };
    Theme {
        id,
        name,
        author: None,
        source: Some(source),
        appearance,
        foreground,
        background,
        cursor: cursor.unwrap_or(foreground),
        cursor_text,
        selection_bg: selection_bg.unwrap_or_else(|| background.mix(foreground, 0.25)),
        selection_fg,
        ansi,
        ui: None,
        extra: Map::new(),
    }
}

/// Split a command line into `(program, args)`, respecting single and double quotes while keeping
/// Windows backslashes in paths intact (`\"` inside double quotes unescapes to `"`).
pub fn split_commandline(cmd: &str) -> Option<(String, Vec<String>)> {
    let clean = sanitize_line(cmd, MAX_FIELD_LEN);
    if clean.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = clean.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some('"') => {
                if c == '\\' && chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else if c == '"' {
                    quote = None;
                } else {
                    cur.push(c);
                }
            }
            Some('\'') => {
                if c == '\'' {
                    quote = None;
                } else {
                    cur.push(c);
                }
            }
            None => match c {
                '"' | '\'' => {
                    quote = Some(c);
                    in_token = true;
                }
                c if c.is_whitespace() => {
                    if in_token {
                        parts.push(std::mem::take(&mut cur));
                        in_token = false;
                    }
                }
                _ => {
                    cur.push(c);
                    in_token = true;
                }
            },
            Some(_) => unreachable!(),
        }
    }
    if in_token {
        parts.push(cur);
    }
    if parts.is_empty() {
        return None;
    }
    let prog = parts.remove(0);
    if prog.is_empty() {
        return None;
    }
    Some((prog, parts))
}

/// Emit a single count-only warning for dropped secrets (NEVER includes any secret value).
pub fn warn_dropped_secrets(warnings: &mut Vec<String>, count: usize, format_label: &str) {
    if count > 0 {
        warnings.push(format!(
            "{count} saved password(s) or embedded credential(s) in the {format_label} file were skipped and not imported; enter them again in NekoTerm"
        ));
    }
}
