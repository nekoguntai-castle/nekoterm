//! Opt-in Google Cloud Compute Engine (GCP) VM discovery via the `gcloud` CLI.
//!
//! Disabled by default and never invokes `gcloud` unless explicitly enabled in
//! [`DiscoveryConfig`]. All optional `--project` and `--zones` flags are strictly
//! allow-list validated (zero cmd.exe / shell metacharacters, no leading `-`) so even
//! Windows `gcloud.cmd` fallback invocation cannot suffer argument injection.

use super::{
    CLOUD_TIMEOUT, DiscoveredHost, DiscoveryConfig, HostConnect, HostPlatform, HostSource,
    MAX_TAGS_PER_HOST, PROBE_ITEMS, RunOutcome, SourceStatus, run_bounded_cmd, sanitize_text,
    sort_hosts, validate_host_or_ip,
};
use serde::Deserialize;
use std::collections::BTreeMap;

/// Validate a GCP project ID (`^[a-zA-Z0-9.:_-]{1,128}$`, no leading `-`).
pub fn validate_gcp_project(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b':' | b'_' | b'-'))
}

/// Validate a GCP zone name (`^[a-z0-9-]{1,64}$`, no leading `-`).
pub fn validate_gcp_zone(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Build validated `gcloud compute instances list` arguments.
pub fn gcp_list_args(project: Option<&str>, zone: Option<&str>) -> Result<Vec<String>, String> {
    let mut args = vec![
        "compute".to_string(),
        "instances".to_string(),
        "list".to_string(),
        "--format=json".to_string(),
    ];
    if let Some(p) = project.map(str::trim).filter(|s| !s.is_empty()) {
        if !validate_gcp_project(p) {
            return Err("invalid GCP project ID".into());
        }
        args.push("--project".into());
        args.push(p.to_string());
    }
    if let Some(z) = zone.map(str::trim).filter(|s| !s.is_empty()) {
        if !validate_gcp_zone(z) {
            return Err("invalid GCP zone name".into());
        }
        args.push("--zones".into());
        args.push(z.to_string());
    }
    Ok(args)
}

#[derive(Debug, Deserialize, Default)]
struct GcpInstance {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    zone: Option<String>,
    #[serde(rename = "machineType", default)]
    machine_type: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(rename = "networkInterfaces", default)]
    network_interfaces: Vec<GcpNetworkInterface>,
    #[serde(default)]
    labels: Option<BTreeMap<String, String>>,
    #[serde(default)]
    tags: Option<GcpTags>,
}

#[derive(Debug, Deserialize, Default)]
struct GcpNetworkInterface {
    #[serde(rename = "networkIP", default)]
    network_ip: Option<String>,
    #[serde(rename = "accessConfigs", default)]
    access_configs: Vec<GcpAccessConfig>,
}

#[derive(Debug, Deserialize, Default)]
struct GcpAccessConfig {
    #[serde(rename = "natIP", default)]
    nat_ip: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct GcpTags {
    #[serde(default)]
    items: Vec<String>,
}

fn last_url_segment(raw: &str) -> &str {
    raw.rsplit('/').next().unwrap_or(raw)
}

/// Parse `gcloud compute instances list --format=json` output.
pub fn parse_gcp_instances(stdout: &str) -> Result<Vec<DiscoveredHost>, String> {
    let parsed: Vec<GcpInstance> = serde_json::from_str(stdout)
        .map_err(|e| sanitize_text(&format!("invalid GCP JSON: {e}"), 200))?;

    let mut hosts = Vec::new();
    for inst in parsed {
        if hosts.len() >= PROBE_ITEMS {
            break;
        }
        let mut nat_ip: Option<&str> = None;
        let mut internal_ip: Option<&str> = None;
        for iface in &inst.network_interfaces {
            if nat_ip.is_none() {
                nat_ip = iface
                    .access_configs
                    .iter()
                    .filter_map(|ac| ac.nat_ip.as_deref())
                    .map(str::trim)
                    .find(|ip| validate_host_or_ip(ip));
            }
            if internal_ip.is_none() {
                internal_ip = iface
                    .network_ip
                    .as_deref()
                    .map(str::trim)
                    .filter(|ip| validate_host_or_ip(ip));
            }
        }
        let Some(ip) = nat_ip.or(internal_ip) else {
            continue;
        };

        let raw_name = inst.name.as_deref().unwrap_or(ip);
        let name = sanitize_text(raw_name, 128);
        let display_name = if name.is_empty() {
            ip.to_string()
        } else {
            name
        };

        let raw_id = inst
            .id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(raw_name);
        let clean_id = sanitize_text(raw_id, 96);
        let id = if clean_id.is_empty() {
            format!("gcp:{ip}")
        } else {
            format!("gcp:{clean_id}")
        };

        let status_raw = inst.status.as_deref().unwrap_or("");
        let online = status_raw.eq_ignore_ascii_case("RUNNING");
        let zone = inst
            .zone
            .as_deref()
            .map(last_url_segment)
            .map(|s| sanitize_text(s, 48))
            .filter(|s| !s.is_empty());
        let mtype = inst
            .machine_type
            .as_deref()
            .map(last_url_segment)
            .map(|s| sanitize_text(s, 48))
            .filter(|s| !s.is_empty());

        let mut detail_parts = Vec::new();
        if let Some(m) = mtype {
            detail_parts.push(m);
        }
        if let Some(z) = zone {
            detail_parts.push(z);
        }
        let status_clean = sanitize_text(status_raw, 32);
        if !status_clean.is_empty() {
            detail_parts.push(status_clean);
        }

        let mut tags = Vec::new();
        if let Some(labels) = inst.labels {
            for (k, v) in labels {
                if tags.len() >= MAX_TAGS_PER_HOST {
                    break;
                }
                let ck = sanitize_text(&k, 32);
                let cv = sanitize_text(&v, 48);
                if !ck.is_empty() {
                    tags.push(if cv.is_empty() {
                        ck
                    } else {
                        format!("{ck}={cv}")
                    });
                }
            }
        }
        if let Some(net_tags) = inst.tags {
            for t in net_tags.items {
                if tags.len() >= MAX_TAGS_PER_HOST {
                    break;
                }
                let ct = sanitize_text(&t, 48);
                if !ct.is_empty() && !tags.contains(&ct) {
                    tags.push(ct);
                }
            }
        }

        hosts.push(DiscoveredHost {
            source: HostSource::Gcp,
            id,
            name: display_name,
            address: ip.to_string(),
            detail: detail_parts.join(" · "),
            tags,
            online,
            platform: HostPlatform::Unix,
            connect: HostConnect::Ssh {
                host: ip.to_string(),
                port: 22,
                user: None,
            },
        });
    }

    sort_hosts(&mut hosts);
    Ok(hosts)
}

fn run_gcloud(args: &[&str]) -> RunOutcome {
    #[cfg(windows)]
    {
        match run_bounded_cmd("gcloud.exe", args, CLOUD_TIMEOUT) {
            RunOutcome::NotFound => run_bounded_cmd("gcloud.cmd", args, CLOUD_TIMEOUT),
            other => other,
        }
    }
    #[cfg(not(windows))]
    {
        run_bounded_cmd("gcloud", args, CLOUD_TIMEOUT)
    }
}

/// Discover GCP Compute Engine instances when `config.gcp` is enabled.
pub fn discover(config: &DiscoveryConfig) -> (SourceStatus, Vec<DiscoveredHost>) {
    if !config.gcp {
        return (SourceStatus::Disabled, Vec::new());
    }
    let args = match gcp_list_args(config.gcp_project.as_deref(), config.gcp_zone.as_deref()) {
        Ok(a) => a,
        Err(msg) => return (SourceStatus::Error(msg), Vec::new()),
    };
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    match run_gcloud(&arg_refs) {
        RunOutcome::NotFound => (
            SourceStatus::Unavailable("gcloud CLI is not installed".into()),
            Vec::new(),
        ),
        RunOutcome::Failed(err) => (SourceStatus::Error(err), Vec::new()),
        RunOutcome::Ok(bytes) => match parse_gcp_instances(&String::from_utf8_lossy(&bytes)) {
            Ok(hosts) => (SourceStatus::Ok, hosts),
            Err(err) => (SourceStatus::Error(err), Vec::new()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gcp_validators_and_args_reject_metacharacters() {
        assert_eq!(
            gcp_list_args(Some("my-proj-123"), Some("us-central1-a")).unwrap(),
            vec![
                "compute",
                "instances",
                "list",
                "--format=json",
                "--project",
                "my-proj-123",
                "--zones",
                "us-central1-a",
            ]
        );
        for bad in ["-evil", "a b", "p%PATH%", "p&calc", "p|id", "p^x", "p;id"] {
            assert!(gcp_list_args(Some(bad), None).is_err(), "{bad:?}");
            assert!(gcp_list_args(None, Some(bad)).is_err(), "{bad:?}");
        }
        // Zones must be lowercase ASCII/digits/hyphens.
        assert!(gcp_list_args(None, Some("US-CENTRAL1-A")).is_err());
    }

    #[test]
    fn parses_gcp_instances_fixture() {
        let json = r#"[
            {
                "id": "10001",
                "name": "web-\u001b[31m01",
                "zone": "https://www.googleapis.com/compute/v1/projects/p/zones/us-central1-a",
                "machineType": "https://www.googleapis.com/compute/v1/projects/p/machineTypes/e2-medium",
                "status": "RUNNING",
                "networkInterfaces": [
                    {
                        "networkIP": "10.128.0.2",
                        "accessConfigs": [{ "natIP": "34.120.1.5" }]
                    }
                ],
                "labels": { "env": "prod" },
                "tags": { "items": ["http-server"] }
            },
            {
                "id": "10002",
                "name": "worker-stopped",
                "zone": "projects/p/zones/europe-west1-b",
                "status": "TERMINATED",
                "networkInterfaces": [{ "networkIP": "10.128.0.9" }]
            },
            {
                "id": "10003",
                "name": "bad-ip-vm",
                "status": "RUNNING",
                "networkInterfaces": [{ "networkIP": "-oProxyCommand=evil" }]
            }
        ]"#;
        let hosts = parse_gcp_instances(json).unwrap();
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0].name, "web-01");
        assert_eq!(hosts[0].address, "34.120.1.5");
        assert!(hosts[0].online);
        assert_eq!(hosts[0].source, HostSource::Gcp);
        assert!(hosts[0].detail.contains("e2-medium"));
        assert!(hosts[0].detail.contains("us-central1-a"));
        assert!(hosts[0].tags.contains(&"env=prod".to_string()));
        assert!(hosts[0].tags.contains(&"http-server".to_string()));

        assert_eq!(hosts[1].name, "worker-stopped");
        assert_eq!(hosts[1].address, "10.128.0.9");
        assert!(!hosts[1].online);
    }

    #[test]
    fn disabled_gcp_returns_disabled_without_running() {
        let cfg = DiscoveryConfig::default();
        assert!(!cfg.gcp);
        let (st, hosts) = discover(&cfg);
        assert_eq!(st, SourceStatus::Disabled);
        assert!(hosts.is_empty());
    }
}
