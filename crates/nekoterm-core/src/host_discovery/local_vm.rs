//! Local VM discovery: WSL (Windows), Multipass (cross-platform), and Lima (Linux/macOS).

use super::{
    DiscoveredHost, HostConnect, HostPlatform, HostSource, LOCAL_TIMEOUT, PROBE_ITEMS, RunOutcome,
    SourceStatus, run_bounded_cmd, sanitize_text, sort_hosts, validate_host_or_ip,
    validate_vm_name,
};
use serde::Deserialize;

#[derive(Debug, Deserialize, Default)]
struct MultipassListJson {
    #[serde(default)]
    list: Vec<MultipassInstanceJson>,
}

#[derive(Debug, Deserialize, Default)]
struct MultipassInstanceJson {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    ipv4: Option<Vec<String>>,
    #[serde(default)]
    release: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct LimaInstanceJson {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    arch: Option<String>,
    #[serde(rename = "vmType", default)]
    vm_type: Option<String>,
}

/// Parse raw bytes from `wsl.exe -l -v` (UTF-16LE with or without BOM, or UTF-8).
///
/// Skips `docker-desktop*` helper distributions and validates names against option
/// injection, whitespace, quotes, and metacharacters.
pub fn parse_wsl_verbose(raw_bytes: &[u8]) -> Vec<DiscoveredHost> {
    parse_wsl_with_running(raw_bytes, None)
}

/// The distribution names `wsl.exe -l --running -q` printed (UTF-16LE or UTF-8), one per line.
/// A distribution is running or not whatever language `wsl -l -v` printed its state in, so this
/// list, not the state text, says which are online.
pub fn parse_wsl_running(raw_bytes: &[u8]) -> Vec<String> {
    crate::shell::decode_wsl_output(raw_bytes)
        .lines()
        .map(|l| {
            l.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}' || c == '\0')
                .trim_start_matches('*')
                .trim()
        })
        .filter(|l| !l.contains(char::is_whitespace) && validate_vm_name(l))
        .map(str::to_string)
        .collect()
}

/// [`parse_wsl_verbose`], with the running distributions when they are known. `None` (the second
/// query failed): only the English words are understood, and any other state text is shown as
/// printed with a note that it was not checked, never taken as offline.
pub fn parse_wsl_with_running(raw_bytes: &[u8], running: Option<&[String]>) -> Vec<DiscoveredHost> {
    let text = crate::shell::decode_wsl_output(raw_bytes);
    let mut hosts = Vec::new();

    for raw_line in text.lines() {
        if hosts.len() >= PROBE_ITEMS {
            break;
        }
        let line =
            raw_line.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}' || c == '\0');
        if line.is_empty() {
            continue;
        }
        let (is_default, rest) = match line.strip_prefix('*') {
            Some(after) => (true, after.trim_start()),
            None => (false, line),
        };
        let cols: Vec<&str> = rest.split_whitespace().collect();
        // Every real `wsl -l -v` row has `<name> <state...> <version>` where `<version>`
        // is 1–2 ASCII digits (e.g. `1` or `2`). Requiring this rejects headers (even
        // localized) and multi-line non-table prose when no distributions are installed.
        if cols.len() < 3 {
            continue;
        }
        let Some(&version_raw) = cols.last() else {
            continue;
        };
        if !(1..=2).contains(&version_raw.len()) || !version_raw.bytes().all(|b| b.is_ascii_digit())
        {
            continue;
        }

        let name = cols[0];
        if name.starts_with("docker-desktop") || !validate_vm_name(name) {
            continue;
        }
        let state = sanitize_text(&cols[1..cols.len() - 1].join(" "), 48);
        let english_running = state.eq_ignore_ascii_case("running");
        let (online, checked) = match running {
            Some(r) => (r.iter().any(|n| n == name), true),
            None => (
                english_running,
                english_running || state.eq_ignore_ascii_case("stopped"),
            ),
        };

        let mut detail_parts = vec![format!("WSL {version_raw}")];
        if !state.is_empty() {
            detail_parts.push(if checked {
                state
            } else {
                format!("{state} (not checked)")
            });
        }
        let detail = detail_parts.join(" \u{b7} ");

        let mut tags = vec!["wsl".into()];
        if is_default {
            tags.push("default".into());
        }

        hosts.push(DiscoveredHost {
            source: HostSource::LocalVm,
            id: format!("wsl:{name}"),
            name: name.to_string(),
            address: "wsl".into(),
            detail,
            tags,
            online,
            platform: HostPlatform::Unix,
            connect: HostConnect::LocalPty {
                program: "wsl.exe".into(),
                args: crate::shell::wsl_args(name),
            },
        });
    }

    sort_hosts(&mut hosts);
    hosts
}

/// Parse `multipass list --format json` output.
pub fn parse_multipass_json(stdout: &str) -> Result<Vec<DiscoveredHost>, String> {
    let parsed: MultipassListJson = serde_json::from_str(stdout)
        .map_err(|e| sanitize_text(&format!("invalid Multipass JSON: {e}"), 200))?;

    let mut hosts = Vec::new();
    for inst in parsed.list {
        if hosts.len() >= PROBE_ITEMS {
            break;
        }
        let Some(raw_name) = inst.name.as_deref() else {
            continue;
        };
        let name = raw_name.trim();
        if !validate_vm_name(name) {
            continue;
        }

        let state = inst
            .state
            .as_deref()
            .map(|s| sanitize_text(s, 32))
            .unwrap_or_default();
        let online = state.eq_ignore_ascii_case("running");

        let ip = inst
            .ipv4
            .as_deref()
            .and_then(|ips| {
                ips.iter()
                    .map(|s| s.trim())
                    .find(|s| validate_host_or_ip(s))
            })
            .unwrap_or("multipass")
            .to_string();

        let mut detail_parts = vec!["Multipass".to_string()];
        if let Some(rel) = inst
            .release
            .as_deref()
            .map(|s| sanitize_text(s, 48))
            .filter(|s| !s.is_empty())
        {
            detail_parts.push(rel);
        }
        if !state.is_empty() {
            detail_parts.push(state);
        }

        hosts.push(DiscoveredHost {
            source: HostSource::LocalVm,
            id: format!("multipass:{name}"),
            name: name.to_string(),
            address: ip,
            detail: detail_parts.join(" \u{b7} "),
            tags: vec!["multipass".into()],
            online,
            platform: HostPlatform::Unix,
            connect: HostConnect::LocalPty {
                program: "multipass".into(),
                args: vec!["shell".into(), name.to_string()],
            },
        });
    }

    sort_hosts(&mut hosts);
    Ok(hosts)
}

/// Parse `limactl list --json` output (NDJSON: one JSON object per line, NOT a JSON array).
pub fn parse_lima_ndjson(stdout: &str) -> Result<Vec<DiscoveredHost>, String> {
    let mut hosts = Vec::new();
    for raw_line in stdout.lines() {
        if hosts.len() >= PROBE_ITEMS {
            break;
        }
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let inst: LimaInstanceJson = serde_json::from_str(line)
            .map_err(|e| sanitize_text(&format!("invalid Lima NDJSON: {e}"), 200))?;
        let Some(raw_name) = inst.name.as_deref() else {
            continue;
        };
        let name = raw_name.trim();
        if !validate_vm_name(name) {
            continue;
        }

        let status = inst
            .status
            .as_deref()
            .map(|s| sanitize_text(s, 32))
            .unwrap_or_default();
        let online = status.eq_ignore_ascii_case("running");

        let mut detail_parts = vec!["Lima".to_string()];
        if let Some(arch) = inst
            .arch
            .as_deref()
            .map(|s| sanitize_text(s, 24))
            .filter(|s| !s.is_empty())
        {
            detail_parts.push(arch);
        }
        if let Some(vm_type) = inst
            .vm_type
            .as_deref()
            .map(|s| sanitize_text(s, 24))
            .filter(|s| !s.is_empty())
        {
            detail_parts.push(vm_type);
        }
        if !status.is_empty() {
            detail_parts.push(status);
        }

        hosts.push(DiscoveredHost {
            source: HostSource::LocalVm,
            id: format!("lima:{name}"),
            name: name.to_string(),
            address: "lima".into(),
            detail: detail_parts.join(" \u{b7} "),
            tags: vec!["lima".into()],
            online,
            platform: HostPlatform::Unix,
            connect: HostConnect::LocalPty {
                program: "limactl".into(),
                args: vec!["shell".into(), name.to_string()],
            },
        });
    }

    sort_hosts(&mut hosts);
    Ok(hosts)
}

#[cfg(windows)]
fn discover_wsl() -> (SourceStatus, Vec<DiscoveredHost>) {
    match run_bounded_cmd("wsl.exe", &["-l", "-v"], LOCAL_TIMEOUT) {
        RunOutcome::Ok(bytes) => {
            // Which distributions run is asked in a way no language changes; if that query fails
            // the state text is shown as printed (see `parse_wsl_with_running`).
            let running =
                match run_bounded_cmd("wsl.exe", &["-l", "--running", "-q"], LOCAL_TIMEOUT) {
                    RunOutcome::Ok(out) => Some(parse_wsl_running(&out)),
                    _ => None,
                };
            (
                SourceStatus::Ok,
                parse_wsl_with_running(&bytes, running.as_deref()),
            )
        }
        RunOutcome::NotFound => (
            SourceStatus::Unavailable("WSL is not installed.".into()),
            Vec::new(),
        ),
        RunOutcome::Failed(msg) => (SourceStatus::Error(format!("WSL: {msg}")), Vec::new()),
    }
}

fn discover_multipass() -> (SourceStatus, Vec<DiscoveredHost>) {
    match run_bounded_cmd("multipass", &["list", "--format", "json"], LOCAL_TIMEOUT) {
        RunOutcome::Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            match parse_multipass_json(&text) {
                Ok(hosts) => (SourceStatus::Ok, hosts),
                Err(msg) => (SourceStatus::Error(msg), Vec::new()),
            }
        }
        RunOutcome::NotFound => (
            SourceStatus::Unavailable("Multipass is not installed.".into()),
            Vec::new(),
        ),
        RunOutcome::Failed(msg) => (SourceStatus::Error(format!("Multipass: {msg}")), Vec::new()),
    }
}

#[cfg(unix)]
fn discover_lima() -> (SourceStatus, Vec<DiscoveredHost>) {
    match run_bounded_cmd("limactl", &["list", "--json"], LOCAL_TIMEOUT) {
        RunOutcome::Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            match parse_lima_ndjson(&text) {
                Ok(hosts) => (SourceStatus::Ok, hosts),
                Err(msg) => (SourceStatus::Error(msg), Vec::new()),
            }
        }
        RunOutcome::NotFound => (
            SourceStatus::Unavailable("Lima is not installed.".into()),
            Vec::new(),
        ),
        RunOutcome::Failed(msg) => (SourceStatus::Error(format!("Lima: {msg}")), Vec::new()),
    }
}

/// Merge results from multiple local VM sub-providers into one status + sorted host list.
pub(crate) fn merge_provider_results(
    results: Vec<(SourceStatus, Vec<DiscoveredHost>)>,
) -> (SourceStatus, Vec<DiscoveredHost>) {
    let mut any_ok = false;
    let mut errors = Vec::new();
    let mut hosts = Vec::new();

    for (status, list) in results {
        match status {
            SourceStatus::Ok => {
                any_ok = true;
                hosts.extend(list);
            }
            SourceStatus::Partial(msg) => {
                any_ok = true;
                hosts.extend(list);
                errors.push(msg);
            }
            SourceStatus::Error(msg) => errors.push(msg),
            SourceStatus::Unavailable(_) | SourceStatus::Disabled => {}
        }
    }

    sort_hosts(&mut hosts);
    hosts.truncate(PROBE_ITEMS);

    let status = if any_ok && !errors.is_empty() {
        // Listed from the providers that answered; the failed ones stay named beside the count.
        SourceStatus::Partial(errors.join("; "))
    } else if any_ok {
        SourceStatus::Ok
    } else if !errors.is_empty() {
        SourceStatus::Error(errors.join("; "))
    } else {
        SourceStatus::Unavailable("No local VM providers found (WSL / Multipass / Lima).".into())
    };
    (status, hosts)
}

/// Discover local VMs concurrently across the providers supported on this OS.
pub fn discover() -> (SourceStatus, Vec<DiscoveredHost>) {
    std::thread::scope(|s| {
        let mp_job = s.spawn(discover_multipass);
        #[cfg(windows)]
        let wsl_job = s.spawn(discover_wsl);
        #[cfg(unix)]
        let lima_job = s.spawn(discover_lima);

        let mut results = Vec::new();
        #[cfg(windows)]
        if let Ok(r) = wsl_job.join() {
            results.push(r);
        }
        if let Ok(r) = mp_job.join() {
            results.push(r);
        }
        #[cfg(unix)]
        if let Ok(r) = lima_job.join() {
            results.push(r);
        }

        merge_provider_results(results)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16le(s: &str, bom: bool) -> Vec<u8> {
        let mut out = Vec::new();
        if bom {
            out.extend([0xFF, 0xFE]);
        }
        for u in s.encode_utf16() {
            out.extend(u.to_le_bytes());
        }
        out
    }

    #[test]
    fn parses_utf16le_wsl_verbose_skips_docker_and_hostile_names() {
        let text = "\
  NAME                   STATE           VERSION\r\n\
* Ubuntu-24.04           Running         2\r\n\
  Debian                 Stopped         2\r\n\
  docker-desktop         Running         2\r\n\
  docker-desktop-data    Stopped         2\r\n\
  -evil-flag             Running         2\r\n\
  bad;name               Running         2\r\n";

        let bytes = utf16le(text, true);
        let hosts = parse_wsl_verbose(&bytes);
        assert_eq!(hosts.len(), 2);

        assert_eq!(hosts[0].id, "wsl:Ubuntu-24.04");
        assert_eq!(hosts[0].name, "Ubuntu-24.04");
        assert!(hosts[0].online);
        assert_eq!(hosts[0].detail, "WSL 2 \u{b7} Running");
        assert_eq!(hosts[0].tags, vec!["wsl", "default"]);
        assert_eq!(
            hosts[0].connect,
            HostConnect::LocalPty {
                program: "wsl.exe".into(),
                args: crate::shell::wsl_args("Ubuntu-24.04"),
            }
        );

        assert_eq!(hosts[1].id, "wsl:Debian");
        assert!(!hosts[1].online);
        assert_eq!(hosts[1].detail, "WSL 2 \u{b7} Stopped");
        assert_eq!(hosts[1].tags, vec!["wsl"]);
    }

    #[test]
    fn parses_wsl_multi_word_localized_state_and_ignores_multiline_prose() {
        let localized = "\
  NAME                   STATUS           VERSION\r\n\
* Ubuntu-24.04           Wird ausgeführt  2\r\n\
  Debian                 Angehalten       1\r\n";
        let hosts = parse_wsl_verbose(&utf16le(localized, true));
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0].name, "Debian");
        // Without the running list, a state in another language is said not to be checked.
        assert_eq!(hosts[0].detail, "WSL 1 \u{b7} Angehalten (not checked)");
        assert_eq!(hosts[1].name, "Ubuntu-24.04");
        assert_eq!(
            hosts[1].detail,
            "WSL 2 \u{b7} Wird ausgeführt (not checked)"
        );
        assert_eq!(hosts[1].tags, vec!["wsl", "default"]);

        // The same rows with the running list known: it decides, in any language.
        let running = parse_wsl_running(&utf16le("Ubuntu-24.04\r\n", true));
        assert_eq!(running, vec!["Ubuntu-24.04"]);
        let hosts = parse_wsl_with_running(&utf16le(localized, true), Some(&running));
        let online = |n: &str| hosts.iter().find(|h| h.name == n).map(|h| h.online);
        assert_eq!(
            online("Ubuntu-24.04"),
            Some(true),
            "the running one is online"
        );
        assert_eq!(online("Debian"), Some(false), "the other is offline");

        let prose = "\
Windows Subsystem for Linux has no installed distributions.\r\n\
Use 'wsl.exe --list --online' to list available distributions\r\n\
and 'wsl.exe --install <Distro>' to install.\r\n\
Distributions can also be installed by visiting the Microsoft Store:\r\n\
https://aka.ms/wslstore\r\n";
        assert!(parse_wsl_verbose(&utf16le(prose, true)).is_empty());
    }

    #[test]
    fn parses_multipass_json_and_rejects_bad_vm_names() {
        let json = r#"{
            "list": [
                {
                    "name": "primary",
                    "state": "Running",
                    "ipv4": ["192.168.64.5"],
                    "release": "Ubuntu 24.04 LTS\u001b[31m"
                },
                {
                    "name": "stopped-box",
                    "state": "Stopped",
                    "ipv4": [],
                    "release": "Ubuntu 22.04 LTS"
                },
                {
                    "name": "-badflag",
                    "state": "Running",
                    "ipv4": ["192.168.64.6"]
                },
                {
                    "name": "vm with spaces",
                    "state": "Running"
                }
            ]
        }"#;

        let hosts = parse_multipass_json(json).unwrap();
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0].id, "multipass:primary");
        assert_eq!(hosts[0].address, "192.168.64.5");
        assert!(hosts[0].online);
        assert_eq!(
            hosts[0].detail,
            "Multipass \u{b7} Ubuntu 24.04 LTS \u{b7} Running"
        );
        assert_eq!(
            hosts[0].connect,
            HostConnect::LocalPty {
                program: "multipass".into(),
                args: vec!["shell".into(), "primary".into()],
            }
        );
        assert_eq!(hosts[1].id, "multipass:stopped-box");
        assert!(!hosts[1].online);
        assert_eq!(hosts[1].address, "multipass");
    }

    #[test]
    fn parses_lima_ndjson_one_object_per_line() {
        let ndjson = "\
{\"name\":\"default\",\"status\":\"Running\",\"arch\":\"aarch64\",\"vmType\":\"vz\"}\n\
\n\
{\"name\":\"k8s-dev\",\"status\":\"Stopped\",\"arch\":\"x86_64\",\"vmType\":\"qemu\"}\n\
{\"name\":\"-evil\",\"status\":\"Running\",\"arch\":\"aarch64\"}\n";

        let hosts = parse_lima_ndjson(ndjson).unwrap();
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0].id, "lima:default");
        assert!(hosts[0].online);
        assert_eq!(
            hosts[0].detail,
            "Lima \u{b7} aarch64 \u{b7} vz \u{b7} Running"
        );
        assert_eq!(
            hosts[0].connect,
            HostConnect::LocalPty {
                program: "limactl".into(),
                args: vec!["shell".into(), "default".into()],
            }
        );
        assert_eq!(hosts[1].id, "lima:k8s-dev");
        assert!(!hosts[1].online);

        // Empty output (no VMs) is valid and returns an empty list.
        assert!(parse_lima_ndjson("  \n\n").unwrap().is_empty());
        // A JSON array instead of NDJSON is rejected cleanly.
        assert!(parse_lima_ndjson("[{\"name\":\"a\"}]").is_err());
    }

    #[test]
    fn merge_provider_results_handles_mixed_ok_unavailable_and_error() {
        let (st, hosts) = merge_provider_results(vec![
            (SourceStatus::Unavailable("no wsl".into()), vec![]),
            (SourceStatus::Unavailable("no multipass".into()), vec![]),
        ]);
        assert!(matches!(st, SourceStatus::Unavailable(_)));
        assert!(hosts.is_empty());

        let (st, _) = merge_provider_results(vec![
            (SourceStatus::Unavailable("no wsl".into()), vec![]),
            (SourceStatus::Error("Multipass: timed out".into()), vec![]),
        ]);
        assert_eq!(st, SourceStatus::Error("Multipass: timed out".into()));
    }

    #[test]
    fn a_vm_list_over_the_cap_still_shows_it_was_cut() {
        let vms: Vec<String> = (0..600)
            .map(|i| format!(r#"{{"name":"vm{i}","state":"Running","ipv4":["10.0.0.1"]}}"#))
            .collect();
        let json = format!(r#"{{"list":[{}]}}"#, vms.join(","));
        let hosts = parse_multipass_json(&json).unwrap();
        let (_, mut merged) = merge_provider_results(vec![(SourceStatus::Ok, hosts)]);
        assert!(crate::host_discovery::cap_list(&mut merged));
        assert_eq!(merged.len(), crate::host_discovery::MAX_ITEMS);
    }

    #[test]
    fn merge_keeps_a_failed_provider_visible_when_another_is_ok() {
        let (st, hosts) = merge_provider_results(vec![
            (
                SourceStatus::Ok,
                parse_multipass_json(
                    r#"{"list":[{"name":"vm1","state":"Running","ipv4":["10.0.0.5"]}]}"#,
                )
                .unwrap(),
            ),
            (SourceStatus::Error("WSL: timed out".into()), vec![]),
            (SourceStatus::Unavailable("no lima".into()), vec![]),
        ]);
        assert_eq!(hosts.len(), 1);
        assert_eq!(st, SourceStatus::Partial("WSL: timed out".into()));
        // All providers answering stays a plain Ok.
        let (st, _) = merge_provider_results(vec![
            (SourceStatus::Ok, vec![]),
            (SourceStatus::Unavailable("no lima".into()), vec![]),
        ]);
        assert_eq!(st, SourceStatus::Ok);
    }
}
