//! Tailscale peer discovery via `tailscale status --json`.

use super::{
    DiscoveredHost, HostConnect, HostPlatform, HostSource, LOCAL_TIMEOUT, MAX_TAGS_PER_HOST,
    PROBE_ITEMS, RunOutcome, SourceStatus, run_bounded_cmd, sanitize_text, sort_hosts,
    validate_host_or_ip,
};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::net::Ipv4Addr;

#[derive(Debug, Deserialize, Default)]
struct TailscaleStatusJson {
    #[serde(rename = "BackendState", default)]
    backend_state: Option<String>,
    #[serde(rename = "Self", default)]
    self_node: Option<TailscalePeerJson>,
    #[serde(rename = "Peer", default)]
    peer: Option<BTreeMap<String, TailscalePeerJson>>,
}

#[derive(Debug, Deserialize, Default)]
struct TailscalePeerJson {
    #[serde(rename = "ID", default)]
    id: Option<String>,
    #[serde(rename = "HostName", default)]
    host_name: Option<String>,
    #[serde(rename = "DNSName", default)]
    dns_name: Option<String>,
    #[serde(rename = "TailscaleIPs", default)]
    tailscale_ips: Option<Vec<String>>,
    #[serde(rename = "OS", default)]
    os: Option<String>,
    #[serde(rename = "Online", default)]
    online: Option<bool>,
    #[serde(rename = "Tags", default)]
    tags: Option<Vec<String>>,
    #[serde(rename = "ExitNode", default)]
    exit_node: Option<bool>,
    #[serde(rename = "ExitNodeOption", default)]
    exit_node_option: Option<bool>,
}

/// Platform-specific fallback binary paths when `tailscale` is not on `PATH`.
pub fn fallback_paths(env: &dyn Fn(&str) -> Option<String>) -> Vec<String> {
    #[cfg(windows)]
    {
        let mut out = Vec::new();
        let join =
            |base: &str, rest: &str| format!("{}\\{}", base.trim_end_matches(['\\', '/']), rest);
        for key in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
            if let Some(dir) = env(key).filter(|v| !v.is_empty()) {
                let candidate = join(&dir, r"Tailscale\tailscale.exe");
                if !out.contains(&candidate) {
                    out.push(candidate);
                }
            }
        }
        out
    }
    #[cfg(target_os = "macos")]
    {
        let _ = env;
        vec!["/Applications/Tailscale.app/Contents/MacOS/Tailscale".into()]
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = env;
        Vec::new()
    }
}

fn run_tailscale_status() -> RunOutcome {
    match run_bounded_cmd("tailscale", &["status", "--json"], LOCAL_TIMEOUT) {
        RunOutcome::NotFound => {
            let candidates = fallback_paths(&|k| std::env::var(k).ok());
            for path in candidates {
                if std::path::Path::new(&path).is_file() {
                    return run_bounded_cmd(&path, &["status", "--json"], LOCAL_TIMEOUT);
                }
            }
            RunOutcome::NotFound
        }
        other => other,
    }
}

/// Pick the preferred Tailscale IP: IPv4 (`100.x` / any IPv4) first, else first valid IPv6.
fn preferred_ip(ips: &[String]) -> Option<String> {
    let mut first_valid: Option<String> = None;
    for raw in ips {
        let candidate = raw.trim();
        if !validate_host_or_ip(candidate) {
            continue;
        }
        if candidate.parse::<Ipv4Addr>().is_ok() {
            return Some(candidate.to_string());
        }
        if first_valid.is_none() {
            first_valid = Some(candidate.to_string());
        }
    }
    first_valid
}

/// Parse `tailscale status --json` output into sanitized peer hosts (skipping `Self`).
pub fn parse_status_json(stdout: &str) -> Result<(SourceStatus, Vec<DiscoveredHost>), String> {
    let parsed: TailscaleStatusJson = serde_json::from_str(stdout)
        .map_err(|e| sanitize_text(&format!("invalid JSON: {e}"), 200))?;

    let self_id = parsed
        .self_node
        .as_ref()
        .and_then(|s| s.id.as_deref())
        .map(|s| sanitize_text(s, 128))
        .filter(|s| !s.is_empty());

    let mut hosts = Vec::new();
    if let Some(peers) = parsed.peer {
        for (map_key, peer) in peers {
            if hosts.len() >= PROBE_ITEMS {
                break;
            }
            let raw_id = peer.id.as_deref().unwrap_or(map_key.as_str());
            let id = sanitize_text(raw_id, 128);
            if id.is_empty() {
                continue;
            }
            if self_id.as_deref() == Some(id.as_str()) {
                continue;
            }

            let dns_raw = peer
                .dns_name
                .as_deref()
                .map(|d| d.trim().trim_end_matches('.'))
                .unwrap_or("");
            let dns_valid = validate_host_or_ip(dns_raw).then(|| dns_raw.to_string());

            let ip = peer.tailscale_ips.as_deref().and_then(preferred_ip);

            let Some(connect_host) = dns_valid.clone().or_else(|| ip.clone()) else {
                continue;
            };

            let host_name = peer
                .host_name
                .as_deref()
                .map(|h| sanitize_text(h, 128))
                .filter(|h| !h.is_empty());

            let name = host_name.unwrap_or_else(|| {
                dns_valid
                    .as_deref()
                    .and_then(|d| d.split('.').next())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&connect_host)
                    .to_string()
            });

            // The row shows the host Connect uses (the DNS name when there is one); the address the
            // tailnet gave it goes to the detail line.
            let address = connect_host.clone();
            let os = peer
                .os
                .as_deref()
                .map(|s| sanitize_text(s, 32))
                .unwrap_or_default();

            let mut detail_parts = Vec::new();
            if !os.is_empty() {
                detail_parts.push(os);
            }
            if peer.exit_node.unwrap_or(false) {
                detail_parts.push("exit node".into());
            } else if peer.exit_node_option.unwrap_or(false) {
                detail_parts.push("exit node option".into());
            }
            if let Some(ip) = ip.as_deref().filter(|ip| *ip != connect_host) {
                detail_parts.push(ip.to_string());
            }
            let detail = detail_parts.join(" \u{b7} ");

            let tags: Vec<String> = peer
                .tags
                .unwrap_or_default()
                .into_iter()
                .map(|t| sanitize_text(&t, 64))
                .filter(|t| !t.is_empty())
                .take(MAX_TAGS_PER_HOST)
                .collect();

            hosts.push(DiscoveredHost {
                source: HostSource::Tailscale,
                id: format!("ts:{id}"),
                name,
                address,
                detail,
                tags,
                online: peer.online.unwrap_or(false),
                platform: HostPlatform::Unix,
                connect: HostConnect::Ssh {
                    host: connect_host,
                    port: 22,
                    user: None,
                },
            });
        }
    }

    sort_hosts(&mut hosts);

    if hosts.is_empty()
        && let Some(state) = parsed.backend_state.as_deref()
    {
        let clean = sanitize_text(state, 32);
        if matches!(clean.as_str(), "NeedsLogin" | "Stopped" | "NoState") {
            return Ok((
                SourceStatus::Unavailable(format!("Tailscale is not connected ({clean}).")),
                hosts,
            ));
        }
    }

    Ok((SourceStatus::Ok, hosts))
}

/// Discover Tailscale peers on this machine.
pub fn discover() -> (SourceStatus, Vec<DiscoveredHost>) {
    match run_tailscale_status() {
        RunOutcome::Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            match parse_status_json(&text) {
                Ok(res) => res,
                Err(msg) => (SourceStatus::Error(msg), Vec::new()),
            }
        }
        RunOutcome::NotFound => (
            SourceStatus::Unavailable("Tailscale CLI is not installed.".into()),
            Vec::new(),
        ),
        RunOutcome::Failed(msg) => (SourceStatus::Error(msg), Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_peers_skips_self_prefers_dns_and_ipv4_and_sanitizes() {
        let json = r#"{
            "BackendState": "Running",
            "Self": {
                "ID": "self-1",
                "HostName": "my-laptop",
                "DNSName": "my-laptop.tailnet.ts.net.",
                "TailscaleIPs": ["100.64.0.1"],
                "OS": "windows",
                "Online": true
            },
            "Peer": {
                "nodekey:1": {
                    "ID": "peer-a",
                    "HostName": "web-01\u001b[31m\u202e",
                    "DNSName": "web-01.tailnet.ts.net.",
                    "TailscaleIPs": ["fd7a:115c:a1e0::2", "100.64.0.10"],
                    "OS": "linux",
                    "Online": true,
                    "Tags": ["tag:prod", "tag:web"],
                    "ExitNode": true
                },
                "nodekey:2": {
                    "ID": "peer-b",
                    "HostName": "nas",
                    "DNSName": "",
                    "TailscaleIPs": ["fd7a:115c:a1e0::3", "100.64.0.20"],
                    "OS": "linux",
                    "Online": false,
                    "ExitNodeOption": true
                },
                "nodekey:3": {
                    "ID": "self-1",
                    "HostName": "duplicate-self",
                    "DNSName": "my-laptop.tailnet.ts.net.",
                    "TailscaleIPs": ["100.64.0.1"],
                    "Online": true
                },
                "nodekey:4": {
                    "ID": "evil-peer",
                    "HostName": "bad",
                    "DNSName": "-oProxyCommand=calc.exe",
                    "TailscaleIPs": ["-evil", "bad ip;id"],
                    "Online": true
                }
            }
        }"#;

        let (status, hosts) = parse_status_json(json).unwrap();
        assert_eq!(status, SourceStatus::Ok);
        assert_eq!(hosts.len(), 2);

        // Online peer comes first.
        assert_eq!(hosts[0].id, "ts:peer-a");
        assert_eq!(hosts[0].name, "web-01");
        // The row shows the host Connect uses; the Tailscale address moves to the detail.
        assert_eq!(hosts[0].address, "web-01.tailnet.ts.net");
        assert_eq!(hosts[0].detail, "linux \u{b7} exit node \u{b7} 100.64.0.10");
        assert_eq!(hosts[0].tags, vec!["tag:prod", "tag:web"]);
        assert!(hosts[0].online);
        assert_eq!(
            hosts[0].connect,
            HostConnect::Ssh {
                host: "web-01.tailnet.ts.net".into(),
                port: 22,
                user: None,
            }
        );

        // Peer without DNSName falls back to IPv4 100.x.
        assert_eq!(hosts[1].id, "ts:peer-b");
        assert_eq!(hosts[1].name, "nas");
        assert_eq!(hosts[1].address, "100.64.0.20");
        assert_eq!(hosts[1].detail, "linux \u{b7} exit node option");
        assert!(!hosts[1].online);
        assert_eq!(
            hosts[1].connect,
            HostConnect::Ssh {
                host: "100.64.0.20".into(),
                port: 22,
                user: None,
            }
        );
    }

    #[test]
    fn reports_stopped_or_logged_out_tailscale_cleanly() {
        let json = r#"{"BackendState": "NeedsLogin", "Peer": null}"#;
        let (status, hosts) = parse_status_json(json).unwrap();
        assert!(hosts.is_empty());
        assert!(matches!(status, SourceStatus::Unavailable(ref m) if m.contains("NeedsLogin")));
    }

    #[test]
    fn rejects_malformed_json_without_panicking() {
        assert!(parse_status_json("{not json").is_err());
    }

    #[test]
    fn caps_tags_and_ignores_hostile_dns_while_falling_back_to_safe_ip() {
        let tags: Vec<String> = (0..30).map(|i| format!("tag:t{i}")).collect();
        let val = serde_json::json!({
            "BackendState": "Running",
            "Peer": {
                "k1": {
                    "ID": "p1",
                    "HostName": "box",
                    "DNSName": "-oProxyCommand=evil",
                    "TailscaleIPs": ["100.100.100.100"],
                    "Online": true,
                    "Tags": tags,
                }
            }
        });
        let (_, hosts) = parse_status_json(&val.to_string()).unwrap();
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].tags.len(), MAX_TAGS_PER_HOST);
        assert_eq!(
            hosts[0].connect,
            HostConnect::Ssh {
                host: "100.100.100.100".into(),
                port: 22,
                user: None,
            }
        );
    }
}
