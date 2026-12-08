//! Opt-in AWS EC2 and SSM Managed Instance discovery via the `aws` CLI.
//!
//! Both sources are disabled by default and never invoke `aws` unless explicitly enabled
//! in [`DiscoveryConfig`].

use super::{
    AWS_TIMEOUT, DiscoveredHost, DiscoveryConfig, HostConnect, HostSource, MAX_ITEMS,
    MAX_TAGS_PER_HOST, RunOutcome, SourceStatus, run_bounded_cmd, sanitize_text, sort_hosts,
    validate_aws_instance_id, validate_aws_name, validate_host_or_ip,
};
use serde::Deserialize;

#[derive(Debug, Deserialize, Default)]
struct Ec2DescribeResponse {
    #[serde(rename = "Reservations", default)]
    reservations: Vec<Ec2Reservation>,
}

#[derive(Debug, Deserialize, Default)]
struct Ec2Reservation {
    #[serde(rename = "Instances", default)]
    instances: Vec<Ec2Instance>,
}

#[derive(Debug, Deserialize, Default)]
struct Ec2Instance {
    #[serde(rename = "InstanceId", default)]
    instance_id: Option<String>,
    #[serde(rename = "PublicIpAddress", default)]
    public_ip_address: Option<String>,
    #[serde(rename = "PrivateIpAddress", default)]
    private_ip_address: Option<String>,
    #[serde(rename = "PlatformDetails", default)]
    platform_details: Option<String>,
    #[serde(rename = "InstanceType", default)]
    instance_type: Option<String>,
    #[serde(rename = "State", default)]
    state: Option<Ec2State>,
    #[serde(rename = "Tags", default)]
    tags: Option<Vec<Ec2Tag>>,
}

#[derive(Debug, Deserialize, Default)]
struct Ec2State {
    #[serde(rename = "Name", default)]
    name: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct Ec2Tag {
    #[serde(rename = "Key", default)]
    key: Option<String>,
    #[serde(rename = "Value", default)]
    value: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct SsmDescribeResponse {
    #[serde(rename = "InstanceInformationList", default)]
    instance_information_list: Vec<SsmInstanceInfo>,
}

#[derive(Debug, Deserialize, Default)]
struct SsmInstanceInfo {
    #[serde(rename = "InstanceId", default)]
    instance_id: Option<String>,
    #[serde(rename = "ComputerName", default)]
    computer_name: Option<String>,
    #[serde(rename = "Name", default)]
    name: Option<String>,
    #[serde(rename = "PlatformName", default)]
    platform_name: Option<String>,
    #[serde(rename = "PlatformVersion", default)]
    platform_version: Option<String>,
    #[serde(rename = "IPAddress", default)]
    ip_address: Option<String>,
    #[serde(rename = "PingStatus", default)]
    ping_status: Option<String>,
}

/// Normalize and validate optional AWS `--profile` and `--region` values.
pub fn normalize_aws_options(
    profile: Option<&str>,
    region: Option<&str>,
) -> Result<(Option<String>, Option<String>), String> {
    let profile = match profile.map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(p) if validate_aws_name(p) => Some(p.to_string()),
        Some(_) => {
            return Err(
                "invalid AWS profile name (use letters, digits, `.`, `_`, `-`; no leading `-`)"
                    .into(),
            );
        }
    };
    let region = match region.map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(r) if validate_aws_name(r) => Some(r.to_string()),
        Some(_) => {
            return Err(
                "invalid AWS region (use letters, digits, `.`, `_`, `-`; no leading `-`)".into(),
            );
        }
    };
    Ok((profile, region))
}

/// Build validated `aws ssm start-session` arguments without shell interpolation.
pub fn build_ssm_start_session_args(
    instance_id: &str,
    profile: Option<&str>,
    region: Option<&str>,
) -> Result<Vec<String>, String> {
    if !validate_aws_instance_id(instance_id) {
        return Err("invalid AWS SSM instance ID".into());
    }
    let (profile, region) = normalize_aws_options(profile, region)?;
    let mut args = vec![
        "ssm".into(),
        "start-session".into(),
        "--target".into(),
        instance_id.to_string(),
    ];
    if let Some(p) = profile {
        args.push("--profile".into());
        args.push(p);
    }
    if let Some(r) = region {
        args.push("--region".into());
        args.push(r);
    }
    Ok(args)
}

/// Parse `aws ec2 describe-instances --output json` output.
pub fn parse_ec2_instances(stdout: &str) -> Result<Vec<DiscoveredHost>, String> {
    let parsed: Ec2DescribeResponse = serde_json::from_str(stdout)
        .map_err(|e| sanitize_text(&format!("invalid EC2 JSON: {e}"), 200))?;

    let mut hosts = Vec::new();
    'outer: for res in parsed.reservations {
        for inst in res.instances {
            if hosts.len() >= MAX_ITEMS {
                break 'outer;
            }
            let Some(raw_id) = inst.instance_id.as_deref() else {
                continue;
            };
            let id = raw_id.trim();
            if !validate_aws_instance_id(id) {
                continue;
            }

            let pub_ip = inst
                .public_ip_address
                .as_deref()
                .map(str::trim)
                .filter(|s| validate_host_or_ip(s));
            let priv_ip = inst
                .private_ip_address
                .as_deref()
                .map(str::trim)
                .filter(|s| validate_host_or_ip(s));
            let Some(ip) = pub_ip.or(priv_ip) else {
                continue;
            };

            let mut display_name: Option<String> = None;
            let mut tags = Vec::new();
            for tag in inst.tags.unwrap_or_default() {
                let k = tag
                    .key
                    .as_deref()
                    .map(|s| sanitize_text(s, 32))
                    .unwrap_or_default();
                let v = tag
                    .value
                    .as_deref()
                    .map(|s| sanitize_text(s, 64))
                    .unwrap_or_default();
                if k == "Name" && !v.is_empty() && display_name.is_none() {
                    display_name = Some(v);
                } else if !k.is_empty() && tags.len() < MAX_TAGS_PER_HOST {
                    if v.is_empty() {
                        tags.push(k);
                    } else {
                        tags.push(sanitize_text(&format!("{k}={v}"), 64));
                    }
                }
            }

            let name = display_name.unwrap_or_else(|| id.to_string());
            let state_name = inst
                .state
                .and_then(|s| s.name)
                .map(|s| sanitize_text(&s, 32))
                .unwrap_or_default();
            let online = state_name.eq_ignore_ascii_case("running");

            let mut detail_parts = Vec::new();
            if let Some(p) = inst
                .platform_details
                .as_deref()
                .map(|s| sanitize_text(s, 48))
                .filter(|s| !s.is_empty())
            {
                detail_parts.push(p);
            }
            if let Some(t) = inst
                .instance_type
                .as_deref()
                .map(|s| sanitize_text(s, 32))
                .filter(|s| !s.is_empty())
            {
                detail_parts.push(t);
            }
            if !state_name.is_empty() {
                detail_parts.push(state_name);
            }
            let detail = detail_parts.join(" \u{b7} ");

            hosts.push(DiscoveredHost {
                source: HostSource::AwsEc2,
                id: format!("ec2:{id}"),
                name,
                address: ip.to_string(),
                detail,
                tags,
                online,
                connect: HostConnect::Ssh {
                    host: ip.to_string(),
                    port: 22,
                    user: None,
                },
            });
        }
    }

    sort_hosts(&mut hosts);
    Ok(hosts)
}

/// Parse `aws ssm describe-instance-information --output json` output.
///
/// Includes only instances with `PingStatus == "Online"` and valid `InstanceId`s.
pub fn parse_ssm_instances(
    stdout: &str,
    profile: Option<&str>,
    region: Option<&str>,
) -> Result<Vec<DiscoveredHost>, String> {
    let (profile, region) = normalize_aws_options(profile, region)?;
    let parsed: SsmDescribeResponse = serde_json::from_str(stdout)
        .map_err(|e| sanitize_text(&format!("invalid SSM JSON: {e}"), 200))?;

    let mut hosts = Vec::new();
    for info in parsed.instance_information_list {
        if hosts.len() >= MAX_ITEMS {
            break;
        }
        let ping = info.ping_status.as_deref().unwrap_or("");
        if ping != "Online" {
            continue;
        }
        let Some(raw_id) = info.instance_id.as_deref() else {
            continue;
        };
        let id = raw_id.trim();
        if !validate_aws_instance_id(id) {
            continue;
        }

        let name = info
            .name
            .as_deref()
            .map(|s| sanitize_text(s, 128))
            .filter(|s| !s.is_empty())
            .or_else(|| {
                info.computer_name
                    .as_deref()
                    .map(|s| sanitize_text(s, 128))
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| id.to_string());

        let address = info
            .ip_address
            .as_deref()
            .map(str::trim)
            .filter(|s| validate_host_or_ip(s))
            .unwrap_or(id)
            .to_string();

        let mut detail_parts = Vec::new();
        if let Some(p) = info
            .platform_name
            .as_deref()
            .map(|s| sanitize_text(s, 48))
            .filter(|s| !s.is_empty())
        {
            detail_parts.push(p);
        }
        if let Some(v) = info
            .platform_version
            .as_deref()
            .map(|s| sanitize_text(s, 24))
            .filter(|s| !s.is_empty())
        {
            detail_parts.push(v);
        }
        detail_parts.push("SSM Online".into());
        let detail = detail_parts.join(" \u{b7} ");

        let args = build_ssm_start_session_args(id, profile.as_deref(), region.as_deref())?;

        hosts.push(DiscoveredHost {
            source: HostSource::AwsSsm,
            id: format!("ssm:{id}"),
            name,
            address,
            detail,
            tags: vec!["ssm".into()],
            online: true,
            connect: HostConnect::LocalPty {
                program: "aws".into(),
                args,
            },
        });
    }

    sort_hosts(&mut hosts);
    Ok(hosts)
}

/// Discover running AWS EC2 instances (returns `Disabled` immediately unless opted in).
pub fn discover_ec2(config: &DiscoveryConfig) -> (SourceStatus, Vec<DiscoveredHost>) {
    if !config.aws_ec2 {
        return (SourceStatus::Disabled, Vec::new());
    }
    let (profile, region) =
        match normalize_aws_options(config.aws_profile.as_deref(), config.aws_region.as_deref()) {
            Ok(pair) => pair,
            Err(msg) => return (SourceStatus::Error(msg), Vec::new()),
        };

    let mut owned_args: Vec<String> = vec![
        "ec2".into(),
        "describe-instances".into(),
        "--filters".into(),
        "Name=instance-state-name,Values=running".into(),
        "--output".into(),
        "json".into(),
    ];
    if let Some(p) = profile {
        owned_args.push("--profile".into());
        owned_args.push(p);
    }
    if let Some(r) = region {
        owned_args.push("--region".into());
        owned_args.push(r);
    }
    let arg_refs: Vec<&str> = owned_args.iter().map(String::as_str).collect();

    match run_bounded_cmd("aws", &arg_refs, AWS_TIMEOUT) {
        RunOutcome::Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            match parse_ec2_instances(&text) {
                Ok(hosts) => (SourceStatus::Ok, hosts),
                Err(msg) => (SourceStatus::Error(msg), Vec::new()),
            }
        }
        RunOutcome::NotFound => (
            SourceStatus::Unavailable("AWS CLI (`aws`) is not installed.".into()),
            Vec::new(),
        ),
        RunOutcome::Failed(msg) => (SourceStatus::Error(msg), Vec::new()),
    }
}

/// Discover online AWS SSM managed instances (returns `Disabled` immediately unless opted in).
pub fn discover_ssm(config: &DiscoveryConfig) -> (SourceStatus, Vec<DiscoveredHost>) {
    if !config.aws_ssm {
        return (SourceStatus::Disabled, Vec::new());
    }
    let (profile, region) =
        match normalize_aws_options(config.aws_profile.as_deref(), config.aws_region.as_deref()) {
            Ok(pair) => pair,
            Err(msg) => return (SourceStatus::Error(msg), Vec::new()),
        };

    let mut owned_args: Vec<String> = vec![
        "ssm".into(),
        "describe-instance-information".into(),
        "--output".into(),
        "json".into(),
    ];
    if let Some(ref p) = profile {
        owned_args.push("--profile".into());
        owned_args.push(p.clone());
    }
    if let Some(ref r) = region {
        owned_args.push("--region".into());
        owned_args.push(r.clone());
    }
    let arg_refs: Vec<&str> = owned_args.iter().map(String::as_str).collect();

    match run_bounded_cmd("aws", &arg_refs, AWS_TIMEOUT) {
        RunOutcome::Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            match parse_ssm_instances(&text, profile.as_deref(), region.as_deref()) {
                Ok(hosts) => (SourceStatus::Ok, hosts),
                Err(msg) => (SourceStatus::Error(msg), Vec::new()),
            }
        }
        RunOutcome::NotFound => (
            SourceStatus::Unavailable("AWS CLI (`aws`) is not installed.".into()),
            Vec::new(),
        ),
        RunOutcome::Failed(msg) => (SourceStatus::Error(msg), Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_aws_sources_never_spawn_and_return_disabled() {
        let cfg = DiscoveryConfig {
            aws_ec2: false,
            aws_ssm: false,
            aws_profile: Some("--bad-option".into()),
            aws_region: Some("bad region".into()),
            ..Default::default()
        };
        assert_eq!(discover_ec2(&cfg), (SourceStatus::Disabled, Vec::new()));
        assert_eq!(discover_ssm(&cfg), (SourceStatus::Disabled, Vec::new()));
    }

    #[test]
    fn rejects_invalid_aws_profile_and_region_before_spawning() {
        let cfg = DiscoveryConfig {
            aws_ec2: true,
            aws_ssm: true,
            aws_profile: Some("-evil".into()),
            aws_region: Some("us-east-1".into()),
            ..Default::default()
        };
        let (ec2_st, _) = discover_ec2(&cfg);
        assert!(matches!(ec2_st, SourceStatus::Error(ref m) if m.contains("profile")));
        let (ssm_st, _) = discover_ssm(&cfg);
        assert!(matches!(ssm_st, SourceStatus::Error(ref m) if m.contains("profile")));

        let bad_region = DiscoveryConfig {
            aws_ec2: true,
            aws_ssm: false,
            aws_profile: Some("prod".into()),
            aws_region: Some("us-east-1;id".into()),
            ..Default::default()
        };
        let (st, _) = discover_ec2(&bad_region);
        assert!(matches!(st, SourceStatus::Error(ref m) if m.contains("region")));
    }

    #[test]
    fn parses_ec2_reservations_and_rejects_bad_ids_and_ips() {
        let json = r#"{
            "Reservations": [
                {
                    "Instances": [
                        {
                            "InstanceId": "i-0123456789abcdef0",
                            "PublicIpAddress": "203.0.113.10",
                            "PrivateIpAddress": "10.0.1.5",
                            "PlatformDetails": "Linux/UNIX",
                            "InstanceType": "t3.medium",
                            "State": { "Name": "running" },
                            "Tags": [
                                { "Key": "Name", "Value": "api-\u001b[31mprod\u202e" },
                                { "Key": "env", "Value": "prod" }
                            ]
                        },
                        {
                            "InstanceId": "i-abcdef0123456789",
                            "PrivateIpAddress": "10.0.2.8",
                            "PlatformDetails": "Linux/UNIX",
                            "State": { "Name": "running" }
                        },
                        {
                            "InstanceId": "-oProxyCommand=evil",
                            "PublicIpAddress": "203.0.113.99",
                            "State": { "Name": "running" }
                        },
                        {
                            "InstanceId": "i-99999999",
                            "PublicIpAddress": "-badip",
                            "PrivateIpAddress": "bad ip;id",
                            "State": { "Name": "running" }
                        }
                    ]
                }
            ]
        }"#;

        let hosts = parse_ec2_instances(json).unwrap();
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0].id, "ec2:i-0123456789abcdef0");
        assert_eq!(hosts[0].name, "api-prod");
        assert_eq!(hosts[0].address, "203.0.113.10");
        assert_eq!(hosts[0].tags, vec!["env=prod"]);
        assert!(hosts[0].online);
        assert_eq!(
            hosts[0].connect,
            HostConnect::Ssh {
                host: "203.0.113.10".into(),
                port: 22,
                user: None,
            }
        );

        // Falls back to PrivateIpAddress and InstanceId when Name/PublicIp absent.
        assert_eq!(hosts[1].id, "ec2:i-abcdef0123456789");
        assert_eq!(hosts[1].name, "i-abcdef0123456789");
        assert_eq!(hosts[1].address, "10.0.2.8");
    }

    #[test]
    fn parses_ssm_instances_filters_online_and_validates_instance_id() {
        let json = r#"{
            "InstanceInformationList": [
                {
                    "InstanceId": "mi-0123456789abcdef",
                    "ComputerName": "bastion.internal",
                    "Name": "bastion-01\u202e",
                    "PlatformName": "Ubuntu",
                    "PlatformVersion": "24.04",
                    "IPAddress": "10.20.30.40",
                    "PingStatus": "Online"
                },
                {
                    "InstanceId": "i-deadbeef",
                    "ComputerName": "offline-box",
                    "PingStatus": "ConnectionLost"
                },
                {
                    "InstanceId": "i-NOTHEX!!",
                    "ComputerName": "bad-id",
                    "PingStatus": "Online"
                },
                {
                    "InstanceId": "--target=evil",
                    "ComputerName": "inject",
                    "PingStatus": "Online"
                }
            ]
        }"#;

        let hosts = parse_ssm_instances(json, Some("ops"), Some("us-west-2")).unwrap();
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].id, "ssm:mi-0123456789abcdef");
        assert_eq!(hosts[0].name, "bastion-01");
        assert_eq!(hosts[0].address, "10.20.30.40");
        assert!(hosts[0].online);
        assert_eq!(
            hosts[0].connect,
            HostConnect::LocalPty {
                program: "aws".into(),
                args: vec![
                    "ssm".into(),
                    "start-session".into(),
                    "--target".into(),
                    "mi-0123456789abcdef".into(),
                    "--profile".into(),
                    "ops".into(),
                    "--region".into(),
                    "us-west-2".into(),
                ],
            }
        );
    }

    #[test]
    fn rejects_malformed_aws_json() {
        assert!(parse_ec2_instances("not json").is_err());
        assert!(parse_ssm_instances("not json", None, None).is_err());
    }
}
