//! Opt-in Proxmox VE cluster host discovery over its REST API.
//!
//! Security invariants:
//! * Disabled by default (`config.proxmox == false`).
//! * Enforces `https://` for remote servers (`http://` loopback-only) with OS platform TLS
//!   verification (`RootCerts::PlatformVerifier`) — zero cert-bypass flags.
//! * Authenticates with `Authorization: PVEAPIToken=USER@REALM!TOKENID=SECRET` wrapped in
//!   `Zeroizing<String>` and scrubbed from all diagnostics.
//! * Makes at most 2 bounded GET requests (`/api2/json/cluster/resources` and
//!   `/api2/json/cluster/status`), zero redirects, 2 MiB cap per response.

use super::http::{build_http_agent, get_json_bounded, validate_endpoint_url};
use super::{
    CLOUD_TIMEOUT, DiscoveredHost, DiscoveryConfig, HostConnect, HostPlatform, HostSource,
    MAX_STDOUT_BYTES, MAX_TAGS_PER_HOST, PROBE_ITEMS, SourceStatus, sanitize_text, sort_hosts,
    validate_host_or_ip,
};
use serde_json::Value;
use std::collections::HashMap;
use zeroize::Zeroizing;

/// Validate a Proxmox VE API token string (`USER@REALM!TOKENID=SECRET`), rejecting empty strings,
/// whitespace, and control characters.
pub fn validate_proxmox_token(raw: &str) -> Result<Zeroizing<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 512 {
        return Err("Proxmox API token is missing or too long".into());
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("Proxmox API token contains invalid whitespace or control characters".into());
    }
    // Expected format: user@realm!tokenid=secret
    let Some((lhs, secret)) = trimmed.split_once('=') else {
        return Err("Proxmox API token must have format USER@REALM!TOKENID=SECRET".into());
    };
    if !lhs.contains('!') || !lhs.contains('@') || secret.is_empty() {
        return Err("Proxmox API token must have format USER@REALM!TOKENID=SECRET".into());
    }
    Ok(Zeroizing::new(trimmed.to_string()))
}

/// Parse Proxmox VE `/api2/json/cluster/resources` and optional `/api2/json/cluster/status` JSON.
pub fn parse_proxmox_resources(
    resources_json: &Value,
    cluster_status_json: Option<&Value>,
) -> Result<Vec<DiscoveredHost>, String> {
    let mut node_ips: HashMap<String, String> = HashMap::new();
    if let Some(status_arr) = cluster_status_json
        .and_then(|v| v.get("data"))
        .and_then(Value::as_array)
    {
        for item in status_arr {
            if item.get("type").and_then(Value::as_str) == Some("node")
                && let Some(name) = item.get("name").and_then(Value::as_str)
                && let Some(ip) = item
                    .get("ip")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| validate_host_or_ip(s))
            {
                node_ips.insert(name.to_string(), ip.to_string());
            }
        }
    }

    let Some(items) = resources_json.get("data").and_then(Value::as_array) else {
        return Err("Proxmox response missing data array".into());
    };

    let mut hosts = Vec::new();
    for item in items {
        if hosts.len() >= PROBE_ITEMS {
            break;
        }
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "node" => {
                let raw_node = item
                    .get("node")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if raw_node.is_empty() {
                    continue;
                }
                let addr = node_ips
                    .get(raw_node)
                    .map(String::as_str)
                    .or_else(|| validate_host_or_ip(raw_node).then_some(raw_node));
                let Some(host_addr) = addr else {
                    continue;
                };
                let status = item.get("status").and_then(Value::as_str).unwrap_or("");
                let online = status.eq_ignore_ascii_case("online");
                let clean_node = sanitize_text(raw_node, 128);
                let mut detail_parts = vec!["PVE node".to_string()];
                if !status.is_empty() {
                    detail_parts.push(sanitize_text(status, 32));
                }
                hosts.push(DiscoveredHost {
                    source: HostSource::Proxmox,
                    id: format!("pve:node:{clean_node}"),
                    name: clean_node,
                    address: host_addr.to_string(),
                    detail: detail_parts.join(" · "),
                    tags: vec!["node".to_string()],
                    online,
                    platform: HostPlatform::Unix,
                    connect: HostConnect::Ssh {
                        host: host_addr.to_string(),
                        port: 22,
                        user: Some("root".to_string()),
                    },
                });
            }
            "qemu" | "lxc" => {
                if item.get("template").and_then(Value::as_i64) == Some(1) {
                    continue;
                }
                let raw_name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                // Guests whose name is a valid hostname or IP can be connected via SSH.
                if !validate_host_or_ip(raw_name) {
                    continue;
                }
                let vmid = item
                    .get("vmid")
                    .and_then(Value::as_u64)
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| sanitize_text(raw_name, 64));
                let node = item
                    .get("node")
                    .and_then(Value::as_str)
                    .map(|s| sanitize_text(s, 48))
                    .unwrap_or_default();
                let status = item.get("status").and_then(Value::as_str).unwrap_or("");
                let online = status.eq_ignore_ascii_case("running");

                let kind_label = if kind == "qemu" { "QEMU VM" } else { "LXC" };
                let mut detail_parts = vec![format!("{kind_label} #{vmid}")];
                if !node.is_empty() {
                    detail_parts.push(format!("node {node}"));
                }
                if !status.is_empty() {
                    detail_parts.push(sanitize_text(status, 32));
                }

                // Proxmox VE separates guest tags with `;` (or `,`).
                let mut tags = Vec::new();
                if let Some(raw_tags) = item.get("tags").and_then(Value::as_str) {
                    for t in raw_tags.split([';', ',']) {
                        if tags.len() >= MAX_TAGS_PER_HOST {
                            break;
                        }
                        let ct = sanitize_text(t, 48);
                        if !ct.is_empty() && !tags.contains(&ct) {
                            tags.push(ct);
                        }
                    }
                }

                let clean_name = sanitize_text(raw_name, 128);
                hosts.push(DiscoveredHost {
                    source: HostSource::Proxmox,
                    id: format!("pve:{kind}:{vmid}"),
                    name: clean_name,
                    address: raw_name.to_string(),
                    detail: detail_parts.join(" · "),
                    tags,
                    online,
                    platform: HostPlatform::Unix,
                    connect: HostConnect::Ssh {
                        host: raw_name.to_string(),
                        port: 22,
                        user: None,
                    },
                });
            }
            _ => {}
        }
    }

    sort_hosts(&mut hosts);
    Ok(hosts)
}

/// Discover Proxmox VE nodes & guests when `config.proxmox` is enabled.
pub fn discover(config: &DiscoveryConfig) -> (SourceStatus, Vec<DiscoveredHost>) {
    if !config.proxmox {
        return (SourceStatus::Disabled, Vec::new());
    }
    let Some(raw_url) = config
        .proxmox_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return (
            SourceStatus::Unavailable("Proxmox VE URL is not configured".into()),
            Vec::new(),
        );
    };
    let validated_url = match validate_endpoint_url(raw_url) {
        Ok(u) => u,
        Err(err) => return (SourceStatus::Error(err), Vec::new()),
    };
    let Some(raw_tok) = config.proxmox_token.as_ref() else {
        return (
            SourceStatus::Unavailable(
                "Proxmox VE API token is not saved (or vault is locked)".into(),
            ),
            Vec::new(),
        );
    };
    let token = match validate_proxmox_token(raw_tok.as_str()) {
        Ok(t) => t,
        Err(err) => return (SourceStatus::Error(err), Vec::new()),
    };

    let auth_header = Zeroizing::new(format!("PVEAPIToken={}", token.as_str()));
    let agent = build_http_agent(validated_url.is_loopback, CLOUD_TIMEOUT);

    let res_url = format!("{}/api2/json/cluster/resources", validated_url.base_url);
    let resources_json = match get_json_bounded(
        &agent,
        &res_url,
        Some(&auth_header),
        Some(token.as_str()),
        MAX_STDOUT_BYTES,
        "Proxmox VE",
    ) {
        Ok(v) => v,
        Err(err) => return (SourceStatus::Error(err), Vec::new()),
    };

    // Best-effort node IP lookup; non-fatal if user token lacks Sys.Audit on cluster/status.
    let status_url = format!("{}/api2/json/cluster/status", validated_url.base_url);
    let status_json = get_json_bounded(
        &agent,
        &status_url,
        Some(&auth_header),
        Some(token.as_str()),
        MAX_STDOUT_BYTES,
        "Proxmox VE",
    )
    .ok();

    match parse_proxmox_resources(&resources_json, status_json.as_ref()) {
        Ok(hosts) => (SourceStatus::Ok, hosts),
        Err(err) => (SourceStatus::Error(err), Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_proxmox_token_format() {
        assert!(validate_proxmox_token("root@pam!nekoterm=1234-5678").is_ok());
        assert!(validate_proxmox_token("").is_err());
        assert!(validate_proxmox_token("no-bang-or-equals").is_err());
        assert!(validate_proxmox_token("root@pam!tok=").is_err());
        assert!(validate_proxmox_token("root@pam!tok=abc\r\nX-Evil: 1").is_err());
    }

    #[test]
    fn parses_proxmox_nodes_and_guests_with_semicolon_tags() {
        let resources = json!({
            "data": [
                { "type": "node", "node": "pve1", "status": "online" },
                { "type": "qemu", "vmid": 101, "name": "app01.lab.local", "node": "pve1", "status": "running", "tags": "prod;web" },
                { "type": "lxc", "vmid": 200, "name": "db01.lab.local", "node": "pve1", "status": "stopped", "tags": "db" },
                { "type": "qemu", "vmid": 900, "name": "ubuntu-template", "node": "pve1", "status": "stopped", "template": 1 },
                { "type": "qemu", "vmid": 102, "name": "bad name with spaces", "node": "pve1", "status": "running" }
            ]
        });
        let status = json!({
            "data": [
                { "type": "node", "name": "pve1", "ip": "10.0.0.10", "online": 1 }
            ]
        });
        let hosts = parse_proxmox_resources(&resources, Some(&status)).unwrap();
        assert_eq!(hosts.len(), 3);
        let node = hosts.iter().find(|h| h.id == "pve:node:pve1").unwrap();
        assert_eq!(node.address, "10.0.0.10");
        assert!(node.online);

        let vm = hosts.iter().find(|h| h.id == "pve:qemu:101").unwrap();
        assert_eq!(vm.address, "app01.lab.local");
        assert_eq!(vm.tags, vec!["prod", "web"]);
        assert!(vm.online);

        let lxc = hosts.iter().find(|h| h.id == "pve:lxc:200").unwrap();
        assert!(!lxc.online);
    }

    #[test]
    fn disabled_proxmox_returns_disabled() {
        let cfg = DiscoveryConfig::default();
        assert!(!cfg.proxmox);
        let (st, hosts) = discover(&cfg);
        assert_eq!(st, SourceStatus::Disabled);
        assert!(hosts.is_empty());
    }
}
