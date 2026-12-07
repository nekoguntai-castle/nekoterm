//! Electerm JSON export importer (bookmark groups tree, bookmarks, and terminal themes).

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::Value;

use crate::error::{Error, Result};
use crate::exchange::ExportDoc;
use crate::importers::common::{
    self, IdMint, MAX_BOOKMARKS, MAX_DEPTH, MAX_FIELD_LEN, MAX_GROUPS, MAX_THEMES,
};
use crate::importers::{CompetitorFormat, ParsedImport};
use crate::model::{
    Bookmark, Extra, Group, InlineHost, JumpHost, LocalSession, PortForward, Proxy, RdpSession,
    SerialFlow, SerialParity, SerialSession, Session, SshSession, TelnetLogin, TelnetSession,
    VncSession, X11Mode,
};
use crate::theme::{Color, Theme};

/// True when a parsed JSON object looks like an Electerm export.
pub fn looks_like_electerm(v: &Value) -> bool {
    let Some(obj) = v.as_object() else {
        return false;
    };
    if obj.get("format").and_then(Value::as_str).is_some() {
        return false;
    }
    let has_groups = obj
        .get("bookmarkGroups")
        .and_then(Value::as_array)
        .is_some();
    let has_themes = obj
        .get("terminalThemes")
        .and_then(Value::as_array)
        .is_some();
    let has_bookmarks = obj.get("bookmarks").and_then(Value::as_array).is_some();
    has_groups || has_themes || (has_bookmarks && !obj.contains_key("profiles"))
}

pub fn parse(text: &str) -> Result<ParsedImport> {
    let stripped = common::strip_jsonc(text);
    let root: Value = serde_json::from_str(&stripped)
        .map_err(|e| Error::BadExport(format!("not valid Electerm JSON: {e}")))?;
    let Some(obj) = root.as_object() else {
        return Err(Error::BadExport(
            "Electerm export top level must be a JSON object".into(),
        ));
    };

    let mut doc = ExportDoc::empty();
    let mut warnings: Vec<String> = Vec::new();
    let mut dropped_secrets: usize = 0;
    let mut unsupported_types: BTreeMap<String, usize> = BTreeMap::new();
    let mut id_mint = IdMint::new("electerm");

    // 1. Bookmark groups with parent-first emission and cycle guard.
    let (group_id_map, bookmark_to_group) = parse_electerm_groups(
        obj.get("bookmarkGroups").and_then(Value::as_array),
        &mut doc.groups,
        &mut warnings,
        &mut id_mint,
    );

    // 2. Bookmarks
    if let Some(bookmarks) = obj.get("bookmarks").and_then(Value::as_array) {
        for raw in bookmarks.iter().take(MAX_BOOKMARKS) {
            let Some(b) = raw.as_object() else {
                continue;
            };
            parse_electerm_bookmark(
                b,
                &group_id_map,
                &bookmark_to_group,
                &mut doc,
                &mut warnings,
                &mut dropped_secrets,
                &mut unsupported_types,
                &mut id_mint,
            );
        }
    }

    // 3. Themes (`terminalThemes[]` / `themes[]`)
    doc.themes = extract_electerm_themes(&root, &mut id_mint);

    if !unsupported_types.is_empty() {
        let total: usize = unsupported_types.values().sum();
        let kinds: Vec<String> = unsupported_types
            .iter()
            .map(|(k, v)| format!("{k}: {v}"))
            .collect();
        warnings.push(format!(
            "skipped {total} Electerm bookmark(s) with unsupported type ({})",
            kinds.join(", ")
        ));
    }
    common::warn_dropped_secrets(&mut warnings, dropped_secrets, "Electerm");

    Ok(ParsedImport {
        format: CompetitorFormat::Electerm,
        doc,
        warnings,
        dropped_secrets,
    })
}

/// Extract Electerm themes from a full export (`terminalThemes[]`/`themes[]`) or a single theme JSON object.
pub fn parse_themes(text: &str) -> Result<Vec<Theme>> {
    let stripped = common::strip_jsonc(text);
    let root: Value = serde_json::from_str(&stripped)
        .map_err(|e| Error::ThemeParse(format!("not valid Electerm JSON: {e}")))?;
    let mut id_mint = IdMint::new("electerm");
    let mut themes = extract_electerm_themes(&root, &mut id_mint);
    if themes.is_empty() {
        if let Some(t) = parse_electerm_theme_obj(&root, &mut id_mint) {
            themes.push(t);
        }
    }
    if themes.is_empty() {
        return Err(Error::ThemeParse(
            "no Electerm terminal themes found in this JSON file".into(),
        ));
    }
    Ok(themes)
}

struct RawGroup {
    name: String,
    parent_src: Option<String>,
}

fn parse_electerm_groups(
    raw_groups: Option<&Vec<Value>>,
    out_groups: &mut Vec<Group>,
    warnings: &mut Vec<String>,
    id_mint: &mut IdMint,
) -> (HashMap<String, String>, HashMap<String, String>) {
    let mut group_id_map: HashMap<String, String> = HashMap::new();
    let mut bookmark_to_src_group: HashMap<String, String> = HashMap::new();
    let Some(arr) = raw_groups else {
        return (group_id_map, HashMap::new());
    };

    let mut by_id: HashMap<String, RawGroup> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    // child_src_id -> parent_src_id inferred from parent's `bookmarkGroupIds`.
    let mut child_to_parent: HashMap<String, String> = HashMap::new();

    for item in arr.iter().take(MAX_GROUPS) {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(src_id) = obj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let title_raw = obj
            .get("title")
            .or_else(|| obj.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let name = common::sanitize_line(title_raw, 128);

        // Electerm's built-in "default" root container maps to NekoTerm's top level.
        let is_default_root =
            src_id == "default" && (name.is_empty() || name.eq_ignore_ascii_case("default"));

        if let Some(bm_ids) = obj.get("bookmarkIds").and_then(Value::as_array) {
            if !is_default_root {
                for bid in bm_ids.iter().filter_map(Value::as_str) {
                    bookmark_to_src_group
                        .entry(bid.to_string())
                        .or_insert_with(|| src_id.to_string());
                }
            }
        }
        if let Some(sub_ids) = obj.get("bookmarkGroupIds").and_then(Value::as_array) {
            if !is_default_root {
                for cid in sub_ids.iter().filter_map(Value::as_str) {
                    child_to_parent
                        .entry(cid.to_string())
                        .or_insert_with(|| src_id.to_string());
                }
            }
        }

        if is_default_root {
            continue;
        }
        let name = if name.is_empty() {
            "Electerm Group".to_string()
        } else {
            name
        };
        let explicit_parent = obj
            .get("parentId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "default")
            .map(str::to_string);

        if !by_id.contains_key(src_id) {
            order.push(src_id.to_string());
            by_id.insert(
                src_id.to_string(),
                RawGroup {
                    name,
                    parent_src: explicit_parent,
                },
            );
        }
    }

    // Merge parent links from `bookmarkGroupIds` when explicit `parentId` was absent.
    for (cid, pid) in child_to_parent {
        if let Some(g) = by_id.get_mut(&cid) {
            if g.parent_src.is_none() {
                g.parent_src = Some(pid);
            }
        }
    }

    // Pre-mint deterministic IDs in document order.
    for src_id in &order {
        let neko_id = id_mint.mint("group", src_id);
        group_id_map.insert(src_id.clone(), neko_id);
    }

    // Cycle-safe parent-first topological emission.
    let mut emitted: HashSet<String> = HashSet::new();
    let mut pending: Vec<String> = order;
    let mut cycle_broken = false;

    while !pending.is_empty() {
        let before = pending.len();
        let mut next = Vec::new();
        for src_id in pending {
            let Some(raw) = by_id.get(&src_id) else {
                continue;
            };
            let parent_src = raw.parent_src.as_deref().filter(|p| by_id.contains_key(*p));
            let parent_ready = match parent_src {
                None => true,
                Some(p) if p == src_id => {
                    cycle_broken = true;
                    true
                }
                Some(p) => emitted.contains(p),
            };
            if !parent_ready {
                next.push(src_id);
                continue;
            }
            let parent_neko = parent_src
                .filter(|p| *p != src_id && depth_of(&by_id, p) < MAX_DEPTH)
                .and_then(|p| group_id_map.get(p).cloned());
            out_groups.push(Group {
                id: group_id_map[&src_id].clone(),
                name: raw.name.clone(),
                parent_id: parent_neko,
                color: None,
                sort_order: out_groups.len() as i64,
                created_at: 0,
                updated_at: 0,
                extra: Extra::new(),
            });
            emitted.insert(src_id);
        }
        if next.len() == before {
            // Break cycle by promoting the first remaining node to top level.
            cycle_broken = true;
            let first = next.remove(0);
            if let Some(raw) = by_id.get(&first) {
                out_groups.push(Group {
                    id: group_id_map[&first].clone(),
                    name: raw.name.clone(),
                    parent_id: None,
                    color: None,
                    sort_order: out_groups.len() as i64,
                    created_at: 0,
                    updated_at: 0,
                    extra: Extra::new(),
                });
                emitted.insert(first);
            }
        }
        pending = next;
    }

    if cycle_broken {
        warnings.push(
            "Electerm bookmarkGroups contained a folder cycle; cyclic folder(s) were moved to top level"
                .into(),
        );
    }

    let bookmark_to_neko_group: HashMap<String, String> = bookmark_to_src_group
        .into_iter()
        .filter_map(|(bid, gid)| group_id_map.get(&gid).map(|nid| (bid, nid.clone())))
        .collect();

    (group_id_map, bookmark_to_neko_group)
}

fn depth_of(by_id: &HashMap<String, RawGroup>, start: &str) -> usize {
    let mut depth = 0;
    let mut cur = Some(start);
    let mut seen = HashSet::new();
    while let Some(id) = cur {
        if !seen.insert(id) || depth > MAX_DEPTH {
            return MAX_DEPTH;
        }
        depth += 1;
        cur = by_id.get(id).and_then(|g| g.parent_src.as_deref());
    }
    depth
}

#[allow(clippy::too_many_arguments)]
fn parse_electerm_bookmark(
    b: &serde_json::Map<String, Value>,
    group_id_map: &HashMap<String, String>,
    bookmark_to_group: &HashMap<String, String>,
    doc: &mut ExportDoc,
    warnings: &mut Vec<String>,
    dropped_secrets: &mut usize,
    unsupported_types: &mut BTreeMap<String, usize>,
    id_mint: &mut IdMint,
) {
    let btype = b
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("ssh")
        .trim()
        .to_ascii_lowercase();
    let title_raw = b
        .get("title")
        .or_else(|| b.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let title = common::sanitize_line(title_raw, 256);

    // Always inspect and drop secret fields regardless of session kind.
    for key in ["password", "passphrase", "privateKey"] {
        if is_non_empty_json_str(b.get(key)) {
            *dropped_secrets += 1;
        }
    }
    if let Some(proxy_obj) = b.get("proxy").and_then(Value::as_object) {
        if is_non_empty_json_str(proxy_obj.get("proxyPassword"))
            || is_non_empty_json_str(proxy_obj.get("password"))
        {
            *dropped_secrets += 1;
        }
    }
    if let Some(hops) = b.get("connectionHopping").and_then(Value::as_array) {
        for hop in hops.iter().filter_map(Value::as_object) {
            for key in ["password", "passphrase", "privateKey"] {
                if is_non_empty_json_str(hop.get(key)) {
                    *dropped_secrets += 1;
                }
            }
        }
    }

    let src_id = b
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let group_id = src_id
        .and_then(|sid| bookmark_to_group.get(sid).cloned())
        .or_else(|| {
            b.get("groupId")
                .or_else(|| b.get("group"))
                .and_then(Value::as_str)
                .and_then(|gid| group_id_map.get(gid).cloned())
        });

    let (final_title, session) = match btype.as_str() {
        "" | "ssh" => {
            let (host, extracted_user, host_dropped) =
                common::sanitize_host_and_user(b.get("host").and_then(Value::as_str).unwrap_or(""));
            if host_dropped {
                *dropped_secrets += 1;
            }
            if host.is_empty() {
                warnings.push(format!(
                    "Electerm SSH bookmark {title:?} skipped: missing host"
                ));
                return;
            }
            let title = if title.is_empty() {
                host.clone()
            } else {
                title
            };
            let port = json_u16(b.get("port")).filter(|&p| p > 0).unwrap_or(22);
            let username = b
                .get("username")
                .or_else(|| b.get("user"))
                .and_then(Value::as_str)
                .and_then(|u| common::sanitize_optional_line(u, 256))
                .or(extracted_user)
                .unwrap_or_default();

            let mut ssh = SshSession {
                host,
                port,
                username,
                ..Default::default()
            };

            if let Some(raw_kp) = b.get("privateKeyPath").and_then(Value::as_str) {
                let (kp_opt, kp_dropped) = common::sanitize_key_path(raw_kp);
                if kp_dropped {
                    *dropped_secrets += 1;
                } else if let Some(kp) = kp_opt {
                    if kp.to_ascii_lowercase().ends_with(".ppk") {
                        warnings.push(format!(
                            "Electerm bookmark {title:?}: key file is in .ppk format; convert it to OpenSSH format to use it in NekoTerm"
                        ));
                    }
                    ssh.key_path = Some(kp);
                }
            }

            if b.get("x11").and_then(Value::as_bool) == Some(true) {
                // Always Restricted, never Trusted.
                ssh.x11 = X11Mode::Restricted;
            }

            if let Some(ms) = json_u64(b.get("keepaliveInterval")) {
                if ms > 0 {
                    ssh.keepalive_interval_secs =
                        Some((ms / 1000).max(1).min(u64::from(u32::MAX)) as u32);
                }
            }

            if let Some(dir) = b
                .get("startDirectory")
                .and_then(Value::as_str)
                .and_then(|s| common::sanitize_optional_line(s, MAX_FIELD_LEN))
            {
                ssh.start_directory = Some(dir);
            }

            if let Some(proxy_val) = b.get("proxy") {
                ssh.proxy = parse_electerm_proxy(proxy_val, dropped_secrets);
            }

            if let Some(tunnels) = b.get("sshTunnels").and_then(Value::as_array) {
                for t in tunnels {
                    if let Some(fwd) = parse_electerm_tunnel(&title, t, warnings) {
                        ssh.forwards.push(fwd);
                    }
                }
            }

            if let Some(hops) = b.get("connectionHopping").and_then(Value::as_array) {
                for (i, hop) in hops.iter().filter_map(Value::as_object).enumerate() {
                    let (hh, hu_from_host, hdrop) = common::sanitize_host_and_user(
                        hop.get("host").and_then(Value::as_str).unwrap_or(""),
                    );
                    if hdrop {
                        *dropped_secrets += 1;
                    }
                    if hh.is_empty() {
                        continue;
                    }
                    let hp = json_u16(hop.get("port")).filter(|&p| p > 0).unwrap_or(22);
                    let hu = hop
                        .get("username")
                        .or_else(|| hop.get("user"))
                        .and_then(Value::as_str)
                        .and_then(|u| common::sanitize_optional_line(u, 256))
                        .or(hu_from_host)
                        .unwrap_or_default();
                    let hop_id = common::deterministic_id(
                        "electerm",
                        "hop",
                        &format!("{}\0hop\0{i}", src_id.unwrap_or(&title)),
                    );
                    let hop_key_path = match hop.get("privateKeyPath").and_then(Value::as_str) {
                        Some(raw) => {
                            let (kp, dropped) = common::sanitize_key_path(raw);
                            if dropped {
                                *dropped_secrets += 1;
                            }
                            kp
                        }
                        None => None,
                    };
                    ssh.jump_chain.push(JumpHost::Inline(InlineHost {
                        id: hop_id,
                        host: hh,
                        port: hp,
                        username: hu,
                        auth_order: crate::model::default_auth_order(),
                        key_path: hop_key_path,
                        use_agent: true,
                        extra: Extra::new(),
                    }));
                }
            }

            if let Some(env_obj) = b.get("env").and_then(Value::as_object) {
                for (k, v) in env_obj {
                    let ck = common::sanitize_line(k, 128);
                    if ck.is_empty() {
                        continue;
                    }
                    if let Some(vs) = v.as_str() {
                        ssh.env.insert(ck, common::sanitize_line(vs, 1024));
                    }
                }
            }

            (title, Session::Ssh(ssh))
        }
        "telnet" => {
            let (host, extracted_user, host_dropped) =
                common::sanitize_host_and_user(b.get("host").and_then(Value::as_str).unwrap_or(""));
            if host_dropped {
                *dropped_secrets += 1;
            }
            if host.is_empty() {
                warnings.push(format!(
                    "Electerm Telnet bookmark {title:?} skipped: missing host"
                ));
                return;
            }
            let title = if title.is_empty() {
                host.clone()
            } else {
                title
            };
            let port = json_u16(b.get("port")).filter(|&p| p > 0).unwrap_or(23);
            let username = b
                .get("username")
                .or_else(|| b.get("user"))
                .and_then(Value::as_str)
                .and_then(|u| common::sanitize_optional_line(u, 256))
                .or(extracted_user);
            (
                title,
                Session::Telnet(TelnetSession {
                    host,
                    port,
                    login: username.map(|u| TelnetLogin {
                        username: u,
                        require_remote_echo: true,
                        extra: Extra::new(),
                    }),
                    ..Default::default()
                }),
            )
        }
        "serial" => {
            let port = b
                .get("path")
                .or_else(|| b.get("port"))
                .and_then(Value::as_str)
                .and_then(|s| common::sanitize_optional_line(s, 256))
                .unwrap_or_default();
            if port.is_empty() {
                warnings.push(format!(
                    "Electerm Serial bookmark {title:?} skipped: missing port path"
                ));
                return;
            }
            let title = if title.is_empty() {
                port.clone()
            } else {
                title
            };
            let baud = json_u64(b.get("baudRate"))
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&v| v > 0 && v <= 100_000_000)
                .unwrap_or(115_200);
            let data_bits = json_u16(b.get("dataBits"))
                .and_then(|v| u8::try_from(v).ok())
                .filter(|v| (5..=8).contains(v))
                .unwrap_or(8);
            let stop_bits = json_u16(b.get("stopBits"))
                .and_then(|v| u8::try_from(v).ok())
                .filter(|v| (1..=2).contains(v))
                .unwrap_or(1);
            let parity = match b
                .get("parity")
                .and_then(Value::as_str)
                .unwrap_or("none")
                .to_ascii_lowercase()
                .as_str()
            {
                "odd" => SerialParity::Odd,
                "even" => SerialParity::Even,
                _ => SerialParity::None,
            };
            let flow = if b.get("rtscts").and_then(Value::as_bool) == Some(true) {
                SerialFlow::RtsCts
            } else if b.get("xon").and_then(Value::as_bool) == Some(true)
                || b.get("xoff").and_then(Value::as_bool) == Some(true)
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
        "rdp" => {
            let (host, extracted_user, host_dropped) =
                common::sanitize_host_and_user(b.get("host").and_then(Value::as_str).unwrap_or(""));
            if host_dropped {
                *dropped_secrets += 1;
            }
            if host.is_empty() {
                warnings.push(format!(
                    "Electerm RDP bookmark {title:?} skipped: missing host"
                ));
                return;
            }
            let title = if title.is_empty() {
                host.clone()
            } else {
                title
            };
            let port = json_u16(b.get("port")).filter(|&p| p > 0).unwrap_or(3389);
            let username = b
                .get("username")
                .or_else(|| b.get("user"))
                .and_then(Value::as_str)
                .and_then(|u| common::sanitize_optional_line(u, 256))
                .or(extracted_user)
                .unwrap_or_default();
            let domain = b
                .get("domain")
                .and_then(Value::as_str)
                .and_then(|d| common::sanitize_optional_line(d, 256));
            (
                title,
                Session::Rdp(RdpSession {
                    host,
                    port,
                    username,
                    domain,
                    ..Default::default()
                }),
            )
        }
        "vnc" => {
            let (host, extracted_user, host_dropped) =
                common::sanitize_host_and_user(b.get("host").and_then(Value::as_str).unwrap_or(""));
            if host_dropped {
                *dropped_secrets += 1;
            }
            if host.is_empty() {
                warnings.push(format!(
                    "Electerm VNC bookmark {title:?} skipped: missing host"
                ));
                return;
            }
            let title = if title.is_empty() {
                host.clone()
            } else {
                title
            };
            let port = json_u16(b.get("port")).filter(|&p| p > 0).unwrap_or(5900);
            let username = b
                .get("username")
                .or_else(|| b.get("user"))
                .and_then(Value::as_str)
                .and_then(|u| common::sanitize_optional_line(u, 256))
                .or(extracted_user)
                .unwrap_or_default();
            (
                title,
                Session::Vnc(VncSession {
                    host,
                    port,
                    username,
                    ..Default::default()
                }),
            )
        }
        "local" => {
            let mut local = LocalSession::default();
            if let Some(cmd) = b
                .get("command")
                .or_else(|| b.get("shell"))
                .and_then(Value::as_str)
                .and_then(common::split_commandline)
            {
                local.shell = Some(cmd.0);
                local.args = cmd.1;
            }
            if let Some(dir) = b
                .get("startDirectory")
                .and_then(Value::as_str)
                .and_then(|s| common::sanitize_optional_line(s, MAX_FIELD_LEN))
            {
                local.start_directory = Some(dir);
            }
            let title = if title.is_empty() {
                "Electerm Local".to_string()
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
            return;
        }
    };

    let nat_key = match src_id {
        Some(sid) => sid.to_string(),
        None => format!("{btype}\0{final_title}\0{}", session.host()),
    };
    let mut bm = Bookmark::new(&final_title, session);
    bm.id = id_mint.mint("bookmark", &nat_key);
    bm.group_id = group_id;
    bm.description = b
        .get("description")
        .and_then(Value::as_str)
        .map(|s| common::sanitize_line(s, 1024))
        .unwrap_or_default();
    bm.created_at = 0;
    bm.updated_at = 0;
    doc.bookmarks.push(bm);
}

fn parse_electerm_proxy(v: &Value, dropped_secrets: &mut usize) -> Option<Proxy> {
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return None;
        }
        let lower = trimmed.to_ascii_lowercase();
        let (is_socks, rest) = if let Some(r) = lower.strip_prefix("socks5://") {
            (true, &trimmed[trimmed.len() - r.len()..])
        } else if let Some(r) = lower.strip_prefix("http://") {
            (false, &trimmed[trimmed.len() - r.len()..])
        } else {
            let r = lower.strip_prefix("https://")?;
            (false, &trimmed[trimmed.len() - r.len()..])
        };
        let (username, host_port) = match rest.rfind('@') {
            Some(at) => {
                let userinfo = &rest[..at];
                let user = match userinfo.split_once(':') {
                    Some((u, _pw)) => {
                        *dropped_secrets += 1;
                        common::sanitize_optional_line(u, 256)
                    }
                    None => common::sanitize_optional_line(userinfo, 256),
                };
                (user, &rest[at + 1..])
            }
            None => (None, rest),
        };
        let host_port = host_port.trim_end_matches('/');
        let (host_raw, port_raw) = host_port.rsplit_once(':')?;
        let host = common::sanitize_optional_line(host_raw, MAX_FIELD_LEN)?;
        let port = common::parse_port(port_raw)?;
        return Some(if is_socks {
            Proxy::Socks5 {
                host,
                port,
                username,
            }
        } else {
            Proxy::Http {
                host,
                port,
                username,
            }
        });
    }
    let obj = v.as_object()?;
    let raw_host = obj
        .get("proxyIp")
        .or_else(|| obj.get("host"))
        .and_then(Value::as_str)?;
    let (host_opt, extracted_user, host_dropped) = common::sanitize_proxy_host(raw_host);
    if host_dropped {
        *dropped_secrets += 1;
    }
    let host = host_opt?;
    let kind = obj
        .get("proxyType")
        .or_else(|| obj.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("socks5")
        .trim()
        .to_ascii_lowercase();
    let username = obj
        .get("proxyUsername")
        .or_else(|| obj.get("username"))
        .and_then(Value::as_str)
        .and_then(|s| common::sanitize_optional_line(s, 256))
        .or(extracted_user);
    match kind.as_str() {
        "socks5" | "5" => {
            let port = json_u16(obj.get("proxyPort").or_else(|| obj.get("port")))
                .filter(|&p| p > 0)
                .unwrap_or(1080);
            Some(Proxy::Socks5 {
                host,
                port,
                username,
            })
        }
        "http" | "https" => {
            let port = json_u16(obj.get("proxyPort").or_else(|| obj.get("port")))
                .filter(|&p| p > 0)
                .unwrap_or(8080);
            Some(Proxy::Http {
                host,
                port,
                username,
            })
        }
        _ => None,
    }
}

fn parse_electerm_tunnel(
    title: &str,
    v: &Value,
    warnings: &mut Vec<String>,
) -> Option<PortForward> {
    let obj = v.as_object()?;
    let kind = obj.get("sshTunnel").and_then(Value::as_str)?.trim();
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .and_then(|s| common::sanitize_optional_line(s, 128))
        .unwrap_or_default();
    let local_host = obj
        .get("sshTunnelLocalHost")
        .and_then(Value::as_str)
        .and_then(|s| common::sanitize_optional_line(s, 256));
    let local_port = json_u16(obj.get("sshTunnelLocalPort")).filter(|&p| p > 0);
    let remote_host = obj
        .get("sshTunnelRemoteHost")
        .and_then(Value::as_str)
        .and_then(|s| common::sanitize_optional_line(s, 256));
    let remote_port = json_u16(obj.get("sshTunnelRemotePort")).filter(|&p| p > 0);

    let fwd = match kind {
        "forwardLocal" => {
            let bp = local_port?;
            let dh = remote_host?;
            let dp = remote_port?;
            PortForward::Local {
                name,
                bind_host: local_host,
                bind_port: bp,
                dest_host: dh,
                dest_port: dp,
            }
        }
        "forwardRemote" => {
            let bp = remote_port?;
            let dh = local_host.unwrap_or_else(|| "127.0.0.1".into());
            let dp = local_port?;
            PortForward::Remote {
                name,
                bind_host: remote_host,
                bind_port: bp,
                dest_host: dh,
                dest_port: dp,
            }
        }
        "dynamicForward" => {
            let bp = local_port?;
            PortForward::Dynamic {
                name,
                bind_host: local_host,
                bind_port: bp,
            }
        }
        _ => return None,
    };
    if fwd.problem().is_some() {
        return None;
    }
    if let Some(bh) = fwd.bind_host() {
        if common::is_non_loopback_bind(bh) {
            warnings.push(format!(
                "Electerm bookmark {title:?}: port forward listens on non-loopback address {bh}"
            ));
        }
    }
    Some(fwd)
}

fn extract_electerm_themes(root: &Value, id_mint: &mut IdMint) -> Vec<Theme> {
    let mut out = Vec::new();
    let Some(obj) = root.as_object() else {
        return out;
    };
    for key in ["terminalThemes", "themes"] {
        if let Some(arr) = obj.get(key).and_then(Value::as_array) {
            for item in arr {
                if out.len() >= MAX_THEMES {
                    break;
                }
                if let Some(t) = parse_electerm_theme_obj(item, id_mint) {
                    out.push(t);
                }
            }
        }
    }
    out
}

fn parse_electerm_theme_obj(v: &Value, id_mint: &mut IdMint) -> Option<Theme> {
    let obj = v.as_object()?;
    let cfg = obj
        .get("themeConfig")
        .and_then(Value::as_object)
        .unwrap_or(obj);

    let col = |k: &str| {
        cfg.get(k)
            .and_then(Value::as_str)
            .and_then(common::parse_color_flexible)
    };
    let fg = col("foreground")?;
    let bg = col("background")?;

    let keys: [(&str, Option<&str>); 16] = [
        ("black", None),
        ("red", None),
        ("green", None),
        ("yellow", None),
        ("blue", None),
        ("magenta", Some("purple")),
        ("cyan", None),
        ("white", None),
        ("brightBlack", None),
        ("brightRed", None),
        ("brightGreen", None),
        ("brightYellow", None),
        ("brightBlue", None),
        ("brightMagenta", Some("brightPurple")),
        ("brightCyan", None),
        ("brightWhite", None),
    ];
    let mut ansi = [Color::default(); 16];
    for (i, (primary, alt)) in keys.iter().enumerate() {
        ansi[i] = col(primary).or_else(|| alt.and_then(col))?;
    }

    let cursor = col("cursor").or_else(|| col("cursorColor"));
    let cursor_text = col("cursorAccent");
    let selection_bg = col("selectionBackground").or_else(|| col("selection"));
    let selection_fg = col("selectionForeground");

    let name = obj
        .get("name")
        .or_else(|| obj.get("title"))
        .and_then(Value::as_str)
        .and_then(|s| common::sanitize_optional_line(s, 128))
        .unwrap_or_else(|| "Electerm Theme".to_string());
    let key = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&name);
    let id = id_mint.mint("theme", key);
    Some(common::build_theme(
        id,
        name,
        "Imported from Electerm".into(),
        fg,
        bg,
        cursor,
        cursor_text,
        selection_bg,
        selection_fg,
        ansi,
    ))
}

fn is_non_empty_json_str(v: Option<&Value>) -> bool {
    v.and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
}

fn json_u16(v: Option<&Value>) -> Option<u16> {
    let v = v?;
    if let Some(n) = v.as_u64() {
        return u16::try_from(n).ok();
    }
    if let Some(s) = v.as_str() {
        return s.trim().parse().ok();
    }
    None
}

fn json_u64(v: Option<&Value>) -> Option<u64> {
    let v = v?;
    if let Some(n) = v.as_u64() {
        return Some(n);
    }
    if let Some(s) = v.as_str() {
        return s.trim().parse().ok();
    }
    None
}
