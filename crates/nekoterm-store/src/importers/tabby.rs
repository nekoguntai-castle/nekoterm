//! Tabby `config.yaml` importer (profiles, groups, and colour schemes).

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::error::{Error, Result};
use crate::exchange::ExportDoc;
use crate::importers::common::{
    self, IdMint, MAX_BOOKMARKS, MAX_FIELD_LEN, MAX_GROUPS, MAX_THEMES,
};
use crate::importers::yaml::{self, YamlValue};
use crate::importers::{CompetitorFormat, ParsedImport};
use crate::model::{
    Bookmark, Extra, Group, JumpHost, LocalSession, PortForward, Proxy, SerialFlow, SerialParity,
    SerialSession, Session, SshSession, TelnetSession, X11Mode,
};
use crate::theme::{Color, Theme};

/// True when a parsed YAML root looks like a Tabby `config.yaml`.
pub fn looks_like_tabby(root: &YamlValue) -> bool {
    let Some(map) = root.as_map() else {
        return false;
    };
    let has_profiles = root.get("profiles").and_then(YamlValue::as_seq).is_some();
    let has_groups = root.get("groups").and_then(YamlValue::as_seq).is_some();
    let has_terminal_schemes = root
        .get("terminal")
        .is_some_and(|t| t.get("customColorSchemes").is_some() || t.get("colorScheme").is_some());
    if has_profiles || has_groups || has_terminal_schemes {
        return true;
    }
    // Check for Tabby-specific top-level keys if profiles is empty/absent.
    let tabby_keys = [
        "hotkeys",
        "terminal",
        "ssh",
        "serial",
        "appearance",
        "vault",
    ];
    let hits = map
        .iter()
        .filter(|(k, _)| tabby_keys.contains(&k.as_str()))
        .count();
    hits >= 3
}

pub fn parse(text: &str) -> Result<ParsedImport> {
    let root = yaml::parse_yaml(text)?;
    if root.as_map().is_none() {
        return Err(Error::BadExport(
            "Tabby config.yaml top level must be a YAML mapping".into(),
        ));
    }

    let mut doc = ExportDoc::empty();
    let mut warnings: Vec<String> = Vec::new();
    let mut dropped_secrets: usize = 0;
    let mut dropped_scripts: usize = 0;
    let mut unsupported_types: BTreeMap<String, usize> = BTreeMap::new();
    let mut id_mint = IdMint::new("tabby");

    // 1. Groups
    let mut group_id_map: HashMap<String, String> = HashMap::new();
    if let Some(groups) = root.get("groups").and_then(YamlValue::as_seq) {
        for g in groups.iter().take(MAX_GROUPS) {
            let Some(name_raw) = g.get_str("name") else {
                continue;
            };
            let name = common::sanitize_line(name_raw, 128);
            if name.is_empty() {
                continue;
            }
            let src_id = g.get_str("id").unwrap_or(name_raw);
            let id = id_mint.mint("group", src_id);
            group_id_map.insert(src_id.to_string(), id.clone());
            doc.groups.push(Group {
                id,
                name,
                parent_id: None,
                color: None,
                sort_order: doc.groups.len() as i64,
                created_at: 0,
                updated_at: 0,
                extra: Extra::new(),
            });
        }
    }

    // 2. Profiles — pre-assign deterministic bookmark IDs so `jumpHost` references resolve cleanly.
    let profiles = root
        .get("profiles")
        .and_then(YamlValue::as_seq)
        .unwrap_or(&[]);

    let mut profile_id_map: HashMap<String, String> = HashMap::new();
    let mut pre_ids: Vec<String> = Vec::with_capacity(profiles.len().min(MAX_BOOKMARKS));
    for p in profiles.iter().take(MAX_BOOKMARKS) {
        let ptype = p.get_str("type").unwrap_or("").trim().to_ascii_lowercase();
        let name = p.get_str("name").unwrap_or("");
        let host = p
            .get("options")
            .and_then(|o| o.get_str("host").or_else(|| o.get_str("port")))
            .unwrap_or("");
        let src_id = p.get_str("id").map(str::trim).filter(|s| !s.is_empty());
        let nat_key = match src_id {
            Some(sid) => sid.to_string(),
            None => format!("{ptype}\0{name}\0{host}"),
        };
        let neko_id = id_mint.mint("bookmark", &nat_key);
        if let Some(sid) = src_id {
            profile_id_map.insert(sid.to_string(), neko_id.clone());
        }
        pre_ids.push(neko_id);
    }

    // Track which profiles are actually emitted as SSH bookmarks (so jumpHost only points to valid ones).
    let mut emitted_ssh_ids: HashSet<String> = HashSet::new();
    for (idx, p) in profiles.iter().take(MAX_BOOKMARKS).enumerate() {
        let ptype = p.get_str("type").unwrap_or("").trim().to_ascii_lowercase();
        if ptype == "ssh" {
            if let Some(host) = p.get("options").and_then(|o| o.get_str("host")) {
                if !common::sanitize_host_and_user(host).0.is_empty() {
                    emitted_ssh_ids.insert(pre_ids[idx].clone());
                }
            }
        }
    }

    for (idx, p) in profiles.iter().take(MAX_BOOKMARKS).enumerate() {
        let ptype = p.get_str("type").unwrap_or("").trim().to_ascii_lowercase();
        let title_raw = p.get_str("name").unwrap_or("");
        let title = common::sanitize_line(title_raw, 256);
        let opts = p.get("options");

        // Always inspect secret fields so count is accurate even if profile is skipped.
        if let Some(o) = opts {
            for secret_key in [
                "password",
                "passphrase",
                "socksProxyPassword",
                "httpProxyPassword",
            ] {
                if o.get(secret_key).is_some_and(YamlValue::is_non_empty_value) {
                    dropped_secrets += 1;
                }
            }
            if let Some(scripts) = o.get("scripts").and_then(YamlValue::as_seq) {
                if !scripts.is_empty() {
                    dropped_scripts += scripts.len();
                }
            }
        }

        let group_id = p
            .get_str("group")
            .and_then(|g| group_id_map.get(g).cloned());

        let session = match ptype.as_str() {
            "ssh" => {
                let Some(o) = opts else {
                    warnings.push(format!(
                        "Tabby SSH profile {title:?} skipped: missing options"
                    ));
                    continue;
                };
                let (host, extracted_user, host_dropped) =
                    common::sanitize_host_and_user(o.get_str("host").unwrap_or(""));
                if host_dropped {
                    dropped_secrets += 1;
                }
                if host.is_empty() {
                    warnings.push(format!("Tabby SSH profile {title:?} skipped: missing host"));
                    continue;
                }
                let title = if title.is_empty() {
                    host.clone()
                } else {
                    title
                };
                let port = o
                    .get("port")
                    .and_then(YamlValue::as_u16)
                    .filter(|&p| p > 0)
                    .unwrap_or(22);
                let username = o
                    .get_str("user")
                    .or_else(|| o.get_str("username"))
                    .and_then(|u| common::sanitize_optional_line(u, 256))
                    .or(extracted_user)
                    .unwrap_or_default();

                let mut ssh = SshSession {
                    host,
                    port,
                    username,
                    ..Default::default()
                };

                if let Some(keys) = o.get("privateKeys").and_then(YamlValue::as_seq) {
                    let mut valid_keys: Vec<String> = Vec::new();
                    for raw_key in keys.iter().filter_map(YamlValue::as_str) {
                        let (kp, dropped) = common::sanitize_key_path(raw_key);
                        if dropped {
                            dropped_secrets += 1;
                        } else if let Some(k) = kp {
                            valid_keys.push(k);
                        }
                    }
                    if let Some(first) = valid_keys.first() {
                        if first.to_ascii_lowercase().ends_with(".ppk") {
                            warnings.push(format!(
                                "Tabby profile {title:?}: key file is in .ppk format; convert it to OpenSSH format to use it in NekoTerm"
                            ));
                        }
                        ssh.key_path = Some(first.clone());
                    }
                    if valid_keys.len() > 1 {
                        warnings.push(format!(
                            "Tabby profile {title:?}: {} private keys configured; only the first was imported",
                            valid_keys.len()
                        ));
                    }
                }

                if let Some(ms) = o.get("keepaliveInterval").and_then(YamlValue::as_u64) {
                    if ms > 0 {
                        let secs = (ms / 1000).max(1).min(u64::from(u32::MAX)) as u32;
                        ssh.keepalive_interval_secs = Some(secs);
                    }
                }
                if let Some(max) = o.get("keepaliveCountMax").and_then(YamlValue::as_u32) {
                    if max > 0 {
                        ssh.keepalive_max = Some(max);
                    }
                }

                if o.get("agentForward")
                    .or_else(|| o.get("forwardAgent"))
                    .and_then(YamlValue::as_bool)
                    == Some(true)
                {
                    ssh.agent_forwarding = true;
                    warnings.push(format!(
                        "Tabby profile {title:?}: SSH agent forwarding is enabled"
                    ));
                }

                if o.get("x11").and_then(YamlValue::as_bool) == Some(true) {
                    // Always Restricted, never Trusted.
                    ssh.x11 = X11Mode::Restricted;
                }

                if let Some(jump_ref) = o
                    .get_str("jumpHost")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if let Some(mapped) = profile_id_map.get(jump_ref) {
                        if emitted_ssh_ids.contains(mapped) && mapped != &pre_ids[idx] {
                            ssh.jump_chain.push(JumpHost::Bookmark {
                                bookmark_id: mapped.clone(),
                            });
                        } else {
                            warnings.push(format!(
                                "Tabby profile {title:?}: referenced jumpHost was not an importable SSH profile"
                            ));
                        }
                    } else {
                        warnings.push(format!(
                            "Tabby profile {title:?}: referenced jumpHost not found in this file"
                        ));
                    }
                }

                if let Some(fwds) = o.get("forwardedPorts").and_then(YamlValue::as_seq) {
                    for f in fwds {
                        match map_tabby_forward(&title, f, &mut warnings) {
                            Ok(pf) => ssh.forwards.push(pf),
                            Err(why) => warnings.push(format!(
                                "Tabby profile {title:?}: a port forward was skipped: {why}"
                            )),
                        }
                    }
                }

                if let Some(cmd) = o
                    .get_str("proxyCommand")
                    .and_then(|s| common::sanitize_optional_line(s, MAX_FIELD_LEN))
                {
                    ssh.proxy = Some(Proxy::Command { command: cmd });
                } else if let Some(raw_sh) = o.get_str("socksProxyHost") {
                    let (sh_opt, extracted_user, sh_dropped) = common::sanitize_proxy_host(raw_sh);
                    if sh_dropped {
                        dropped_secrets += 1;
                    }
                    if let Some(sh) = sh_opt {
                        let sp = o
                            .get("socksProxyPort")
                            .and_then(YamlValue::as_u16)
                            .filter(|&p| p > 0)
                            .unwrap_or(1080);
                        let su = o
                            .get_str("socksProxyUser")
                            .and_then(|s| common::sanitize_optional_line(s, 256))
                            .or(extracted_user);
                        ssh.proxy = Some(Proxy::Socks5 {
                            host: sh,
                            port: sp,
                            username: su,
                        });
                    }
                } else if let Some(raw_hh) = o.get_str("httpProxyHost") {
                    let (hh_opt, extracted_user, hh_dropped) = common::sanitize_proxy_host(raw_hh);
                    if hh_dropped {
                        dropped_secrets += 1;
                    }
                    if let Some(hh) = hh_opt {
                        let hp = o
                            .get("httpProxyPort")
                            .and_then(YamlValue::as_u16)
                            .filter(|&p| p > 0)
                            .unwrap_or(8080);
                        let hu = o
                            .get_str("httpProxyUser")
                            .and_then(|s| common::sanitize_optional_line(s, 256))
                            .or(extracted_user);
                        ssh.proxy = Some(Proxy::Http {
                            host: hh,
                            port: hp,
                            username: hu,
                        });
                    }
                }

                (title, Session::Ssh(ssh))
            }
            "telnet" => {
                let Some(o) = opts else {
                    warnings.push(format!(
                        "Tabby Telnet profile {title:?} skipped: missing options"
                    ));
                    continue;
                };
                let (host, _, host_dropped) =
                    common::sanitize_host_and_user(o.get_str("host").unwrap_or(""));
                if host_dropped {
                    dropped_secrets += 1;
                }
                if host.is_empty() {
                    warnings.push(format!(
                        "Tabby Telnet profile {title:?} skipped: missing host"
                    ));
                    continue;
                }
                let title = if title.is_empty() {
                    host.clone()
                } else {
                    title
                };
                let port = o
                    .get("port")
                    .and_then(YamlValue::as_u16)
                    .filter(|&p| p > 0)
                    .unwrap_or(23);
                (
                    title,
                    Session::Telnet(TelnetSession {
                        host,
                        port,
                        ..Default::default()
                    }),
                )
            }
            "serial" => {
                let Some(o) = opts else {
                    warnings.push(format!(
                        "Tabby Serial profile {title:?} skipped: missing options"
                    ));
                    continue;
                };
                let port = o
                    .get_str("port")
                    .and_then(|s| common::sanitize_optional_line(s, 256))
                    .unwrap_or_default();
                if port.is_empty() {
                    warnings.push(format!(
                        "Tabby Serial profile {title:?} skipped: missing port"
                    ));
                    continue;
                }
                let title = if title.is_empty() {
                    port.clone()
                } else {
                    title
                };
                let baud = o
                    .get("baudrate")
                    .and_then(YamlValue::as_u32)
                    .filter(|&b| b > 0 && b <= 100_000_000)
                    .unwrap_or(115_200);
                let data_bits = o
                    .get("databits")
                    .and_then(YamlValue::as_u16)
                    .and_then(|d| u8::try_from(d).ok())
                    .filter(|d| (5..=8).contains(d))
                    .unwrap_or(8);
                let stop_bits = o
                    .get("stopbits")
                    .and_then(YamlValue::as_u16)
                    .and_then(|s| u8::try_from(s).ok())
                    .filter(|s| (1..=2).contains(s))
                    .unwrap_or(1);
                let parity = match o
                    .get_str("parity")
                    .unwrap_or("none")
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "odd" => SerialParity::Odd,
                    "even" => SerialParity::Even,
                    _ => SerialParity::None,
                };
                let flow = if o.get("rtscts").and_then(YamlValue::as_bool) == Some(true) {
                    SerialFlow::RtsCts
                } else if o.get("xon").and_then(YamlValue::as_bool) == Some(true)
                    || o.get("xoff").and_then(YamlValue::as_bool) == Some(true)
                {
                    SerialFlow::XonXoff
                } else {
                    SerialFlow::None
                };
                (
                    title,
                    Session::Serial(SerialSession {
                        port,
                        baud,
                        data_bits,
                        parity,
                        stop_bits,
                        flow,
                        ..Default::default()
                    }),
                )
            }
            "local" => {
                let mut local = LocalSession::default();
                if let Some(o) = opts {
                    if let Some(cmd) = o
                        .get_str("command")
                        .and_then(|s| common::sanitize_optional_line(s, MAX_FIELD_LEN))
                    {
                        local.shell = Some(cmd);
                    }
                    if let Some(args) = o.get("args").and_then(YamlValue::as_seq) {
                        for a in args {
                            if let Some(s) = a
                                .as_str()
                                .and_then(|s| common::sanitize_optional_line(s, MAX_FIELD_LEN))
                            {
                                local.args.push(s);
                            }
                        }
                    }
                    if let Some(cwd) = o
                        .get_str("cwd")
                        .and_then(|s| common::sanitize_optional_line(s, MAX_FIELD_LEN))
                    {
                        local.start_directory = Some(cwd);
                    }
                    if let Some(env_map) = o.get("env").and_then(YamlValue::as_map) {
                        for (k, v) in env_map {
                            let ck = common::sanitize_line(k, 128);
                            if ck.is_empty() {
                                continue;
                            }
                            if let Some(vs) = v.as_str() {
                                local.env.insert(ck, common::sanitize_line(vs, 1024));
                            }
                        }
                    }
                }
                let title = if title.is_empty() {
                    local
                        .shell
                        .clone()
                        .unwrap_or_else(|| "Tabby Local".to_string())
                } else {
                    title
                };
                (title, Session::Local(local))
            }
            other => {
                let clean = common::sanitize_line(other, 64);
                let label = if clean.is_empty() {
                    "unknown".to_string()
                } else {
                    clean
                };
                *unsupported_types.entry(label).or_insert(0) += 1;
                continue;
            }
        };

        let (final_title, session) = session;
        let mut bm = Bookmark::new(&final_title, session);
        bm.id = pre_ids[idx].clone();
        bm.group_id = group_id;
        bm.created_at = 0;
        bm.updated_at = 0;
        doc.bookmarks.push(bm);
    }

    // 3. Themes (`terminal.customColorSchemes[]` + inline `terminal.colorScheme`).
    doc.themes = extract_tabby_themes(&root, &mut id_mint);

    if !unsupported_types.is_empty() {
        let total: usize = unsupported_types.values().sum();
        let kinds: Vec<String> = unsupported_types
            .iter()
            .map(|(k, v)| format!("{k}: {v}"))
            .collect();
        warnings.push(format!(
            "skipped {total} Tabby profile(s) with unsupported type ({})",
            kinds.join(", ")
        ));
    }
    if dropped_scripts > 0 {
        warnings.push(format!(
            "{dropped_scripts} Tabby login script(s) were skipped because scripts can embed passwords or automated commands"
        ));
    }
    common::warn_dropped_secrets(&mut warnings, dropped_secrets, "Tabby");

    Ok(ParsedImport {
        format: CompetitorFormat::Tabby,
        doc,
        warnings,
        dropped_secrets,
    })
}

/// Extract themes from a Tabby `config.yaml` or standalone Tabby YAML colour scheme.
pub fn parse_themes(text: &str) -> Result<Vec<Theme>> {
    let root = yaml::parse_yaml(text)?;
    let mut id_mint = IdMint::new("tabby");
    let mut themes = extract_tabby_themes(&root, &mut id_mint);
    if themes.is_empty() {
        // Also accept a standalone single Tabby colour scheme object or list of schemes.
        if let Some(t) = parse_tabby_scheme(&root, &mut id_mint) {
            themes.push(t);
        } else if let Some(seq) = root.as_seq() {
            for item in seq.iter().take(MAX_THEMES) {
                if let Some(t) = parse_tabby_scheme(item, &mut id_mint) {
                    themes.push(t);
                }
            }
        }
    }
    if themes.is_empty() {
        return Err(Error::ThemeParse(
            "no Tabby colour schemes found in this YAML file".into(),
        ));
    }
    Ok(themes)
}

fn extract_tabby_themes(root: &YamlValue, id_mint: &mut IdMint) -> Vec<Theme> {
    let mut out = Vec::new();
    let mut seen_names: HashSet<String> = HashSet::new();
    let Some(term) = root.get("terminal") else {
        return out;
    };
    if let Some(custom) = term.get("customColorSchemes").and_then(YamlValue::as_seq) {
        for item in custom {
            if out.len() >= MAX_THEMES {
                break;
            }
            if let Some(t) = parse_tabby_scheme(item, id_mint) {
                seen_names.insert(t.name.to_ascii_lowercase());
                out.push(t);
            }
        }
    }
    if out.len() < MAX_THEMES {
        if let Some(inline) = term.get("colorScheme") {
            if let Some(t) = parse_tabby_scheme(inline, id_mint) {
                if !seen_names.contains(&t.name.to_ascii_lowercase()) {
                    out.push(t);
                }
            }
        }
    }
    out
}

fn parse_tabby_scheme(v: &YamlValue, id_mint: &mut IdMint) -> Option<Theme> {
    let fg = v
        .get_str("foreground")
        .and_then(common::parse_color_flexible)?;
    let bg = v
        .get_str("background")
        .and_then(common::parse_color_flexible)?;
    let colors = v.get("colors").and_then(YamlValue::as_seq)?;
    if colors.len() < 16 {
        return None;
    }
    let mut ansi = [Color::default(); 16];
    for (i, slot) in ansi.iter_mut().enumerate() {
        *slot = colors[i].as_str().and_then(common::parse_color_flexible)?;
    }
    let cursor = v.get_str("cursor").and_then(common::parse_color_flexible);
    let cursor_text = v
        .get_str("cursorAccent")
        .and_then(common::parse_color_flexible);
    let selection_bg = v
        .get_str("selection")
        .or_else(|| v.get_str("selectionBackground"))
        .and_then(common::parse_color_flexible);
    let selection_fg = v
        .get_str("selectionForeground")
        .and_then(common::parse_color_flexible);
    let name = v
        .get_str("name")
        .and_then(|s| common::sanitize_optional_line(s, 128))
        .unwrap_or_else(|| "Tabby Theme".to_string());
    let id = id_mint.mint("theme", &name);
    Some(common::build_theme(
        id,
        name,
        "Imported from Tabby".into(),
        fg,
        bg,
        cursor,
        cursor_text,
        selection_bg,
        selection_fg,
        ansi,
    ))
}

/// Map one Tabby port forward; `Err` is the reason it was left out (the caller warns).
fn map_tabby_forward(
    title: &str,
    v: &YamlValue,
    warnings: &mut Vec<String>,
) -> std::result::Result<PortForward, &'static str> {
    let kind = v
        .get_str("type")
        .ok_or("it has no type")?
        .trim()
        .to_ascii_lowercase();
    let bind_host = v
        .get_str("host")
        .and_then(|s| common::sanitize_optional_line(s, 256));
    let bind_port = v
        .get("port")
        .and_then(YamlValue::as_u16)
        .filter(|&p| p > 0)
        .ok_or("its listening port is missing or not 1 to 65535")?;
    let name = v
        .get_str("description")
        .and_then(|s| common::sanitize_optional_line(s, 128))
        .unwrap_or_default();
    let dest = |v: &YamlValue| -> std::result::Result<(String, u16), &'static str> {
        let host = v
            .get_str("targetAddress")
            .and_then(|s| common::sanitize_optional_line(s, 256))
            .ok_or("its target address is missing")?;
        let port = v
            .get("targetPort")
            .and_then(YamlValue::as_u16)
            .filter(|&p| p > 0)
            .ok_or("its target port is missing or not 1 to 65535")?;
        Ok((host, port))
    };
    let fwd = match kind.as_str() {
        "local" => {
            let (dest_host, dest_port) = dest(v)?;
            PortForward::Local {
                name,
                bind_host,
                bind_port,
                dest_host,
                dest_port,
            }
        }
        "remote" => {
            let (dest_host, dest_port) = dest(v)?;
            PortForward::Remote {
                name,
                bind_host,
                bind_port,
                dest_host,
                dest_port,
            }
        }
        "dynamic" => PortForward::Dynamic {
            name,
            bind_host,
            bind_port,
        },
        _ => return Err("its type is not local, remote or dynamic"),
    };
    if fwd.problem().is_some() {
        return Err("NekoTerm does not accept its addresses or ports");
    }
    if let Some(bh) = fwd.bind_host() {
        if common::is_non_loopback_bind(bh) {
            warnings.push(format!(
                "Tabby profile {title:?}: port forward listens on non-loopback address {bh}"
            ));
        }
    }
    Ok(fwd)
}
