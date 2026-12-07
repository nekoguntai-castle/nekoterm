//! PuTTY session importer (`.reg` v5 / REGEDIT4 exports and shared Windows Registry mapper).

use std::collections::{BTreeMap, HashMap};

use serde_json::Value;

use crate::error::{Error, Result};
use crate::exchange::ExportDoc;
use crate::importers::common::{self, IdMint, MAX_BOOKMARKS, MAX_FIELD_LEN, MAX_THEMES};
use crate::importers::{CompetitorFormat, ParsedImport};
use crate::model::{
    Bookmark, Extra, Group, PortForward, Proxy, SerialFlow, SerialParity, SerialSession, Session,
    SshSession, TelnetLogin, TelnetSession, X11Mode,
};
use crate::theme::{Color, Theme};

/// Raw PuTTY session record collected either from a `.reg` file or from the Windows Registry.
#[derive(Debug, Default)]
pub(crate) struct PuttySessionRecord {
    /// Raw subkey name (percent-encoded in PuTTY).
    pub raw_name: String,
    /// Lower-cased value name -> string value (never stores `proxypassword`).
    pub strings: HashMap<String, String>,
    /// Lower-cased value name -> DWORD value.
    pub dwords: HashMap<String, u32>,
    /// Whether a non-empty `ProxyPassword` value was seen (value itself is never retained).
    pub has_proxy_password: bool,
}

impl PuttySessionRecord {
    fn str_val(&self, key: &str) -> Option<&str> {
        self.strings.get(key).map(String::as_str)
    }

    fn dword_val(&self, key: &str) -> Option<u32> {
        self.dwords.get(key).copied()
    }
}

/// PuTTY factory default RGB values for Colour0..Colour21.
const PUTTY_DEFAULT_COLOURS: [(u8, u8, u8); 22] = [
    (187, 187, 187), // 0: Default Foreground
    (255, 255, 255), // 1: Default Bold Foreground
    (0, 0, 0),       // 2: Default Background
    (85, 85, 85),    // 3: Default Bold Background
    (0, 0, 0),       // 4: Cursor Text
    (0, 255, 0),     // 5: Cursor Colour
    (0, 0, 0),       // 6: ANSI Black
    (85, 85, 85),    // 7: ANSI Black Bold
    (187, 0, 0),     // 8: ANSI Red
    (255, 85, 85),   // 9: ANSI Red Bold
    (0, 187, 0),     // 10: ANSI Green
    (85, 255, 85),   // 11: ANSI Green Bold
    (187, 187, 0),   // 12: ANSI Yellow
    (255, 255, 85),  // 13: ANSI Yellow Bold
    (0, 0, 187),     // 14: ANSI Blue
    (85, 85, 255),   // 15: ANSI Blue Bold
    (187, 0, 187),   // 16: ANSI Magenta
    (255, 85, 255),  // 17: ANSI Magenta Bold
    (0, 187, 187),   // 18: ANSI Cyan
    (85, 255, 255),  // 19: ANSI Cyan Bold
    (187, 187, 187), // 20: ANSI White
    (255, 255, 255), // 21: ANSI White Bold
];

/// Parse a PuTTY `.reg` file (Registry Editor v5 UTF-16LE/UTF-8 or REGEDIT4).
pub fn parse_reg(text: &str) -> Result<ParsedImport> {
    let (is_v5, records) = parse_reg_records(text)?;
    let _ = is_v5;
    map_records(CompetitorFormat::PuttyReg, records)
}

/// Extract custom non-default themes from a PuTTY `.reg` file, including standalone colour-scheme
/// `.reg` files whose session is `"Default Settings"` or has no `HostName`/`Protocol`.
pub fn parse_reg_themes(text: &str) -> Result<Vec<Theme>> {
    let (_is_v5, records) =
        parse_reg_records(text).map_err(|e| Error::ThemeParse(e.to_string()))?;
    let mut seen: HashMap<[Color; 20], ()> = HashMap::new();
    let mut themes = Vec::new();
    for rec in records {
        if themes.len() >= MAX_THEMES {
            break;
        }
        let decoded = percent_decode_name(&rec.raw_name);
        let title = common::sanitize_line(&decoded, 256);
        let title = if title.is_empty() {
            "PuTTY Theme".to_string()
        } else {
            title
        };
        if let Some((palette_key, theme)) = extract_putty_theme(&title, &rec) {
            if seen.insert(palette_key, ()).is_none() {
                themes.push(theme);
            }
        }
    }
    if themes.is_empty() {
        return Err(Error::ThemeParse(
            "no custom PuTTY colour schemes found in this registry file".into(),
        ));
    }
    Ok(themes)
}

/// True if `text` looks like a Windows `.reg` export containing PuTTY sessions.
pub fn looks_like_putty_reg(text: &str) -> bool {
    let trimmed = text.trim_start_matches('\u{feff}').trim_start();
    let first_line = trimmed.lines().next().unwrap_or("").trim();
    let has_header = first_line.eq_ignore_ascii_case("Windows Registry Editor Version 5.00")
        || first_line.eq_ignore_ascii_case("REGEDIT4");
    if !has_header {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    lower.contains("\\simontatham\\putty\\sessions")
}

fn parse_reg_records(text: &str) -> Result<(bool, Vec<PuttySessionRecord>)> {
    let clean = text.strip_prefix('\u{feff}').unwrap_or(text);
    // Join backslash line continuations (used for `hex:` / `hex(2):` values).
    let mut logical_lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut continuing = false;
    for raw in clean.lines() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if continuing {
            let trimmed = line.trim_start();
            if let Some(prefix) = trimmed.strip_suffix('\\') {
                current.push_str(prefix);
            } else {
                current.push_str(trimmed);
                logical_lines.push(std::mem::take(&mut current));
                continuing = false;
            }
            continue;
        }
        // Only treat trailing `\` as continuation on value lines (never inside `[...]` headers).
        let trimmed_end = line.trim_end();
        if !trimmed_end.starts_with('[')
            && !trimmed_end.starts_with(';')
            && trimmed_end.ends_with('\\')
            && trimmed_end.to_ascii_lowercase().contains("=hex")
        {
            current.push_str(&trimmed_end[..trimmed_end.len() - 1]);
            continuing = true;
        } else {
            logical_lines.push(line.to_string());
        }
    }
    if continuing && !current.is_empty() {
        logical_lines.push(current);
    }

    let first_non_empty = logical_lines
        .iter()
        .map(|l| l.trim())
        .find(|l| !l.is_empty() && !l.starts_with(';'))
        .unwrap_or("");
    let is_v5 = if first_non_empty.eq_ignore_ascii_case("Windows Registry Editor Version 5.00") {
        true
    } else if first_non_empty.eq_ignore_ascii_case("REGEDIT4") {
        false
    } else {
        return Err(Error::BadExport(
            "not a Windows Registry (.reg) file".into(),
        ));
    };

    let mut records: Vec<PuttySessionRecord> = Vec::new();
    let mut active_idx: Option<usize> = None;

    for raw in &logical_lines {
        let line = raw.trim();
        if line.is_empty() || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let inner = &line[1..line.len() - 1];
            if inner.starts_with('-') {
                // Deletion section.
                active_idx = None;
                continue;
            }
            if let Some(session_name) = extract_putty_session_subkey(inner) {
                if records.len() < MAX_BOOKMARKS {
                    records.push(PuttySessionRecord {
                        raw_name: session_name.to_string(),
                        strings: HashMap::new(),
                        dwords: HashMap::new(),
                        has_proxy_password: false,
                    });
                    active_idx = Some(records.len() - 1);
                } else {
                    active_idx = None;
                }
            } else {
                active_idx = None;
            }
            continue;
        }
        let Some(idx) = active_idx else {
            continue;
        };
        let Some((key, val_raw)) = parse_reg_kv(line) else {
            continue;
        };
        let key_lower = key.to_ascii_lowercase();
        let val = val_raw.trim();
        if val.starts_with('"') && val.ends_with('"') && val.len() >= 2 {
            let s = unescape_reg_string(&val[1..val.len() - 1]);
            if key_lower == "proxypassword" {
                if !s.trim().is_empty() {
                    records[idx].has_proxy_password = true;
                }
            } else {
                records[idx].strings.insert(key_lower, s);
            }
        } else if let Some(hex) = val
            .strip_prefix("dword:")
            .or_else(|| val.strip_prefix("DWORD:"))
        {
            if let Ok(n) = u32::from_str_radix(hex.trim(), 16) {
                records[idx].dwords.insert(key_lower, n);
            }
        } else if let Some(hex_body) = val
            .strip_prefix("hex(2):")
            .or_else(|| val.strip_prefix("HEX(2):"))
            .or_else(|| val.strip_prefix("hex(1):"))
            .or_else(|| val.strip_prefix("HEX(1):"))
        {
            if let Some(s) = decode_reg_hex_string(hex_body, is_v5) {
                if key_lower == "proxypassword" {
                    if !s.trim().is_empty() {
                        records[idx].has_proxy_password = true;
                    }
                } else {
                    records[idx].strings.insert(key_lower, s);
                }
            }
        }
    }

    Ok((is_v5, records))
}

fn extract_putty_session_subkey(path: &str) -> Option<&str> {
    let lower = path.to_ascii_lowercase();
    let needle = "\\simontatham\\putty\\sessions\\";
    let pos = lower.find(needle)?;
    let rest = &path[pos + needle.len()..];
    if rest.is_empty() || rest.contains('\\') {
        return None;
    }
    Some(rest)
}

fn parse_reg_kv(line: &str) -> Option<(String, &str)> {
    if !line.starts_with('"') {
        return None;
    }
    let bytes = line.as_bytes();
    let mut i = 1;
    let mut key = String::new();
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let ch = line[i + 1..].chars().next()?;
            key.push(ch);
            i += 1 + ch.len_utf8();
            continue;
        }
        if bytes[i] == b'"' {
            let rest = line[i + 1..].trim_start();
            let val = rest.strip_prefix('=')?;
            return Some((key, val));
        }
        let ch = line[i..].chars().next()?;
        key.push(ch);
        i += ch.len_utf8();
    }
    None
}

fn unescape_reg_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn decode_reg_hex_string(hex_body: &str, is_v5: bool) -> Option<String> {
    let mut bytes = Vec::new();
    for part in hex_body.split(',') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        bytes.push(u8::from_str_radix(p, 16).ok()?);
    }
    if is_v5 {
        let mut units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        while units.last() == Some(&0) {
            units.pop();
        }
        Some(
            char::decode_utf16(units)
                .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
                .collect(),
        )
    } else {
        while bytes.last() == Some(&0) {
            bytes.pop();
        }
        Some(common::decode_text(&bytes))
    }
}

/// Percent-decode a PuTTY session subkey name (e.g. `My%20Server` -> `My Server`).
pub(crate) fn percent_decode_name(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    common::decode_text(&out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Shared mapper from [`PuttySessionRecord`]s (from `.reg` or live Windows Registry) into a [`ParsedImport`].
pub(crate) fn map_records(
    format: CompetitorFormat,
    records: Vec<PuttySessionRecord>,
) -> Result<ParsedImport> {
    let mut doc = ExportDoc::empty();
    let mut warnings: Vec<String> = Vec::new();
    let mut dropped_secrets: usize = 0;
    let mut unsupported_protos: BTreeMap<String, usize> = BTreeMap::new();
    let mut id_mint = IdMint::new("putty");
    let group_id = common::deterministic_id("putty", "group", "PuTTY");
    let mut theme_keys: HashMap<[Color; 20], String> = HashMap::new();

    for rec in records.into_iter().take(MAX_BOOKMARKS) {
        let decoded_name = percent_decode_name(&rec.raw_name);
        let title = common::sanitize_line(&decoded_name, 256);
        let raw_host = rec.str_val("hostname").unwrap_or("");
        if title.eq_ignore_ascii_case("Default Settings") && raw_host.trim().is_empty() {
            continue;
        }
        let title = if title.is_empty() {
            "PuTTY Session".to_string()
        } else {
            title
        };

        // Always account for ProxyPassword even if proxy or protocol is skipped.
        if rec.has_proxy_password {
            dropped_secrets += 1;
        }

        let proto = rec
            .str_val("protocol")
            .unwrap_or("ssh")
            .trim()
            .to_ascii_lowercase();

        let session = match proto.as_str() {
            "" | "ssh" => {
                let (host, extracted_user, host_dropped) = common::sanitize_host_and_user(raw_host);
                if host_dropped {
                    dropped_secrets += 1;
                }
                if host.is_empty() {
                    warnings.push(format!("PuTTY session {title:?} skipped: missing host"));
                    continue;
                }
                let port = rec
                    .dword_val("portnumber")
                    .and_then(|p| u16::try_from(p).ok())
                    .filter(|&p| p > 0)
                    .unwrap_or(22);
                let username = rec
                    .str_val("username")
                    .and_then(|u| common::sanitize_optional_line(u, 256))
                    .or(extracted_user)
                    .unwrap_or_default();

                let mut ssh = SshSession {
                    host,
                    port,
                    username,
                    ..Default::default()
                };

                if let Some(raw_key) = rec.str_val("publickeyfile") {
                    let (key_opt, key_dropped) = common::sanitize_key_path(raw_key);
                    if key_dropped {
                        dropped_secrets += 1;
                    } else if let Some(key) = key_opt {
                        if key.to_ascii_lowercase().ends_with(".ppk") {
                            warnings.push(format!(
                                "PuTTY session {title:?}: key file is in .ppk format; convert it to OpenSSH format with PuTTYgen to use it in NekoTerm"
                            ));
                        }
                        ssh.key_path = Some(key);
                    }
                }

                let ping_mins = rec.dword_val("pinginterval").unwrap_or(0);
                let ping_secs = rec.dword_val("pingintervalsecs").unwrap_or(0);
                let keepalive = ping_mins.saturating_mul(60).saturating_add(ping_secs);
                if keepalive > 0 {
                    ssh.keepalive_interval_secs = Some(keepalive);
                }

                if rec.dword_val("agentfwd").unwrap_or(0) != 0 {
                    ssh.agent_forwarding = true;
                    warnings.push(format!(
                        "PuTTY session {title:?}: SSH agent forwarding is enabled"
                    ));
                }

                if rec.dword_val("x11forward").unwrap_or(0) != 0 {
                    // Always Restricted, never Trusted.
                    ssh.x11 = X11Mode::Restricted;
                }

                if let Some(raw_fwds) = rec.str_val("portforwardings") {
                    parse_putty_forwards(&title, raw_fwds, &mut ssh.forwards, &mut warnings);
                }

                if let Some(cmd) = rec
                    .str_val("remotecommand")
                    .and_then(|s| common::sanitize_optional_line(s, MAX_FIELD_LEN))
                {
                    ssh.startup_input = Some(cmd);
                }

                if let Some(env_raw) = rec.str_val("environment") {
                    parse_putty_env(env_raw, &mut ssh.env);
                }

                if let Some(term) = rec
                    .str_val("terminaltype")
                    .and_then(|s| common::sanitize_optional_line(s, 64))
                {
                    if term.bytes().all(|b| (0x21..0x7f).contains(&b)) {
                        ssh.term = term;
                    }
                }

                if let Some(proxy) =
                    map_putty_proxy(&title, &rec, &mut warnings, &mut dropped_secrets)
                {
                    ssh.proxy = Some(proxy);
                }

                Session::Ssh(ssh)
            }
            "telnet" => {
                let (host, extracted_user, host_dropped) = common::sanitize_host_and_user(raw_host);
                if host_dropped {
                    dropped_secrets += 1;
                }
                if host.is_empty() {
                    warnings.push(format!("PuTTY session {title:?} skipped: missing host"));
                    continue;
                }
                let port = rec
                    .dword_val("portnumber")
                    .and_then(|p| u16::try_from(p).ok())
                    .filter(|&p| p > 0)
                    .unwrap_or(23);
                let username = rec
                    .str_val("username")
                    .and_then(|u| common::sanitize_optional_line(u, 256))
                    .or(extracted_user);
                let mut telnet = TelnetSession {
                    host,
                    port,
                    login: username.map(|u| TelnetLogin {
                        username: u,
                        require_remote_echo: true,
                        extra: Extra::new(),
                    }),
                    ..Default::default()
                };
                if let Some(term) = rec
                    .str_val("terminaltype")
                    .and_then(|s| common::sanitize_optional_line(s, 40))
                {
                    if term.bytes().all(|b| (0x21..0x7f).contains(&b)) {
                        telnet.term = term;
                    }
                }
                if let Some(env_raw) = rec.str_val("environment") {
                    let mut env_map = BTreeMap::new();
                    parse_putty_env(env_raw, &mut env_map);
                    for (k, v) in env_map {
                        if !k.is_empty()
                            && k.len() <= 64
                            && k.bytes().all(|b| (0x21..0x7f).contains(&b) && b != b'=')
                            && v.len() <= 256
                        {
                            telnet.env.insert(k, v);
                        }
                    }
                }
                Session::Telnet(telnet)
            }
            "serial" => {
                let port = rec
                    .str_val("serialline")
                    .and_then(|s| common::sanitize_optional_line(s, 256))
                    .unwrap_or_default();
                if port.is_empty() {
                    warnings.push(format!(
                        "PuTTY serial session {title:?} skipped: missing serial port"
                    ));
                    continue;
                }
                let baud = rec
                    .dword_val("serialspeed")
                    .filter(|&b| b > 0 && b <= 100_000_000)
                    .unwrap_or(9_600);
                let data_bits = rec
                    .dword_val("serialdatabits")
                    .and_then(|b| u8::try_from(b).ok())
                    .filter(|b| (5..=8).contains(b))
                    .unwrap_or(8);
                let stop_bits = match rec.dword_val("serialstophalfbits").unwrap_or(2) {
                    2 => 1,
                    4 => 2,
                    3 => {
                        warnings.push(format!(
                            "PuTTY serial session {title:?}: 1.5 stop bits approximated as 2"
                        ));
                        2
                    }
                    _ => 1,
                };
                let parity = match rec.dword_val("serialparity").unwrap_or(0) {
                    0 => SerialParity::None,
                    1 => SerialParity::Odd,
                    2 => SerialParity::Even,
                    _ => {
                        warnings.push(format!(
                            "PuTTY serial session {title:?}: unsupported serial parity mapped to None"
                        ));
                        SerialParity::None
                    }
                };
                let flow = match rec.dword_val("serialflowcontrol").unwrap_or(0) {
                    0 => SerialFlow::None,
                    1 => SerialFlow::XonXoff,
                    2 => SerialFlow::RtsCts,
                    _ => {
                        warnings.push(format!(
                            "PuTTY serial session {title:?}: unsupported flow control mapped to None"
                        ));
                        SerialFlow::None
                    }
                };
                Session::Serial(SerialSession {
                    port,
                    baud,
                    data_bits,
                    parity,
                    stop_bits,
                    flow,
                    ..Default::default()
                })
            }
            other => {
                let clean = common::sanitize_line(other, 64);
                let label = if clean.is_empty() {
                    "unknown".to_string()
                } else {
                    clean
                };
                *unsupported_protos.entry(label).or_insert(0) += 1;
                continue;
            }
        };

        let mut bm = Bookmark::new(&title, session);
        bm.id = id_mint.mint("bookmark", &rec.raw_name);
        bm.group_id = Some(group_id.clone());
        bm.created_at = 0;
        bm.updated_at = 0;

        if let Some((palette_key, theme)) = extract_putty_theme(&title, &rec) {
            let tid = if let Some(existing_id) = theme_keys.get(&palette_key) {
                existing_id.clone()
            } else if doc.themes.len() < MAX_THEMES {
                let tid = theme.id.clone();
                theme_keys.insert(palette_key, tid.clone());
                doc.themes.push(theme);
                tid
            } else {
                String::new()
            };
            if !tid.is_empty() {
                bm.overrides.insert("theme_id".into(), Value::String(tid));
            }
        }

        doc.bookmarks.push(bm);
    }

    if !doc.bookmarks.is_empty() {
        doc.groups.push(Group {
            id: group_id,
            name: "PuTTY".into(),
            parent_id: None,
            color: None,
            sort_order: 0,
            created_at: 0,
            updated_at: 0,
            extra: Extra::new(),
        });
    }

    if !unsupported_protos.is_empty() {
        let total: usize = unsupported_protos.values().sum();
        let kinds: Vec<String> = unsupported_protos
            .iter()
            .map(|(k, v)| format!("{k}: {v}"))
            .collect();
        warnings.push(format!(
            "skipped {total} PuTTY session(s) with unsupported protocol ({})",
            kinds.join(", ")
        ));
    }
    common::warn_dropped_secrets(&mut warnings, dropped_secrets, "PuTTY");

    Ok(ParsedImport {
        format,
        doc,
        warnings,
        dropped_secrets,
    })
}

fn map_putty_proxy(
    title: &str,
    rec: &PuttySessionRecord,
    warnings: &mut Vec<String>,
    dropped_secrets: &mut usize,
) -> Option<Proxy> {
    match rec.dword_val("proxymethod").unwrap_or(0) {
        0 => None,
        2 => {
            let (host_opt, extracted_user, host_dropped) =
                common::sanitize_proxy_host(rec.str_val("proxyhost").unwrap_or(""));
            if host_dropped {
                *dropped_secrets += 1;
            }
            let host = host_opt?;
            let port = rec
                .dword_val("proxyport")
                .and_then(|p| u16::try_from(p).ok())
                .filter(|&p| p > 0)
                .unwrap_or(1080);
            let username = rec
                .str_val("proxyusername")
                .and_then(|s| common::sanitize_optional_line(s, 256))
                .or(extracted_user);
            Some(Proxy::Socks5 {
                host,
                port,
                username,
            })
        }
        3 => {
            let (host_opt, extracted_user, host_dropped) =
                common::sanitize_proxy_host(rec.str_val("proxyhost").unwrap_or(""));
            if host_dropped {
                *dropped_secrets += 1;
            }
            let host = host_opt?;
            let port = rec
                .dword_val("proxyport")
                .and_then(|p| u16::try_from(p).ok())
                .filter(|&p| p > 0)
                .unwrap_or(8080);
            let username = rec
                .str_val("proxyusername")
                .and_then(|s| common::sanitize_optional_line(s, 256))
                .or(extracted_user);
            Some(Proxy::Http {
                host,
                port,
                username,
            })
        }
        5 => {
            let cmd = rec
                .str_val("proxytelnetcommand")
                .and_then(|s| common::sanitize_optional_line(s, MAX_FIELD_LEN))?;
            Some(Proxy::Command { command: cmd })
        }
        other => {
            warnings.push(format!(
                "PuTTY session {title:?}: unsupported proxy method ({other}) was not imported"
            ));
            None
        }
    }
}

fn parse_putty_forwards(
    title: &str,
    raw: &str,
    out: &mut Vec<PortForward>,
    warnings: &mut Vec<String>,
) {
    for entry in raw.split(',') {
        let e = entry.trim();
        if e.is_empty() {
            continue;
        }
        let body = e
            .strip_prefix('4')
            .or_else(|| e.strip_prefix('6'))
            .unwrap_or(e);
        let mut chars = body.chars();
        let Some(dir) = chars.next() else {
            continue;
        };
        let rest = chars.as_str();
        match dir {
            'L' | 'l' | 'R' | 'r' => {
                let Some((src, dst)) = rest.split_once('=') else {
                    warnings.push(format!(
                        "PuTTY session {title:?}: skipped malformed port forward"
                    ));
                    continue;
                };
                let Some((bind_host, bind_port)) = parse_host_port_opt(src) else {
                    warnings.push(format!(
                        "PuTTY session {title:?}: skipped malformed port forward"
                    ));
                    continue;
                };
                let Some((dest_host, dest_port)) = parse_host_port_req(dst) else {
                    warnings.push(format!(
                        "PuTTY session {title:?}: skipped malformed port forward"
                    ));
                    continue;
                };
                let fwd = if matches!(dir, 'L' | 'l') {
                    PortForward::Local {
                        name: String::new(),
                        bind_host,
                        bind_port,
                        dest_host,
                        dest_port,
                    }
                } else {
                    PortForward::Remote {
                        name: String::new(),
                        bind_host,
                        bind_port,
                        dest_host,
                        dest_port,
                    }
                };
                if fwd.problem().is_none() {
                    if let Some(bh) = fwd.bind_host() {
                        if common::is_non_loopback_bind(bh) {
                            warnings.push(format!(
                                "PuTTY session {title:?}: port forward listens on non-loopback address {bh}"
                            ));
                        }
                    }
                    out.push(fwd);
                }
            }
            'D' | 'd' => {
                let src = rest.split_once('=').map_or(rest, |(l, _)| l);
                let Some((bind_host, bind_port)) = parse_host_port_opt(src) else {
                    warnings.push(format!(
                        "PuTTY session {title:?}: skipped malformed dynamic forward"
                    ));
                    continue;
                };
                let fwd = PortForward::Dynamic {
                    name: String::new(),
                    bind_host,
                    bind_port,
                };
                if fwd.problem().is_none() {
                    if let Some(bh) = fwd.bind_host() {
                        if common::is_non_loopback_bind(bh) {
                            warnings.push(format!(
                                "PuTTY session {title:?}: dynamic forward listens on non-loopback address {bh}"
                            ));
                        }
                    }
                    out.push(fwd);
                }
            }
            _ => {
                warnings.push(format!(
                    "PuTTY session {title:?}: skipped unknown port forward entry"
                ));
            }
        }
    }
}

fn parse_host_port_opt(s: &str) -> Option<(Option<String>, u16)> {
    let t = s.trim();
    if let Some(p) = common::parse_port(t) {
        return Some((None, p));
    }
    let (h, p) = parse_host_port_req(t)?;
    Some((Some(h), p))
}

fn parse_host_port_req(s: &str) -> Option<(String, u16)> {
    let t = s.trim();
    if let Some(rest) = t.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        let port_str = after.strip_prefix(':')?;
        let port = common::parse_port(port_str)?;
        let clean = common::sanitize_line(host, 256);
        if clean.is_empty() {
            return None;
        }
        return Some((clean, port));
    }
    let (host, port_str) = t.rsplit_once(':')?;
    let port = common::parse_port(port_str)?;
    let clean = common::sanitize_line(host, 256);
    if clean.is_empty() {
        return None;
    }
    Some((clean, port))
}

fn parse_putty_env(raw: &str, out: &mut BTreeMap<String, String>) {
    for entry in raw.split(',') {
        let e = entry.trim();
        if e.is_empty() {
            continue;
        }
        let pair = e.split_once('\t').or_else(|| e.split_once('='));
        if let Some((k, v)) = pair {
            let ck = common::sanitize_line(k, 128);
            let cv = common::sanitize_line(v, 1024);
            if !ck.is_empty() {
                out.insert(ck, cv);
            }
        }
    }
}

fn parse_putty_rgb(s: &str) -> Option<Color> {
    let mut parts = s.split(',');
    let r: u8 = parts.next()?.trim().parse().ok()?;
    let g: u8 = parts.next()?.trim().parse().ok()?;
    let b: u8 = parts.next()?.trim().parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(Color::new(r, g, b))
}

/// Extract a theme when all 22 PuTTY colours are present and differ from PuTTY's factory default.
fn extract_putty_theme(title: &str, rec: &PuttySessionRecord) -> Option<([Color; 20], Theme)> {
    let mut raw = [Color::default(); 22];
    for (i, slot) in raw.iter_mut().enumerate() {
        let s = rec.str_val(&format!("colour{i}"))?;
        *slot = parse_putty_rgb(s)?;
    }
    let is_default = raw
        .iter()
        .zip(PUTTY_DEFAULT_COLOURS.iter())
        .all(|(c, &(r, g, b))| *c == Color::new(r, g, b));
    if is_default {
        return None;
    }
    let fg = raw[0];
    let bg = raw[2];
    let cursor_text = Some(raw[4]);
    let cursor = Some(raw[5]);
    // PuTTY interleaves normal/bold pairs starting at Colour6:
    // 6/7 black, 8/9 red, 10/11 green, 12/13 yellow, 14/15 blue, 16/17 magenta, 18/19 cyan, 20/21 white.
    let ansi = [
        raw[6], raw[8], raw[10], raw[12], raw[14], raw[16], raw[18], raw[20], raw[7], raw[9],
        raw[11], raw[13], raw[15], raw[17], raw[19], raw[21],
    ];
    let mut key = [Color::default(); 20];
    key[0] = fg;
    key[1] = bg;
    key[2] = raw[5];
    key[3] = raw[4];
    key[4..20].copy_from_slice(&ansi);

    let theme_name = common::sanitize_line(&format!("PuTTY - {title}"), 128);
    let palette_sig: String = key.iter().map(|c| c.to_hex()).collect();
    let id = common::deterministic_id("putty", "theme", &palette_sig);
    let theme = common::build_theme(
        id,
        theme_name,
        "Imported from PuTTY".into(),
        fg,
        bg,
        cursor,
        cursor_text,
        None,
        None,
        ansi,
    );
    Some((key, theme))
}
