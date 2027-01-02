//! MobaXterm `.mxtsessions` importer.

use std::collections::{BTreeMap, HashMap};

use crate::error::Result;
use crate::exchange::ExportDoc;
use crate::importers::common::{self, IdMint, MAX_BOOKMARKS, MAX_DEPTH, MAX_FIELD_LEN, MAX_GROUPS};
use crate::importers::{CompetitorFormat, ParsedImport};
use crate::model::{
    Bookmark, Extra, Group, InlineHost, JumpHost, PortForward, RdpSession, SerialFlow,
    SerialParity, SerialSession, Session, SshSession, SshTransport, TelnetLogin, TelnetSession,
    VncSession, X11Mode,
};

/// True when `text` looks like a MobaXterm `.mxtsessions` INI export.
pub fn looks_like_mobaxterm(text: &str) -> bool {
    let clean = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut has_bookmarks_section = false;
    let mut has_moba_markers = false;
    for raw in clean.lines().take(200) {
        let l = raw.trim();
        if l.eq_ignore_ascii_case("[Bookmarks]")
            || (l
                .get(..11)
                .is_some_and(|p| p.eq_ignore_ascii_case("[Bookmarks_"))
                && l.ends_with(']'))
        {
            has_bookmarks_section = true;
        } else if l.starts_with("SubRep=") || l.starts_with("ImgNum=") || l.contains("=#") {
            has_moba_markers = true;
        }
        if has_bookmarks_section && has_moba_markers {
            return true;
        }
    }
    false
}

pub fn parse(text: &str) -> Result<ParsedImport> {
    let clean = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut doc = ExportDoc::empty();
    let mut warnings: Vec<String> = Vec::new();
    let mut dropped_secrets: usize = 0;
    let mut unsupported_protos: BTreeMap<String, usize> = BTreeMap::new();
    let mut id_mint = IdMint::new("mobaxterm");

    // Canonical path -> Group ID (emitted parent-first).
    let mut groups_by_path: HashMap<String, String> = HashMap::new();

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Section {
        Other,
        Bookmarks,
        Passwords,
    }

    let mut section = Section::Other;
    let mut current_group_path = String::new();
    let mut current_group_id: Option<String> = None;
    let mut pending_lines: Vec<(String, String)> = Vec::new();

    // Helper closure to flush a bookmark section's session entries once SubRep is known.
    let flush_section = |entries: &mut Vec<(String, String)>,
                         group_path: &str,
                         group_id: &Option<String>,
                         doc: &mut ExportDoc,
                         warnings: &mut Vec<String>,
                         dropped_secrets: &mut usize,
                         unsupported_protos: &mut BTreeMap<String, usize>,
                         id_mint: &mut IdMint| {
        for (raw_title, raw_val) in entries.drain(..) {
            if doc.bookmarks.len() >= MAX_BOOKMARKS {
                break;
            }
            parse_session_entry(
                &raw_title,
                &raw_val,
                group_path,
                group_id,
                doc,
                warnings,
                dropped_secrets,
                unsupported_protos,
                id_mint,
            );
        }
    };

    for raw in clean.lines() {
        let line = raw.strip_suffix('\r').unwrap_or(raw).trim();
        if line.is_empty() || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            if section == Section::Bookmarks {
                flush_section(
                    &mut pending_lines,
                    &current_group_path,
                    &current_group_id,
                    &mut doc,
                    &mut warnings,
                    &mut dropped_secrets,
                    &mut unsupported_protos,
                    &mut id_mint,
                );
            }
            let header = &line[1..line.len() - 1];
            if header.eq_ignore_ascii_case("Bookmarks")
                || header
                    .get(..10)
                    .is_some_and(|p| p.eq_ignore_ascii_case("Bookmarks_"))
            {
                section = Section::Bookmarks;
                current_group_path.clear();
                current_group_id = None;
            } else if header.eq_ignore_ascii_case("Passwords")
                || header.eq_ignore_ascii_case("Credentials")
            {
                section = Section::Passwords;
            } else {
                section = Section::Other;
            }
            continue;
        }

        let Some((k, v)) = line.split_once('=') else {
            continue;
        };

        match section {
            Section::Passwords => {
                if !v.trim().is_empty() {
                    dropped_secrets += 1;
                }
            }
            Section::Bookmarks => {
                let key = k.trim();
                let val = v.trim();
                if key.eq_ignore_ascii_case("SubRep") {
                    current_group_path = val.to_string();
                    current_group_id = ensure_group_chain(
                        val,
                        &mut groups_by_path,
                        &mut doc.groups,
                        &mut warnings,
                    );
                } else if key.eq_ignore_ascii_case("ImgNum") {
                    // Folder icon index, ignored.
                } else if val.starts_with('#') {
                    pending_lines.push((key.to_string(), val.to_string()));
                }
            }
            Section::Other => {}
        }
    }

    if section == Section::Bookmarks {
        flush_section(
            &mut pending_lines,
            &current_group_path,
            &current_group_id,
            &mut doc,
            &mut warnings,
            &mut dropped_secrets,
            &mut unsupported_protos,
            &mut id_mint,
        );
    }

    if !unsupported_protos.is_empty() {
        let total: usize = unsupported_protos.values().sum();
        let kinds: Vec<String> = unsupported_protos
            .iter()
            .map(|(k, v)| format!("{k}: {v}"))
            .collect();
        warnings.push(format!(
            "skipped {total} MobaXterm session(s) with unsupported protocol ({})",
            kinds.join(", ")
        ));
    }
    common::warn_dropped_secrets(&mut warnings, dropped_secrets, "MobaXterm");

    Ok(ParsedImport {
        format: CompetitorFormat::MobaXterm,
        doc,
        warnings,
        dropped_secrets,
    })
}

fn ensure_group_chain(
    sub_rep: &str,
    groups_by_path: &mut HashMap<String, String>,
    groups: &mut Vec<Group>,
    warnings: &mut Vec<String>,
) -> Option<String> {
    let mut parent_id: Option<String> = None;
    let mut path_acc = String::new();
    let mut depth = 0;

    for raw_seg in sub_rep.split(['\\', '/']) {
        let seg = common::sanitize_line(&unescape_moba(raw_seg), 128);
        if seg.is_empty() {
            continue;
        }
        depth += 1;
        if depth > MAX_DEPTH {
            warnings.push(format!(
                "MobaXterm folder path exceeded maximum depth ({MAX_DEPTH}); nested folders flattened"
            ));
            break;
        }
        if !path_acc.is_empty() {
            path_acc.push('/');
        }
        path_acc.push_str(&seg);
        if let Some(existing) = groups_by_path.get(&path_acc) {
            parent_id = Some(existing.clone());
            continue;
        }
        if groups.len() >= MAX_GROUPS {
            break;
        }
        let id = common::deterministic_id("mobaxterm", "group", &path_acc);
        groups.push(Group {
            id: id.clone(),
            name: seg,
            parent_id: parent_id.clone(),
            color: None,
            sort_order: groups.len() as i64,
            created_at: 0,
            updated_at: 0,
            extra: Extra::new(),
        });
        groups_by_path.insert(path_acc.clone(), id.clone());
        parent_id = Some(id);
    }

    parent_id
}

fn unescape_moba(s: &str) -> String {
    s.replace("__PERCENT__", "%")
        .replace("__DIESE__", "#")
        .replace("__PIPE__", "|")
}

#[allow(clippy::too_many_arguments)]
fn parse_session_entry(
    raw_title: &str,
    raw_val: &str,
    group_path: &str,
    group_id: &Option<String>,
    doc: &mut ExportDoc,
    warnings: &mut Vec<String>,
    dropped_secrets: &mut usize,
    unsupported_protos: &mut BTreeMap<String, usize>,
    id_mint: &mut IdMint,
) {
    // Format: #<icon>#<proto>%<field1>%<field2>%...#<trailing>#...
    let Some(after_first_hash) = raw_val.strip_prefix('#') else {
        return;
    };
    let Some((_icon, rest)) = after_first_hash.split_once('#') else {
        return;
    };
    let (proto_block, trailing) = match rest.split_once('#') {
        Some((head, tail)) => (head, tail),
        None => (rest, ""),
    };
    let fields: Vec<String> = proto_block.split('%').map(unescape_moba).collect();
    let Some(proto_code) = fields.first().map(|s| s.trim()) else {
        return;
    };

    let title = common::sanitize_line(&unescape_moba(raw_title), 256);
    let title = if title.is_empty() {
        "MobaXterm Session".to_string()
    } else {
        title
    };

    let get_field = |idx: usize| -> &str { fields.get(idx).map_or("", String::as_str) };

    let session = match proto_code {
        "0" => {
            // SSH: 0%host%port%user%...%x11%comp%startup_cmd%gw_host%gw_port%gw_user%...%key_path
            let (host, extracted_user, host_dropped) = common::sanitize_host_and_user(get_field(1));
            if host_dropped {
                *dropped_secrets += 1;
            }
            if host.is_empty() {
                warnings.push(format!(
                    "MobaXterm SSH session {title:?} skipped: missing host"
                ));
                return;
            }
            let port = common::parse_port(get_field(2)).unwrap_or(22);
            let username = common::sanitize_optional_line(get_field(3), 256)
                .or(extracted_user)
                .unwrap_or_default();
            let mut ssh = SshSession {
                host,
                port,
                username,
                ..Default::default()
            };

            // Field 5: X11 forwarding (-1 or 1 = enabled, 0 = disabled). Never Trusted.
            let x11_raw = get_field(5).trim();
            if x11_raw == "-1" || x11_raw == "1" {
                ssh.x11 = X11Mode::Restricted;
            }

            // Field 7: Startup / Execute command.
            if let Some(cmd) = common::sanitize_optional_line(get_field(7), MAX_FIELD_LEN) {
                ssh.startup_input = Some(cmd);
            }

            // Fields 8, 9, 10: SSH gateway / jump host(s).
            let gw_hosts = get_field(8).trim();
            if !gw_hosts.is_empty() {
                let gw_ports: Vec<&str> = get_field(9).split([';', ',', '|']).collect();
                let gw_users: Vec<&str> = get_field(10).split([';', ',', '|']).collect();
                for (i, raw_gw) in gw_hosts.split([';', ',', '|']).enumerate() {
                    let (gh, guser_from_host, gdrop) = common::sanitize_host_and_user(raw_gw);
                    if gdrop {
                        *dropped_secrets += 1;
                    }
                    if gh.is_empty() {
                        continue;
                    }
                    let gp = gw_ports
                        .get(i)
                        .and_then(|s| common::parse_port(s))
                        .unwrap_or(22);
                    let gu = gw_users
                        .get(i)
                        .and_then(|s| common::sanitize_optional_line(s, 256))
                        .or(guser_from_host)
                        .unwrap_or_default();
                    let hop_id = common::deterministic_id(
                        "mobaxterm",
                        "hop",
                        &format!("{group_path}\0{title}\0{proto_code}\0hop\0{i}"),
                    );
                    ssh.jump_chain.push(JumpHost::Inline(InlineHost {
                        id: hop_id,
                        host: gh,
                        port: gp,
                        username: gu,
                        auth_order: crate::model::default_auth_order(),
                        key_path: None,
                        use_agent: true,
                        extra: Extra::new(),
                    }));
                }
            }

            // Field 14: Private key path (MobaXterm standard position; some versions place it at 15).
            let (key14, drop14) = common::sanitize_key_path(get_field(14));
            if drop14 {
                *dropped_secrets += 1;
            }
            let key_candidate = key14
                .filter(|k| !matches!(k.as_str(), "-1" | "0" | "1"))
                .or_else(|| {
                    let (key15, drop15) = common::sanitize_key_path(get_field(15));
                    if drop15 {
                        *dropped_secrets += 1;
                    }
                    key15.filter(|k| {
                        (k.contains('/') || k.contains('\\'))
                            && !k.starts_with("L:")
                            && !k.starts_with("R:")
                            && !k.starts_with("D:")
                    })
                });
            if let Some(key) = key_candidate {
                ssh.key_path = Some(key);
            }

            // Optional port forwards in fields or trailing metadata (e.g. `L8080:127.0.0.1:80`).
            parse_moba_forwards(&title, &fields, trailing, &mut ssh.forwards, warnings);

            Session::Ssh(ssh)
        }
        "11" => {
            // Mosh: 11%host%port%user%...; only these three are read.
            let (host, extracted_user, host_dropped) = common::sanitize_host_and_user(get_field(1));
            if host_dropped {
                *dropped_secrets += 1;
            }
            if host.is_empty() {
                warnings.push(format!(
                    "MobaXterm Mosh session {title:?} skipped: missing host"
                ));
                return;
            }
            Session::Ssh(SshSession {
                host,
                port: common::parse_port(get_field(2)).unwrap_or(22),
                username: common::sanitize_optional_line(get_field(3), 256)
                    .or(extracted_user)
                    .unwrap_or_default(),
                transport: SshTransport::Mosh,
                ..Default::default()
            })
        }
        "1" => {
            // Telnet: 1%host%port%user%...
            let (host, extracted_user, host_dropped) = common::sanitize_host_and_user(get_field(1));
            if host_dropped {
                *dropped_secrets += 1;
            }
            if host.is_empty() {
                warnings.push(format!(
                    "MobaXterm Telnet session {title:?} skipped: missing host"
                ));
                return;
            }
            let port = common::parse_port(get_field(2)).unwrap_or(23);
            let username = common::sanitize_optional_line(get_field(3), 256).or(extracted_user);
            Session::Telnet(TelnetSession {
                host,
                port,
                login: username.map(|u| TelnetLogin {
                    username: u,
                    require_remote_echo: true,
                    extra: Extra::new(),
                }),
                ..Default::default()
            })
        }
        "4" => {
            // RDP: 4%host%port%user%...
            let (host, extracted_user, host_dropped) = common::sanitize_host_and_user(get_field(1));
            if host_dropped {
                *dropped_secrets += 1;
            }
            if host.is_empty() {
                warnings.push(format!(
                    "MobaXterm RDP session {title:?} skipped: missing host"
                ));
                return;
            }
            let port = common::parse_port(get_field(2)).unwrap_or(3389);
            let raw_user = common::sanitize_optional_line(get_field(3), 256)
                .or(extracted_user)
                .unwrap_or_default();
            let (domain, username) = match raw_user.split_once('\\') {
                Some((d, u)) if !d.is_empty() => (Some(d.to_string()), u.to_string()),
                _ => (None, raw_user),
            };
            Session::Rdp(RdpSession {
                host,
                port,
                username,
                domain,
                ..Default::default()
            })
        }
        "5" => {
            // VNC: 5%host%port%...
            let (host, _, host_dropped) = common::sanitize_host_and_user(get_field(1));
            if host_dropped {
                *dropped_secrets += 1;
            }
            if host.is_empty() {
                warnings.push(format!(
                    "MobaXterm VNC session {title:?} skipped: missing host"
                ));
                return;
            }
            let port = common::parse_port(get_field(2)).unwrap_or(5900);
            Session::Vnc(VncSession {
                host,
                port,
                ..Default::default()
            })
        }
        "8" => {
            // Serial: 8%port%baud%data_bits%stop_bits%parity%flow
            let port = common::sanitize_line(get_field(1), 256);
            if port.is_empty() {
                warnings.push(format!(
                    "MobaXterm Serial session {title:?} skipped: missing port"
                ));
                return;
            }
            let baud = get_field(2)
                .trim()
                .parse::<u32>()
                .ok()
                .filter(|&b| b > 0 && b <= 100_000_000)
                .unwrap_or(115_200);
            let data_bits = get_field(3)
                .trim()
                .parse::<u8>()
                .ok()
                .filter(|b| (5..=8).contains(b))
                .unwrap_or(8);
            let stop_bits = get_field(4)
                .trim()
                .parse::<u8>()
                .ok()
                .filter(|b| (1..=2).contains(b))
                .unwrap_or(1);
            let parity = match get_field(5).trim().to_ascii_lowercase().as_str() {
                "1" | "odd" | "o" => SerialParity::Odd,
                "2" | "even" | "e" => SerialParity::Even,
                _ => SerialParity::None,
            };
            let flow = match get_field(6).trim().to_ascii_lowercase().as_str() {
                "1" | "xon/xoff" | "xonxoff" | "software" => SerialFlow::XonXoff,
                "2" | "rts/cts" | "rtscts" | "hardware" => SerialFlow::RtsCts,
                _ => SerialFlow::None,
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
            let label = match other {
                "2" => "Rsh".to_string(),
                "3" => "Xdmcp".to_string(),
                "6" => "FTP".to_string(),
                "7" => "SFTP".to_string(),
                "9" => "Shell".to_string(),
                "10" => "Browser".to_string(),
                "12" => "S3".to_string(),
                "13" => "WSL".to_string(),
                "14" => "CMD".to_string(),
                _ => {
                    let clean = common::sanitize_line(other, 64);
                    if clean.is_empty() {
                        "unknown".to_string()
                    } else {
                        clean
                    }
                }
            };
            *unsupported_protos.entry(label).or_insert(0) += 1;
            return;
        }
    };

    let natural_key = format!("{group_path}\0{title}\0{proto_code}");
    let mut bm = Bookmark::new(&title, session);
    bm.id = id_mint.mint("bookmark", &natural_key);
    bm.group_id = group_id.clone();
    bm.created_at = 0;
    bm.updated_at = 0;
    doc.bookmarks.push(bm);
}

fn parse_moba_forwards(
    title: &str,
    fields: &[String],
    trailing: &str,
    out: &mut Vec<PortForward>,
    warnings: &mut Vec<String>,
) {
    // MobaXterm sometimes encodes forwards in SSH options (`-L 8080:127.0.0.1:80`, `-R ...`, `-D 1080`)
    // or semicolon-separated `L:8080:127.0.0.1:80` specs in a trailing field.
    let candidates = fields
        .iter()
        .skip(15)
        .map(String::as_str)
        .chain(trailing.split('#'));
    for chunk in candidates {
        for token in chunk.split([';', ',']) {
            let t = token.trim();
            if t.is_empty() {
                continue;
            }
            if let Some(rest) = t.strip_prefix("L:").or_else(|| t.strip_prefix("R:")) {
                let is_local = t.starts_with("L:");
                let parts: Vec<&str> = rest.split(':').collect();
                let parsed = match parts.as_slice() {
                    [bp, dh, dp] => common::parse_port(bp)
                        .zip(common::parse_port(dp))
                        .map(|(bp, dp)| (None, bp, *dh, dp)),
                    [bh, bp, dh, dp] => common::parse_port(bp)
                        .zip(common::parse_port(dp))
                        .map(|(bp, dp)| (common::sanitize_optional_line(bh, 256), bp, *dh, dp)),
                    _ => None,
                };
                if let Some((bind_host, bind_port, dh, dest_port)) = parsed {
                    let dest_host = common::sanitize_line(dh, 256);
                    let fwd = if is_local {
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
                                    "MobaXterm session {title:?}: port forward listens on non-loopback address {bh}"
                                ));
                            }
                        }
                        out.push(fwd);
                    }
                }
            } else if let Some(rest) = t.strip_prefix("D:") {
                let parts: Vec<&str> = rest.split(':').collect();
                let parsed = match parts.as_slice() {
                    [bp] => common::parse_port(bp).map(|bp| (None, bp)),
                    [bh, bp] => common::parse_port(bp)
                        .map(|bp| (common::sanitize_optional_line(bh, 256), bp)),
                    _ => None,
                };
                if let Some((bind_host, bind_port)) = parsed {
                    let fwd = PortForward::Dynamic {
                        name: String::new(),
                        bind_host,
                        bind_port,
                    };
                    if fwd.problem().is_none() {
                        if let Some(bh) = fwd.bind_host() {
                            if common::is_non_loopback_bind(bh) {
                                warnings.push(format!(
                                    "MobaXterm session {title:?}: dynamic forward listens on non-loopback address {bh}"
                                ));
                            }
                        }
                        out.push(fwd);
                    }
                }
            }
        }
    }
}
