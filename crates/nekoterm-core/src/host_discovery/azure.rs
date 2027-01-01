//! Opt-in Microsoft Azure Virtual Machine discovery via the `az` CLI.
//!
//! Disabled by default and never invokes `az` unless explicitly enabled in
//! [`DiscoveryConfig`]. Optional `--subscription` and `--resource-group` flags are strictly
//! allow-list validated (`[a-zA-Z0-9._-]`, no leading `-`) so zero cmd.exe / shell
//! metacharacters can ever reach Windows `az.cmd` fallback invocation.

use super::{
    CLOUD_TIMEOUT, DiscoveredHost, DiscoveryConfig, HostConnect, HostPlatform, HostSource,
    MAX_TAGS_PER_HOST, PROBE_ITEMS, RunOutcome, SourceStatus, run_bounded_cmd, sanitize_text,
    sort_hosts, validate_host_or_ip, validate_username,
};
use serde::Deserialize;
use std::collections::BTreeMap;

/// Validate an Azure subscription ID/name (`^[a-zA-Z0-9._-]{1,128}$`, no leading `-`).
pub fn validate_azure_subscription(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Validate an Azure resource group name (`^[a-zA-Z0-9._-]{1,90}$`, no leading `-`).
/// Excludes `(` and `)` so zero cmd.exe metacharacters can ever be passed to `az.cmd`.
pub fn validate_azure_resource_group(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 90
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Build validated `az vm list -d --output json` arguments.
pub fn azure_list_args(
    subscription: Option<&str>,
    resource_group: Option<&str>,
) -> Result<Vec<String>, String> {
    let mut args = vec![
        "vm".to_string(),
        "list".to_string(),
        "-d".to_string(),
        "--output".to_string(),
        "json".to_string(),
    ];
    if let Some(sub) = subscription.map(str::trim).filter(|s| !s.is_empty()) {
        if !validate_azure_subscription(sub) {
            return Err("invalid Azure subscription identifier".into());
        }
        args.push("--subscription".into());
        args.push(sub.to_string());
    }
    if let Some(rg) = resource_group.map(str::trim).filter(|s| !s.is_empty()) {
        if !validate_azure_resource_group(rg) {
            return Err("invalid Azure resource group name".into());
        }
        args.push("--resource-group".into());
        args.push(rg.to_string());
    }
    Ok(args)
}

#[derive(Debug, Deserialize, Default)]
struct AzureVm {
    #[serde(default)]
    id: Option<String>,
    #[serde(rename = "vmId", default)]
    vm_id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(rename = "resourceGroup", default)]
    resource_group: Option<String>,
    #[serde(default)]
    location: Option<String>,
    #[serde(rename = "powerState", default)]
    power_state: Option<String>,
    #[serde(rename = "publicIps", default)]
    public_ips: Option<String>,
    #[serde(rename = "privateIps", default)]
    private_ips: Option<String>,
    #[serde(rename = "hardwareProfile", default)]
    hardware_profile: Option<AzureHardwareProfile>,
    #[serde(rename = "storageProfile", default)]
    storage_profile: Option<AzureStorageProfile>,
    #[serde(rename = "osProfile", default)]
    os_profile: Option<AzureOsProfile>,
    #[serde(default)]
    tags: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Deserialize, Default)]
struct AzureHardwareProfile {
    #[serde(rename = "vmSize", default)]
    vm_size: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct AzureStorageProfile {
    #[serde(rename = "osDisk", default)]
    os_disk: Option<AzureOsDisk>,
}

#[derive(Debug, Deserialize, Default)]
struct AzureOsDisk {
    #[serde(rename = "osType", default)]
    os_type: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct AzureOsProfile {
    #[serde(rename = "adminUsername", default)]
    admin_username: Option<String>,
}

fn first_valid_ip(csv: Option<&str>) -> Option<&str> {
    csv?.split(',')
        .map(str::trim)
        .find(|s| !s.is_empty() && validate_host_or_ip(s))
}

/// Parse `az vm list -d --output json` output.
pub fn parse_azure_vms(stdout: &str) -> Result<Vec<DiscoveredHost>, String> {
    let parsed: Vec<AzureVm> = serde_json::from_str(stdout)
        .map_err(|e| sanitize_text(&format!("invalid Azure JSON: {e}"), 200))?;

    let mut hosts = Vec::new();
    for vm in parsed {
        if hosts.len() >= PROBE_ITEMS {
            break;
        }
        let pub_ip = first_valid_ip(vm.public_ips.as_deref());
        let priv_ip = first_valid_ip(vm.private_ips.as_deref());
        let Some(ip) = pub_ip.or(priv_ip) else {
            continue;
        };

        let raw_name = vm.name.as_deref().unwrap_or(ip);
        let name = sanitize_text(raw_name, 128);
        let display_name = if name.is_empty() {
            ip.to_string()
        } else {
            name
        };

        let raw_id = vm
            .vm_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| vm.id.as_deref().filter(|s| !s.trim().is_empty()))
            .unwrap_or(raw_name);
        let clean_id = sanitize_text(raw_id, 128);
        let id = if clean_id.is_empty() {
            format!("az:{ip}")
        } else {
            format!("az:{clean_id}")
        };

        let power = vm.power_state.as_deref().unwrap_or("");
        let online = power.eq_ignore_ascii_case("VM running");

        let platform = match vm
            .storage_profile
            .as_ref()
            .and_then(|s| s.os_disk.as_ref())
            .and_then(|d| d.os_type.as_deref())
        {
            Some(os) if os.eq_ignore_ascii_case("Windows") => HostPlatform::Windows,
            _ => HostPlatform::Unix,
        };

        let user = vm
            .os_profile
            .as_ref()
            .and_then(|p| p.admin_username.as_deref())
            .map(str::trim)
            .filter(|u| validate_username(u))
            .map(str::to_string);

        let mut detail_parts = Vec::new();
        if let Some(sz) = vm
            .hardware_profile
            .as_ref()
            .and_then(|h| h.vm_size.as_deref())
            .map(|s| sanitize_text(s, 48))
            .filter(|s| !s.is_empty())
        {
            detail_parts.push(sz);
        }
        if let Some(rg) = vm
            .resource_group
            .as_deref()
            .map(|s| sanitize_text(s, 48))
            .filter(|s| !s.is_empty())
        {
            detail_parts.push(rg);
        }
        if let Some(loc) = vm
            .location
            .as_deref()
            .map(|s| sanitize_text(s, 32))
            .filter(|s| !s.is_empty())
        {
            detail_parts.push(loc);
        }
        let clean_power = sanitize_text(power, 32);
        if !clean_power.is_empty() {
            detail_parts.push(clean_power);
        }

        let mut tags = Vec::new();
        if let Some(map) = vm.tags {
            for (k, v) in map {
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

        hosts.push(DiscoveredHost {
            source: HostSource::Azure,
            id,
            name: display_name,
            address: ip.to_string(),
            detail: detail_parts.join(" · "),
            tags,
            online,
            platform,
            connect: HostConnect::Ssh {
                host: ip.to_string(),
                port: 22,
                user,
            },
        });
    }

    sort_hosts(&mut hosts);
    Ok(hosts)
}

fn run_az(args: &[&str]) -> RunOutcome {
    #[cfg(windows)]
    {
        match run_bounded_cmd("az.exe", args, CLOUD_TIMEOUT) {
            RunOutcome::NotFound => run_bounded_cmd("az.cmd", args, CLOUD_TIMEOUT),
            other => other,
        }
    }
    #[cfg(not(windows))]
    {
        run_bounded_cmd("az", args, CLOUD_TIMEOUT)
    }
}

/// Discover Azure Virtual Machines when `config.azure` is enabled.
pub fn discover(config: &DiscoveryConfig) -> (SourceStatus, Vec<DiscoveredHost>) {
    if !config.azure {
        return (SourceStatus::Disabled, Vec::new());
    }
    let args = match azure_list_args(
        config.azure_subscription.as_deref(),
        config.azure_resource_group.as_deref(),
    ) {
        Ok(a) => a,
        Err(msg) => return (SourceStatus::Error(msg), Vec::new()),
    };
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    match run_az(&arg_refs) {
        RunOutcome::NotFound => (
            SourceStatus::Unavailable("Azure CLI (`az`) is not installed".into()),
            Vec::new(),
        ),
        RunOutcome::Failed(err) => (SourceStatus::Error(err), Vec::new()),
        RunOutcome::Ok(bytes) => match parse_azure_vms(&String::from_utf8_lossy(&bytes)) {
            Ok(hosts) => (SourceStatus::Ok, hosts),
            Err(err) => (SourceStatus::Error(err), Vec::new()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn azure_validators_and_args_reject_metacharacters() {
        assert_eq!(
            azure_list_args(
                Some("00000000-1111-2222-3333-444444444444"),
                Some("prod-rg_01")
            )
            .unwrap(),
            vec![
                "vm",
                "list",
                "-d",
                "--output",
                "json",
                "--subscription",
                "00000000-1111-2222-3333-444444444444",
                "--resource-group",
                "prod-rg_01",
            ]
        );
        for bad in ["-sub", "rg(1)", "a b", "x%VAR%", "x&id", "x|id", "x^y"] {
            assert!(azure_list_args(Some(bad), None).is_err(), "{bad:?}");
            assert!(azure_list_args(None, Some(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn parses_azure_vms_fixture_with_windows_and_admin_user() {
        let json = r#"[
            {
                "vmId": "aaaa-1111",
                "name": "win-jump",
                "resourceGroup": "ops-rg",
                "location": "eastus",
                "powerState": "VM running",
                "publicIps": "20.1.2.3, 20.1.2.4",
                "privateIps": "10.0.0.5",
                "hardwareProfile": { "vmSize": "Standard_B2s" },
                "storageProfile": { "osDisk": { "osType": "Windows" } },
                "osProfile": { "adminUsername": "azureadmin" },
                "tags": { "role": "jump" }
            },
            {
                "vmId": "bbbb-2222",
                "name": "linux-db",
                "resourceGroup": "ops-rg",
                "location": "eastus",
                "powerState": "VM deallocated",
                "publicIps": "",
                "privateIps": "10.0.0.9",
                "osProfile": { "adminUsername": "-eviluser" }
            }
        ]"#;
        let hosts = parse_azure_vms(json).unwrap();
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0].name, "win-jump");
        assert_eq!(hosts[0].address, "20.1.2.3");
        assert!(hosts[0].online);
        assert_eq!(hosts[0].platform, HostPlatform::Windows);
        assert_eq!(
            hosts[0].connect,
            HostConnect::Ssh {
                host: "20.1.2.3".into(),
                port: 22,
                user: Some("azureadmin".into()),
            }
        );
        assert_eq!(hosts[0].tags, vec!["role=jump"]);

        assert_eq!(hosts[1].name, "linux-db");
        assert_eq!(hosts[1].address, "10.0.0.9");
        assert!(!hosts[1].online);
        assert_eq!(hosts[1].platform, HostPlatform::Unix);
        assert_eq!(
            hosts[1].connect,
            HostConnect::Ssh {
                host: "10.0.0.9".into(),
                port: 22,
                user: None,
            }
        );
    }

    #[test]
    fn disabled_azure_returns_disabled_without_running() {
        let cfg = DiscoveryConfig::default();
        assert!(!cfg.azure);
        let (st, hosts) = discover(&cfg);
        assert_eq!(st, SourceStatus::Disabled);
        assert!(hosts.is_empty());
    }
}
