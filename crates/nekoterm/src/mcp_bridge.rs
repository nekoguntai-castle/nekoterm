//! Live MCP bridge runtime and read-only workspace dispatcher for the running NekoTerm GUI.
//!
//! Security invariants:
//! * Disabled (`BridgeMode::Off`) by default; `ui.mcp_bridge_mode` and the optional read-only
//!   module toggles (`ui.mcp_bridge_sftp_read`, `ui.mcp_bridge_ops_meta`,
//!   `ui.mcp_bridge_resources`) are machine-local and never exported or synced.
//! * Never binds a listener in temporary data folders, `--selftest`, or unrelated unit tests.
//! * Private tabs and Private panes are strictly invisible: omitted from `list_panes`,
//!   `list_tunnels`, `resources/list`, and `get_fleet_diff`, and answered with the same
//!   `pane_not_found` error as non-existent IDs on `read_pane_output`, `read_last_command`,
//!   `sftp_list`, `sftp_read_file`, and `resources/read`.
//! * Panes with hidden input (password prompts or active app prompts) refuse output reads with
//!   `hidden_input`.
//! * SFTP read-only tools reuse only existing non-Private `SshConnection` handles and NEVER dial
//!   new SSH connections in Read-only mode.
//! * All blocking/network work (SFTP, host discovery, bookmark store reads) runs off the GPUI UI
//!   thread with strict timeouts and bounded output sizes.

use crate::app;
use crate::pane_origin::{LocalOrigin, RestoreTarget};
use crate::ui::fleet_diff::{
    FleetDiffStore, FleetRound, PaneClusterKind, PaneOutcome, RoundPhase, analyze_round,
    compute_unified_diff, format_unified_diff,
};
use crate::window_hub::{self, AppRuntime, StorePhase};
use futures::StreamExt;
use gpui::{App, BorrowAppContext, Task};
use nekoterm_core::host_discovery::{
    self, DiscoveryConfig, DiscoverySnapshot, HostConnect, HostSource, SourceStatus,
};
use nekoterm_core::mcp::{McpDataSource, cap_utf8_head, strip_ansi_and_sanitize};
use nekoterm_core::ssh::SshConnection;
use nekoterm_core::ssh::sftp::preview::{
    MAX_TEXT_PREVIEW_BYTES, PREVIEW_PROBE_BYTES, PreviewFetch, PreviewReadOptions, read_preview,
};
use nekoterm_core::ssh::sftp::{
    FileType, RemotePath, SftpClient, SftpOptions, mask_permission_bits,
};
use nekoterm_core::stream::text::clean_line;
use nekoterm_ipc::mcp_bridge::{
    BridgeError, BridgeErrorCode, BridgeMode, BridgePush, BridgeRequest, BridgeResponse,
    BridgeServer, BridgeStatus, DiscoveredHostSummary, DiscoveredHostsResult, FleetDiffResult,
    IncomingRequest, McpResourceInfo, PaneSummary, ResourceReadResult, ResourcesListResult,
    SftpEntrySummary, SftpListResult, SftpReadResult, TunnelSummary, TunnelsResult,
};
use nekoterm_store::settings::AppSettings;
use serde_json::json;
use std::collections::HashSet;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

/// Machine-local setting key controlling the live MCP bridge (`"off"` or `"read"`).
pub const MCP_BRIDGE_MODE_KEY: &str = nekoterm_store::settings_registry::MCP_BRIDGE_MODE_KEY;
/// Machine-local setting key enabling SFTP read-only tools (`sftp_list`, `sftp_read_file`).
pub const MCP_BRIDGE_SFTP_READ_KEY: &str =
    nekoterm_store::settings_registry::MCP_BRIDGE_SFTP_READ_KEY;
/// Machine-local setting key enabling live ops metadata tools (`list_discovered_hosts`,
/// `list_tunnels`, `get_fleet_diff`).
pub const MCP_BRIDGE_OPS_META_KEY: &str =
    nekoterm_store::settings_registry::MCP_BRIDGE_OPS_META_KEY;
/// Machine-local setting key enabling MCP Resources (`resources/list`, `resources/read`).
pub const MCP_BRIDGE_RESOURCES_KEY: &str =
    nekoterm_store::settings_registry::MCP_BRIDGE_RESOURCES_KEY;

pub const DEFAULT_READ_MAX_LINES: usize = 200;
pub const HARD_READ_MAX_LINES: usize = 5000;
pub const DEFAULT_READ_MAX_BYTES: usize = 65_536;
pub const HARD_READ_MAX_BYTES: usize = nekoterm_core::mcp::MAX_MCP_TOOL_OUTPUT_BYTES;

pub const DEFAULT_SFTP_LIST_MAX_ENTRIES: usize = 500;
pub const HARD_SFTP_LIST_MAX_ENTRIES: usize = 2000;
pub const MAX_SFTP_LIST_PAYLOAD_BYTES: usize = 512 * 1024;
pub const DEFAULT_SFTP_READ_MAX_BYTES: usize = 65_536;
pub const HARD_SFTP_READ_MAX_BYTES: usize = MAX_TEXT_PREVIEW_BYTES;
pub const SFTP_OP_TIMEOUT: Duration = Duration::from_secs(15);
pub const DISCOVERY_OP_TIMEOUT: Duration = Duration::from_secs(15);

pub const MAX_DISCOVERED_HOSTS_RETURNED: usize = 500;
pub const MAX_TUNNELS_RETURNED: usize = 500;
pub const MAX_RESOURCE_PANES: usize = 128;
pub const MAX_CONCURRENT_DISCOVERIES: usize = 2;
pub const MAX_FLEET_DIFF_ITEMS: usize = 32;
pub const MAX_FLEET_DIFF_SNIPPET_BYTES: usize = 4096;
pub const MAX_FLEET_DIFF_TOTAL_SNIPPET_BYTES: usize = 32 * 1024;
pub const MIN_IMAGE_SNIFF_PROBE_BYTES: usize = 64;

const CAP_LIVE: u8 = 1 << 0;
const CAP_SFTP_READ: u8 = 1 << 1;
const CAP_OPS_META: u8 = 1 << 2;
const CAP_RESOURCES: u8 = 1 << 3;

/// Effective live MCP bridge operating mode and optional module flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BridgeCapabilities {
    pub mode: BridgeMode,
    pub sftp_read: bool,
    pub ops_meta: bool,
    pub resources: bool,
}

impl BridgeCapabilities {
    pub fn status(self) -> BridgeStatus {
        let live = self.mode != BridgeMode::Off;
        let sftp_read = live && self.sftp_read;
        let ops_meta = live && self.ops_meta;
        let resources = live && self.resources;
        let mut capabilities = vec!["offline_metadata".to_string()];
        if live {
            capabilities.push("live_read".to_string());
            if sftp_read {
                capabilities.push("sftp_read".to_string());
            }
            if ops_meta {
                capabilities.push("ops_meta".to_string());
            }
            if resources {
                capabilities.push("resources".to_string());
            }
        }
        BridgeStatus {
            live_connected: live,
            mode: self.mode,
            capabilities,
            sftp_read,
            ops_meta,
            resources,
        }
    }

    pub fn to_mask(self) -> u8 {
        if self.mode == BridgeMode::Off {
            return 0;
        }
        let mut mask = CAP_LIVE;
        if self.sftp_read {
            mask |= CAP_SFTP_READ;
        }
        if self.ops_meta {
            mask |= CAP_OPS_META;
        }
        if self.resources {
            mask |= CAP_RESOURCES;
        }
        mask
    }
}

/// Re-check the live atomic capability mask immediately before an async worker sends a response.
///
/// If the user toggled the bridge or optional module off while the background operation was in
/// flight, substitutes a structured `BridgeDisabled` or `CapabilityDisabled` error instead of
/// returning newly-disallowed data.
fn gate_in_flight_response(
    cap_mask: &AtomicU8,
    required_bit: u8,
    resp: BridgeResponse,
) -> BridgeResponse {
    let bits = cap_mask.load(Ordering::SeqCst);
    if bits & CAP_LIVE == 0 {
        return BridgeResponse::Error(BridgeError::new(
            BridgeErrorCode::BridgeDisabled,
            "Live MCP bridge is disabled in Settings.",
        ));
    }
    if required_bit != 0 && (bits & required_bit == 0) {
        return BridgeResponse::Error(BridgeError::new(
            BridgeErrorCode::CapabilityDisabled,
            "This optional MCP capability was disabled in Settings.",
        ));
    }
    resp
}

/// RAII concurrency guard limiting concurrent background host discovery tasks.
struct DiscoveryPermit {
    active: Arc<AtomicUsize>,
}

impl DiscoveryPermit {
    fn try_acquire(active: &Arc<AtomicUsize>, limit: usize) -> Option<Self> {
        active
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                (cur < limit).then_some(cur + 1)
            })
            .ok()
            .map(|_| Self {
                active: active.clone(),
            })
    }
}

impl Drop for DiscoveryPermit {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Read the effective live MCP bridge mode from settings (absent or unrecognized -> `Off`).
pub fn bridge_mode(settings: &AppSettings) -> BridgeMode {
    settings
        .extra
        .get(MCP_BRIDGE_MODE_KEY)
        .and_then(|v| v.as_str())
        .map_or(BridgeMode::Off, BridgeMode::from_setting_str)
}

/// Read the stored machine-local toggle for MCP SFTP read-only access (default `false`).
pub fn bridge_sftp_read(settings: &AppSettings) -> bool {
    crate::app::extra_bool(settings, MCP_BRIDGE_SFTP_READ_KEY).unwrap_or(false)
}

/// Read the stored machine-local toggle for MCP live ops metadata (default `false`).
pub fn bridge_ops_meta(settings: &AppSettings) -> bool {
    crate::app::extra_bool(settings, MCP_BRIDGE_OPS_META_KEY).unwrap_or(false)
}

/// Read the stored machine-local toggle for MCP Resources (default `false`).
pub fn bridge_resources(settings: &AppSettings) -> bool {
    crate::app::extra_bool(settings, MCP_BRIDGE_RESOURCES_KEY).unwrap_or(false)
}

/// Read effective live bridge capabilities (all optional flags are forced `false` when `Off`).
pub fn bridge_capabilities(settings: &AppSettings) -> BridgeCapabilities {
    let mode = bridge_mode(settings);
    if mode == BridgeMode::Off {
        BridgeCapabilities::default()
    } else {
        BridgeCapabilities {
            mode,
            sftp_read: bridge_sftp_read(settings),
            ops_meta: bridge_ops_meta(settings),
            resources: bridge_resources(settings),
        }
    }
}

/// Clamp `max_lines` for `read_pane_output` to `1..=HARD_READ_MAX_LINES` (default `200`).
pub fn clamp_max_lines(requested: Option<usize>) -> usize {
    requested
        .unwrap_or(DEFAULT_READ_MAX_LINES)
        .clamp(1, HARD_READ_MAX_LINES)
}

/// Clamp `max_bytes` for output reads to `1..=HARD_READ_MAX_BYTES` (default `64 KiB`, hard cap
/// `256 KiB`).
pub fn clamp_max_bytes(requested: Option<usize>) -> usize {
    requested
        .unwrap_or(DEFAULT_READ_MAX_BYTES)
        .clamp(1, HARD_READ_MAX_BYTES)
}

/// Clamp `max_entries` for `sftp_list` to `1..=HARD_SFTP_LIST_MAX_ENTRIES` (default `500`).
pub fn clamp_sftp_max_entries(requested: Option<usize>) -> usize {
    requested
        .unwrap_or(DEFAULT_SFTP_LIST_MAX_ENTRIES)
        .clamp(1, HARD_SFTP_LIST_MAX_ENTRIES)
}

/// Clamp `max_bytes` for `sftp_read_file` to `1..=HARD_SFTP_READ_MAX_BYTES` (`256 KiB`).
pub fn clamp_sftp_max_bytes(requested: Option<usize>) -> usize {
    requested
        .unwrap_or(DEFAULT_SFTP_READ_MAX_BYTES)
        .clamp(1, HARD_SFTP_READ_MAX_BYTES)
}

/// Map a local pane's [`LocalOrigin`] to the protocol string reported by `list_panes`.
pub fn classify_local_protocol(origin: &LocalOrigin) -> &'static str {
    match origin {
        LocalOrigin::Container { .. } => "container",
        LocalOrigin::Discovered {
            target: RestoreTarget::Wsl { .. },
            ..
        } => "wsl",
        LocalOrigin::ShellProfile { id, .. } if id.starts_with("wsl:") => "wsl",
        _ => "local",
    }
}

/// Pure request gate checked before dispatching any live bridge call.
pub fn preflight_request(mode: BridgeMode, quitting: bool) -> Result<(), BridgeError> {
    if quitting {
        return Err(BridgeError::new(
            BridgeErrorCode::NotConnected,
            "NekoTerm is quitting.",
        ));
    }
    if mode == BridgeMode::Off {
        return Err(BridgeError::new(
            BridgeErrorCode::BridgeDisabled,
            "Live MCP bridge is disabled in Settings.",
        ));
    }
    Ok(())
}

/// Parsed and strictly validated MCP Resource URI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResourceUri {
    Bookmarks,
    Panes,
    PaneOutput(u64),
    PaneLastCommand(u64),
}

/// Parse one MCP Resource URI (`nekoterm://bookmarks`, `nekoterm://panes`,
/// `nekoterm://panes/{id}/output`, `nekoterm://panes/{id}/last-command`).
pub fn parse_resource_uri(uri: &str) -> Result<ResourceUri, BridgeError> {
    match uri {
        "nekoterm://bookmarks" => Ok(ResourceUri::Bookmarks),
        "nekoterm://panes" => Ok(ResourceUri::Panes),
        other => {
            let Some(rest) = other.strip_prefix("nekoterm://panes/") else {
                return Err(BridgeError::new(
                    BridgeErrorCode::InvalidParams,
                    "Unknown or malformed MCP resource URI.",
                ));
            };
            let mut parts = rest.split('/');
            let (Some(id_str), Some(leaf), None) = (parts.next(), parts.next(), parts.next())
            else {
                return Err(BridgeError::new(
                    BridgeErrorCode::InvalidParams,
                    "Unknown or malformed MCP resource URI.",
                ));
            };
            if id_str.is_empty()
                || id_str.starts_with('0')
                || !id_str.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(BridgeError::new(
                    BridgeErrorCode::InvalidParams,
                    "Malformed pane ID in MCP resource URI.",
                ));
            }
            let pane_id = id_str
                .parse::<u64>()
                .ok()
                .filter(|&n| n > 0)
                .ok_or_else(|| {
                    BridgeError::new(
                        BridgeErrorCode::InvalidParams,
                        "Invalid pane ID in MCP resource URI.",
                    )
                })?;
            match leaf {
                "output" => Ok(ResourceUri::PaneOutput(pane_id)),
                "last-command" => Ok(ResourceUri::PaneLastCommand(pane_id)),
                _ => Err(BridgeError::new(
                    BridgeErrorCode::InvalidParams,
                    "Unknown MCP pane resource suffix.",
                )),
            }
        }
    }
}

/// Restrict `cfg` to a requested discovery source filter, preserving user opt-in defaults
/// (never enabling a source that is disabled in Settings).
pub fn apply_discovery_source_filter(
    cfg: &mut DiscoveryConfig,
    source: Option<&str>,
) -> Result<(), BridgeError> {
    let Some(raw) = source.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    match raw.to_ascii_lowercase().as_str() {
        "tailscale" => {
            cfg.local_vms = false;
            cfg.aws_ec2 = false;
            cfg.aws_ssm = false;
        }
        "local_vm" | "local_vms" => {
            cfg.tailscale = false;
            cfg.aws_ec2 = false;
            cfg.aws_ssm = false;
        }
        "aws_ec2" => {
            cfg.tailscale = false;
            cfg.local_vms = false;
            cfg.aws_ssm = false;
        }
        "aws_ssm" => {
            cfg.tailscale = false;
            cfg.local_vms = false;
            cfg.aws_ec2 = false;
        }
        "aws" => {
            cfg.tailscale = false;
            cfg.local_vms = false;
        }
        _ => {
            return Err(BridgeError::new(
                BridgeErrorCode::InvalidParams,
                "Unknown discovery source filter; expected tailscale, local_vm, aws_ec2, aws_ssm, or aws.",
            ));
        }
    }
    Ok(())
}

fn clean_ansi_line(raw: &str, max_chars: usize) -> String {
    clean_line(&strip_ansi_and_sanitize(raw), max_chars)
}

fn source_slug(source: HostSource) -> &'static str {
    match source {
        HostSource::Tailscale => "tailscale",
        HostSource::AwsEc2 => "aws_ec2",
        HostSource::AwsSsm => "aws_ssm",
        HostSource::LocalVm => "local_vm",
    }
}

/// Convert a [`DiscoverySnapshot`] into strictly non-secret, sanitized MCP summaries.
///
/// Never includes CLI binary paths, raw CLI arguments, AWS profile names, or secret paths.
pub fn map_discovery_snapshot(snapshot: &DiscoverySnapshot) -> DiscoveredHostsResult {
    let mut hosts = Vec::with_capacity(snapshot.hosts.len().min(MAX_DISCOVERED_HOSTS_RETURNED));
    for h in snapshot.hosts.iter().take(MAX_DISCOVERED_HOSTS_RETURNED) {
        let (port, user, kind) = match &h.connect {
            HostConnect::Ssh { port, user, .. } => (
                Some(*port),
                user.as_deref()
                    .map(|u| clean_ansi_line(u, 128))
                    .filter(|u| !u.is_empty()),
                "ssh",
            ),
            HostConnect::LocalPty { .. } => (None, None, "local_pty"),
        };
        let tags = h
            .tags
            .iter()
            .take(host_discovery::MAX_TAGS_PER_HOST)
            .map(|t| clean_ansi_line(t, 64))
            .filter(|t| !t.is_empty())
            .collect();
        hosts.push(DiscoveredHostSummary {
            source: source_slug(h.source).to_string(),
            name: clean_ansi_line(&h.name, 200),
            address: clean_ansi_line(&h.address, 256),
            port,
            user,
            online: h.online,
            tags,
            kind: kind.to_string(),
        });
    }

    let mut warnings = Vec::new();
    for (src, st) in &snapshot.statuses {
        if warnings.len() >= 32 {
            break;
        }
        match st {
            SourceStatus::Partial(msg) => warnings.push(format!(
                "{}: partial ({})",
                source_slug(*src),
                clean_ansi_line(msg, 200)
            )),
            SourceStatus::Unavailable(msg) => warnings.push(format!(
                "{}: unavailable ({})",
                source_slug(*src),
                clean_ansi_line(msg, 200)
            )),
            SourceStatus::Error(msg) => warnings.push(format!(
                "{}: error ({})",
                source_slug(*src),
                clean_ansi_line(msg, 200)
            )),
            SourceStatus::Ok | SourceStatus::Disabled => {}
        }
    }
    if snapshot.hosts.len() > MAX_DISCOVERED_HOSTS_RETURNED {
        warnings.push(format!(
            "Host list truncated to {MAX_DISCOVERED_HOSTS_RETURNED} entries."
        ));
    }
    for src in &snapshot.cut {
        if warnings.len() >= 32 {
            break;
        }
        warnings.push(format!(
            "{}: listing reached per-source limit",
            source_slug(*src)
        ));
    }

    DiscoveredHostsResult { hosts, warnings }
}

/// Convert a [`PreviewFetch`] into a sanitized [`SftpReadResult`], refusing non-regular files and
/// never dumping raw binary bytes.
pub fn preview_fetch_to_sftp_read(
    clean_path: &str,
    fetch: PreviewFetch,
    max_bytes: usize,
) -> Result<SftpReadResult, BridgeError> {
    match fetch {
        PreviewFetch::NotRegular { file_type, .. } => Err(BridgeError::new(
            BridgeErrorCode::InvalidParams,
            format!(
                "Target path is not a regular file ({}).",
                file_type_label(file_type)
            ),
        )),
        PreviewFetch::Image {
            format, total_size, ..
        } => Ok(SftpReadResult {
            path: clean_path.to_string(),
            text: format!("[binary {} image omitted]", format.label()),
            is_binary: true,
            truncated: false,
            total_size: Some(total_size),
        }),
        PreviewFetch::ImageTooLarge {
            format, total_size, ..
        } => Ok(SftpReadResult {
            path: clean_path.to_string(),
            text: format!("[binary {} image omitted]", format.label()),
            is_binary: true,
            truncated: true,
            total_size,
        }),
        PreviewFetch::Bytes {
            bytes,
            truncated,
            total_size,
            ..
        } => {
            let valid_slice = match std::str::from_utf8(&bytes) {
                Ok(s) => Some(s),
                Err(err) if truncated && err.error_len().is_none() => {
                    // Truncated at `max_bytes` mid-UTF-8 codepoint: keep the valid prefix.
                    std::str::from_utf8(&bytes[..err.valid_up_to()]).ok()
                }
                Err(_) => None,
            };
            let is_binary = match valid_slice {
                None => true,
                Some(s) => bytes.contains(&0) || looks_like_binary_text(s),
            };
            if is_binary {
                return Ok(SftpReadResult {
                    path: clean_path.to_string(),
                    text: String::new(),
                    is_binary: true,
                    truncated,
                    total_size,
                });
            }
            let sanitized = strip_ansi_and_sanitize(valid_slice.unwrap_or_default());
            let (capped, cap_trunc) = cap_utf8_head(&sanitized, max_bytes);
            Ok(SftpReadResult {
                path: clean_path.to_string(),
                text: capped.to_string(),
                is_binary: false,
                truncated: truncated || cap_trunc,
                total_size,
            })
        }
    }
}

fn looks_like_binary_text(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    let mut total = 0usize;
    let mut non_text_ctrl = 0usize;
    for ch in s.chars().take(4096) {
        total += 1;
        if ch.is_control() && !matches!(ch, '\n' | '\r' | '\t' | '\x0c' | '\x1b') {
            non_text_ctrl += 1;
        }
    }
    total > 0 && non_text_ctrl.saturating_mul(20) > total
}

fn file_type_label(ft: FileType) -> &'static str {
    match ft {
        FileType::File => "file",
        FileType::Dir => "dir",
        FileType::Symlink => "symlink",
        FileType::Other => "other",
        FileType::Unknown => "unknown",
    }
}

/// Filter a [`FleetRound`] down to strictly non-Private panes so Private sessions can never
/// influence counts, badge text, majority baseline selection, exit-code clustering, or
/// `<HOST>` normalization tokens.
fn filter_fleet_round_for_mcp(round: &FleetRound) -> Option<FleetRound> {
    let source_was_private = round.panes.iter().any(|p| {
        p.pane_id == round.source_pane && (p.is_private || p.outcome == PaneOutcome::PrivateCleared)
    });
    let panes: Vec<_> = round
        .panes
        .iter()
        .filter(|p| !p.is_private && p.outcome != PaneOutcome::PrivateCleared)
        .cloned()
        .collect();
    if panes.is_empty() {
        return None;
    }
    let baseline_override = round
        .baseline_override
        .filter(|pid| panes.iter().any(|p| p.pane_id == *pid));
    let command_label = if source_was_private {
        String::new()
    } else {
        round.command_label.clone()
    };
    Some(FleetRound {
        id: round.id,
        source_pane: round.source_pane,
        scope: round.scope,
        command_label,
        started_ms: round.started_ms,
        phase: round.phase,
        baseline_override,
        panes,
    })
}

/// Build a sanitized, bounded JSON summary of `AppRuntime::fleet_diff`.
///
/// Re-runs [`analyze_round`] exclusively over non-Private panes so Private sessions never leak
/// through counts, badge text, majority baseline selection, or `<HOST>` normalization tokens.
pub fn build_fleet_diff_result(store: &FleetDiffStore, broadcast_active: bool) -> FleetDiffResult {
    let non_private_rounds = store
        .rounds()
        .iter()
        .filter(|r| filter_fleet_round_for_mcp(r).is_some())
        .count();
    let latest_filtered = store.latest_round().and_then(filter_fleet_round_for_mcp);
    let latest_accepts = latest_filtered.as_ref().is_some_and(|r| r.accepts_marks());
    let active = (broadcast_active && non_private_rounds > 0) || latest_accepts;

    let Some(round) = latest_filtered else {
        return FleetDiffResult {
            active,
            summary: json!({
                "rounds_recorded": non_private_rounds,
                "latest_round": null,
            }),
        };
    };

    let analysis = analyze_round(&round, &store.norm_options);

    let phase = match round.phase {
        RoundPhase::Open => "open",
        RoundPhase::Closing(_) => "closing",
        RoundPhase::Closed => "closed",
    };

    let clusters: Vec<serde_json::Value> = analysis
        .clusters
        .iter()
        .filter_map(|c| {
            let pane_ids: Vec<u64> = c.panes.iter().map(|pid| pid.raw()).collect();
            if pane_ids.is_empty() {
                return None;
            }
            Some(json!({
                "cluster_id": c.id,
                "is_baseline": analysis.baseline_cluster == Some(c.id),
                "exit_code": c.exit_code,
                "pane_count": pane_ids.len(),
                "pane_ids": pane_ids,
            }))
        })
        .take(MAX_FLEET_DIFF_ITEMS)
        .collect();

    let baseline_lines: Option<&[String]> = analysis
        .baseline_pane
        .and_then(|pid| analysis.normalized_by_pane.get(&pid))
        .map(Vec::as_slice);
    let baseline_label = analysis
        .baseline_pane
        .and_then(|pid| round.pane(pid))
        .map(|p| clean_ansi_line(&p.label, 80))
        .unwrap_or_else(|| "baseline".to_string());

    let mut outliers = Vec::new();
    let mut snippet_budget = MAX_FLEET_DIFF_TOTAL_SNIPPET_BYTES;
    for entry in &round.panes {
        if outliers.len() >= MAX_FLEET_DIFF_ITEMS {
            break;
        }
        if matches!(entry.outcome, PaneOutcome::RedactedHidden) {
            continue;
        }
        let kind = match analysis.classification.get(&entry.pane_id).copied() {
            Some(PaneClusterKind::Outlier) => "outlier",
            Some(PaneClusterKind::ExitCodeOutlier) => "exit_code_outlier",
            _ => continue,
        };
        let label = clean_ansi_line(&entry.label, 80);
        let diff_snippet = if snippet_budget > 0
            && let Some(base) = baseline_lines
            && let Some(target) = analysis.normalized_by_pane.get(&entry.pane_id)
        {
            let diff = compute_unified_diff(base, target);
            let raw_diff = format_unified_diff(&baseline_label, &label, &diff);
            let sanitized = strip_ansi_and_sanitize(&raw_diff);
            let cap = MAX_FLEET_DIFF_SNIPPET_BYTES.min(snippet_budget);
            let (snippet, truncated) = cap_utf8_head(&sanitized, cap);
            snippet_budget = snippet_budget.saturating_sub(snippet.len());
            Some(json!({
                "text": snippet,
                "truncated": truncated,
            }))
        } else {
            None
        };
        outliers.push(json!({
            "pane_id": entry.pane_id.raw(),
            "label": label,
            "kind": kind,
            "exit_code": entry.outcome.exit_code(),
            "diff_snippet": diff_snippet,
        }));
    }

    let summary = json!({
        "rounds_recorded": non_private_rounds,
        "latest_round": {
            "round_id": round.id,
            "phase": phase,
            "command_label": clean_ansi_line(&round.command_label, 256),
            "badge_text": clean_ansi_line(&analysis.summary.badge_text, 128),
            "baseline_exit_code": analysis.baseline_exit_code,
            "completed_count": analysis.summary.completed_count,
            "partial_count": analysis.summary.partial_count,
            "comparable_count": analysis.summary.comparable_count,
            "in_progress_count": analysis.summary.in_progress_count,
            "unfinished_count": analysis.summary.unfinished_count,
            "not_compared_count": analysis.summary.not_compared_count,
            "baseline_count": analysis.summary.baseline_count,
            "outlier_count": outliers.len(),
            "is_split": analysis.summary.is_split,
            "has_outliers": !outliers.is_empty(),
            "clusters": clusters,
            "outliers": outliers,
        }
    });

    FleetDiffResult { active, summary }
}

/// Live bridge listener state owned by [`AppRuntime`].
#[derive(Default)]
pub struct BridgeRuntime {
    caps: BridgeCapabilities,
    cap_mask: Arc<AtomicU8>,
    active_discoveries: Arc<AtomicUsize>,
    server: Option<BridgeServer>,
    task: Option<Task<()>>,
}

impl BridgeRuntime {
    pub fn stop(&mut self, reason: &str) {
        // Zero the shared capability mask synchronously BEFORE spawning teardown so any in-flight
        // async worker refuses to emit data immediately.
        self.cap_mask.store(0, Ordering::SeqCst);
        if let Some(server) = self.server.take() {
            let reason = reason.to_string();
            // Teardown broadcasts Revoked, shuts down active client sockets, and joins the accept
            // thread. Run it off the GPUI UI thread so slow/stalled peers never stall rendering.
            // `Listener::drop` verifies file/inode identity before unlinking, so an immediate
            // restart cannot have its handoff file or socket removed by this background teardown.
            let _ = std::thread::Builder::new()
                .name("mcp-bridge-stop".into())
                .spawn(move || {
                    server.broadcast(BridgePush::Revoked { reason });
                    server.disconnect_all();
                    drop(server);
                });
        }
        self.task = None;
        self.caps = BridgeCapabilities::default();
    }
}

impl Drop for BridgeRuntime {
    fn drop(&mut self) {
        self.stop("NekoTerm window closed.");
    }
}

/// Reconcile the live MCP bridge listener with current settings and runtime mode.
pub fn sync_from_runtime(cx: &mut App) {
    let Some((desired, allowed)) = cx.try_global::<AppRuntime>().map(|rt| {
        let ready_real = matches!(
            rt.store_phase,
            StorePhase::Ready {
                temporary: false,
                ..
            }
        );
        let allowed = !cfg!(test) && !rt.non_interactive && !app::is_temporary(cx) && ready_real;
        (bridge_capabilities(&rt.settings), allowed)
    }) else {
        return;
    };

    if !allowed || desired.mode == BridgeMode::Off {
        cx.update_global::<AppRuntime, _>(|rt, _| {
            rt.mcp_bridge.stop("Live MCP bridge disabled in Settings.");
        });
        return;
    }

    let already_running = cx.update_global::<AppRuntime, _>(|rt, _| {
        if let Some(server) = &rt.mcp_bridge.server {
            if rt.mcp_bridge.caps != desired {
                rt.mcp_bridge.caps = desired;
                rt.mcp_bridge
                    .cap_mask
                    .store(desired.to_mask(), Ordering::SeqCst);
                server.broadcast(BridgePush::ToolsChanged {
                    mode: desired.mode,
                    sftp_read: desired.sftp_read,
                    ops_meta: desired.ops_meta,
                    resources: desired.resources,
                });
            }
            true
        } else {
            false
        }
    });
    if already_running {
        return;
    }

    let dir = match nekoterm_store::default_data_dir() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("nekoterm: could not locate data folder for live MCP bridge: {e}");
            return;
        }
    };

    match BridgeServer::start(&dir) {
        Ok((server, mut rx)) => {
            let task = cx.spawn(async move |cx| {
                while let Some(req) = rx.next().await {
                    let ok = cx.update(|cx| handle_incoming_request(req, cx));
                    if ok.is_err() {
                        break;
                    }
                }
            });
            cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.mcp_bridge.caps = desired;
                rt.mcp_bridge
                    .cap_mask
                    .store(desired.to_mask(), Ordering::SeqCst);
                rt.mcp_bridge.server = Some(server);
                rt.mcp_bridge.task = Some(task);
            });
        }
        Err(e) => {
            eprintln!("nekoterm: could not start live MCP bridge: {e}");
        }
    }
}

/// Stop the live MCP bridge immediately (called when quitting the application).
pub fn stop_bridge(cx: &mut App) {
    if cx.try_global::<AppRuntime>().is_some() {
        cx.update_global::<AppRuntime, _>(|rt, _| {
            rt.mcp_bridge.stop("NekoTerm is quitting.");
        });
    }
}

fn collect_live_panes(cx: &App) -> Vec<PaneSummary> {
    let mut panes: Vec<PaneSummary> = Vec::new();
    for (win_id, _handle, weak_root) in window_hub::live_roots(cx) {
        let win_num = window_hub::window_number(win_id, cx);
        if let Some(root) = weak_root.upgrade() {
            panes.extend(root.read(cx).mcp_list_panes(win_num, cx));
        }
    }
    panes
}

fn read_pane_output_across_windows(
    pane_id: u64,
    max_lines: Option<usize>,
    max_bytes: Option<usize>,
    raw_ansi: bool,
    cx: &App,
) -> Result<nekoterm_ipc::mcp_bridge::PaneOutputResult, BridgeError> {
    for (_win_id, _handle, weak_root) in window_hub::live_roots(cx) {
        if let Some(root) = weak_root.upgrade()
            && let Some(res) = root
                .read(cx)
                .mcp_read_pane_output(pane_id, max_lines, max_bytes, raw_ansi, cx)
        {
            return res;
        }
    }
    Err(BridgeError::new(
        BridgeErrorCode::PaneNotFound,
        "Pane not found.",
    ))
}

fn read_last_command_across_windows(
    pane_id: u64,
    max_bytes: Option<usize>,
    raw_ansi: bool,
    cx: &App,
) -> Result<nekoterm_ipc::mcp_bridge::LastCommandResult, BridgeError> {
    for (_win_id, _handle, weak_root) in window_hub::live_roots(cx) {
        if let Some(root) = weak_root.upgrade()
            && let Some(res) = root
                .read(cx)
                .mcp_read_last_command(pane_id, max_bytes, raw_ansi, cx)
        {
            return res;
        }
    }
    Err(BridgeError::new(
        BridgeErrorCode::PaneNotFound,
        "Pane not found.",
    ))
}

fn resolve_sftp_connection(
    pane_id: Option<u64>,
    bookmark_id: Option<&str>,
    cx: &App,
) -> Result<Arc<SshConnection>, BridgeError> {
    if let Some(pid) = pane_id {
        for (_win_id, _handle, weak_root) in window_hub::live_roots(cx) {
            if let Some(root) = weak_root.upgrade()
                && let Some(res) = root.read(cx).mcp_resolve_ssh_connection_by_pane(pid, cx)
            {
                return res;
            }
        }
        return Err(BridgeError::new(
            BridgeErrorCode::PaneNotFound,
            "Pane not found.",
        ));
    }
    if let Some(bm_id) = bookmark_id.map(str::trim).filter(|s| !s.is_empty()) {
        for (_win_id, _handle, weak_root) in window_hub::live_roots(cx) {
            if let Some(root) = weak_root.upgrade()
                && let Some(conn) = root
                    .read(cx)
                    .mcp_resolve_ssh_connection_by_bookmark(bm_id, cx)
            {
                return Ok(conn);
            }
        }
        return Err(BridgeError::new(
            BridgeErrorCode::NotConnected,
            "No active non-Private SSH connection for this bookmark. Read-only mode never opens new SSH connections.",
        ));
    }
    Err(BridgeError::new(
        BridgeErrorCode::InvalidParams,
        "Either 'pane_id' or 'bookmark_id' is required.",
    ))
}

fn validate_sftp_path(path: &str) -> Result<(), BridgeError> {
    if path.is_empty() || path.len() > 4096 || path.contains('\0') {
        return Err(BridgeError::new(
            BridgeErrorCode::InvalidParams,
            "SFTP path must be non-empty, at most 4096 bytes, and contain no NUL bytes.",
        ));
    }
    Ok(())
}

/// SFTP session options for read-only MCP listings. Preserves [`SftpOptions::default`]
/// `max_dir_entries` so OpenSSH ~100-entry `FXP_NAME` batches never fail with `SftpError::Limit`
/// when `max_entries` is smaller than one batch; truncation is enforced per entry in
/// [`append_sftp_batch`].
fn sftp_list_options() -> SftpOptions {
    SftpOptions {
        handshake_timeout: Duration::from_secs(10),
        request_timeout: SFTP_OP_TIMEOUT,
        ..SftpOptions::default()
    }
}

/// Preview options for read-only MCP file previews. Keeps `probe_bytes` at least
/// [`MIN_IMAGE_SNIFF_PROBE_BYTES`] so raster image magic bytes (PNG/JPEG/GIF/WebP/BMP) are
/// reliably sniffed even for very small `max_bytes` requests.
fn sftp_preview_options(max_bytes: usize) -> PreviewReadOptions {
    PreviewReadOptions {
        probe_bytes: PREVIEW_PROBE_BYTES.min(max_bytes.max(MIN_IMAGE_SNIFF_PROBE_BYTES)),
        max_text_bytes: max_bytes,
        max_image_bytes: 0,
        timeout: SFTP_OP_TIMEOUT,
    }
}

/// Append one batch of sanitized [`SftpEntrySummary`] items up to `max_entries` and
/// `max_payload_bytes` (measured by actual serialized JSON byte length). Returns `true` when
/// further entries were truncated.
fn append_sftp_batch(
    entries: &mut Vec<SftpEntrySummary>,
    payload_bytes: &mut usize,
    batch: impl IntoIterator<Item = SftpEntrySummary>,
    max_entries: usize,
    max_payload_bytes: usize,
) -> bool {
    for entry in batch {
        if entries.len() >= max_entries {
            return true;
        }
        let item_bytes = serde_json::to_string(&entry).map_or_else(
            |_| entry.name.len().saturating_mul(6).saturating_add(160),
            |s| s.len().saturating_add(2),
        );
        if payload_bytes.saturating_add(item_bytes) > max_payload_bytes {
            return true;
        }
        *payload_bytes = payload_bytes.saturating_add(item_bytes);
        entries.push(entry);
    }
    false
}

/// Serialize a list resource (`nekoterm://bookmarks` or `nekoterm://panes`) into compact JSON
/// strictly bounded to `max_bytes` (at most [`HARD_READ_MAX_BYTES`]).
fn encode_bounded_resource_list<T: serde::Serialize>(
    items: &[T],
    array_key: &str,
    raw_array_when_untruncated: bool,
    max_bytes: usize,
) -> String {
    let limit = max_bytes.min(HARD_READ_MAX_BYTES);
    if raw_array_when_untruncated
        && let Ok(full) = serde_json::to_string(items)
        && full.len() <= limit
    {
        return full;
    }
    // Compact wrapper: `{"<key>":[...],"truncated":false,"total_count":N}`
    let total_count = items.len();
    let overhead =
        format!(r#"{{"{array_key}":[],"truncated":true,"total_count":{total_count}}}"#).len();
    let budget = limit.saturating_sub(overhead);
    let mut kept = Vec::new();
    let mut used = 0usize;
    let mut truncated = false;
    for item in items {
        let Ok(piece) = serde_json::to_string(item) else {
            continue;
        };
        let extra = if kept.is_empty() {
            piece.len()
        } else {
            piece.len().saturating_add(1)
        };
        if used.saturating_add(extra) > budget {
            truncated = true;
            break;
        }
        used = used.saturating_add(extra);
        kept.push(piece);
    }
    let joined = kept.join(",");
    format!(r#"{{"{array_key}":[{joined}],"truncated":{truncated},"total_count":{total_count}}}"#)
}

fn spawn_sftp_list(
    conn: Arc<SshConnection>,
    path: String,
    max_entries: usize,
    cap_mask: Arc<AtomicU8>,
    incoming: IncomingRequest,
) {
    let rt = match nekoterm_core::ssh::runtime::handle() {
        Ok(h) => h,
        Err(e) => {
            incoming.respond(BridgeResponse::Error(BridgeError::new(
                BridgeErrorCode::InternalError,
                format!(
                    "SSH runtime unavailable: {}",
                    clean_ansi_line(&e.to_string(), 240)
                ),
            )));
            return;
        }
    };
    rt.spawn(async move {
        let resp =
            match tokio::time::timeout(SFTP_OP_TIMEOUT, run_sftp_list(&conn, &path, max_entries))
                .await
            {
                Ok(Ok(res)) => BridgeResponse::SftpList(res),
                Ok(Err(err)) => BridgeResponse::Error(err),
                Err(_) => BridgeResponse::Error(BridgeError::new(
                    BridgeErrorCode::InternalError,
                    "SFTP directory listing timed out after 15 seconds.",
                )),
            };
        incoming.respond(gate_in_flight_response(&cap_mask, CAP_SFTP_READ, resp));
    });
}

async fn run_sftp_list(
    conn: &Arc<SshConnection>,
    path: &str,
    max_entries: usize,
) -> Result<SftpListResult, BridgeError> {
    let opts = sftp_list_options();
    let sftp = SftpClient::open(conn, opts).await.map_err(|e| {
        BridgeError::new(
            BridgeErrorCode::NotConnected,
            format!(
                "Could not open SFTP session: {}",
                clean_ansi_line(&e.to_string(), 240)
            ),
        )
    })?;

    let remote_path = RemotePath::from(path);
    let mut reader = sftp.read_dir(&remote_path).await.map_err(|e| {
        BridgeError::new(
            BridgeErrorCode::InternalError,
            format!(
                "SFTP opendir failed: {}",
                clean_ansi_line(&e.to_string(), 240)
            ),
        )
    })?;

    let mut entries = Vec::new();
    let mut payload_bytes: usize = 0;
    let mut truncated = false;

    loop {
        match reader.next_batch().await {
            Ok(Some(batch)) => {
                let mapped = batch.into_iter().map(|item| SftpEntrySummary {
                    name: clean_ansi_line(item.name.display().as_str(), 512),
                    file_type: file_type_label(item.file_type()).to_string(),
                    size: item.attrs.size,
                    mtime: item.attrs.mtime,
                    permissions: item
                        .attrs
                        .permissions
                        .map(|m| format!("{:04o}", mask_permission_bits(m))),
                });
                if append_sftp_batch(
                    &mut entries,
                    &mut payload_bytes,
                    mapped,
                    max_entries,
                    MAX_SFTP_LIST_PAYLOAD_BYTES,
                ) {
                    truncated = true;
                    break;
                }
            }
            Ok(None) => break,
            Err(e) => {
                reader.close().await;
                return Err(BridgeError::new(
                    BridgeErrorCode::InternalError,
                    format!(
                        "SFTP readdir failed: {}",
                        clean_ansi_line(&e.to_string(), 240)
                    ),
                ));
            }
        }
    }
    reader.close().await;

    Ok(SftpListResult {
        path: clean_ansi_line(path, 4096),
        entries,
        truncated,
    })
}

fn spawn_sftp_read_file(
    conn: Arc<SshConnection>,
    path: String,
    max_bytes: usize,
    cap_mask: Arc<AtomicU8>,
    incoming: IncomingRequest,
) {
    let rt = match nekoterm_core::ssh::runtime::handle() {
        Ok(h) => h,
        Err(e) => {
            incoming.respond(BridgeResponse::Error(BridgeError::new(
                BridgeErrorCode::InternalError,
                format!(
                    "SSH runtime unavailable: {}",
                    clean_ansi_line(&e.to_string(), 240)
                ),
            )));
            return;
        }
    };
    rt.spawn(async move {
        let resp = match tokio::time::timeout(
            SFTP_OP_TIMEOUT,
            run_sftp_read_file(&conn, &path, max_bytes),
        )
        .await
        {
            Ok(Ok(res)) => BridgeResponse::SftpRead(res),
            Ok(Err(err)) => BridgeResponse::Error(err),
            Err(_) => BridgeResponse::Error(BridgeError::new(
                BridgeErrorCode::InternalError,
                "SFTP file read timed out after 15 seconds.",
            )),
        };
        incoming.respond(gate_in_flight_response(&cap_mask, CAP_SFTP_READ, resp));
    });
}

async fn run_sftp_read_file(
    conn: &Arc<SshConnection>,
    path: &str,
    max_bytes: usize,
) -> Result<SftpReadResult, BridgeError> {
    let sftp_opts = sftp_list_options();
    let sftp = SftpClient::open(conn, sftp_opts).await.map_err(|e| {
        BridgeError::new(
            BridgeErrorCode::NotConnected,
            format!(
                "Could not open SFTP session: {}",
                clean_ansi_line(&e.to_string(), 240)
            ),
        )
    })?;

    let remote_path = RemotePath::from(path);
    let preview_opts = sftp_preview_options(max_bytes);
    let fetch = read_preview(&sftp, &remote_path, preview_opts)
        .await
        .map_err(|e| {
            BridgeError::new(
                BridgeErrorCode::InternalError,
                format!("SFTP read failed: {}", clean_ansi_line(&e.to_string(), 240)),
            )
        })?;
    let clean_path = clean_ansi_line(path, 4096);
    preview_fetch_to_sftp_read(&clean_path, fetch, max_bytes)
}

fn spawn_host_discovery(
    cfg: DiscoveryConfig,
    permit: DiscoveryPermit,
    cap_mask: Arc<AtomicU8>,
    incoming: IncomingRequest,
) {
    let req_slot = Arc::new(std::sync::Mutex::new(Some(incoming)));
    let req_for_thread = req_slot.clone();
    let spawn_res = std::thread::Builder::new()
        .name("mcp-bridge-discover".into())
        .stack_size(nekoterm_core::IO_THREAD_STACK)
        .spawn(move || {
            let (tx, rx) = mpsc::sync_channel(1);
            let worker_res = std::thread::Builder::new()
                .name("mcp-bridge-discover-w".into())
                .stack_size(nekoterm_core::IO_THREAD_STACK)
                .spawn(move || {
                    // Keep `_permit` on the actual CLI worker so a timed-out subprocess continues
                    // counting against `MAX_CONCURRENT_DISCOVERIES` until it exits.
                    let _permit = permit;
                    let snapshot = host_discovery::discover_all(&cfg);
                    let _ = tx.send(snapshot);
                });
            let resp = match worker_res {
                Err(_) => BridgeResponse::Error(BridgeError::new(
                    BridgeErrorCode::InternalError,
                    "Could not start host discovery worker thread.",
                )),
                Ok(_) => match rx.recv_timeout(DISCOVERY_OP_TIMEOUT) {
                    Ok(snapshot) => {
                        BridgeResponse::DiscoveredHosts(map_discovery_snapshot(&snapshot))
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        BridgeResponse::Error(BridgeError::new(
                            BridgeErrorCode::InternalError,
                            "Host discovery timed out.",
                        ))
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        BridgeResponse::Error(BridgeError::new(
                            BridgeErrorCode::InternalError,
                            "Host discovery worker terminated unexpectedly.",
                        ))
                    }
                },
            };
            if let Some(req) = req_for_thread
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                req.respond(gate_in_flight_response(&cap_mask, CAP_OPS_META, resp));
            }
        });
    if spawn_res.is_err()
        && let Some(req) = req_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    {
        req.respond(BridgeResponse::Error(BridgeError::new(
            BridgeErrorCode::InternalError,
            "Could not start host discovery thread.",
        )));
    }
}

fn spawn_bookmarks_resource(
    store: nekoterm_store::Store,
    uri: String,
    cap_mask: Arc<AtomicU8>,
    incoming: IncomingRequest,
) {
    let req_slot = Arc::new(std::sync::Mutex::new(Some(incoming)));
    let req_for_thread = req_slot.clone();
    let spawn_res = std::thread::Builder::new()
        .name("mcp-bridge-bookmarks".into())
        .stack_size(nekoterm_core::IO_THREAD_STACK)
        .spawn(move || {
            let ds = crate::mcp_server::StoreDataSource::new(store);
            let resp = match ds.list_bookmarks() {
                Ok(list) => {
                    let text =
                        encode_bounded_resource_list(&list, "bookmarks", true, HARD_READ_MAX_BYTES);
                    BridgeResponse::ResourceRead(ResourceReadResult {
                        uri,
                        mime_type: "application/json".into(),
                        text,
                    })
                }
                Err(e) => BridgeResponse::Error(BridgeError::new(
                    BridgeErrorCode::InternalError,
                    clean_ansi_line(&e, 240),
                )),
            };
            if let Some(req) = req_for_thread
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                req.respond(gate_in_flight_response(&cap_mask, CAP_RESOURCES, resp));
            }
        });
    if spawn_res.is_err()
        && let Some(req) = req_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    {
        req.respond(BridgeResponse::Error(BridgeError::new(
            BridgeErrorCode::InternalError,
            "Could not start bookmarks resource thread.",
        )));
    }
}

fn handle_incoming_request(incoming: IncomingRequest, cx: &mut App) {
    let (caps, cap_mask, active_discoveries) = cx.try_global::<AppRuntime>().map_or_else(
        || {
            (
                BridgeCapabilities::default(),
                Arc::new(AtomicU8::new(0)),
                Arc::new(AtomicUsize::new(0)),
            )
        },
        |rt| {
            (
                bridge_capabilities(&rt.settings),
                rt.mcp_bridge.cap_mask.clone(),
                rt.mcp_bridge.active_discoveries.clone(),
            )
        },
    );
    if let Err(err) = preflight_request(caps.mode, window_hub::is_quitting(cx)) {
        incoming.respond(BridgeResponse::Error(err));
        return;
    }

    match incoming.request.clone() {
        BridgeRequest::GetStatus => {
            incoming.respond(BridgeResponse::Status(caps.status()));
        }
        BridgeRequest::ListPanes => {
            incoming.respond(BridgeResponse::Panes {
                panes: collect_live_panes(cx),
            });
        }
        BridgeRequest::ReadPaneOutput {
            pane_id,
            max_lines,
            max_bytes,
            raw_ansi,
        } => {
            let resp = match read_pane_output_across_windows(
                pane_id, max_lines, max_bytes, raw_ansi, cx,
            ) {
                Ok(out) => BridgeResponse::PaneOutput(out),
                Err(err) => BridgeResponse::Error(err),
            };
            incoming.respond(resp);
        }
        BridgeRequest::ReadLastCommand {
            pane_id,
            max_bytes,
            raw_ansi,
        } => {
            let resp = match read_last_command_across_windows(pane_id, max_bytes, raw_ansi, cx) {
                Ok(out) => BridgeResponse::LastCommand(out),
                Err(err) => BridgeResponse::Error(err),
            };
            incoming.respond(resp);
        }
        BridgeRequest::SftpList {
            pane_id,
            bookmark_id,
            path,
            max_entries,
        } => {
            if !caps.sftp_read {
                incoming.respond(BridgeResponse::Error(BridgeError::new(
                    BridgeErrorCode::CapabilityDisabled,
                    "SFTP read-only access is disabled in Settings.",
                )));
                return;
            }
            if let Err(err) = validate_sftp_path(&path) {
                incoming.respond(BridgeResponse::Error(err));
                return;
            }
            let conn = match resolve_sftp_connection(pane_id, bookmark_id.as_deref(), cx) {
                Ok(c) => c,
                Err(err) => {
                    incoming.respond(BridgeResponse::Error(err));
                    return;
                }
            };
            spawn_sftp_list(
                conn,
                path,
                clamp_sftp_max_entries(max_entries),
                cap_mask,
                incoming,
            );
        }
        BridgeRequest::SftpReadFile {
            pane_id,
            bookmark_id,
            path,
            max_bytes,
        } => {
            if !caps.sftp_read {
                incoming.respond(BridgeResponse::Error(BridgeError::new(
                    BridgeErrorCode::CapabilityDisabled,
                    "SFTP read-only access is disabled in Settings.",
                )));
                return;
            }
            if let Err(err) = validate_sftp_path(&path) {
                incoming.respond(BridgeResponse::Error(err));
                return;
            }
            let conn = match resolve_sftp_connection(pane_id, bookmark_id.as_deref(), cx) {
                Ok(c) => c,
                Err(err) => {
                    incoming.respond(BridgeResponse::Error(err));
                    return;
                }
            };
            spawn_sftp_read_file(
                conn,
                path,
                clamp_sftp_max_bytes(max_bytes),
                cap_mask,
                incoming,
            );
        }
        BridgeRequest::ListDiscoveredHosts { source } => {
            if !caps.ops_meta {
                incoming.respond(BridgeResponse::Error(BridgeError::new(
                    BridgeErrorCode::CapabilityDisabled,
                    "Live ops metadata is disabled in Settings.",
                )));
                return;
            }
            let mut cfg = cx
                .try_global::<AppRuntime>()
                .map(|rt| crate::host_discovery_ui::config_from_settings(&rt.settings))
                .unwrap_or_default();
            if let Err(err) = apply_discovery_source_filter(&mut cfg, source.as_deref()) {
                incoming.respond(BridgeResponse::Error(err));
                return;
            }
            let Some(permit) =
                DiscoveryPermit::try_acquire(&active_discoveries, MAX_CONCURRENT_DISCOVERIES)
            else {
                incoming.respond(BridgeResponse::Error(BridgeError::new(
                    BridgeErrorCode::Busy,
                    "Too many concurrent host discovery requests in progress.",
                )));
                return;
            };
            spawn_host_discovery(cfg, permit, cap_mask, incoming);
        }
        BridgeRequest::ListTunnels => {
            if !caps.ops_meta {
                incoming.respond(BridgeResponse::Error(BridgeError::new(
                    BridgeErrorCode::CapabilityDisabled,
                    "Live ops metadata is disabled in Settings.",
                )));
                return;
            }
            let mut tunnels: Vec<TunnelSummary> = Vec::new();
            let mut seen_forwards = HashSet::new();
            for (_win_id, _handle, weak_root) in window_hub::live_roots(cx) {
                if tunnels.len() >= MAX_TUNNELS_RETURNED {
                    break;
                }
                if let Some(root) = weak_root.upgrade() {
                    let remaining = MAX_TUNNELS_RETURNED.saturating_sub(tunnels.len());
                    tunnels.extend(
                        root.read(cx)
                            .mcp_list_tunnels(&mut seen_forwards, cx)
                            .into_iter()
                            .take(remaining),
                    );
                }
            }
            incoming.respond(BridgeResponse::Tunnels(TunnelsResult { tunnels }));
        }
        BridgeRequest::GetFleetDiff => {
            if !caps.ops_meta {
                incoming.respond(BridgeResponse::Error(BridgeError::new(
                    BridgeErrorCode::CapabilityDisabled,
                    "Live ops metadata is disabled in Settings.",
                )));
                return;
            }
            let result = cx
                .try_global::<AppRuntime>()
                .map(|rt| build_fleet_diff_result(&rt.fleet_diff, rt.broadcast.current().is_on()))
                .unwrap_or_else(|| FleetDiffResult {
                    active: false,
                    summary: json!({ "rounds_recorded": 0, "latest_round": null }),
                });
            incoming.respond(BridgeResponse::FleetDiff(result));
        }
        BridgeRequest::ListResources => {
            if !caps.resources {
                incoming.respond(BridgeResponse::Error(BridgeError::new(
                    BridgeErrorCode::CapabilityDisabled,
                    "MCP Resources are disabled in Settings.",
                )));
                return;
            }
            let mut resources = vec![
                McpResourceInfo {
                    uri: "nekoterm://bookmarks".into(),
                    name: "Saved Bookmarks".into(),
                    description: Some(
                        "Saved connection bookmarks (read-only metadata; secrets omitted).".into(),
                    ),
                    mime_type: Some("application/json".into()),
                },
                McpResourceInfo {
                    uri: "nekoterm://panes".into(),
                    name: "Open Panes".into(),
                    description: Some(
                        "Open non-Private terminal panes across running NekoTerm windows.".into(),
                    ),
                    mime_type: Some("application/json".into()),
                },
            ];
            for pane in collect_live_panes(cx).into_iter().take(MAX_RESOURCE_PANES) {
                let title = clean_ansi_line(&pane.tab_title, 100);
                resources.push(McpResourceInfo {
                    uri: format!("nekoterm://panes/{}/output", pane.pane_id),
                    name: format!("Pane {} Output ({title})", pane.pane_id),
                    description: Some(
                        "Bounded recent output for this non-Private terminal pane.".into(),
                    ),
                    mime_type: Some("text/plain".into()),
                });
                resources.push(McpResourceInfo {
                    uri: format!("nekoterm://panes/{}/last-command", pane.pane_id),
                    name: format!("Pane {} Last Command ({title})", pane.pane_id),
                    description: Some(
                        "Last finished OSC 133 command output and exit code for this non-Private pane."
                            .into(),
                    ),
                    mime_type: Some("application/json".into()),
                });
            }
            incoming.respond(BridgeResponse::ResourcesList(ResourcesListResult {
                resources,
            }));
        }
        BridgeRequest::ReadResource { uri } => {
            if !caps.resources {
                incoming.respond(BridgeResponse::Error(BridgeError::new(
                    BridgeErrorCode::CapabilityDisabled,
                    "MCP Resources are disabled in Settings.",
                )));
                return;
            }
            let parsed = match parse_resource_uri(&uri) {
                Ok(p) => p,
                Err(err) => {
                    incoming.respond(BridgeResponse::Error(err));
                    return;
                }
            };
            match parsed {
                ResourceUri::Bookmarks => {
                    let Some(store) = cx
                        .try_global::<crate::app::Services>()
                        .map(|svc| svc.store().clone())
                    else {
                        incoming.respond(BridgeResponse::Error(BridgeError::new(
                            BridgeErrorCode::NotConnected,
                            "Bookmark store is not ready.",
                        )));
                        return;
                    };
                    spawn_bookmarks_resource(store, uri, cap_mask, incoming);
                }
                ResourceUri::Panes => {
                    let panes = collect_live_panes(cx);
                    let text =
                        encode_bounded_resource_list(&panes, "panes", false, HARD_READ_MAX_BYTES);
                    incoming.respond(BridgeResponse::ResourceRead(ResourceReadResult {
                        uri,
                        mime_type: "application/json".into(),
                        text,
                    }));
                }
                ResourceUri::PaneOutput(pane_id) => {
                    let resp = match read_pane_output_across_windows(pane_id, None, None, false, cx)
                    {
                        Ok(out) => BridgeResponse::ResourceRead(ResourceReadResult {
                            uri,
                            mime_type: "text/plain".into(),
                            text: out.text,
                        }),
                        Err(err) => BridgeResponse::Error(err),
                    };
                    incoming.respond(resp);
                }
                ResourceUri::PaneLastCommand(pane_id) => {
                    let resp = match read_last_command_across_windows(pane_id, None, false, cx) {
                        Ok(out) => match serde_json::to_string_pretty(&out) {
                            Ok(text) => BridgeResponse::ResourceRead(ResourceReadResult {
                                uri,
                                mime_type: "application/json".into(),
                                text,
                            }),
                            Err(e) => BridgeResponse::Error(BridgeError::new(
                                BridgeErrorCode::InternalError,
                                e.to_string(),
                            )),
                        },
                        Err(err) => BridgeResponse::Error(err),
                    };
                    incoming.respond(resp);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::broadcast::Scope;
    use crate::ui::fleet_diff::{CaptureMode, FleetMarkEvent, PaneInit};
    use crate::ui::panes::PaneId;
    use nekoterm_core::host_discovery::{DiscoveredHost, HostPlatform};
    use nekoterm_core::ssh::sftp::preview::RasterImageFormat;

    #[test]
    fn bridge_mode_and_optional_capabilities_default_off_and_gate_on_mode() {
        let mut s = AppSettings::default();
        assert_eq!(bridge_mode(&s), BridgeMode::Off);
        assert!(!bridge_sftp_read(&s));
        assert!(!bridge_ops_meta(&s));
        assert!(!bridge_resources(&s));
        assert_eq!(bridge_capabilities(&s), BridgeCapabilities::default());

        // Enabling sub-flags while mode is Off leaves effective capabilities disabled.
        crate::host_discovery_ui::set_bool_key(&mut s, MCP_BRIDGE_SFTP_READ_KEY, false, true);
        crate::host_discovery_ui::set_bool_key(&mut s, MCP_BRIDGE_OPS_META_KEY, false, true);
        crate::host_discovery_ui::set_bool_key(&mut s, MCP_BRIDGE_RESOURCES_KEY, false, true);
        assert!(bridge_sftp_read(&s));
        assert_eq!(bridge_capabilities(&s), BridgeCapabilities::default());

        // Enabling Read mode activates the selected optional capabilities.
        s.extra.insert(MCP_BRIDGE_MODE_KEY.into(), "read".into());
        let caps = bridge_capabilities(&s);
        assert_eq!(caps.mode, BridgeMode::Read);
        assert!(caps.sftp_read);
        assert!(caps.ops_meta);
        assert!(caps.resources);
        let st = caps.status();
        assert!(st.live_connected);
        assert!(st.sftp_read);
        assert!(st.ops_meta);
        assert!(st.resources);
        assert_eq!(
            st.capabilities,
            vec![
                "offline_metadata",
                "live_read",
                "sftp_read",
                "ops_meta",
                "resources"
            ]
        );

        // Turning off a boolean removes the extra key (default == absent).
        crate::host_discovery_ui::set_bool_key(&mut s, MCP_BRIDGE_OPS_META_KEY, false, false);
        assert!(!s.extra.contains_key(MCP_BRIDGE_OPS_META_KEY));
        assert!(!bridge_capabilities(&s).ops_meta);

        // Unrecognized modes map to Off.
        s.extra.insert(MCP_BRIDGE_MODE_KEY.into(), "act".into());
        assert_eq!(bridge_mode(&s), BridgeMode::Off);
    }

    #[test]
    fn read_and_sftp_bounds_are_clamped_to_hard_limits() {
        assert_eq!(clamp_max_lines(None), DEFAULT_READ_MAX_LINES);
        assert_eq!(clamp_max_lines(Some(0)), 1);
        assert_eq!(clamp_max_lines(Some(999_999)), HARD_READ_MAX_LINES);
        assert_eq!(clamp_max_bytes(None), DEFAULT_READ_MAX_BYTES);
        assert_eq!(clamp_max_bytes(Some(0)), 1);
        assert_eq!(clamp_max_bytes(Some(10_000_000)), HARD_READ_MAX_BYTES);
        assert_eq!(clamp_sftp_max_entries(None), DEFAULT_SFTP_LIST_MAX_ENTRIES);
        assert_eq!(clamp_sftp_max_entries(Some(0)), 1);
        assert_eq!(
            clamp_sftp_max_entries(Some(999_999)),
            HARD_SFTP_LIST_MAX_ENTRIES
        );
        assert_eq!(clamp_sftp_max_bytes(None), DEFAULT_SFTP_READ_MAX_BYTES);
        assert_eq!(clamp_sftp_max_bytes(Some(0)), 1);
        assert_eq!(
            clamp_sftp_max_bytes(Some(10_000_000)),
            HARD_SFTP_READ_MAX_BYTES
        );
    }

    #[test]
    fn resource_uri_parser_accepts_valid_uris_and_rejects_malformed_or_unknown() {
        assert_eq!(
            parse_resource_uri("nekoterm://bookmarks").unwrap(),
            ResourceUri::Bookmarks
        );
        assert_eq!(
            parse_resource_uri("nekoterm://panes").unwrap(),
            ResourceUri::Panes
        );
        assert_eq!(
            parse_resource_uri("nekoterm://panes/42/output").unwrap(),
            ResourceUri::PaneOutput(42)
        );
        assert_eq!(
            parse_resource_uri("nekoterm://panes/42/last-command").unwrap(),
            ResourceUri::PaneLastCommand(42)
        );

        for bad in [
            "",
            "file:///etc/passwd",
            "nekoterm://secrets",
            "nekoterm://panes/0/output",
            "nekoterm://panes/01/output",
            "nekoterm://panes/007/last-command",
            "nekoterm://panes/+1/output",
            "nekoterm://panes/abc/output",
            "nekoterm://panes/42/unknown",
            "nekoterm://panes/42/output/extra",
            "nekoterm://panes/42",
        ] {
            let err = parse_resource_uri(bad).unwrap_err();
            assert_eq!(err.code, BridgeErrorCode::InvalidParams, "{bad}");
        }
    }

    #[test]
    fn preview_fetch_conversion_handles_text_utf8_truncation_binary_images_and_non_regular() {
        // Non-regular refused cleanly.
        let dir_err = preview_fetch_to_sftp_read(
            "/etc",
            PreviewFetch::NotRegular {
                file_type: FileType::Dir,
                is_symlink: false,
            },
            1024,
        )
        .unwrap_err();
        assert_eq!(dir_err.code, BridgeErrorCode::InvalidParams);

        // Raster image reported as binary without raw bytes.
        let img = preview_fetch_to_sftp_read(
            "/tmp/a.png",
            PreviewFetch::ImageTooLarge {
                format: RasterImageFormat::Png,
                total_size: Some(4096),
                limit: 0,
                is_symlink: false,
            },
            1024,
        )
        .unwrap();
        assert!(img.is_binary);
        assert!(img.text.contains("PNG"));
        assert_eq!(img.total_size, Some(4096));

        // Binary payload containing NUL reports is_binary with empty text.
        let bin = preview_fetch_to_sftp_read(
            "/bin/ls",
            PreviewFetch::Bytes {
                bytes: b"\x7fELF\x00\x01\x02".to_vec(),
                truncated: false,
                total_size: Some(7),
                stat_size: Some(7),
                mtime: None,
                is_symlink: false,
            },
            1024,
        )
        .unwrap();
        assert!(bin.is_binary);
        assert!(bin.text.is_empty());

        // Truncated mid-UTF-8 emoji still decodes the valid prefix and strips ANSI/BiDi.
        let mut bytes = "\x1b[31mhi\x1b[0m\u{202E}🐱".as_bytes().to_vec();
        bytes.pop(); // cut inside the 4-byte emoji
        let txt = preview_fetch_to_sftp_read(
            "/tmp/log.txt",
            PreviewFetch::Bytes {
                bytes,
                truncated: true,
                total_size: Some(99),
                stat_size: Some(99),
                mtime: None,
                is_symlink: false,
            },
            1024,
        )
        .unwrap();
        assert!(!txt.is_binary);
        assert!(txt.truncated);
        assert_eq!(txt.text, "hi");
    }

    #[test]
    fn discovery_source_filter_and_mapping_omit_secrets_and_validate_sources() {
        let mut cfg = DiscoveryConfig {
            tailscale: true,
            local_vms: true,
            aws_ec2: false,
            aws_ssm: true,
            aws_profile: Some("secret-profile".into()),
            aws_region: Some("us-east-1".into()),
        };
        apply_discovery_source_filter(&mut cfg, Some("aws")).unwrap();
        assert!(!cfg.tailscale);
        assert!(!cfg.local_vms);
        assert!(!cfg.aws_ec2, "filter must never enable an opted-out source");
        assert!(cfg.aws_ssm);

        let err = apply_discovery_source_filter(&mut cfg, Some("invalid")).unwrap_err();
        assert_eq!(err.code, BridgeErrorCode::InvalidParams);

        let snap = DiscoverySnapshot {
            statuses: vec![
                (HostSource::Tailscale, SourceStatus::Ok),
                (
                    HostSource::LocalVm,
                    SourceStatus::Partial("multipass\x1b[31m missing".into()),
                ),
            ],
            hosts: vec![
                DiscoveredHost {
                    source: HostSource::Tailscale,
                    id: "ts-1".into(),
                    name: "web\u{202E}-01".into(),
                    address: "100.64.0.10".into(),
                    detail: "linux".into(),
                    tags: vec!["tag:prod".into()],
                    online: true,
                    platform: HostPlatform::Unix,
                    connect: HostConnect::Ssh {
                        host: "100.64.0.10".into(),
                        port: 2222,
                        user: Some("ops".into()),
                    },
                },
                DiscoveredHost {
                    source: HostSource::LocalVm,
                    id: "wsl-1".into(),
                    name: "Ubuntu".into(),
                    address: "wsl".into(),
                    detail: "running".into(),
                    tags: vec![],
                    online: true,
                    platform: HostPlatform::Unix,
                    connect: HostConnect::LocalPty {
                        program: "/secret/local/path/wsl.exe".into(),
                        args: vec!["--secret-arg".into()],
                    },
                },
            ],
            cut: vec![],
            aws: None,
        };
        let mapped = map_discovery_snapshot(&snap);
        assert_eq!(mapped.hosts.len(), 2);
        assert_eq!(mapped.hosts[0].name, "web-01");
        assert_eq!(mapped.hosts[0].port, Some(2222));
        assert_eq!(mapped.hosts[0].kind, "ssh");
        assert_eq!(mapped.hosts[1].kind, "local_pty");
        let json = serde_json::to_string(&mapped).unwrap();
        assert!(!json.contains("secret-arg"));
        assert!(!json.contains("/secret/local/path"));
        assert_eq!(mapped.warnings.len(), 1);
        assert!(!mapped.warnings[0].contains('\x1b'));
    }

    #[test]
    fn fleet_diff_summary_omits_private_panes_and_bounds_diff_snippets() {
        use crate::ui::fleet_diff::NormOptions;

        let mut store = FleetDiffStore::new();
        let empty = build_fleet_diff_result(&store, false);
        assert!(!empty.active);
        assert_eq!(empty.summary["rounds_recorded"], 0);
        assert!(empty.summary["latest_round"].is_null());

        let mk_init = |pane_id, label: &str, host_token: Option<&str>, is_private| PaneInit {
            pane_id,
            label: label.into(),
            host_token: host_token.map(str::to_string),
            env_badge: None,
            is_private,
            session_token: 1,
            mode: CaptureMode::ExactSeq { target_seq: 1 },
            target_orphan_seq: 1,
            has_integration: true,
            hidden_at_submit: false,
        };

        // (a) 2 public + 1 private pane -> counts, badge_text, and outputs reflect ONLY 2 public panes;
        // (d) private pane's host_token must NOT rewrite matching text in public pane output to <HOST>.
        store.set_norm_options(NormOptions {
            ignore_whitespace: true,
            ignore_timestamps: false,
            ignore_hosts_ips: true,
        });
        let p1 = PaneId::alloc();
        let p2 = PaneId::alloc();
        let p_priv = PaneId::alloc();
        store.open_round(
            p1,
            Scope::Tab,
            "uname -a",
            1000,
            vec![
                mk_init(p1, "web-1", Some("web-1.example.invalid"), false),
                mk_init(p2, "web-2", Some("web-2.example.invalid"), false),
                mk_init(p_priv, "secret-host", Some("secret-vault-host"), true),
            ],
        );
        for (pid, out) in [
            (p1, "Linux 6.1\n"),
            (p2, "Linux 6.6 secret-vault-host\n"),
            (p_priv, "TOP-SECRET-OUTPUT\n"),
        ] {
            store.apply_mark(
                pid,
                1,
                FleetMarkEvent::CommandFinished {
                    command_seq: 1,
                    exit_code: Some(0),
                    duration_ms: Some(10),
                    output: Some(out.into()),
                    truncated: false,
                    hidden: false,
                },
            );
        }

        let res = build_fleet_diff_result(&store, true);
        assert!(res.active);
        let serialized = serde_json::to_string(&res).unwrap();
        assert!(!serialized.contains("TOP-SECRET-OUTPUT"));
        assert!(!serialized.contains("secret-host"));
        assert_eq!(res.summary["rounds_recorded"], 1);
        assert_eq!(res.summary["latest_round"]["command_label"], "uname -a");
        assert_eq!(res.summary["latest_round"]["completed_count"], 2);
        assert_eq!(res.summary["latest_round"]["comparable_count"], 2);
        assert_eq!(res.summary["latest_round"]["outlier_count"], 1);
        let badge = res.summary["latest_round"]["badge_text"].as_str().unwrap();
        assert!(
            !badge.contains("3"),
            "badge_text must reflect only the 2 non-Private panes, got: {badge}"
        );
        // Public pane output mentioning the private host token was NOT rewritten to `<HOST>`.
        let diff_txt = res.summary["latest_round"]["outliers"][0]["diff_snippet"]["text"]
            .as_str()
            .unwrap();
        assert!(
            diff_txt.contains("secret-vault-host") && !diff_txt.contains("<HOST>"),
            "private host_token must not normalize public output: {diff_txt}"
        );

        // (b) 2 private panes (exit 7) + 1 public pane (exit 0) -> public pane is baseline!
        let mut store2 = FleetDiffStore::new();
        let pub_only = PaneId::alloc();
        let priv_a = PaneId::alloc();
        let priv_b = PaneId::alloc();
        store2.open_round(
            priv_a,
            Scope::Tab,
            "secret-cmd",
            2000,
            vec![
                mk_init(priv_a, "priv-a", None, true),
                mk_init(priv_b, "priv-b", None, true),
                mk_init(pub_only, "pub-1", None, false),
            ],
        );
        for (pid, code, out) in [
            (priv_a, 7, "priv-out\n"),
            (priv_b, 7, "priv-out\n"),
            (pub_only, 0, "pub-out\n"),
        ] {
            store2.apply_mark(
                pid,
                1,
                FleetMarkEvent::CommandFinished {
                    command_seq: 1,
                    exit_code: Some(code),
                    duration_ms: Some(5),
                    output: Some(out.into()),
                    truncated: false,
                    hidden: false,
                },
            );
        }
        let res2 = build_fleet_diff_result(&store2, true);
        assert_eq!(res2.summary["latest_round"]["completed_count"], 1);
        assert_eq!(res2.summary["latest_round"]["baseline_count"], 1);
        assert_eq!(res2.summary["latest_round"]["outlier_count"], 0);
        assert_eq!(res2.summary["latest_round"]["baseline_exit_code"], 0);
        assert_eq!(res2.summary["latest_round"]["command_label"], "");

        // (c) Private-only round -> latest_round is null, rounds_recorded == 0, active == false.
        let mut store3 = FleetDiffStore::new();
        let only_priv = PaneId::alloc();
        store3.open_round(
            only_priv,
            Scope::Tab,
            "priv-only",
            3000,
            vec![mk_init(only_priv, "priv-only", None, true)],
        );
        let res3 = build_fleet_diff_result(&store3, true);
        assert!(!res3.active);
        assert_eq!(res3.summary["rounds_recorded"], 0);
        assert!(res3.summary["latest_round"].is_null());
    }

    #[test]
    fn in_flight_capability_gate_refuses_when_module_or_bridge_disabled_mid_flight() {
        let caps = BridgeCapabilities {
            mode: BridgeMode::Read,
            sftp_read: true,
            ops_meta: true,
            resources: true,
        };
        let mask = AtomicU8::new(caps.to_mask());
        let data = BridgeResponse::SftpRead(SftpReadResult {
            path: "/etc/hosts".into(),
            text: "ok".into(),
            is_binary: false,
            truncated: false,
            total_size: Some(2),
        });

        // While enabled, data passes through.
        assert!(matches!(
            gate_in_flight_response(&mask, CAP_SFTP_READ, data.clone()),
            BridgeResponse::SftpRead(_)
        ));

        // Disabling only sftp_read mid-flight substitutes CapabilityDisabled.
        mask.store(
            BridgeCapabilities {
                sftp_read: false,
                ..caps
            }
            .to_mask(),
            Ordering::SeqCst,
        );
        match gate_in_flight_response(&mask, CAP_SFTP_READ, data.clone()) {
            BridgeResponse::Error(err) => assert_eq!(err.code, BridgeErrorCode::CapabilityDisabled),
            other => panic!("expected CapabilityDisabled, got {other:?}"),
        }

        // Disabling the whole bridge (CAP_LIVE cleared) substitutes BridgeDisabled.
        mask.store(0, Ordering::SeqCst);
        match gate_in_flight_response(&mask, CAP_SFTP_READ, data) {
            BridgeResponse::Error(err) => assert_eq!(err.code, BridgeErrorCode::BridgeDisabled),
            other => panic!("expected BridgeDisabled, got {other:?}"),
        }
    }

    #[test]
    fn sftp_list_options_and_batch_truncation_never_fail_on_large_batches() {
        // Default max_dir_entries is preserved (not shrunk to max_entries + 1).
        assert!(sftp_list_options().max_dir_entries >= SftpOptions::default().max_dir_entries);

        // A 150-entry batch with max_entries = 10 cleanly yields 10 entries + truncated = true.
        let batch: Vec<SftpEntrySummary> = (0..150)
            .map(|i| SftpEntrySummary {
                name: format!("file-{i:03}.txt"),
                file_type: "file".into(),
                size: Some(i as u64),
                mtime: Some(1_700_000_000),
                permissions: Some("0644".into()),
            })
            .collect();
        let mut entries = Vec::new();
        let mut payload_bytes = 0usize;
        let truncated = append_sftp_batch(
            &mut entries,
            &mut payload_bytes,
            batch,
            10,
            MAX_SFTP_LIST_PAYLOAD_BYTES,
        );
        assert!(truncated);
        assert_eq!(entries.len(), 10);

        // Byte budget stops before exceeding max_payload_bytes even for heavily escaped names.
        let quoted_batch: Vec<SftpEntrySummary> = (0..50)
            .map(|i| SftpEntrySummary {
                name: format!("{}-{i}", "\"".repeat(40)),
                file_type: "file".into(),
                size: None,
                mtime: None,
                permissions: None,
            })
            .collect();
        let mut entries2 = Vec::new();
        let mut bytes2 = 0usize;
        let trunc2 = append_sftp_batch(&mut entries2, &mut bytes2, quoted_batch, 50, 512);
        assert!(trunc2);
        assert!(bytes2 <= 512);
    }

    #[test]
    fn discovery_permit_caps_concurrency_and_releases_on_drop() {
        let active = Arc::new(AtomicUsize::new(0));
        let p1 = DiscoveryPermit::try_acquire(&active, MAX_CONCURRENT_DISCOVERIES)
            .expect("first permit");
        let p2 = DiscoveryPermit::try_acquire(&active, MAX_CONCURRENT_DISCOVERIES)
            .expect("second permit");
        assert!(
            DiscoveryPermit::try_acquire(&active, MAX_CONCURRENT_DISCOVERIES).is_none(),
            "third concurrent discovery must be rejected with Busy"
        );
        drop(p1);
        let p3 = DiscoveryPermit::try_acquire(&active, MAX_CONCURRENT_DISCOVERIES)
            .expect("permit released after drop");
        drop(p2);
        drop(p3);
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn resource_list_encoding_stays_strictly_bounded_under_hard_cap() {
        let items: Vec<String> = (0..500)
            .map(|i| format!("entry-{i:04}-{}", "a".repeat(200)))
            .collect();
        let encoded = encode_bounded_resource_list(&items, "bookmarks", true, 4096);
        assert!(encoded.len() <= 4096, "encoded len = {}", encoded.len());
        let val: serde_json::Value = serde_json::from_str(&encoded).expect("valid JSON");
        assert_eq!(val["truncated"], true);
        assert_eq!(val["total_count"], 500);
        assert!(!val["bookmarks"].as_array().unwrap().is_empty());
    }

    #[test]
    fn clean_ansi_line_leaves_zero_csi_or_osc_residue_and_probe_floor_sniffs_images() {
        let cleaned = clean_ansi_line("\x1b[31mred\x1b[0m\x1b]0;evil-title\x07ok", 100);
        assert_eq!(cleaned, "redok");
        assert!(!cleaned.contains("[31m"));
        assert!(!cleaned.contains("]0;"));

        // Even for max_bytes = 5, probe_bytes stays at least 64 to sniff image magic bytes.
        let opts_small = sftp_preview_options(5);
        assert_eq!(opts_small.probe_bytes, MIN_IMAGE_SNIFF_PROBE_BYTES);
        assert_eq!(opts_small.max_text_bytes, 5);
        assert_eq!(
            sftp_preview_options(DEFAULT_SFTP_READ_MAX_BYTES).probe_bytes,
            PREVIEW_PROBE_BYTES
        );
    }

    #[test]
    fn local_origin_maps_to_expected_protocol_labels() {
        assert_eq!(classify_local_protocol(&LocalOrigin::DefaultShell), "local");
        assert_eq!(
            classify_local_protocol(&LocalOrigin::ShellProfile {
                id: "pwsh".into(),
                name: "PowerShell".into(),
            }),
            "local"
        );
        assert_eq!(
            classify_local_protocol(&LocalOrigin::ShellProfile {
                id: "wsl:Ubuntu".into(),
                name: "Ubuntu".into(),
            }),
            "wsl"
        );
        assert_eq!(
            classify_local_protocol(&LocalOrigin::Discovered {
                target: RestoreTarget::Wsl {
                    name: "Debian".into(),
                },
                title: "Debian".into(),
            }),
            "wsl"
        );
        assert_eq!(
            classify_local_protocol(&LocalOrigin::Container {
                target: RestoreTarget::Docker {
                    context: None,
                    name: "web".into(),
                    shell: "/bin/sh".into(),
                },
                title: "web".into(),
            }),
            "container"
        );
    }

    #[test]
    fn preflight_refuses_requests_when_quitting_or_disabled() {
        let quit_err = preflight_request(BridgeMode::Read, true).unwrap_err();
        assert_eq!(quit_err.code, BridgeErrorCode::NotConnected);

        let off_err = preflight_request(BridgeMode::Off, false).unwrap_err();
        assert_eq!(off_err.code, BridgeErrorCode::BridgeDisabled);

        let both_err = preflight_request(BridgeMode::Off, true).unwrap_err();
        assert_eq!(both_err.code, BridgeErrorCode::NotConnected);

        assert!(preflight_request(BridgeMode::Read, false).is_ok());
    }
}
