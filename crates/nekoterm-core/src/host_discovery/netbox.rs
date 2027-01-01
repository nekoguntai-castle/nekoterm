//! Opt-in NetBox DCIM/Virtualization host discovery over its REST API.
//!
//! Security invariants:
//! * Disabled by default (`config.netbox == false`).
//! * Enforces `https://` for remote servers (`http://` loopback-only) with OS platform TLS
//!   verification — zero cert-bypass flags, zero HTTP redirects.
//! * Authenticates with `Authorization: Bearer <token>` for NetBox v4.5+ `nbt_*` tokens or
//!   `Authorization: Token <token>` for v1 tokens, wrapped in `Zeroizing<String>` and scrubbed
//!   from all error messages.
//! * Paginates up to [`MAX_NETBOX_PAGES`] (3) per endpoint and validates every `response.next`
//!   URL with [`super::http::validate_same_origin_url`] so API tokens are NEVER sent to another
//!   origin.

use super::http::{
    ValidatedDiscoveryUrl, build_http_agent, get_json_bounded, validate_endpoint_url,
    validate_same_origin_url,
};
use super::{
    CLOUD_TIMEOUT, DiscoveredHost, DiscoveryConfig, HostConnect, HostPlatform, HostSource,
    MAX_STDOUT_BYTES, MAX_TAGS_PER_HOST, PROBE_ITEMS, SourceStatus, sanitize_text, sort_hosts,
    validate_host_or_ip,
};
use serde_json::Value;
use ureq::Agent;
use zeroize::Zeroizing;

/// Maximum pages fetched per NetBox resource endpoint (`/devices/` and `/virtual-machines/`).
pub const MAX_NETBOX_PAGES: usize = 3;

/// Validate a NetBox API token (non-empty, <= 512 chars, no control chars or whitespace).
pub fn validate_netbox_token(raw: &str) -> Result<Zeroizing<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 512 {
        return Err("NetBox API token is missing or too long".into());
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("NetBox API token contains invalid whitespace or control characters".into());
    }
    Ok(Zeroizing::new(trimmed.to_string()))
}

/// Build the NetBox `Authorization` header value (`Bearer` for `nbt_*`, `Token` otherwise).
pub fn netbox_auth_header(token: &Zeroizing<String>) -> Zeroizing<String> {
    if token.starts_with("nbt_") {
        Zeroizing::new(format!("Bearer {}", token.as_str()))
    } else {
        Zeroizing::new(format!("Token {}", token.as_str()))
    }
}

fn strip_cidr(raw: &str) -> &str {
    raw.split('/').next().unwrap_or(raw).trim()
}

fn extract_ip(item: &Value) -> Option<String> {
    for key in ["primary_ip", "primary_ip4", "primary_ip6"] {
        if let Some(addr) = item
            .get(key)
            .and_then(|v| v.get("address"))
            .and_then(Value::as_str)
        {
            let ip = strip_cidr(addr);
            if validate_host_or_ip(ip) {
                return Some(ip.to_string());
            }
        }
    }
    None
}

fn detect_platform(item: &Value) -> HostPlatform {
    let slug = item
        .get("platform")
        .and_then(|p| p.get("slug"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let name = item
        .get("platform")
        .and_then(|p| p.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if slug.to_ascii_lowercase().contains("windows")
        || name.to_ascii_lowercase().contains("windows")
    {
        HostPlatform::Windows
    } else {
        HostPlatform::Unix
    }
}

fn parse_netbox_records(
    results: &[Value],
    kind_prefix: &str,
    kind_label: &str,
    out: &mut Vec<DiscoveredHost>,
) {
    for item in results {
        if out.len() >= PROBE_ITEMS {
            break;
        }
        let raw_name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let ip = extract_ip(item)
            .or_else(|| validate_host_or_ip(raw_name).then(|| raw_name.to_string()));
        let Some(host_addr) = ip else {
            continue;
        };

        let id_str = item
            .get("id")
            .and_then(Value::as_u64)
            .map(|n| n.to_string())
            .unwrap_or_else(|| sanitize_text(raw_name, 64));
        let clean_name = sanitize_text(raw_name, 128);
        let display_name = if clean_name.is_empty() {
            host_addr.clone()
        } else {
            clean_name
        };

        let status_val = item
            .get("status")
            .and_then(|s| s.get("value"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let status_label = item
            .get("status")
            .and_then(|s| s.get("label"))
            .and_then(Value::as_str)
            .unwrap_or(status_val);
        let online = status_val.eq_ignore_ascii_case("active");

        let mut detail_parts = vec![kind_label.to_string()];
        for (field, sub) in [
            ("site", "name"),
            ("role", "name"),
            ("device_type", "display"),
            ("cluster", "name"),
            ("platform", "name"),
        ] {
            if let Some(val) = item
                .get(field)
                .and_then(|f| f.get(sub))
                .and_then(Value::as_str)
                .map(|s| sanitize_text(s, 48))
                .filter(|s| !s.is_empty())
            {
                detail_parts.push(val);
            }
        }
        let clean_status = sanitize_text(status_label, 32);
        if !clean_status.is_empty() {
            detail_parts.push(clean_status);
        }

        let mut tags = Vec::new();
        if let Some(tag_arr) = item.get("tags").and_then(Value::as_array) {
            for t in tag_arr {
                if tags.len() >= MAX_TAGS_PER_HOST {
                    break;
                }
                if let Some(tn) = t
                    .get("name")
                    .and_then(Value::as_str)
                    .map(|s| sanitize_text(s, 48))
                    .filter(|s| !s.is_empty())
                {
                    tags.push(tn);
                }
            }
        }

        out.push(DiscoveredHost {
            source: HostSource::NetBox,
            id: format!("netbox:{kind_prefix}:{id_str}"),
            name: display_name,
            address: host_addr.clone(),
            detail: detail_parts.join(" · "),
            tags,
            online,
            platform: detect_platform(item),
            connect: HostConnect::Ssh {
                host: host_addr,
                port: 22,
                user: None,
            },
        });
    }
}

/// Parse one NetBox `/api/dcim/devices/` JSON response page.
pub fn parse_netbox_devices(json: &Value) -> Result<Vec<DiscoveredHost>, String> {
    let Some(arr) = json.get("results").and_then(Value::as_array) else {
        return Err("NetBox devices response missing results array".into());
    };
    let mut out = Vec::new();
    parse_netbox_records(arr, "dev", "Device", &mut out);
    sort_hosts(&mut out);
    Ok(out)
}

/// Parse one NetBox `/api/virtualization/virtual-machines/` JSON response page.
pub fn parse_netbox_vms(json: &Value) -> Result<Vec<DiscoveredHost>, String> {
    let Some(arr) = json.get("results").and_then(Value::as_array) else {
        return Err("NetBox VMs response missing results array".into());
    };
    let mut out = Vec::new();
    parse_netbox_records(arr, "vm", "VM", &mut out);
    sort_hosts(&mut out);
    Ok(out)
}

struct NetBoxFetchCtx<'a> {
    agent: &'a Agent,
    base: &'a ValidatedDiscoveryUrl,
    auth: &'a Zeroizing<String>,
    secret: &'a str,
}

fn fetch_paginated(
    ctx: &NetBoxFetchCtx<'_>,
    initial_url: String,
    kind_prefix: &str,
    kind_label: &str,
    out: &mut Vec<DiscoveredHost>,
) -> Result<(), String> {
    let mut next_url = Some(initial_url);
    for _page in 0..MAX_NETBOX_PAGES {
        if out.len() >= PROBE_ITEMS {
            break;
        }
        let Some(url) = next_url.take() else {
            break;
        };
        let json = get_json_bounded(
            ctx.agent,
            &url,
            Some(ctx.auth),
            Some(ctx.secret),
            MAX_STDOUT_BYTES,
            "NetBox",
        )?;
        let Some(arr) = json.get("results").and_then(Value::as_array) else {
            return Err("NetBox response missing results array".into());
        };
        parse_netbox_records(arr, kind_prefix, kind_label, out);
        if let Some(raw_next) = json.get("next").and_then(Value::as_str)
            && !raw_next.trim().is_empty()
        {
            // Strict same-origin guard: never leak token to a different origin!
            let validated_next = validate_same_origin_url(ctx.base, raw_next)?;
            next_url = Some(validated_next);
        }
    }
    Ok(())
}

/// Discover NetBox DCIM devices & virtual machines when `config.netbox` is enabled.
pub fn discover(config: &DiscoveryConfig) -> (SourceStatus, Vec<DiscoveredHost>) {
    if !config.netbox {
        return (SourceStatus::Disabled, Vec::new());
    }
    let Some(raw_url) = config
        .netbox_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return (
            SourceStatus::Unavailable("NetBox URL is not configured".into()),
            Vec::new(),
        );
    };
    let base = match validate_endpoint_url(raw_url) {
        Ok(u) => u,
        Err(err) => return (SourceStatus::Error(err), Vec::new()),
    };
    let Some(raw_tok) = config.netbox_token.as_ref() else {
        return (
            SourceStatus::Unavailable("NetBox API token is not saved (or vault is locked)".into()),
            Vec::new(),
        );
    };
    let token = match validate_netbox_token(raw_tok.as_str()) {
        Ok(t) => t,
        Err(err) => return (SourceStatus::Error(err), Vec::new()),
    };

    let auth = netbox_auth_header(&token);
    let agent = build_http_agent(base.is_loopback, CLOUD_TIMEOUT);
    let ctx = NetBoxFetchCtx {
        agent: &agent,
        base: &base,
        auth: &auth,
        secret: token.as_str(),
    };

    let mut hosts = Vec::new();
    let mut errors = Vec::new();
    let mut ok_any = false;

    let dev_url = format!("{}/api/dcim/devices/?limit=200", base.base_url);
    match fetch_paginated(&ctx, dev_url, "dev", "Device", &mut hosts) {
        Ok(()) => ok_any = true,
        Err(e) => errors.push(e),
    }

    let vm_url = format!(
        "{}/api/virtualization/virtual-machines/?limit=200",
        base.base_url
    );
    match fetch_paginated(&ctx, vm_url, "vm", "VM", &mut hosts) {
        Ok(()) => ok_any = true,
        Err(e) => errors.push(e),
    }

    sort_hosts(&mut hosts);
    if errors.is_empty() {
        (SourceStatus::Ok, hosts)
    } else if ok_any {
        (SourceStatus::Partial(errors.join("; ")), hosts)
    } else {
        (SourceStatus::Error(errors.join("; ")), Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn netbox_auth_header_uses_bearer_for_nbt_and_token_for_v1() {
        let v2 = validate_netbox_token("nbt_abc123.secret").unwrap();
        assert_eq!(netbox_auth_header(&v2).as_str(), "Bearer nbt_abc123.secret");

        let v1 = validate_netbox_token("0123456789abcdef0123456789abcdef").unwrap();
        assert_eq!(
            netbox_auth_header(&v1).as_str(),
            "Token 0123456789abcdef0123456789abcdef"
        );
        assert!(validate_netbox_token("bad\ntoken").is_err());
    }

    #[test]
    fn parses_netbox_devices_and_vms_stripping_cidr_and_detecting_windows() {
        let devices = json!({
            "results": [
                {
                    "id": 42,
                    "name": "core-sw-01",
                    "primary_ip": { "address": "10.1.0.1/24" },
                    "status": { "value": "active", "label": "Active" },
                    "site": { "name": "nyc1" },
                    "role": { "name": "switch" },
                    "device_type": { "display": "Arista 7050" },
                    "platform": { "slug": "eos", "name": "Arista EOS" },
                    "tags": [{ "name": "core" }]
                }
            ]
        });
        let parsed_devs = parse_netbox_devices(&devices).unwrap();
        assert_eq!(parsed_devs.len(), 1);
        assert_eq!(parsed_devs[0].id, "netbox:dev:42");
        assert_eq!(parsed_devs[0].address, "10.1.0.1");
        assert!(parsed_devs[0].online);
        assert_eq!(parsed_devs[0].platform, HostPlatform::Unix);
        assert_eq!(parsed_devs[0].tags, vec!["core"]);

        let vms = json!({
            "results": [
                {
                    "id": 99,
                    "name": "ad-dc-01",
                    "primary_ip4": { "address": "10.2.0.50/24" },
                    "status": { "value": "offline", "label": "Offline" },
                    "cluster": { "name": "prod-cluster" },
                    "platform": { "slug": "windows-server-2022", "name": "Windows Server 2022" }
                }
            ]
        });
        let parsed_vms = parse_netbox_vms(&vms).unwrap();
        assert_eq!(parsed_vms.len(), 1);
        assert_eq!(parsed_vms[0].id, "netbox:vm:99");
        assert_eq!(parsed_vms[0].address, "10.2.0.50");
        assert!(!parsed_vms[0].online);
        assert_eq!(parsed_vms[0].platform, HostPlatform::Windows);
    }

    #[test]
    fn disabled_netbox_returns_disabled() {
        let cfg = DiscoveryConfig::default();
        assert!(!cfg.netbox);
        let (st, hosts) = discover(&cfg);
        assert_eq!(st, SourceStatus::Disabled);
        assert!(hosts.is_empty());
    }
}
