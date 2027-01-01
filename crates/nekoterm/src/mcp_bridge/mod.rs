//! Live MCP bridge runtime, Read + Act policy orchestration, approval queue, Kill Switch, and
//! workspace dispatcher for the running NekoTerm GUI.
//!
//! Security invariants:
//! * Disabled (`BridgeMode::Off`) by default; `ui.mcp_bridge_mode`, `ui.mcp_bridge_block_prod_act`,
//!   and the optional read-only module toggles (`ui.mcp_bridge_sftp_read`, `ui.mcp_bridge_ops_meta`,
//!   `ui.mcp_bridge_resources`) are machine-local and never exported or synced.
//! * Never binds a listener in temporary data folders, `--selftest`, or unrelated unit tests.
//! * Private tabs and Private panes are strictly invisible: omitted from `list_panes`,
//!   `list_tunnels`, `resources/list`, and `get_fleet_diff`, and answered with the same
//!   `pane_not_found` error as non-existent IDs on `read_pane_output`, `read_last_command`,
//!   `sftp_list`, `sftp_read_file`, `ssh_exec`, and `resources/read`.
//! * Panes with hidden input (password prompts or active app prompts) refuse output reads with
//!   `hidden_input`.
//! * `Observe` mode (checked across ALL open panes matching target pane, bookmark, or shared SSH
//!   connection) hard-blocks every `Read + Act` call with `observe_mode`.
//! * `PROD` targets and Prod Shield firewall matches NEVER auto-allow via session grants; they
//!   either hard-block (`prod_blocked` when `ui.mcp_bridge_block_prod_act` is on) or require
//!   explicit per-call confirmation with `danger: true`, `DANGER_GRACE`, and `quiet_period: true`.
//! * Every approval click re-runs the full TOCTOU preflight before executing.
//! * All blocking/network work (SFTP, SSH `exec`, host discovery, bookmark store reads) runs off
//!   the GPUI UI thread with strict timeouts, bounded output sizes, and cooperative cancellation.

pub mod policy;
pub mod ui;

#[cfg(test)]
pub use policy::APPROVAL_TIMEOUT;
pub use policy::{
    ActPolicyDecision, ActTargetInfo, ActToolKind, ApprovalQueue, ApprovalSnapshot, AuditDecision,
    AuditEntry, AuditLog, GrantScope, GrantStore, GrantTarget, OpenPaneObserveInfo,
    QueueTickResult, SessionGrant, SessionGrantKey, any_matching_pane_observe, evaluate_act_policy,
    merge_env_prod, recheck_approval_preflight, verify_pinned_session,
};
pub use ui::McpBridgeActivityDialog;

use crate::app::{self, ConfirmAlt, ConfirmPhrase, ConfirmSpec, Services};
use crate::binding_trust::DetailLine;
use crate::pane_origin::{LocalOrigin, RestoreTarget};
use crate::status_bar::{McpStatusBadge, mcp_status_badge};
use crate::ui::display::display_text;
use crate::ui::fleet_diff::{
    FleetDiffStore, FleetRound, PaneClusterKind, PaneOutcome, RoundPhase, analyze_round,
    compute_unified_diff, format_unified_diff,
};
use crate::ui::toast::ToastLevel;
use crate::window_hub::{self, AppRuntime, StorePhase};
use futures::StreamExt;
use gpui::{App, BorrowAppContext, Task, WindowId};
use nekoterm_core::host_discovery::{
    self, DiscoveryConfig, DiscoverySnapshot, HostConnect, HostSource, SourceStatus,
};
use nekoterm_core::mcp::{
    DEFAULT_SSH_EXEC_MAX_BYTES, DEFAULT_SSH_EXEC_TIMEOUT_SECS, MAX_SFTP_WRITE_BYTES,
    MAX_SSH_EXEC_COMMAND_BYTES, MAX_SSH_EXEC_MAX_BYTES, MAX_SSH_EXEC_TIMEOUT_SECS, McpDataSource,
    cap_utf8_head, normalize_mcp_pane_input, strip_ansi_and_sanitize,
};
use nekoterm_core::ssh::sftp::preview::{
    MAX_TEXT_PREVIEW_BYTES, PREVIEW_PROBE_BYTES, PreviewFetch, PreviewReadOptions, read_preview,
};
use nekoterm_core::ssh::sftp::{
    FileType, RemotePath, SftpClient, SftpError, SftpOptions, delete_regular_file,
    mask_permission_bits, write_file_atomic,
};
use nekoterm_core::ssh::{ExecOptions, SshConnection};
use nekoterm_core::stream::text::clean_line;
use nekoterm_ipc::mcp_bridge::{
    BridgeError, BridgeErrorCode, BridgeMode, BridgePush, BridgeRequest, BridgeResponse,
    BridgeServer, BridgeStatus, DiscoveredHostSummary, DiscoveredHostsResult, FleetDiffResult,
    IncomingRequest, McpResourceInfo, OpenSessionResult, PaneSummary, ResourceReadResult,
    ResourcesListResult, SendToPaneResult, SftpDeleteResult, SftpEntrySummary, SftpListResult,
    SftpReadResult, SftpWriteResult, SshExecResult, TunnelSummary, TunnelsResult,
};
use nekoterm_store::env_label;
use nekoterm_store::profiles::Profile;
use nekoterm_store::settings::AppSettings;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Weak, mpsc};
use std::time::{Duration, Instant};

/// Machine-local setting key controlling the live MCP bridge (`"off"`, `"read"`, or `"act"`).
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
/// Machine-local setting key blocking Read + Act MCP actions on Production hosts without prompting.
pub const MCP_BRIDGE_BLOCK_PROD_ACT_KEY: &str =
    nekoterm_store::settings_registry::MCP_BRIDGE_BLOCK_PROD_ACT_KEY;
/// Machine-local setting key enabling `send_to_pane` in Read + Act mode.
pub const MCP_BRIDGE_SEND_TO_PANE_KEY: &str =
    nekoterm_store::settings_registry::MCP_BRIDGE_SEND_TO_PANE_KEY;
/// Machine-local setting key enabling `sftp_write_file` and `sftp_delete` in Read + Act mode.
pub const MCP_BRIDGE_SFTP_WRITE_KEY: &str =
    nekoterm_store::settings_registry::MCP_BRIDGE_SFTP_WRITE_KEY;
/// Machine-local setting key storing a JSON array of individually disabled bridge tool names.
pub const MCP_BRIDGE_DISABLED_TOOLS_KEY: &str =
    nekoterm_store::settings_registry::MCP_BRIDGE_DISABLED_TOOLS_KEY;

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

const QUEUE_TICK_INTERVAL: Duration = Duration::from_millis(200);

const CAP_LIVE: u8 = 1 << 0;
const CAP_SFTP_READ: u8 = 1 << 1;
const CAP_OPS_META: u8 = 1 << 2;
const CAP_RESOURCES: u8 = 1 << 3;
const CAP_ACT: u8 = 1 << 4;
const CAP_SEND_TO_PANE: u8 = 1 << 5;
const CAP_SFTP_WRITE: u8 = 1 << 6;

/// Effective live MCP bridge operating mode and optional module flags.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BridgeCapabilities {
    pub mode: BridgeMode,
    pub sftp_read: bool,
    pub ops_meta: bool,
    pub resources: bool,
    pub block_prod_act: bool,
    pub send_to_pane: bool,
    pub sftp_write: bool,
    pub disabled_tools: Vec<String>,
}

impl BridgeCapabilities {
    pub fn is_tool_disabled(&self, tool_name: &str) -> bool {
        tool_name != "get_bridge_status" && self.disabled_tools.iter().any(|t| t == tool_name)
    }

    pub fn status(&self) -> BridgeStatus {
        let live = self.mode != BridgeMode::Off;
        let act = self.mode == BridgeMode::Act;
        let sftp_read = live && self.sftp_read;
        let ops_meta = live && self.ops_meta;
        let resources = live && self.resources;
        let block_prod_act = live && self.block_prod_act;
        let send_to_pane = act && self.send_to_pane;
        let sftp_write = act && self.sftp_write;
        let mut capabilities = vec!["offline_metadata".to_string()];
        if live {
            capabilities.push("live_read".to_string());
            if act {
                capabilities.push("live_act".to_string());
            }
            if sftp_read {
                capabilities.push("sftp_read".to_string());
            }
            if ops_meta {
                capabilities.push("ops_meta".to_string());
            }
            if resources {
                capabilities.push("resources".to_string());
            }
            if send_to_pane {
                capabilities.push("send_to_pane".to_string());
            }
            if sftp_write {
                capabilities.push("sftp_write".to_string());
            }
        }
        BridgeStatus {
            live_connected: live,
            mode: self.mode,
            capabilities,
            sftp_read,
            ops_meta,
            resources,
            block_prod_act,
            send_to_pane,
            sftp_write,
            disabled_tools: self.disabled_tools.clone(),
        }
    }

    pub fn to_mask(&self) -> u8 {
        if self.mode == BridgeMode::Off {
            return 0;
        }
        let mut mask = CAP_LIVE;
        if self.mode == BridgeMode::Act {
            mask |= CAP_ACT;
            if self.send_to_pane {
                mask |= CAP_SEND_TO_PANE;
            }
            if self.sftp_write {
                mask |= CAP_SFTP_WRITE;
            }
        }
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

/// Snapshot rendered by [`McpBridgeActivityDialog`].
#[derive(Clone, Debug)]
pub struct ActivitySnapshot {
    pub mode: BridgeMode,
    pub block_prod_act: bool,
    pub client_count: usize,
    pub pending_approvals: usize,
    pub grants: Vec<SessionGrant>,
    pub audit: Vec<AuditEntry>,
    pub disabled_tools: Vec<String>,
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
    if required_bit != 0 && (bits & required_bit) != required_bit {
        return BridgeResponse::Error(BridgeError::new(
            BridgeErrorCode::CapabilityDisabled,
            "This MCP capability was disabled in Settings.",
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

/// Read the stored machine-local toggle blocking Read + Act MCP actions on PROD hosts (default
/// `false`).
pub fn bridge_block_prod_act(settings: &AppSettings) -> bool {
    crate::app::extra_bool(settings, MCP_BRIDGE_BLOCK_PROD_ACT_KEY).unwrap_or(false)
}

/// Read the stored machine-local toggle allowing `send_to_pane` input in Read + Act mode (default
/// `false`).
pub fn bridge_send_to_pane(settings: &AppSettings) -> bool {
    crate::app::extra_bool(settings, MCP_BRIDGE_SEND_TO_PANE_KEY).unwrap_or(false)
}

/// Read the stored machine-local toggle allowing `sftp_write_file` and `sftp_delete` in Read + Act
/// mode (default `false`).
pub fn bridge_sftp_write(settings: &AppSettings) -> bool {
    crate::app::extra_bool(settings, MCP_BRIDGE_SFTP_WRITE_KEY).unwrap_or(false)
}

/// Parse the stored JSON array of disabled built-in MCP bridge tool names.
pub fn parse_disabled_tools_json(raw: &str) -> Vec<String> {
    let Ok(list) = serde_json::from_str::<Vec<String>>(raw) else {
        return Vec::new();
    };
    let mut out: Vec<String> = list
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| {
            !s.is_empty()
                && s != "get_bridge_status"
                && s.len() <= 128
                && !s.chars().any(char::is_control)
        })
        .collect();
    out.sort();
    out.dedup();
    out.truncate(64);
    out
}

/// Read the sorted, deduplicated list of individually disabled NekoTerm MCP bridge tools.
pub fn bridge_disabled_tools(settings: &AppSettings) -> Vec<String> {
    settings
        .extra
        .get(MCP_BRIDGE_DISABLED_TOOLS_KEY)
        .and_then(|v| v.as_str())
        .map(parse_disabled_tools_json)
        .unwrap_or_default()
}

/// Read effective live bridge capabilities (all optional flags are forced `false` when `Off`;
/// `send_to_pane` and `sftp_write` are forced `false` unless `mode == Act`).
pub fn bridge_capabilities(settings: &AppSettings) -> BridgeCapabilities {
    let disabled_tools = bridge_disabled_tools(settings);
    let mode = bridge_mode(settings);
    if mode == BridgeMode::Off {
        BridgeCapabilities {
            disabled_tools,
            ..BridgeCapabilities::default()
        }
    } else {
        let act = mode == BridgeMode::Act;
        BridgeCapabilities {
            mode,
            sftp_read: bridge_sftp_read(settings),
            ops_meta: bridge_ops_meta(settings),
            resources: bridge_resources(settings),
            block_prod_act: bridge_block_prod_act(settings),
            send_to_pane: act && bridge_send_to_pane(settings),
            sftp_write: act && bridge_sftp_write(settings),
            disabled_tools,
        }
    }
}

/// Persist enabling or disabling a single built-in NekoTerm MCP bridge tool (machine-local),
/// optimistically updating `AppRuntime.settings` so `sync_from_runtime` broadcasts
/// `BridgePush::ToolsChanged` and revokes any newly-disabled Act tool approvals immediately.
pub fn toggle_bridge_tool_disabled(tool_name: &str, cx: &mut App) {
    if tool_name.trim().is_empty() || tool_name == "get_bridge_status" {
        return;
    }
    let tool = tool_name.trim().to_string();

    // Update in-memory settings optimistically (matching `kill_switch`) so UI chips,
    // `apply_caps_transition`, and `BridgePush::ToolsChanged` update immediately.
    let updated = cx.try_global::<AppRuntime>().map(|rt| {
        let mut next = (*rt.settings).clone();
        let mut list = bridge_disabled_tools(&next);
        if list.iter().any(|t| t == &tool) {
            list.retain(|t| t != &tool);
        } else {
            list.push(tool.clone());
            list.sort();
        }
        if list.is_empty() {
            next.extra.remove(MCP_BRIDGE_DISABLED_TOOLS_KEY);
        } else if let Ok(encoded) = serde_json::to_string(&list) {
            next.extra
                .insert(MCP_BRIDGE_DISABLED_TOOLS_KEY.into(), encoded.into());
        }
        Arc::new(next)
    });
    if let Some(next_settings) = updated {
        window_hub::update_settings_optimistic(next_settings, cx);
        sync_from_runtime(cx);
        notify_all_windows(cx);
    }

    let Some(svc) = app::services(cx) else {
        return;
    };
    let store = svc.store().clone();
    let rx = spawn_store_io("mcp-tool-toggle", move || {
        let _ = store.update_settings(|s| {
            let mut list = bridge_disabled_tools(s);
            if list.iter().any(|t| t == &tool) {
                list.retain(|t| t != &tool);
            } else {
                list.push(tool.clone());
                list.sort();
            }
            if list.is_empty() {
                s.extra.remove(MCP_BRIDGE_DISABLED_TOOLS_KEY);
            } else if let Ok(encoded) = serde_json::to_string(&list) {
                s.extra
                    .insert(MCP_BRIDGE_DISABLED_TOOLS_KEY.into(), encoded.into());
            }
        });
    });
    cx.spawn(async move |cx| {
        let _ = rx.await;
        let _ = cx.update(|cx| {
            sync_from_runtime(cx);
            notify_all_windows(cx);
        });
    })
    .detach();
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

/// Clamp `timeout_secs` for `ssh_exec` to `1..=MAX_SSH_EXEC_TIMEOUT_SECS` (default `30`).
pub fn clamp_exec_timeout_secs(requested: Option<u64>) -> u64 {
    requested
        .unwrap_or(DEFAULT_SSH_EXEC_TIMEOUT_SECS)
        .clamp(1, MAX_SSH_EXEC_TIMEOUT_SECS)
}

/// Clamp `max_bytes` for `ssh_exec` to `1..=MAX_SSH_EXEC_MAX_BYTES` (default `65536`).
pub fn clamp_exec_max_bytes(requested: Option<usize>) -> usize {
    requested
        .unwrap_or(DEFAULT_SSH_EXEC_MAX_BYTES)
        .clamp(1, MAX_SSH_EXEC_MAX_BYTES)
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
    let keep = raw.to_ascii_lowercase();
    let keep_str = keep.as_str();
    if !matches!(
        keep_str,
        "tailscale"
            | "local_vm"
            | "local_vms"
            | "aws_ec2"
            | "aws_ssm"
            | "aws"
            | "gcp"
            | "azure"
            | "ansible"
            | "proxmox"
            | "netbox"
    ) {
        return Err(BridgeError::new(
            BridgeErrorCode::InvalidParams,
            "Unknown discovery source filter; expected tailscale, local_vm, aws_ec2, aws_ssm, aws, gcp, azure, ansible, proxmox, or netbox.",
        ));
    }
    cfg.tailscale &= keep_str == "tailscale";
    cfg.local_vms &= matches!(keep_str, "local_vm" | "local_vms");
    cfg.aws_ec2 &= matches!(keep_str, "aws_ec2" | "aws");
    cfg.aws_ssm &= matches!(keep_str, "aws_ssm" | "aws");
    cfg.gcp &= keep_str == "gcp";
    cfg.azure &= keep_str == "azure";
    cfg.ansible &= keep_str == "ansible";
    cfg.proxmox &= keep_str == "proxmox";
    cfg.netbox &= keep_str == "netbox";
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
        HostSource::Gcp => "gcp",
        HostSource::Azure => "azure",
        HostSource::Ansible => "ansible",
        HostSource::Proxmox => "proxmox",
        HostSource::NetBox => "netbox",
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

/// Connection-defining destination identity pinned when an `open_session` approval prompt opens
/// and re-verified against the freshly loaded bookmark right before opening the session.
#[derive(Clone, Debug, PartialEq)]
struct OpenSessionTargetPin {
    protocol: String,
    destination_key: Option<String>,
    target_summary: String,
    session: nekoterm_store::Session,
}

/// Verify that the freshly re-read bookmark destination still matches the pinned destination shown
/// when the `open_session` approval prompt opened (TOCTOU guard against bookmark edits).
fn verify_pinned_open_session(
    expected: &OpenSessionTargetPin,
    live: &OpenSessionTargetPin,
) -> Result<(), BridgeError> {
    if expected != live {
        return Err(BridgeError::new(
            BridgeErrorCode::Revoked,
            "Target bookmark destination changed while approval was pending; request refused.",
        ));
    }
    Ok(())
}

enum PendingActAction {
    OpenSession {
        bookmark_id: String,
        focus: bool,
        title: String,
        protocol: String,
        expected_target: Box<OpenSessionTargetPin>,
    },
    SshExec {
        pane_id: Option<u64>,
        bookmark_id: Option<String>,
        expected_conn_id: u64,
        command: String,
        timeout_secs: u64,
        max_bytes: usize,
    },
    SendToPane {
        pane_id: u64,
        expected_session_token: u64,
        expected_ssh_conn_id: Option<u64>,
        text: String,
        press_enter: bool,
    },
    SftpWriteFile {
        pane_id: Option<u64>,
        bookmark_id: Option<String>,
        expected_conn_id: u64,
        path: String,
        content: String,
        overwrite: bool,
    },
    SftpDelete {
        pane_id: Option<u64>,
        bookmark_id: Option<String>,
        expected_conn_id: u64,
        path: String,
    },
}

struct InFlightCancel {
    flag: Weak<AtomicBool>,
    pane_id: Option<u64>,
    bookmark_id: Option<String>,
    ssh_conn_id: Option<u64>,
    required_bit: u8,
}

struct PendingApproval {
    started: Instant,
    target: ActTargetInfo,
    snapshot: ApprovalSnapshot,
    danger: bool,
    allow_session_grant: bool,
    firewall_reason: Option<String>,
    action: PendingActAction,
    incoming: IncomingRequest,
}

impl PendingApproval {
    fn expected_ssh_conn_id(&self) -> Option<u64> {
        match &self.action {
            PendingActAction::SshExec {
                expected_conn_id, ..
            }
            | PendingActAction::SftpWriteFile {
                expected_conn_id, ..
            }
            | PendingActAction::SftpDelete {
                expected_conn_id, ..
            } => (*expected_conn_id != 0).then_some(*expected_conn_id),
            PendingActAction::SendToPane {
                expected_ssh_conn_id,
                ..
            } => expected_ssh_conn_id.filter(|&id| id != 0),
            PendingActAction::OpenSession { .. } => None,
        }
    }

    fn matches_observe(
        &self,
        pane_ids: &[u64],
        bookmark_ids: &[String],
        ssh_conn_id: Option<u64>,
    ) -> bool {
        let matches_pane = self.target.pane_id.is_some_and(|p| pane_ids.contains(&p));
        let matches_bm = self
            .target
            .bookmark_id
            .as_deref()
            .is_some_and(|b| bookmark_ids.iter().any(|x| x == b));
        let matches_conn = ssh_conn_id
            .filter(|&id| id != 0)
            .is_some_and(|cid| self.expected_ssh_conn_id() == Some(cid));
        matches_pane || matches_bm || matches_conn
    }
}

struct RevokedTick {
    tick: QueueTickResult<PendingApproval>,
    cancel_code: BridgeErrorCode,
    cancel_message: &'static str,
    cancel_audit: AuditDecision,
}

/// Live bridge listener, policy state, grants, audit log, and approval queue owned by [`AppRuntime`].
#[derive(Default)]
pub struct BridgeRuntime {
    caps: BridgeCapabilities,
    cap_mask: Arc<AtomicU8>,
    active_discoveries: Arc<AtomicUsize>,
    server: Option<BridgeServer>,
    task: Option<Task<()>>,
    queue_timer: Option<Task<()>>,
    grants: GrantStore,
    audit: AuditLog,
    approvals: ApprovalQueue<PendingApproval>,
    /// `(approval_id, window_id, modal_id)` for the currently visible approval dialog.
    active_modal: Option<(u64, WindowId, u64)>,
    /// Weak handles to cancellation flags of in-flight async Act tasks (`ssh_exec`,
    /// `sftp_write_file`, `sftp_delete`) so Kill Switch, capability disable, or Observe toggle
    /// cancels matching active work immediately.
    in_flight_cancels: Vec<InFlightCancel>,
    /// Number of in-flight `mcp-kill-save` persistence threads; while non-zero, any concurrent
    /// settings reload that read the pre-kill mode from SQLite is forced back to `Off`.
    kill_persist_pending: u64,
    /// Highest `AppRuntime::read_gen` already in flight when the Kill Switch fired; any reload
    /// with `reload_gen <= kill_reload_gen` may have read pre-kill settings and must not revive
    /// the bridge even after `kill_persist_pending` drops back to zero.
    kill_reload_gen: u64,
    /// Coalescing flag for deferred `notify_all_windows` refreshes.
    notify_pending: bool,
}

impl BridgeRuntime {
    pub fn is_kill_persist_pending(&self) -> bool {
        self.kill_persist_pending > 0
    }

    pub fn should_suppress_reloaded_mode(&self, reload_gen: u64) -> bool {
        self.is_kill_persist_pending() || reload_gen <= self.kill_reload_gen
    }

    pub fn finish_kill_persist(&mut self, current_read_gen: u64) {
        self.kill_reload_gen = self.kill_reload_gen.max(current_read_gen);
        self.kill_persist_pending = self.kill_persist_pending.saturating_sub(1);
    }

    fn register_cancel(
        &mut self,
        flag: &Arc<AtomicBool>,
        pane_id: Option<u64>,
        bookmark_id: Option<String>,
        ssh_conn_id: Option<u64>,
        required_bit: u8,
    ) {
        self.in_flight_cancels
            .retain(|entry| entry.flag.strong_count() > 0);
        self.in_flight_cancels.push(InFlightCancel {
            flag: Arc::downgrade(flag),
            pane_id,
            bookmark_id,
            ssh_conn_id: ssh_conn_id.filter(|&id| id != 0),
            required_bit,
        });
    }

    fn trip_all_in_flight_cancels(&mut self) {
        for entry in self.in_flight_cancels.drain(..) {
            if let Some(flag) = entry.flag.upgrade() {
                flag.store(true, Ordering::SeqCst);
            }
        }
    }

    fn trip_cancels_missing_mask(&mut self, new_mask: u8) {
        self.in_flight_cancels.retain(|entry| {
            let Some(flag) = entry.flag.upgrade() else {
                return false;
            };
            if entry.required_bit != 0 && (new_mask & entry.required_bit) != entry.required_bit {
                flag.store(true, Ordering::SeqCst);
                return false;
            }
            true
        });
    }

    pub(crate) fn trip_cancels_for_pane(&mut self, pane_id: u64) {
        self.in_flight_cancels.retain(|entry| {
            let Some(flag) = entry.flag.upgrade() else {
                return false;
            };
            if entry.pane_id == Some(pane_id) {
                flag.store(true, Ordering::SeqCst);
                return false;
            }
            true
        });
    }

    fn trip_cancels_matching_observe(
        &mut self,
        pane_ids: &[u64],
        bookmark_ids: &[String],
        ssh_conn_id: Option<u64>,
    ) {
        let conn = ssh_conn_id.filter(|&id| id != 0);
        self.in_flight_cancels.retain(|entry| {
            let Some(flag) = entry.flag.upgrade() else {
                return false;
            };
            let matches_pane = entry.pane_id.is_some_and(|p| pane_ids.contains(&p));
            let matches_bm = entry
                .bookmark_id
                .as_deref()
                .is_some_and(|b| bookmark_ids.iter().any(|x| x == b));
            let matches_conn = conn.is_some_and(|c| entry.ssh_conn_id == Some(c));
            if matches_pane || matches_bm || matches_conn {
                flag.store(true, Ordering::SeqCst);
                return false;
            }
            true
        });
    }

    fn revoke_all_approvals(
        &mut self,
        code: BridgeErrorCode,
        reason: &str,
    ) -> Option<(u64, WindowId, u64)> {
        let audit_decision = if code == BridgeErrorCode::Revoked {
            AuditDecision::Revoked
        } else {
            AuditDecision::Blocked
        };
        let drained = self.approvals.drain_all();
        for item in drained {
            let p = item.payload;
            let dur = u64::try_from(p.started.elapsed().as_millis()).unwrap_or(u64::MAX);
            self.audit.record(
                p.target.tool.as_str(),
                &p.target.target_summary,
                audit_decision,
                dur,
            );
            p.incoming
                .respond(BridgeResponse::Error(BridgeError::new(code, reason)));
        }
        self.queue_timer = None;
        self.active_modal.take()
    }

    /// Apply a live Settings capability transition while the bridge stays running: updates the
    /// atomic mask, cancels disallowed in-flight work, invalidates dropped capability grants, and
    /// revokes matching pending approvals with specific error codes.
    fn apply_caps_transition(
        &mut self,
        desired: BridgeCapabilities,
        now: Instant,
    ) -> (Option<(u64, WindowId, u64)>, Vec<RevokedTick>) {
        let prev = self.caps.clone();
        let dropped_from_act = prev.mode == BridgeMode::Act && desired.mode != BridgeMode::Act;
        let dropped_send = prev.send_to_pane && !desired.send_to_pane;
        let dropped_sftp_write = prev.sftp_write && !desired.sftp_write;
        let enabled_block_prod_act = !prev.block_prod_act && desired.block_prod_act;

        let new_mask = desired.to_mask();
        self.caps = desired;
        self.cap_mask.store(new_mask, Ordering::SeqCst);

        let mut modal = None;
        let mut revoked_ticks = Vec::new();
        if dropped_from_act {
            self.trip_all_in_flight_cancels();
            modal = self.revoke_all_approvals(
                BridgeErrorCode::CapabilityDisabled,
                "Read + Act mode was disabled in Settings.",
            );
            self.grants.clear();
        } else {
            self.trip_cancels_missing_mask(new_mask);
            if dropped_send {
                self.grants.invalidate_scope(GrantScope::SendToPane);
                let tick = self
                    .approvals
                    .revoke_where(|p| p.target.tool == ActToolKind::SendToPane, now);
                revoked_ticks.push(RevokedTick {
                    tick,
                    cancel_code: BridgeErrorCode::CapabilityDisabled,
                    cancel_message:
                        "MCP input into live terminal panes (send_to_pane) was disabled in Settings while approval was pending.",
                    cancel_audit: AuditDecision::Blocked,
                });
            }
            if dropped_sftp_write {
                self.grants.invalidate_scope(GrantScope::SftpWrite);
                let tick = self.approvals.revoke_where(
                    |p| {
                        matches!(
                            p.target.tool,
                            ActToolKind::SftpWriteFile | ActToolKind::SftpDelete
                        )
                    },
                    now,
                );
                revoked_ticks.push(RevokedTick {
                    tick,
                    cancel_code: BridgeErrorCode::CapabilityDisabled,
                    cancel_message:
                        "MCP SFTP file writes and deletes were disabled in Settings while approval was pending.",
                    cancel_audit: AuditDecision::Blocked,
                });
            }
            if enabled_block_prod_act {
                let tick = self.approvals.revoke_where(|p| p.target.is_prod, now);
                revoked_ticks.push(RevokedTick {
                    tick,
                    cancel_code: BridgeErrorCode::ProdBlocked,
                    cancel_message:
                        "MCP actions on Production hosts were blocked in Settings while approval was pending.",
                    cancel_audit: AuditDecision::Blocked,
                });
            }
            // Per-tool disable transitions (H3b): revoke pending approvals and invalidate
            // corresponding session grants for any Act tool newly added to `disabled_tools`.
            for (tool_name, kind, scope) in [
                (
                    "open_session",
                    ActToolKind::OpenSession,
                    Some(GrantScope::OpenSession),
                ),
                ("ssh_exec", ActToolKind::SshExec, Some(GrantScope::SshExec)),
                (
                    "send_to_pane",
                    ActToolKind::SendToPane,
                    Some(GrantScope::SendToPane),
                ),
                (
                    "sftp_write_file",
                    ActToolKind::SftpWriteFile,
                    Some(GrantScope::SftpWrite),
                ),
                ("sftp_delete", ActToolKind::SftpDelete, None),
            ] {
                if !prev.is_tool_disabled(tool_name) && self.caps.is_tool_disabled(tool_name) {
                    if let Some(sc) = scope {
                        self.grants.invalidate_scope(sc);
                    }
                    let tick = self.approvals.revoke_where(|p| p.target.tool == kind, now);
                    revoked_ticks.push(RevokedTick {
                        tick,
                        cancel_code: BridgeErrorCode::CapabilityDisabled,
                        cancel_message:
                            "This MCP tool was disabled in Settings while approval was pending.",
                        cancel_audit: AuditDecision::Blocked,
                    });
                }
            }
        }
        (modal, revoked_ticks)
    }

    /// Atomically clear capabilities, cancel in-flight tasks, revoke queued approvals, clear all
    /// session grants, and stop the IPC listener (discharging clients off-thread).
    pub fn stop(&mut self, reason: &str) -> Option<(u64, WindowId, u64)> {
        // Zero the shared capability mask synchronously BEFORE spawning teardown so any in-flight
        // async worker refuses to emit data immediately.
        self.cap_mask.store(0, Ordering::SeqCst);
        self.trip_all_in_flight_cancels();
        let modal = self.revoke_all_approvals(BridgeErrorCode::Revoked, reason);
        self.grants.clear();
        if let Some(server) = self.server.take() {
            let reason = reason.to_string();
            // Teardown broadcasts Revoked, shuts down active client sockets (tripping their
            // per-request cancel flags synchronously), and joins the accept thread off the UI
            // thread so slow/stalled peers never stall rendering.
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
        modal
    }

    pub fn client_count(&self) -> usize {
        self.server.as_ref().map_or(0, BridgeServer::client_count)
    }
}

impl Drop for BridgeRuntime {
    fn drop(&mut self) {
        let _ = self.stop("NekoTerm window closed.");
    }
}

fn close_modal_ref(modal: Option<(u64, WindowId, u64)>, cx: &mut App) {
    let Some((_, win_id, modal_id)) = modal else {
        return;
    };
    cx.defer(move |cx| {
        if let Some(handle) = window_hub::handle_of(win_id, cx) {
            let _ = handle.update(cx, |view, window, cx| {
                if let Ok(root) = view.downcast::<crate::root::Root>() {
                    root.update(cx, |r, cx| r.close_modal_by_id(modal_id, window, cx));
                }
            });
        }
    });
}

fn notify_all_windows(cx: &mut App) {
    let already_pending = cx
        .try_global::<AppRuntime>()
        .is_none_or(|rt| rt.mcp_bridge.notify_pending);
    if already_pending {
        return;
    }
    cx.update_global::<AppRuntime, _>(|rt, _| {
        rt.mcp_bridge.notify_pending = true;
    });
    cx.defer(|cx| {
        if cx.try_global::<AppRuntime>().is_some() {
            cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.mcp_bridge.notify_pending = false;
            });
        }
        for (_, handle, _) in window_hub::live_roots(cx) {
            let _ = handle.update(cx, |view, _, cx| {
                if let Ok(root) = view.downcast::<crate::root::Root>() {
                    root.update(cx, |_, cx| cx.notify());
                }
            });
        }
    });
}

/// Build the bottom status-bar pill model for the live MCP bridge (`None` when `Off`).
pub fn status_badge(cx: &App) -> Option<McpStatusBadge> {
    let rt = cx.try_global::<AppRuntime>()?;
    let mode = bridge_mode(&rt.settings);
    let clients = rt.mcp_bridge.client_count();
    let pending = rt.mcp_bridge.approvals.total_len();
    mcp_status_badge(mode, clients, pending)
}

/// Read a point-in-time snapshot for [`McpBridgeActivityDialog`].
pub fn activity_snapshot(cx: &App) -> ActivitySnapshot {
    let Some(rt) = cx.try_global::<AppRuntime>() else {
        return ActivitySnapshot {
            mode: BridgeMode::Off,
            block_prod_act: false,
            client_count: 0,
            pending_approvals: 0,
            grants: Vec::new(),
            audit: Vec::new(),
            disabled_tools: Vec::new(),
        };
    };
    let mode = bridge_mode(&rt.settings);
    ActivitySnapshot {
        mode,
        block_prod_act: bridge_block_prod_act(&rt.settings),
        client_count: rt.mcp_bridge.client_count(),
        pending_approvals: rt.mcp_bridge.approvals.total_len(),
        grants: rt.mcp_bridge.grants.list().to_vec(),
        audit: rt.mcp_bridge.audit.recent(),
        disabled_tools: bridge_disabled_tools(&rt.settings),
    }
}

/// Remove one active non-PROD session grant from the activity modal.
pub fn remove_session_grant(key: &SessionGrantKey, cx: &mut App) {
    if cx.try_global::<AppRuntime>().is_none() {
        return;
    }
    let removed = cx.update_global::<AppRuntime, _>(|rt, _| rt.mcp_bridge.grants.remove(key));
    if removed {
        notify_all_windows(cx);
    }
}

/// Guard applied during `window_hub::apply_reloaded`: while a Kill Switch persistence thread is
/// still committing `Off` to SQLite, prevent a stale concurrent reload carrying `"read"` or `"act"`
/// from re-enabling the bridge.
pub fn apply_kill_guard_to_reloaded(settings: &mut AppSettings, kill_persist_pending: bool) {
    if kill_persist_pending {
        settings.extra.remove(MCP_BRIDGE_MODE_KEY);
    }
}

/// Spawn a blocking SQLite read/write off the GPUI UI thread on a stack-sized worker thread and
/// deliver the result back over a `futures::channel::oneshot`.
fn spawn_store_io<T: Send + 'static>(
    thread_name: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> futures::channel::oneshot::Receiver<T> {
    let (tx, rx) = futures::channel::oneshot::channel();
    let _ = std::thread::Builder::new()
        .name(thread_name.into())
        .stack_size(nekoterm_core::IO_THREAD_STACK)
        .spawn(move || {
            let _ = tx.send(f());
        });
    rx
}

/// Status-bar / Activity-dialog Kill Switch: atomically clears `CAP_LIVE`, drops all IPC clients,
/// cancels all in-flight tasks, dismisses all queued approvals with `Revoked`, clears all session
/// grants, sets `ui.mcp_bridge_mode = "off"` (persisted), and notifies every open window.
pub fn kill_switch(cx: &mut App) {
    if cx.try_global::<AppRuntime>().is_none() {
        return;
    }
    let read_gen = window_hub::current_read_gen(cx);
    let modal_to_close = cx.update_global::<AppRuntime, _>(|rt, _| {
        rt.mcp_bridge.kill_reload_gen = rt.mcp_bridge.kill_reload_gen.max(read_gen);
        let modal = rt
            .mcp_bridge
            .stop("Live MCP bridge stopped by Kill Switch.");
        rt.mcp_bridge.audit.record(
            "kill_switch",
            "all clients & session grants",
            AuditDecision::Revoked,
            0,
        );
        modal
    });
    close_modal_ref(modal_to_close, cx);

    // Update in-memory settings optimistically and persist `"off"` (absent default) to SQLite.
    let updated = cx.try_global::<AppRuntime>().map(|rt| {
        let mut next = (*rt.settings).clone();
        next.extra.remove(MCP_BRIDGE_MODE_KEY);
        Arc::new(next)
    });
    if let Some(next_settings) = updated {
        window_hub::update_settings_optimistic(next_settings, cx);
    }
    if let Some(svc) = app::services(cx) {
        cx.update_global::<AppRuntime, _>(|rt, _| {
            rt.mcp_bridge.kill_persist_pending =
                rt.mcp_bridge.kill_persist_pending.saturating_add(1);
        });
        let done_rx = spawn_store_io("mcp-kill-save", move || {
            let _ = svc.store().update_settings(|st| {
                st.extra.remove(MCP_BRIDGE_MODE_KEY);
            });
        });
        cx.spawn(async move |cx| {
            let _ = done_rx.await;
            let _ = cx.update(|cx| {
                if cx.try_global::<AppRuntime>().is_some() {
                    let done_read_gen = window_hub::current_read_gen(cx);
                    cx.update_global::<AppRuntime, _>(|rt, _| {
                        rt.mcp_bridge.finish_kill_persist(done_read_gen);
                    });
                }
            });
        })
        .detach();
    }
    notify_all_windows(cx);
}

/// Invalidate grants bound to a closed or disconnected pane (and its bookmark, if any) and
/// revoke any pending MCP approval waiting on that pane.
pub fn on_pane_closed(pane_id: u64, bookmark_id: Option<&str>, cx: &mut App) {
    if cx.try_global::<AppRuntime>().is_none() {
        return;
    }
    let (changed, tick) = cx.update_global::<AppRuntime, _>(|rt, _| {
        rt.mcp_bridge.trip_cancels_for_pane(pane_id);
        let grants_changed = rt.mcp_bridge.grants.invalidate_pane(pane_id, bookmark_id);
        let tick = rt
            .mcp_bridge
            .approvals
            .revoke_where(|p| p.target.pane_id == Some(pane_id), Instant::now());
        (grants_changed, tick)
    });
    finish_tick_result_with_cancel(
        tick,
        BridgeErrorCode::NotConnected,
        "Target pane closed while approval was pending.",
        AuditDecision::Blocked,
        cx,
    );
    if changed {
        notify_all_windows(cx);
    }
}

/// Invalidate grants bound to a pane, its bookmark, any tmux gateway/child peers, AND any open
/// pane across all windows sharing the same `ssh_conn_id` or `bookmark_id` when Observe mode is
/// enabled, and immediately revoke matching pending approvals and in-flight work.
///
/// Invalidates the passed `pane_ids` and `bookmark_ids` synchronously (without borrowing any
/// `Root`), and defers the cross-window shared-connection scan via `cx.defer` so calling this
/// from inside `&mut Root` (`toggle_observe_pane`) can never double-borrow `Root`.
pub fn on_observe_enabled(
    pane_ids: &[u64],
    bookmark_ids: &[String],
    ssh_conn_id: Option<u64>,
    cx: &mut App,
) {
    if cx.try_global::<AppRuntime>().is_none() {
        return;
    }
    let (changed, tick) = cx.update_global::<AppRuntime, _>(|rt, _| {
        rt.mcp_bridge
            .trip_cancels_matching_observe(pane_ids, bookmark_ids, ssh_conn_id);
        let grants_changed = rt.mcp_bridge.grants.invalidate_many(pane_ids, bookmark_ids);
        let tick = rt.mcp_bridge.approvals.revoke_where(
            |p| p.matches_observe(pane_ids, bookmark_ids, ssh_conn_id),
            Instant::now(),
        );
        (grants_changed, tick)
    });
    finish_tick_result_with_cancel(
        tick,
        BridgeErrorCode::ObserveMode,
        "Target session entered Observe mode while approval was pending.",
        AuditDecision::Blocked,
        cx,
    );
    if changed {
        notify_all_windows(cx);
    }

    let conn_id = ssh_conn_id.filter(|&id| id != 0);
    if conn_id.is_some() || !bookmark_ids.is_empty() {
        let seed_panes: Vec<u64> = pane_ids.to_vec();
        let seed_bookmarks: Vec<String> = bookmark_ids.to_vec();
        cx.defer(move |cx| {
            if cx.try_global::<AppRuntime>().is_none() {
                return;
            }
            let mut extra_panes = seed_panes;
            let mut extra_bookmarks = seed_bookmarks;
            for p in collect_open_observe_panes(cx) {
                let matches_conn = conn_id.is_some_and(|cid| p.ssh_conn_id == Some(cid));
                let matches_bm = p
                    .bookmark_id
                    .as_deref()
                    .is_some_and(|b| extra_bookmarks.iter().any(|x| x == b));
                if matches_conn || matches_bm {
                    if !extra_panes.contains(&p.pane_id) {
                        extra_panes.push(p.pane_id);
                    }
                    if let Some(bm) = p.bookmark_id
                        && !extra_bookmarks.contains(&bm)
                    {
                        extra_bookmarks.push(bm);
                    }
                }
            }
            let (more_changed, more_tick) = cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.mcp_bridge.trip_cancels_matching_observe(
                    &extra_panes,
                    &extra_bookmarks,
                    conn_id,
                );
                let grants_changed = rt
                    .mcp_bridge
                    .grants
                    .invalidate_many(&extra_panes, &extra_bookmarks);
                let tick = rt.mcp_bridge.approvals.revoke_where(
                    |p| p.matches_observe(&extra_panes, &extra_bookmarks, conn_id),
                    Instant::now(),
                );
                (grants_changed, tick)
            });
            finish_tick_result_with_cancel(
                more_tick,
                BridgeErrorCode::ObserveMode,
                "Target session entered Observe mode while approval was pending.",
                AuditDecision::Blocked,
                cx,
            );
            if more_changed {
                notify_all_windows(cx);
            }
        });
    }
}

/// Invalidate any session grant whose target has become Production after bookmark/label/profile
/// edits. Deferred onto the next App turn so callers holding `&mut Root` never double-borrow a
/// window, and bookmark store reads run off the GPUI UI thread.
pub fn on_env_labels_changed(cx: &mut App) {
    cx.defer(run_env_labels_changed);
}

fn run_env_labels_changed(cx: &mut App) {
    if cx.try_global::<AppRuntime>().is_none() {
        return;
    }
    let keys: Vec<SessionGrantKey> = cx
        .try_global::<AppRuntime>()
        .map(|rt| {
            rt.mcp_bridge
                .grants
                .list()
                .iter()
                .map(|g| g.key.clone())
                .collect()
        })
        .unwrap_or_default();
    if keys.is_empty() {
        return;
    }

    let mut prod_panes = HashSet::new();
    let mut bookmark_keys = Vec::new();
    for key in keys {
        match key.target {
            GrantTarget::Pane(pid) => {
                if pane_is_prod_now(pid, cx) {
                    prod_panes.insert(pid);
                }
            }
            GrantTarget::Bookmark(bm) => {
                if !bookmark_keys.contains(&bm) {
                    bookmark_keys.push(bm);
                }
            }
        }
    }

    if !prod_panes.is_empty() {
        let changed = cx.update_global::<AppRuntime, _>(|rt, _| {
            rt.mcp_bridge
                .grants
                .invalidate_if_prod(|_| false, |pid| prod_panes.contains(&pid))
        });
        if changed {
            notify_all_windows(cx);
        }
    }

    if bookmark_keys.is_empty() {
        return;
    }
    let Some(svc) = app::services(cx) else {
        return;
    };
    let (settings, profiles) = cx
        .try_global::<AppRuntime>()
        .map(|rt| (rt.settings.clone(), rt.profiles.clone()))
        .unwrap_or_else(|| (Arc::new(AppSettings::default()), Arc::new(Vec::new())));
    let store = svc.store().clone();
    let rx = spawn_store_io("mcp-env-check", move || {
        let mut prod_bookmarks = HashSet::new();
        for bm in bookmark_keys {
            if bookmark_env_is_prod_in_store(&store, &settings, &profiles, &bm)
                .is_some_and(|(is_prod, _)| is_prod)
            {
                prod_bookmarks.insert(bm);
            }
        }
        prod_bookmarks
    });
    cx.spawn(async move |cx| {
        let Ok(prod_bookmarks) = rx.await else {
            return;
        };
        if prod_bookmarks.is_empty() {
            return;
        }
        let _ = cx.update(|cx| {
            if cx.try_global::<AppRuntime>().is_none() {
                return;
            }
            let changed = cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.mcp_bridge
                    .grants
                    .invalidate_if_prod(|bm| prod_bookmarks.contains(bm), |_| false)
            });
            if changed {
                notify_all_windows(cx);
            }
        });
    })
    .detach();
}

/// Clear all active MCP session grants immediately when the vault locks.
pub fn on_vault_locked(cx: &mut App) {
    if cx.try_global::<AppRuntime>().is_none() {
        return;
    }
    let cleared = cx.update_global::<AppRuntime, _>(|rt, _| rt.mcp_bridge.grants.clear());
    if cleared > 0 {
        notify_all_windows(cx);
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
        let modal = cx.update_global::<AppRuntime, _>(|rt, _| {
            rt.mcp_bridge.stop("Live MCP bridge disabled in Settings.")
        });
        close_modal_ref(modal, cx);
        notify_all_windows(cx);
        return;
    }

    let (already_running, modal_to_close, revoked_ticks) =
        cx.update_global::<AppRuntime, _>(|rt, _| {
            if rt.mcp_bridge.server.is_some() {
                let mut modal = None;
                let mut revoked_ticks = Vec::new();
                if rt.mcp_bridge.caps != desired {
                    let push_mode = desired.mode;
                    let push_sftp_read = desired.sftp_read;
                    let push_ops_meta = desired.ops_meta;
                    let push_resources = desired.resources;
                    let push_block_prod = desired.block_prod_act;
                    let push_send = desired.send_to_pane;
                    let push_sftp_write = desired.sftp_write;
                    let push_disabled = desired.disabled_tools.clone();
                    let (m, ticks) = rt
                        .mcp_bridge
                        .apply_caps_transition(desired.clone(), Instant::now());
                    modal = m;
                    revoked_ticks = ticks;
                    if let Some(server) = &rt.mcp_bridge.server {
                        server.broadcast(BridgePush::ToolsChanged {
                            mode: push_mode,
                            sftp_read: push_sftp_read,
                            ops_meta: push_ops_meta,
                            resources: push_resources,
                            block_prod_act: push_block_prod,
                            send_to_pane: push_send,
                            sftp_write: push_sftp_write,
                            disabled_tools: push_disabled,
                        });
                    }
                }
                (true, modal, revoked_ticks)
            } else {
                (false, None, Vec::new())
            }
        });
    close_modal_ref(modal_to_close, cx);
    for revoked in revoked_ticks {
        finish_tick_result_with_cancel(
            revoked.tick,
            revoked.cancel_code,
            revoked.cancel_message,
            revoked.cancel_audit,
            cx,
        );
    }
    if already_running {
        notify_all_windows(cx);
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
                let mask = desired.to_mask();
                rt.mcp_bridge.caps = desired;
                rt.mcp_bridge.cap_mask.store(mask, Ordering::SeqCst);
                rt.mcp_bridge.server = Some(server);
                rt.mcp_bridge.task = Some(task);
            });
            notify_all_windows(cx);
        }
        Err(e) => {
            eprintln!("nekoterm: could not start live MCP bridge: {e}");
        }
    }
}

/// Stop the live MCP bridge immediately (called when quitting the application).
pub fn stop_bridge(cx: &mut App) {
    if cx.try_global::<AppRuntime>().is_some() {
        let modal =
            cx.update_global::<AppRuntime, _>(|rt, _| rt.mcp_bridge.stop("NekoTerm is quitting."));
        close_modal_ref(modal, cx);
    }
}

// ---------------------------------------------------------------------------
// Live Environment, Observe, and Target Resolution Helpers
// ---------------------------------------------------------------------------

/// Resolve whether `bookmark_id` currently classifies as Production from live store + settings +
/// profiles (bookmark > folder chain > profile), matching NekoTerm's environment label hierarchy.
pub fn bookmark_env_is_prod_in_store(
    store: &nekoterm_store::Store,
    settings: &AppSettings,
    profiles: &[Profile],
    bookmark_id: &str,
) -> Option<(bool, Option<String>)> {
    let bm = store.get_bookmark(bookmark_id).ok()?;
    let groups = store.list_groups().unwrap_or_default();
    let group_map: HashMap<String, (Option<String>, Option<String>)> = groups
        .into_iter()
        .map(|g| {
            (
                g.id,
                (
                    g.parent_id,
                    env_label::of_extra(&g.extra).map(str::to_string),
                ),
            )
        })
        .collect();
    let folder_chain =
        env_label::folder_chain(bm.group_id.as_deref(), |id| group_map.get(id).cloned());
    let bm_label = env_label::of_extra(&bm.extra).map(str::to_string);
    let profile_label = bm
        .profile_id
        .as_deref()
        .and_then(|pid| profiles.iter().find(|p| p.id == pid))
        .and_then(|p| p.values.get(env_label::PROFILE_KEY))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let all = env_label::labels(settings.extra.get(env_label::SETTING_KEY));
    let mut candidates: Vec<Option<&str>> = Vec::with_capacity(2 + folder_chain.len());
    candidates.push(bm_label.as_deref());
    for f in &folder_chain {
        candidates.push(f.as_deref());
    }
    candidates.push(profile_label.as_deref());
    match env_label::resolve(&all, candidates) {
        Some(lbl) => Some((lbl.id == env_label::PRODUCTION, Some(lbl.name.clone()))),
        None => Some((false, None)),
    }
}

/// Off-thread bookmark + environment label metadata read for `open_session`.
struct StoreOpenSessionInfo {
    title: String,
    protocol: String,
    destination_key: Option<String>,
    target_summary: String,
    session: nekoterm_store::Session,
    is_prod: bool,
    env_label: Option<String>,
}

impl StoreOpenSessionInfo {
    fn target_pin(&self) -> OpenSessionTargetPin {
        OpenSessionTargetPin {
            protocol: self.protocol.clone(),
            destination_key: self.destination_key.clone(),
            target_summary: self.target_summary.clone(),
            session: self.session.clone(),
        }
    }
}

fn lookup_open_session_in_store(
    store: &nekoterm_store::Store,
    settings: &AppSettings,
    profiles: &[Profile],
    bookmark_id: &str,
) -> Result<StoreOpenSessionInfo, BridgeError> {
    let Ok(bm) = store.get_bookmark(bookmark_id) else {
        return Err(BridgeError::new(
            BridgeErrorCode::InvalidTarget,
            "Bookmark not found.",
        ));
    };
    let (is_prod, env_label) =
        bookmark_env_is_prod_in_store(store, settings, profiles, bookmark_id)
            .unwrap_or((false, None));
    let title = clean_ansi_line(&bm.title, 120);
    let protocol = bm.session.kind_str().to_string();
    let destination_key = bm.session.destination_key();
    let host = clean_ansi_line(bm.session.host(), 160);
    let user = clean_ansi_line(bm.session.username(), 64);
    let target_summary = if !host.is_empty() && !user.is_empty() {
        format!("{title} ({user}@{host})")
    } else if !host.is_empty() {
        format!("{title} ({host})")
    } else {
        title.clone()
    };
    Ok(StoreOpenSessionInfo {
        title,
        protocol,
        destination_key,
        target_summary,
        session: bm.session,
        is_prod,
        env_label,
    })
}

fn build_open_session_target(
    bookmark_id: &str,
    info: &StoreOpenSessionInfo,
    open_panes: &[OpenPaneObserveInfo],
) -> ActTargetInfo {
    let is_observe = any_matching_pane_observe(None, Some(bookmark_id), None, open_panes);
    ActTargetInfo {
        tool: ActToolKind::OpenSession,
        target_summary: info.target_summary.clone(),
        grant_key: SessionGrantKey::bookmark(GrantScope::OpenSession, bookmark_id),
        pane_id: None,
        bookmark_id: Some(bookmark_id.to_string()),
        is_private: false,
        is_observe,
        is_prod: info.is_prod,
        env_label: info.env_label.clone(),
        command: None,
    }
}

fn pane_is_prod_now(pane_id: u64, cx: &App) -> bool {
    for (_, _, weak_root) in window_hub::live_roots(cx) {
        if let Some(root) = weak_root.upgrade()
            && let Some(env) = root.read(cx).mcp_pane_env(pane_id, cx)
        {
            return env.is_production;
        }
    }
    false
}

fn collect_open_observe_panes(cx: &App) -> Vec<OpenPaneObserveInfo> {
    let mut out = Vec::new();
    for (_, _, weak_root) in window_hub::live_roots(cx) {
        if let Some(root) = weak_root.upgrade() {
            out.extend(root.read(cx).mcp_collect_observe_panes(cx));
        }
    }
    out
}

/// Resolved live SSH pane details returned by `Root::mcp_inspect_ssh_*`.
pub(crate) struct ResolvedSshPane {
    pub pane_id: u64,
    pub conn: Arc<SshConnection>,
    pub bookmark_id: Option<String>,
    pub target_summary: String,
    pub is_prod: bool,
    pub env_label: Option<String>,
}

/// Resolved live interactive terminal pane details returned by `Root::mcp_inspect_input_pane`.
pub(crate) struct ResolvedInputPane {
    pub pane_id: u64,
    pub session_token: u64,
    pub ssh_conn_id: Option<u64>,
    pub bookmark_id: Option<String>,
    pub target_summary: String,
    pub is_prod: bool,
    pub env_label: Option<String>,
}

fn resolve_input_pane(pane_id: u64, cx: &App) -> Result<ResolvedInputPane, BridgeError> {
    for (_, _, weak_root) in window_hub::live_roots(cx) {
        if let Some(root) = weak_root.upgrade()
            && let Some(res) = root.read(cx).mcp_inspect_input_pane(pane_id, cx)
        {
            return res;
        }
    }
    Err(BridgeError::new(
        BridgeErrorCode::PaneNotFound,
        "Pane not found.",
    ))
}

fn finalize_send_to_pane_target(
    resolved: ResolvedInputPane,
    text: &str,
    store_env: Option<(bool, Option<String>)>,
    open_panes: &[OpenPaneObserveInfo],
) -> ActTargetInfo {
    let is_observe = any_matching_pane_observe(
        Some(resolved.pane_id),
        resolved.bookmark_id.as_deref(),
        resolved.ssh_conn_id,
        open_panes,
    );
    let (store_prod, store_label) = store_env.unwrap_or((false, None));
    let (is_prod, env_label_name) = merge_env_prod(
        resolved.is_prod,
        resolved.env_label,
        store_prod,
        store_label,
    );
    ActTargetInfo {
        tool: ActToolKind::SendToPane,
        target_summary: clean_ansi_line(&resolved.target_summary, 160),
        grant_key: SessionGrantKey::pane(GrantScope::SendToPane, resolved.pane_id),
        pane_id: Some(resolved.pane_id),
        bookmark_id: resolved.bookmark_id,
        is_private: false,
        is_observe,
        is_prod,
        env_label: env_label_name,
        command: (!text.is_empty()).then(|| text.to_string()),
    }
}

fn finalize_sftp_act_target(
    tool: ActToolKind,
    resolved: ResolvedSshPane,
    requested_bookmark_id: Option<&str>,
    path: &str,
    store_env: Option<(bool, Option<String>)>,
    open_panes: &[OpenPaneObserveInfo],
) -> (Arc<SshConnection>, ActTargetInfo) {
    let is_observe = any_matching_pane_observe(
        Some(resolved.pane_id),
        resolved.bookmark_id.as_deref().or(requested_bookmark_id),
        Some(resolved.conn.id()),
        open_panes,
    );
    let (store_prod, store_label) = store_env.unwrap_or((false, None));
    let (is_prod, env_label_name) = merge_env_prod(
        resolved.is_prod,
        resolved.env_label,
        store_prod,
        store_label,
    );
    let grant_key = resolved
        .bookmark_id
        .clone()
        .map(|bm| SessionGrantKey::bookmark(GrantScope::SftpWrite, bm))
        .unwrap_or_else(|| SessionGrantKey::pane(GrantScope::SftpWrite, resolved.pane_id));
    let host_part = clean_ansi_line(&resolved.target_summary, 96);
    let path_part = clean_ansi_line(path, 96);
    let target_summary = clean_ansi_line(&format!("{host_part}:{path_part}"), 160);
    let info = ActTargetInfo {
        tool,
        target_summary,
        grant_key,
        pane_id: Some(resolved.pane_id),
        bookmark_id: resolved.bookmark_id,
        is_private: false,
        is_observe,
        is_prod,
        env_label: env_label_name,
        command: None,
    };
    (resolved.conn, info)
}

fn validate_sftp_file_mutation_path(path: &str) -> Result<(), BridgeError> {
    validate_sftp_path(path)?;
    if path.chars().any(char::is_control) {
        return Err(BridgeError::new(
            BridgeErrorCode::InvalidParams,
            "SFTP file path must not contain control characters.",
        ));
    }
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "/" || path.ends_with('/') {
        return Err(BridgeError::new(
            BridgeErrorCode::InvalidParams,
            "SFTP path must name a regular file, not '/' or an empty path.",
        ));
    }
    let last = trimmed.rsplit('/').next().unwrap_or("");
    if last.is_empty() || last == "." || last == ".." {
        return Err(BridgeError::new(
            BridgeErrorCode::InvalidParams,
            "SFTP path must name a regular file (not '.' or '..').",
        ));
    }
    Ok(())
}

/// Merge live SSH pane matches across windows for `bookmark_id` so a Production classification in
/// Window 2 is never shadowed by a non-Production match in Window 1.
fn merge_resolved_ssh_panes(
    matches: impl IntoIterator<Item = ResolvedSshPane>,
) -> Option<ResolvedSshPane> {
    let mut chosen: Option<ResolvedSshPane> = None;
    for next in matches {
        if let Some(ref mut cur) = chosen {
            let (is_prod, env_label) = merge_env_prod(
                cur.is_prod,
                cur.env_label.take(),
                next.is_prod,
                next.env_label,
            );
            cur.is_prod = is_prod;
            cur.env_label = env_label;
        } else {
            chosen = Some(next);
        }
    }
    chosen
}

/// Purely in-memory resolution of the live SSH pane/connection across ALL open windows (never
/// touches SQLite on the GPUI UI thread).
fn resolve_ssh_exec_live_panes(
    pane_id: Option<u64>,
    bookmark_id: Option<&str>,
    cx: &App,
) -> Result<ResolvedSshPane, BridgeError> {
    if let Some(pid) = pane_id {
        let mut found = None;
        for (_, _, weak_root) in window_hub::live_roots(cx) {
            if let Some(root) = weak_root.upgrade()
                && let Some(res) = root.read(cx).mcp_inspect_ssh_pane(pid, cx)
            {
                found = Some(res);
                break;
            }
        }
        match found {
            Some(Ok(r)) => Ok(r),
            Some(Err(err)) => Err(err),
            None => Err(BridgeError::new(
                BridgeErrorCode::PaneNotFound,
                "Pane not found.",
            )),
        }
    } else if let Some(bm_id) = bookmark_id.map(str::trim).filter(|s| !s.is_empty()) {
        let mut matches = Vec::new();
        for (_, _, weak_root) in window_hub::live_roots(cx) {
            if let Some(root) = weak_root.upgrade()
                && let Some(r) = root.read(cx).mcp_inspect_ssh_bookmark(bm_id, cx)
            {
                matches.push(r);
            }
        }
        merge_resolved_ssh_panes(matches).ok_or_else(|| {
            BridgeError::new(
                BridgeErrorCode::NotConnected,
                "No active non-Private SSH connection for this bookmark. Call open_session first.",
            )
        })
    } else {
        Err(BridgeError::new(
            BridgeErrorCode::InvalidParams,
            "Either 'pane_id' or 'bookmark_id' is required.",
        ))
    }
}

fn finalize_ssh_exec_target(
    resolved: ResolvedSshPane,
    requested_bookmark_id: Option<&str>,
    command: &str,
    store_env: Option<(bool, Option<String>)>,
    open_panes: &[OpenPaneObserveInfo],
) -> (Arc<SshConnection>, ActTargetInfo) {
    let is_observe = any_matching_pane_observe(
        Some(resolved.pane_id),
        resolved.bookmark_id.as_deref().or(requested_bookmark_id),
        Some(resolved.conn.id()),
        open_panes,
    );
    let (store_prod, store_label) = store_env.unwrap_or((false, None));
    let (is_prod, env_label_name) = merge_env_prod(
        resolved.is_prod,
        resolved.env_label,
        store_prod,
        store_label,
    );
    let grant_key = resolved
        .bookmark_id
        .clone()
        .map(|bm| SessionGrantKey::bookmark(GrantScope::SshExec, bm))
        .unwrap_or_else(|| SessionGrantKey::pane(GrantScope::SshExec, resolved.pane_id));

    let info = ActTargetInfo {
        tool: ActToolKind::SshExec,
        target_summary: clean_ansi_line(&resolved.target_summary, 160),
        grant_key,
        pane_id: Some(resolved.pane_id),
        bookmark_id: resolved.bookmark_id,
        is_private: false,
        is_observe,
        is_prod,
        env_label: env_label_name,
        command: Some(command.to_string()),
    };
    (resolved.conn, info)
}

// ---------------------------------------------------------------------------
// Approval Queue & Modal Orchestration
// ---------------------------------------------------------------------------

fn ensure_queue_timer(cx: &mut App) {
    let needs_timer = cx.try_global::<AppRuntime>().is_some_and(|rt| {
        !rt.mcp_bridge.approvals.is_empty() && rt.mcp_bridge.queue_timer.is_none()
    });
    if !needs_timer {
        return;
    }
    let timer = cx.spawn(async move |cx| {
        loop {
            cx.background_executor().timer(QUEUE_TICK_INTERVAL).await;
            let keep_running = cx
                .update(|cx| {
                    tick_approval_queue(cx);
                    cx.try_global::<AppRuntime>()
                        .is_some_and(|rt| !rt.mcp_bridge.approvals.is_empty())
                })
                .unwrap_or(false);
            if !keep_running {
                let _ = cx.update(|cx| {
                    if cx.try_global::<AppRuntime>().is_some() {
                        cx.update_global::<AppRuntime, _>(|rt, _| {
                            rt.mcp_bridge.queue_timer = None;
                        });
                    }
                });
                break;
            }
        }
    });
    cx.update_global::<AppRuntime, _>(|rt, _| {
        rt.mcp_bridge.queue_timer = Some(timer);
    });
}

fn respond_tick_items(
    audit: &mut AuditLog,
    timed_out: Vec<policy::QueuedApproval<PendingApproval>>,
    cancelled: Vec<policy::QueuedApproval<PendingApproval>>,
    cancel_code: BridgeErrorCode,
    cancel_message: &str,
    cancel_audit: AuditDecision,
) {
    for item in timed_out {
        let p = item.payload;
        let dur = u64::try_from(p.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        audit.record(
            p.target.tool.as_str(),
            &p.target.target_summary,
            AuditDecision::TimedOut,
            dur,
        );
        p.incoming.respond(BridgeResponse::Error(BridgeError::new(
            BridgeErrorCode::ApprovalTimedOut,
            "Approval prompt timed out after 60 seconds.",
        )));
    }

    for item in cancelled {
        let p = item.payload;
        let dur = u64::try_from(p.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        audit.record(
            p.target.tool.as_str(),
            &p.target.target_summary,
            cancel_audit,
            dur,
        );
        p.incoming.respond(BridgeResponse::Error(BridgeError::new(
            cancel_code,
            cancel_message,
        )));
    }
}

fn finish_tick_result(tick: QueueTickResult<PendingApproval>, cx: &mut App) {
    finish_tick_result_with_cancel(
        tick,
        BridgeErrorCode::Revoked,
        "MCP client disconnected while approval was pending.",
        AuditDecision::Revoked,
        cx,
    );
}

fn finish_tick_result_with_cancel(
    tick: QueueTickResult<PendingApproval>,
    cancel_code: BridgeErrorCode,
    cancel_message: &str,
    cancel_audit: AuditDecision,
    cx: &mut App,
) {
    let modal_to_close = if let Some(dropped_id) = tick.dropped_active_id {
        cx.update_global::<AppRuntime, _>(|rt, _| {
            if rt
                .mcp_bridge
                .active_modal
                .is_some_and(|(aid, _, _)| aid == dropped_id)
            {
                rt.mcp_bridge.active_modal.take()
            } else {
                None
            }
        })
    } else {
        None
    };

    let had_items = !tick.timed_out.is_empty() || !tick.cancelled.is_empty();
    if had_items {
        cx.update_global::<AppRuntime, _>(|rt, _| {
            respond_tick_items(
                &mut rt.mcp_bridge.audit,
                tick.timed_out,
                tick.cancelled,
                cancel_code,
                cancel_message,
                cancel_audit,
            );
        });
    }

    close_modal_ref(modal_to_close, cx);
    if tick.newly_active_id.is_some() {
        cx.defer(show_active_approval);
    }
    if had_items || tick.dropped_active_id.is_some() || tick.newly_active_id.is_some() {
        notify_all_windows(cx);
    }
}

fn tick_approval_queue(cx: &mut App) {
    if cx.try_global::<AppRuntime>().is_none() {
        return;
    }
    let tick =
        cx.update_global::<AppRuntime, _>(|rt, _| rt.mcp_bridge.approvals.tick(Instant::now()));
    finish_tick_result(tick, cx);
}

fn build_active_approval_spec(cx: &App) -> Option<(u64, ConfirmSpec)> {
    cx.try_global::<AppRuntime>().and_then(|rt| {
        if rt.mcp_bridge.active_modal.is_some() || !rt.mcp_bridge.approvals.needs_modal() {
            return None;
        }
        let active = rt.mcp_bridge.approvals.active()?;
        let p = &active.payload;
        let id = active.id;
        let mut details = vec![DetailLine {
            label: "Target".into(),
            text: display_text(&p.target.target_summary, 160),
            danger: false,
        }];
        if p.target.is_prod {
            details.push(DetailLine {
                label: "Environment".into(),
                text: "Production (PROD)".into(),
                danger: true,
            });
        } else if let Some(lbl) = &p.target.env_label {
            details.push(DetailLine {
                label: "Environment".into(),
                text: display_text(lbl, 60),
                danger: false,
            });
        }
        if let Some(reason) = &p.firewall_reason {
            details.push(DetailLine {
                label: "Prod Shield rule".into(),
                text: display_text(reason, 200),
                danger: true,
            });
        }
        let sftp_lock = crate::prod_shield::sftp_lock_enabled(&rt.settings);
        let mut require_phrase: Option<ConfirmPhrase> = None;
        let (title, message) = match &p.action {
            PendingActAction::OpenSession {
                title: bm_title,
                protocol,
                ..
            } => {
                details.push(DetailLine {
                    label: "Bookmark".into(),
                    text: format!(
                        "{} ({})",
                        display_text(bm_title, 120),
                        display_text(protocol, 24)
                    ),
                    danger: false,
                });
                if p.target.is_prod {
                    (
                        "PROD SHIELD: Allow MCP to open Production session?".to_string(),
                        "An external MCP client asked to open a Production bookmark session in NekoTerm. Review the target before allowing.".to_string(),
                    )
                } else {
                    (
                        "Allow MCP to open session?".to_string(),
                        "An external MCP client asked to open a saved bookmark session in NekoTerm.".to_string(),
                    )
                }
            }
            PendingActAction::SshExec {
                command,
                timeout_secs,
                ..
            } => {
                details.extend(crate::quick_review::detail_rows(command, false));
                details.push(DetailLine {
                    label: "Timeout".into(),
                    text: format!("{timeout_secs} s"),
                    danger: false,
                });
                if p.firewall_reason.is_some() {
                    (
                        "PROD SHIELD: Allow destructive MCP SSH command?".to_string(),
                        "An external MCP client asked to run a command that matched Prod Shield rules. Review every line carefully before allowing.".to_string(),
                    )
                } else if p.target.is_prod {
                    (
                        "PROD SHIELD: Allow MCP SSH command on Production?".to_string(),
                        "An external MCP client asked to run a remote command on a Production host. Review every line carefully before allowing.".to_string(),
                    )
                } else {
                    (
                        "Allow MCP SSH command?".to_string(),
                        "An external MCP client asked to run the non-interactive SSH command below.".to_string(),
                    )
                }
            }
            PendingActAction::SendToPane {
                pane_id,
                text,
                press_enter,
                ..
            } => {
                details.push(DetailLine {
                    label: "Pane".into(),
                    text: format!("#{pane_id}"),
                    danger: false,
                });
                details.extend(crate::quick_review::detail_rows(text, *press_enter));
                if p.firewall_reason.is_some() {
                    (
                        "PROD SHIELD: Allow destructive MCP input to pane?".to_string(),
                        "An external MCP client asked to send text that matched Prod Shield rules into a live terminal pane. Review every character carefully before allowing.".to_string(),
                    )
                } else if p.target.is_prod {
                    (
                        "PROD SHIELD: Allow MCP input into Production pane?".to_string(),
                        "An external MCP client asked to send text into a live Production terminal pane. Review every character carefully before allowing.".to_string(),
                    )
                } else {
                    (
                        "Allow MCP input into terminal pane?".to_string(),
                        "An external MCP client asked to send the text below into a live terminal pane.".to_string(),
                    )
                }
            }
            PendingActAction::SftpWriteFile {
                path,
                content,
                overwrite,
                ..
            } => {
                details.push(DetailLine {
                    label: "Remote path".into(),
                    text: display_text(path, 240),
                    danger: p.target.is_prod && *overwrite,
                });
                details.push(DetailLine {
                    label: "Size".into(),
                    text: format!("{} bytes", content.len()),
                    danger: false,
                });
                details.push(DetailLine {
                    label: "Write mode".into(),
                    text: if *overwrite {
                        "Overwrite existing file (atomic temp file + posix-rename)".into()
                    } else {
                        "Create new file only (refuse if file already exists)".into()
                    },
                    danger: p.target.is_prod && *overwrite,
                });
                if p.target.is_prod && sftp_lock {
                    details.push(DetailLine {
                        label: "SFTP Prod-Lock".into(),
                        text: "Per-call Production confirmation is enforced (no batch overwrite).".into(),
                        danger: true,
                    });
                }
                let (preview_slice, preview_cut) = cap_utf8_head(content, 1024);
                details.extend(crate::quick_review::detail_rows(preview_slice, false));
                if preview_cut {
                    details.push(DetailLine {
                        label: "Preview".into(),
                        text: format!(
                            "Showing first {} of {} bytes.",
                            preview_slice.len(),
                            content.len()
                        ),
                        danger: false,
                    });
                }
                if p.target.is_prod && *overwrite {
                    (
                        "PROD SHIELD: Allow MCP to overwrite Production file?".to_string(),
                        "An external MCP client asked to overwrite a remote file on a Production host over SFTP. Review the path and preview carefully before allowing.".to_string(),
                    )
                } else if p.target.is_prod {
                    (
                        "PROD SHIELD: Allow MCP to write Production file?".to_string(),
                        "An external MCP client asked to write a remote file on a Production host over SFTP. Review the path and preview carefully before allowing.".to_string(),
                    )
                } else if *overwrite {
                    (
                        "Allow MCP to write or overwrite remote file?".to_string(),
                        "An external MCP client asked to write the remote file below over SFTP (atomic replace if it exists).".to_string(),
                    )
                } else {
                    (
                        "Allow MCP to create remote file?".to_string(),
                        "An external MCP client asked to create the remote file below over SFTP.".to_string(),
                    )
                }
            }
            PendingActAction::SftpDelete { path, .. } => {
                details.push(DetailLine {
                    label: "Remote path".into(),
                    text: display_text(path, 240),
                    danger: true,
                });
                details.push(DetailLine {
                    label: "Action".into(),
                    text: "Permanently delete regular file (cannot be undone)".into(),
                    danger: true,
                });
                if p.target.is_prod {
                    if sftp_lock {
                        details.push(DetailLine {
                            label: "SFTP Prod-Lock".into(),
                            text: "Production delete requires typing DELETE to confirm.".into(),
                            danger: true,
                        });
                    }
                    require_phrase = Some(ConfirmPhrase {
                        prompt: "Type DELETE to confirm deleting from Production:".into(),
                        expected: "DELETE".into(),
                    });
                    (
                        "PROD SHIELD: Allow MCP to delete Production file?".to_string(),
                        "An external MCP client asked to permanently delete a remote file on a Production host over SFTP.".to_string(),
                    )
                } else {
                    (
                        "Allow MCP to delete remote file?".to_string(),
                        "An external MCP client asked to permanently delete the remote regular file below over SFTP.".to_string(),
                    )
                }
            }
        };

        let alt = p.allow_session_grant.then(|| ConfirmAlt {
            label: "Allow for this session".into(),
            then: Rc::new(move |_w, cx| {
                // ConfirmDialog invokes `then` inside `window.defer`, which holds the window
                // borrow; defer onto `App` so downstream `handle.update` calls never fail.
                cx.defer(move |cx| resolve_approval_approved(id, true, cx));
            }),
        });
        let confirm_label = if matches!(p.action, PendingActAction::SftpDelete { .. }) {
            "Delete file".to_string()
        } else if p.danger {
            "Allow anyway".to_string()
        } else {
            "Allow once".to_string()
        };
        let spec = ConfirmSpec {
            title,
            message,
            confirm_label,
            cancel_label: None,
            // All external MCP action prompts use `danger: true` (Cancel default + DANGER_GRACE)
            // so a stray Enter can never confirm an external agent request; `p.danger` / `alt`
            // still differentiate PROD/firewall calls (no session grant) from non-PROD safe calls.
            danger: true,
            starts_on_confirm: false,
            unattended: true,
            quiet_period: true,
            alt,
            details,
            require_phrase,
            then: Rc::new(move |_w, cx| {
                // ConfirmDialog invokes `then` inside `window.defer`, which holds the window
                // borrow; defer onto `App` so downstream `handle.update` calls never fail.
                cx.defer(move |cx| resolve_approval_approved(id, false, cx));
            }),
        };
        Some((id, spec))
    })
}

fn fail_closed_active_approval(approval_id: u64, message: &str, cx: &mut App) {
    let taken = cx.update_global::<AppRuntime, _>(|rt, _| {
        if rt
            .mcp_bridge
            .active_modal
            .is_some_and(|(aid, _, _)| aid == approval_id)
        {
            rt.mcp_bridge.active_modal = None;
        }
        rt.mcp_bridge
            .approvals
            .take_active(approval_id, Instant::now())
    });
    if let Some((item, next_tick)) = taken {
        let p = item.payload;
        let dur = u64::try_from(p.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        cx.update_global::<AppRuntime, _>(|rt, _| {
            rt.mcp_bridge.audit.record(
                p.target.tool.as_str(),
                &p.target.target_summary,
                AuditDecision::Denied,
                dur,
            );
        });
        p.incoming.respond(BridgeResponse::Error(BridgeError::new(
            BridgeErrorCode::NotConnected,
            message,
        )));
        finish_tick_result(next_tick, cx);
        notify_all_windows(cx);
    }
}

/// Ordered candidate windows: active window first, then remaining live windows (deduped).
fn ordered_live_roots(
    cx: &App,
) -> Vec<(
    WindowId,
    gpui::AnyWindowHandle,
    gpui::WeakEntity<crate::root::Root>,
)> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if let Some((wid, handle, root)) = window_hub::active_root(cx) {
        seen.insert(wid);
        out.push((wid, handle, root.downgrade()));
    }
    for (wid, handle, weak) in window_hub::live_roots(cx) {
        if seen.insert(wid) {
            out.push((wid, handle, weak));
        }
    }
    out
}

/// Pump any pending MCP approval that deferred while another modal was open on all windows.
/// Called by `Root::remove_modal` whenever `self.modals.is_empty()`.
pub fn pump_pending_approval(cx: &mut App) {
    let should_show = cx.try_global::<AppRuntime>().is_some_and(|rt| {
        rt.mcp_bridge.active_modal.is_none() && rt.mcp_bridge.approvals.needs_modal()
    });
    if should_show {
        show_active_approval(cx);
    }
}

fn show_active_approval(cx: &mut App) {
    let Some((approval_id, _)) = build_active_approval_spec(cx) else {
        return;
    };
    // Always keep the 60 s timeout & disconnect sweep alive whenever an approval is active, even
    // while waiting for an existing user modal to close.
    ensure_queue_timer(cx);

    let candidates = ordered_live_roots(cx);
    let mut open_non_closing = 0usize;
    let mut modal_free: Vec<(WindowId, gpui::AnyWindowHandle)> = Vec::new();
    for (wid, handle, weak) in candidates {
        let Some(root) = weak.upgrade() else {
            continue;
        };
        let r = root.read(cx);
        if r.is_closing_window() {
            continue;
        }
        open_non_closing += 1;
        if r.can_show_mcp_approval() {
            modal_free.push((wid, handle));
        }
    }

    if open_non_closing == 0 {
        fail_closed_active_approval(
            approval_id,
            "No open NekoTerm window is available to show the approval prompt.",
            cx,
        );
        return;
    }

    if modal_free.is_empty() {
        // Every open window currently has another modal open: never stack over it. Leave active
        // queued with the 60 s timer running until `Root::remove_modal` pumps us.
        notify_all_windows(cx);
        return;
    }

    for (win_id, handle) in modal_free {
        let Some((_, spec)) = build_active_approval_spec(cx) else {
            return;
        };
        let opened_modal: Option<(u64, bool)> = handle
            .update(cx, |view, window, cx| {
                let root = view.downcast::<crate::root::Root>().ok()?;
                let is_active = window.is_window_active();
                let modal_id = root.update(cx, |r, cx| {
                    r.open_mcp_approval_dialog(approval_id, spec, window, cx)
                })?;
                Some((modal_id, is_active))
            })
            .ok()
            .flatten();

        if let Some((modal_id, is_window_active)) = opened_modal {
            cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.mcp_bridge.active_modal = Some((approval_id, win_id, modal_id));
            });
            // Gentle OS attention cue when unfocused: NEVER steal window focus.
            if !is_window_active {
                let notify_mode = cx
                    .try_global::<AppRuntime>()
                    .map(|rt| crate::notifications::chosen(&rt.settings))
                    .unwrap_or_default();
                if notify_mode != crate::notifications::NotifyMode::Off {
                    #[cfg(not(test))]
                    if crate::bell::HAS_SOUND {
                        crate::bell::ring();
                    }
                    window_hub::toast_active(
                        ToastLevel::Warning,
                        "MCP approval prompt waiting in NekoTerm.".into(),
                        cx,
                    );
                }
            }
            ensure_queue_timer(cx);
            notify_all_windows(cx);
            return;
        }
    }

    // All modal-free candidate windows failed to open the dialog: fail closed immediately so the
    // approval queue can never wedge on this item.
    fail_closed_active_approval(
        approval_id,
        "Could not open approval prompt in any NekoTerm window.",
        cx,
    );
}

/// Called by `Root::remove_modal` or `Root::begin_window_shutdown` when a
/// `ModalRole::McpApproval(approval_id)` modal closes.
///
/// * When `accepted == true` (user clicked Confirm or Alt right before `CloseDialog`), keeps the
///   entry intact for the deferred `resolve_approval_approved` callback and marks it accepted so
///   `pump_pending_approval` does not re-open a duplicate modal.
/// * When `accepted == false` (Cancel, Escape, backdrop click, or window close), responds with
///   [`BridgeErrorCode::UserDeclined`], records `Denied`, and promotes the next waiting FIFO item.
pub fn on_approval_modal_closed(approval_id: u64, accepted: bool, cx: &mut App) {
    if cx.try_global::<AppRuntime>().is_none() {
        return;
    }
    let taken = cx.update_global::<AppRuntime, _>(|rt, _| {
        if rt
            .mcp_bridge
            .active_modal
            .is_some_and(|(aid, _, _)| aid == approval_id)
        {
            rt.mcp_bridge.active_modal = None;
        }
        rt.mcp_bridge
            .approvals
            .handle_modal_closed(approval_id, accepted, Instant::now())
    });
    if let Some((item, next_tick)) = taken {
        let p = item.payload;
        let dur = u64::try_from(p.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        cx.update_global::<AppRuntime, _>(|rt, _| {
            rt.mcp_bridge.audit.record(
                p.target.tool.as_str(),
                &p.target.target_summary,
                AuditDecision::Denied,
                dur,
            );
        });
        p.incoming.respond(BridgeResponse::Error(BridgeError::new(
            BridgeErrorCode::UserDeclined,
            "User declined the MCP action.",
        )));
        finish_tick_result(next_tick, cx);
        notify_all_windows(cx);
    }
}

fn resolve_approval_approved(approval_id: u64, wants_session_grant: bool, cx: &mut App) {
    if cx.try_global::<AppRuntime>().is_none() {
        return;
    }
    let taken = cx.update_global::<AppRuntime, _>(|rt, _| {
        if rt
            .mcp_bridge
            .active_modal
            .is_some_and(|(aid, _, _)| aid == approval_id)
        {
            rt.mcp_bridge.active_modal = None;
        }
        rt.mcp_bridge
            .approvals
            .take_active(approval_id, Instant::now())
    });
    let Some((item, next_tick)) = taken else {
        return;
    };

    // Promote the next waiting FIFO prompt immediately while this approved request runs its
    // off-thread store verification / execution.
    finish_tick_result(next_tick, cx);
    notify_all_windows(cx);

    let p = item.payload;
    let cancel = item.cancel;
    match p.action {
        PendingActAction::OpenSession {
            bookmark_id,
            focus,
            expected_target,
            ..
        } => {
            let Some(svc) = app::services(cx) else {
                let dur = u64::try_from(p.started.elapsed().as_millis()).unwrap_or(u64::MAX);
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    rt.mcp_bridge.audit.record(
                        "open_session",
                        &p.target.target_summary,
                        AuditDecision::Blocked,
                        dur,
                    );
                });
                p.incoming.respond(BridgeResponse::Error(BridgeError::new(
                    BridgeErrorCode::NotConnected,
                    "Bookmark store is not ready.",
                )));
                return;
            };
            let (settings, profiles) = cx
                .try_global::<AppRuntime>()
                .map(|rt| (rt.settings.clone(), rt.profiles.clone()))
                .unwrap_or_else(|| (Arc::new(AppSettings::default()), Arc::new(Vec::new())));
            let store = svc.store().clone();
            let bm_for_bg = bookmark_id.clone();
            let rx = spawn_store_io("mcp-open-recheck", move || {
                lookup_open_session_in_store(&store, &settings, &profiles, &bm_for_bg)
            });
            let fallback_summary = p.target.target_summary;
            let snapshot = p.snapshot;
            let started = p.started;
            let incoming = p.incoming;
            cx.spawn(async move |cx| {
                let lookup = rx.await.unwrap_or_else(|_| {
                    Err(BridgeError::new(
                        BridgeErrorCode::InternalError,
                        "Bookmark lookup worker terminated unexpectedly.",
                    ))
                });
                let _ = cx.update(|cx| {
                    finish_approved_open_session(
                        bookmark_id,
                        focus,
                        *expected_target,
                        fallback_summary,
                        lookup,
                        snapshot,
                        wants_session_grant,
                        cancel,
                        started,
                        incoming,
                        cx,
                    );
                });
            })
            .detach();
        }
        PendingActAction::SshExec {
            pane_id,
            bookmark_id,
            expected_conn_id,
            command,
            timeout_secs,
            max_bytes,
        } => {
            let live_pane = match resolve_ssh_exec_live_panes(pane_id, bookmark_id.as_deref(), cx) {
                Ok(r) => r,
                Err(err) => {
                    let dur = u64::try_from(p.started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    cx.update_global::<AppRuntime, _>(|rt, _| {
                        rt.mcp_bridge.audit.record(
                            "ssh_exec",
                            &p.target.target_summary,
                            AuditDecision::Blocked,
                            dur,
                        );
                    });
                    p.incoming.respond(BridgeResponse::Error(err));
                    return;
                }
            };
            let effective_bm = live_pane
                .bookmark_id
                .clone()
                .or_else(|| bookmark_id.clone());
            if let Some(bm_for_bg) = effective_bm
                && let Some(svc) = app::services(cx)
            {
                let (settings, profiles) = cx
                    .try_global::<AppRuntime>()
                    .map(|rt| (rt.settings.clone(), rt.profiles.clone()))
                    .unwrap_or_else(|| (Arc::new(AppSettings::default()), Arc::new(Vec::new())));
                let store = svc.store().clone();
                let rx = spawn_store_io("mcp-exec-recheck", move || {
                    bookmark_env_is_prod_in_store(&store, &settings, &profiles, &bm_for_bg)
                });
                let fallback_summary = p.target.target_summary;
                let snapshot = p.snapshot;
                let started = p.started;
                let incoming = p.incoming;
                cx.spawn(async move |cx| {
                    let store_env = rx.await.ok().flatten();
                    let _ = cx.update(|cx| {
                        finish_approved_ssh_exec(
                            pane_id,
                            bookmark_id,
                            expected_conn_id,
                            command,
                            timeout_secs,
                            max_bytes,
                            fallback_summary,
                            store_env,
                            snapshot,
                            wants_session_grant,
                            cancel,
                            started,
                            incoming,
                            cx,
                        );
                    });
                })
                .detach();
            } else {
                finish_approved_ssh_exec(
                    pane_id,
                    bookmark_id,
                    expected_conn_id,
                    command,
                    timeout_secs,
                    max_bytes,
                    p.target.target_summary,
                    None,
                    p.snapshot,
                    wants_session_grant,
                    cancel,
                    p.started,
                    p.incoming,
                    cx,
                );
            }
        }
        PendingActAction::SendToPane {
            pane_id,
            expected_session_token,
            expected_ssh_conn_id,
            text,
            press_enter,
        } => {
            let live_pane = match resolve_input_pane(pane_id, cx) {
                Ok(r) => r,
                Err(err) => {
                    let dur = u64::try_from(p.started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    cx.update_global::<AppRuntime, _>(|rt, _| {
                        rt.mcp_bridge.audit.record(
                            "send_to_pane",
                            &p.target.target_summary,
                            AuditDecision::Blocked,
                            dur,
                        );
                    });
                    p.incoming.respond(BridgeResponse::Error(err));
                    return;
                }
            };
            if let Some(bm_for_bg) = live_pane.bookmark_id.clone()
                && let Some(svc) = app::services(cx)
            {
                let (settings, profiles) = cx
                    .try_global::<AppRuntime>()
                    .map(|rt| (rt.settings.clone(), rt.profiles.clone()))
                    .unwrap_or_else(|| (Arc::new(AppSettings::default()), Arc::new(Vec::new())));
                let store = svc.store().clone();
                let rx = spawn_store_io("mcp-send-recheck", move || {
                    bookmark_env_is_prod_in_store(&store, &settings, &profiles, &bm_for_bg)
                });
                let fallback_summary = p.target.target_summary;
                let snapshot = p.snapshot;
                let started = p.started;
                let incoming = p.incoming;
                cx.spawn(async move |cx| {
                    let store_env = rx.await.ok().flatten();
                    let _ = cx.update(|cx| {
                        finish_approved_send_to_pane(
                            pane_id,
                            expected_session_token,
                            expected_ssh_conn_id,
                            text,
                            press_enter,
                            fallback_summary,
                            store_env,
                            snapshot,
                            wants_session_grant,
                            cancel,
                            started,
                            incoming,
                            cx,
                        );
                    });
                })
                .detach();
            } else {
                finish_approved_send_to_pane(
                    pane_id,
                    expected_session_token,
                    expected_ssh_conn_id,
                    text,
                    press_enter,
                    p.target.target_summary,
                    None,
                    p.snapshot,
                    wants_session_grant,
                    cancel,
                    p.started,
                    p.incoming,
                    cx,
                );
            }
        }
        PendingActAction::SftpWriteFile {
            pane_id,
            bookmark_id,
            expected_conn_id,
            path,
            content,
            overwrite,
        } => {
            let live_pane = match resolve_ssh_exec_live_panes(pane_id, bookmark_id.as_deref(), cx) {
                Ok(r) => r,
                Err(err) => {
                    let dur = u64::try_from(p.started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    cx.update_global::<AppRuntime, _>(|rt, _| {
                        rt.mcp_bridge.audit.record(
                            "sftp_write_file",
                            &p.target.target_summary,
                            AuditDecision::Blocked,
                            dur,
                        );
                    });
                    p.incoming.respond(BridgeResponse::Error(err));
                    return;
                }
            };
            let effective_bm = live_pane
                .bookmark_id
                .clone()
                .or_else(|| bookmark_id.clone());
            if let Some(bm_for_bg) = effective_bm
                && let Some(svc) = app::services(cx)
            {
                let (settings, profiles) = cx
                    .try_global::<AppRuntime>()
                    .map(|rt| (rt.settings.clone(), rt.profiles.clone()))
                    .unwrap_or_else(|| (Arc::new(AppSettings::default()), Arc::new(Vec::new())));
                let store = svc.store().clone();
                let rx = spawn_store_io("mcp-sftpw-recheck", move || {
                    bookmark_env_is_prod_in_store(&store, &settings, &profiles, &bm_for_bg)
                });
                let fallback_summary = p.target.target_summary;
                let snapshot = p.snapshot;
                let started = p.started;
                let incoming = p.incoming;
                cx.spawn(async move |cx| {
                    let store_env = rx.await.ok().flatten();
                    let _ = cx.update(|cx| {
                        finish_approved_sftp_write_file(
                            pane_id,
                            bookmark_id,
                            expected_conn_id,
                            path,
                            content,
                            overwrite,
                            fallback_summary,
                            store_env,
                            snapshot,
                            wants_session_grant,
                            cancel,
                            started,
                            incoming,
                            cx,
                        );
                    });
                })
                .detach();
            } else {
                finish_approved_sftp_write_file(
                    pane_id,
                    bookmark_id,
                    expected_conn_id,
                    path,
                    content,
                    overwrite,
                    p.target.target_summary,
                    None,
                    p.snapshot,
                    wants_session_grant,
                    cancel,
                    p.started,
                    p.incoming,
                    cx,
                );
            }
        }
        PendingActAction::SftpDelete {
            pane_id,
            bookmark_id,
            expected_conn_id,
            path,
        } => {
            let live_pane = match resolve_ssh_exec_live_panes(pane_id, bookmark_id.as_deref(), cx) {
                Ok(r) => r,
                Err(err) => {
                    let dur = u64::try_from(p.started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    cx.update_global::<AppRuntime, _>(|rt, _| {
                        rt.mcp_bridge.audit.record(
                            "sftp_delete",
                            &p.target.target_summary,
                            AuditDecision::Blocked,
                            dur,
                        );
                    });
                    p.incoming.respond(BridgeResponse::Error(err));
                    return;
                }
            };
            let effective_bm = live_pane
                .bookmark_id
                .clone()
                .or_else(|| bookmark_id.clone());
            if let Some(bm_for_bg) = effective_bm
                && let Some(svc) = app::services(cx)
            {
                let (settings, profiles) = cx
                    .try_global::<AppRuntime>()
                    .map(|rt| (rt.settings.clone(), rt.profiles.clone()))
                    .unwrap_or_else(|| (Arc::new(AppSettings::default()), Arc::new(Vec::new())));
                let store = svc.store().clone();
                let rx = spawn_store_io("mcp-sftpd-recheck", move || {
                    bookmark_env_is_prod_in_store(&store, &settings, &profiles, &bm_for_bg)
                });
                let fallback_summary = p.target.target_summary;
                let snapshot = p.snapshot;
                let started = p.started;
                let incoming = p.incoming;
                cx.spawn(async move |cx| {
                    let store_env = rx.await.ok().flatten();
                    let _ = cx.update(|cx| {
                        finish_approved_sftp_delete(
                            pane_id,
                            bookmark_id,
                            expected_conn_id,
                            path,
                            fallback_summary,
                            store_env,
                            snapshot,
                            cancel,
                            started,
                            incoming,
                            cx,
                        );
                    });
                })
                .detach();
            } else {
                finish_approved_sftp_delete(
                    pane_id,
                    bookmark_id,
                    expected_conn_id,
                    path,
                    p.target.target_summary,
                    None,
                    p.snapshot,
                    cancel,
                    p.started,
                    p.incoming,
                    cx,
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn finish_approved_open_session(
    bookmark_id: String,
    focus: bool,
    expected_target: OpenSessionTargetPin,
    fallback_summary: String,
    lookup: Result<StoreOpenSessionInfo, BridgeError>,
    snapshot: ApprovalSnapshot,
    wants_session_grant: bool,
    cancel: Arc<AtomicBool>,
    started: Instant,
    incoming: IncomingRequest,
    cx: &mut App,
) {
    let (caps, custom_rules) = cx.try_global::<AppRuntime>().map_or_else(
        || (BridgeCapabilities::default(), Vec::new()),
        |rt| {
            (
                bridge_capabilities(&rt.settings),
                crate::prod_shield::custom_rules(&rt.settings),
            )
        },
    );
    let quitting = window_hub::is_quitting(cx);
    let cancelled = cancel.load(Ordering::Acquire) || incoming.is_cancelled();

    if caps.is_tool_disabled("open_session") {
        let dur = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        if cx.try_global::<AppRuntime>().is_some() {
            cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.mcp_bridge.audit.record(
                    "open_session",
                    &fallback_summary,
                    AuditDecision::Blocked,
                    dur,
                );
            });
        }
        incoming.respond(BridgeResponse::Error(BridgeError::new(
            BridgeErrorCode::CapabilityDisabled,
            "This tool is disabled in Settings.",
        )));
        return;
    }

    let info = match lookup {
        Ok(i) => i,
        Err(err) => {
            let dur = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            if cx.try_global::<AppRuntime>().is_some() {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    rt.mcp_bridge.audit.record(
                        "open_session",
                        &fallback_summary,
                        AuditDecision::Blocked,
                        dur,
                    );
                });
            }
            incoming.respond(BridgeResponse::Error(err));
            return;
        }
    };
    let open_panes = collect_open_observe_panes(cx);
    let live_target = build_open_session_target(&bookmark_id, &info, &open_panes);
    if let Err(err) = verify_pinned_open_session(&expected_target, &info.target_pin()) {
        let dur = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        if cx.try_global::<AppRuntime>().is_some() {
            cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.mcp_bridge.audit.record(
                    "open_session",
                    &live_target.target_summary,
                    AuditDecision::Revoked,
                    dur,
                );
            });
        }
        incoming.respond(BridgeResponse::Error(err));
        return;
    }

    match recheck_approval_preflight(
        caps.mode,
        quitting,
        caps.block_prod_act,
        cancelled,
        &live_target,
        &custom_rules,
        snapshot,
        wants_session_grant,
    ) {
        Err(err) => {
            let dur = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let dec = if err.code == BridgeErrorCode::Revoked {
                AuditDecision::Revoked
            } else {
                AuditDecision::Blocked
            };
            if cx.try_global::<AppRuntime>().is_some() {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    rt.mcp_bridge.audit.record(
                        "open_session",
                        &live_target.target_summary,
                        dec,
                        dur,
                    );
                });
            }
            incoming.respond(BridgeResponse::Error(err));
        }
        Ok(exec_ok) => {
            let decision = if exec_ok.install_session_grant {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    rt.mcp_bridge.grants.grant(
                        live_target.grant_key.clone(),
                        live_target.target_summary.clone(),
                        policy::unix_now_secs(),
                    );
                });
                AuditDecision::Granted
            } else {
                AuditDecision::Approved
            };
            execute_open_session(
                bookmark_id,
                focus,
                info.title,
                info.protocol,
                &live_target.target_summary,
                decision,
                started,
                incoming,
                cx,
            );
            notify_all_windows(cx);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn finish_approved_ssh_exec(
    pane_id: Option<u64>,
    bookmark_id: Option<String>,
    expected_conn_id: u64,
    command: String,
    timeout_secs: u64,
    max_bytes: usize,
    fallback_summary: String,
    store_env: Option<(bool, Option<String>)>,
    snapshot: ApprovalSnapshot,
    wants_session_grant: bool,
    cancel: Arc<AtomicBool>,
    started: Instant,
    incoming: IncomingRequest,
    cx: &mut App,
) {
    let (caps, custom_rules, cap_mask) = cx.try_global::<AppRuntime>().map_or_else(
        || {
            (
                BridgeCapabilities::default(),
                Vec::new(),
                Arc::new(AtomicU8::new(0)),
            )
        },
        |rt| {
            (
                bridge_capabilities(&rt.settings),
                crate::prod_shield::custom_rules(&rt.settings),
                rt.mcp_bridge.cap_mask.clone(),
            )
        },
    );
    let quitting = window_hub::is_quitting(cx);
    let cancelled = cancel.load(Ordering::Acquire) || incoming.is_cancelled();

    if caps.is_tool_disabled("ssh_exec") {
        let dur = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        if cx.try_global::<AppRuntime>().is_some() {
            cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.mcp_bridge.audit.record(
                    "ssh_exec",
                    &fallback_summary,
                    AuditDecision::Blocked,
                    dur,
                );
            });
        }
        incoming.respond(BridgeResponse::Error(BridgeError::new(
            BridgeErrorCode::CapabilityDisabled,
            "This tool is disabled in Settings.",
        )));
        return;
    }

    let resolved = match resolve_ssh_exec_live_panes(pane_id, bookmark_id.as_deref(), cx) {
        Ok(r) => r,
        Err(err) => {
            let dur = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            if cx.try_global::<AppRuntime>().is_some() {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    rt.mcp_bridge.audit.record(
                        "ssh_exec",
                        &fallback_summary,
                        AuditDecision::Blocked,
                        dur,
                    );
                });
            }
            incoming.respond(BridgeResponse::Error(err));
            return;
        }
    };
    let open_panes = collect_open_observe_panes(cx);
    let (conn, live_target) = finalize_ssh_exec_target(
        resolved,
        bookmark_id.as_deref(),
        &command,
        store_env,
        &open_panes,
    );
    if let Err(err) = verify_pinned_session(None, None, Some(expected_conn_id), Some(conn.id())) {
        let dur = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        if cx.try_global::<AppRuntime>().is_some() {
            cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.mcp_bridge.audit.record(
                    "ssh_exec",
                    &live_target.target_summary,
                    AuditDecision::Blocked,
                    dur,
                );
            });
        }
        incoming.respond(BridgeResponse::Error(err));
        return;
    }

    match recheck_approval_preflight(
        caps.mode,
        quitting,
        caps.block_prod_act,
        cancelled,
        &live_target,
        &custom_rules,
        snapshot,
        wants_session_grant,
    ) {
        Err(err) => {
            let dur = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let dec = if err.code == BridgeErrorCode::Revoked {
                AuditDecision::Revoked
            } else {
                AuditDecision::Blocked
            };
            if cx.try_global::<AppRuntime>().is_some() {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    rt.mcp_bridge
                        .audit
                        .record("ssh_exec", &live_target.target_summary, dec, dur);
                });
            }
            incoming.respond(BridgeResponse::Error(err));
        }
        Ok(exec_ok) => {
            let decision = if exec_ok.install_session_grant {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    rt.mcp_bridge.grants.grant(
                        live_target.grant_key.clone(),
                        live_target.target_summary.clone(),
                        policy::unix_now_secs(),
                    );
                });
                AuditDecision::Granted
            } else {
                AuditDecision::Approved
            };
            cx.update_global::<AppRuntime, _>(|rt, _| {
                let req_val = json!({
                    "pane_id": pane_id,
                    "bookmark_id": bookmark_id,
                    "command": command,
                    "timeout_secs": timeout_secs,
                    "max_bytes": max_bytes,
                });
                let resp_val = json!({
                    "status": "dispatched",
                    "decision": decision.label(),
                });
                rt.mcp_bridge.audit.record_with_trace(
                    "ssh_exec",
                    &live_target.target_summary,
                    decision,
                    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    Some(&req_val),
                    Some(&resp_val),
                );
                rt.mcp_bridge.register_cancel(
                    &cancel,
                    live_target.pane_id,
                    live_target.bookmark_id.clone(),
                    Some(conn.id()),
                    CAP_ACT,
                );
            });
            let done = crate::root::flight::track_mcp_action(
                live_target.pane_id,
                format!("ssh_exec: {command}"),
                cx,
            );
            spawn_ssh_exec(
                conn,
                command,
                timeout_secs,
                max_bytes,
                cap_mask,
                incoming,
                done,
            );
            notify_all_windows(cx);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn finish_approved_send_to_pane(
    pane_id: u64,
    expected_session_token: u64,
    expected_ssh_conn_id: Option<u64>,
    text: String,
    press_enter: bool,
    fallback_summary: String,
    store_env: Option<(bool, Option<String>)>,
    snapshot: ApprovalSnapshot,
    wants_session_grant: bool,
    cancel: Arc<AtomicBool>,
    started: Instant,
    incoming: IncomingRequest,
    cx: &mut App,
) {
    let (caps, custom_rules) = cx.try_global::<AppRuntime>().map_or_else(
        || (BridgeCapabilities::default(), Vec::new()),
        |rt| {
            (
                bridge_capabilities(&rt.settings),
                crate::prod_shield::custom_rules(&rt.settings),
            )
        },
    );
    let quitting = window_hub::is_quitting(cx);
    let cancelled = cancel.load(Ordering::Acquire) || incoming.is_cancelled();

    if !caps.send_to_pane || caps.is_tool_disabled("send_to_pane") {
        let dur = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        if cx.try_global::<AppRuntime>().is_some() {
            cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.mcp_bridge.audit.record(
                    "send_to_pane",
                    &fallback_summary,
                    AuditDecision::Blocked,
                    dur,
                );
            });
        }
        incoming.respond(BridgeResponse::Error(BridgeError::new(
            BridgeErrorCode::CapabilityDisabled,
            if caps.is_tool_disabled("send_to_pane") {
                "This tool is disabled in Settings."
            } else {
                "MCP input into live terminal panes (send_to_pane) is disabled in Settings."
            },
        )));
        return;
    }

    let resolved = match resolve_input_pane(pane_id, cx) {
        Ok(r) => r,
        Err(err) => {
            let dur = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            if cx.try_global::<AppRuntime>().is_some() {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    rt.mcp_bridge.audit.record(
                        "send_to_pane",
                        &fallback_summary,
                        AuditDecision::Blocked,
                        dur,
                    );
                });
            }
            incoming.respond(BridgeResponse::Error(err));
            return;
        }
    };
    let live_session_token = resolved.session_token;
    let live_ssh_conn_id = resolved.ssh_conn_id;
    let open_panes = collect_open_observe_panes(cx);
    let live_target = finalize_send_to_pane_target(resolved, &text, store_env, &open_panes);
    if let Err(err) = verify_pinned_session(
        Some(expected_session_token),
        Some(live_session_token),
        expected_ssh_conn_id,
        live_ssh_conn_id,
    ) {
        let dur = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        if cx.try_global::<AppRuntime>().is_some() {
            cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.mcp_bridge.audit.record(
                    "send_to_pane",
                    &live_target.target_summary,
                    AuditDecision::Blocked,
                    dur,
                );
            });
        }
        incoming.respond(BridgeResponse::Error(err));
        return;
    }

    match recheck_approval_preflight(
        caps.mode,
        quitting,
        caps.block_prod_act,
        cancelled,
        &live_target,
        &custom_rules,
        snapshot,
        wants_session_grant,
    ) {
        Err(err) => {
            let dur = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let dec = if err.code == BridgeErrorCode::Revoked {
                AuditDecision::Revoked
            } else {
                AuditDecision::Blocked
            };
            if cx.try_global::<AppRuntime>().is_some() {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    rt.mcp_bridge.audit.record(
                        "send_to_pane",
                        &live_target.target_summary,
                        dec,
                        dur,
                    );
                });
            }
            incoming.respond(BridgeResponse::Error(err));
        }
        Ok(exec_ok) => {
            let decision = if exec_ok.install_session_grant {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    rt.mcp_bridge.grants.grant(
                        live_target.grant_key.clone(),
                        live_target.target_summary.clone(),
                        policy::unix_now_secs(),
                    );
                });
                AuditDecision::Granted
            } else {
                AuditDecision::Approved
            };
            execute_send_to_pane(
                pane_id,
                Some(expected_session_token),
                text,
                press_enter,
                &live_target.target_summary,
                decision,
                started,
                incoming,
                cx,
            );
            notify_all_windows(cx);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_send_to_pane(
    pane_id: u64,
    expected_session_token: Option<u64>,
    text: String,
    press_enter: bool,
    target_summary: &str,
    decision: AuditDecision,
    started: Instant,
    incoming: IncomingRequest,
    cx: &mut App,
) {
    let mut delivery: Option<Result<usize, BridgeError>> = None;
    for (_, _handle, weak) in ordered_live_roots(cx) {
        let Some(root) = weak.upgrade() else {
            continue;
        };
        if root.read(cx).is_closing_window() {
            continue;
        }
        if let Some(res) = root.update(cx, |r, cx| {
            r.mcp_send_to_pane(pane_id, &text, press_enter, expected_session_token, cx)
        }) {
            delivery = Some(res);
            break;
        }
    }

    let dur = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match delivery {
        Some(Ok(bytes_sent)) => {
            if cx.try_global::<AppRuntime>().is_some() {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    let req_val = json!({
                        "pane_id": pane_id,
                        "text": text,
                        "press_enter": press_enter,
                    });
                    let resp_val = json!({
                        "pane_id": pane_id,
                        "bytes_sent": bytes_sent,
                        "pressed_enter": press_enter,
                    });
                    rt.mcp_bridge.audit.record_with_trace(
                        "send_to_pane",
                        target_summary,
                        decision,
                        dur,
                        Some(&req_val),
                        Some(&resp_val),
                    );
                });
            }
            incoming.respond(BridgeResponse::SendToPane(SendToPaneResult {
                pane_id,
                bytes_sent,
                pressed_enter: press_enter,
            }));
        }
        Some(Err(err)) => {
            if cx.try_global::<AppRuntime>().is_some() {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    let req_val = json!({ "pane_id": pane_id, "press_enter": press_enter });
                    let resp_val = json!({ "error": err.code.as_str() });
                    rt.mcp_bridge.audit.record_with_trace(
                        "send_to_pane",
                        target_summary,
                        AuditDecision::Blocked,
                        dur,
                        Some(&req_val),
                        Some(&resp_val),
                    );
                });
            }
            incoming.respond(BridgeResponse::Error(err));
        }
        None => {
            if cx.try_global::<AppRuntime>().is_some() {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    rt.mcp_bridge.audit.record(
                        "send_to_pane",
                        target_summary,
                        AuditDecision::Blocked,
                        dur,
                    );
                });
            }
            incoming.respond(BridgeResponse::Error(BridgeError::new(
                BridgeErrorCode::PaneNotFound,
                "Pane not found.",
            )));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn finish_approved_sftp_write_file(
    pane_id: Option<u64>,
    bookmark_id: Option<String>,
    expected_conn_id: u64,
    path: String,
    content: String,
    overwrite: bool,
    fallback_summary: String,
    store_env: Option<(bool, Option<String>)>,
    snapshot: ApprovalSnapshot,
    wants_session_grant: bool,
    cancel: Arc<AtomicBool>,
    started: Instant,
    incoming: IncomingRequest,
    cx: &mut App,
) {
    let (caps, custom_rules, cap_mask) = cx.try_global::<AppRuntime>().map_or_else(
        || {
            (
                BridgeCapabilities::default(),
                Vec::new(),
                Arc::new(AtomicU8::new(0)),
            )
        },
        |rt| {
            (
                bridge_capabilities(&rt.settings),
                crate::prod_shield::custom_rules(&rt.settings),
                rt.mcp_bridge.cap_mask.clone(),
            )
        },
    );
    let quitting = window_hub::is_quitting(cx);
    let cancelled = cancel.load(Ordering::Acquire) || incoming.is_cancelled();

    if !caps.sftp_write || caps.is_tool_disabled("sftp_write_file") {
        let dur = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        if cx.try_global::<AppRuntime>().is_some() {
            cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.mcp_bridge.audit.record(
                    "sftp_write_file",
                    &fallback_summary,
                    AuditDecision::Blocked,
                    dur,
                );
            });
        }
        incoming.respond(BridgeResponse::Error(BridgeError::new(
            BridgeErrorCode::CapabilityDisabled,
            if caps.is_tool_disabled("sftp_write_file") {
                "This tool is disabled in Settings."
            } else {
                "MCP SFTP file writes and deletes are disabled in Settings."
            },
        )));
        return;
    }

    let resolved = match resolve_ssh_exec_live_panes(pane_id, bookmark_id.as_deref(), cx) {
        Ok(r) => r,
        Err(err) => {
            let dur = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            if cx.try_global::<AppRuntime>().is_some() {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    rt.mcp_bridge.audit.record(
                        "sftp_write_file",
                        &fallback_summary,
                        AuditDecision::Blocked,
                        dur,
                    );
                });
            }
            incoming.respond(BridgeResponse::Error(err));
            return;
        }
    };
    let open_panes = collect_open_observe_panes(cx);
    let (conn, live_target) = finalize_sftp_act_target(
        ActToolKind::SftpWriteFile,
        resolved,
        bookmark_id.as_deref(),
        &path,
        store_env,
        &open_panes,
    );
    if let Err(err) = verify_pinned_session(None, None, Some(expected_conn_id), Some(conn.id())) {
        let dur = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        if cx.try_global::<AppRuntime>().is_some() {
            cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.mcp_bridge.audit.record(
                    "sftp_write_file",
                    &live_target.target_summary,
                    AuditDecision::Blocked,
                    dur,
                );
            });
        }
        incoming.respond(BridgeResponse::Error(err));
        return;
    }

    match recheck_approval_preflight(
        caps.mode,
        quitting,
        caps.block_prod_act,
        cancelled,
        &live_target,
        &custom_rules,
        snapshot,
        wants_session_grant,
    ) {
        Err(err) => {
            let dur = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let dec = if err.code == BridgeErrorCode::Revoked {
                AuditDecision::Revoked
            } else {
                AuditDecision::Blocked
            };
            if cx.try_global::<AppRuntime>().is_some() {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    rt.mcp_bridge.audit.record(
                        "sftp_write_file",
                        &live_target.target_summary,
                        dec,
                        dur,
                    );
                });
            }
            incoming.respond(BridgeResponse::Error(err));
        }
        Ok(exec_ok) => {
            let decision = if exec_ok.install_session_grant {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    rt.mcp_bridge.grants.grant(
                        live_target.grant_key.clone(),
                        live_target.target_summary.clone(),
                        policy::unix_now_secs(),
                    );
                });
                AuditDecision::Granted
            } else {
                AuditDecision::Approved
            };
            cx.update_global::<AppRuntime, _>(|rt, _| {
                let req_val = json!({
                    "pane_id": pane_id,
                    "bookmark_id": bookmark_id,
                    "path": path,
                    "bytes": content.len(),
                    "overwrite": overwrite,
                });
                let resp_val = json!({
                    "status": "dispatched",
                    "decision": decision.label(),
                });
                rt.mcp_bridge.audit.record_with_trace(
                    "sftp_write_file",
                    &live_target.target_summary,
                    decision,
                    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    Some(&req_val),
                    Some(&resp_val),
                );
                rt.mcp_bridge.register_cancel(
                    &cancel,
                    live_target.pane_id,
                    live_target.bookmark_id.clone(),
                    Some(conn.id()),
                    CAP_ACT | CAP_SFTP_WRITE,
                );
            });
            let done = crate::root::flight::track_mcp_action(
                live_target.pane_id,
                format!("sftp_write_file: {path}"),
                cx,
            );
            spawn_sftp_write_file(conn, path, content, overwrite, cap_mask, incoming, done);
            notify_all_windows(cx);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn finish_approved_sftp_delete(
    pane_id: Option<u64>,
    bookmark_id: Option<String>,
    expected_conn_id: u64,
    path: String,
    fallback_summary: String,
    store_env: Option<(bool, Option<String>)>,
    snapshot: ApprovalSnapshot,
    cancel: Arc<AtomicBool>,
    started: Instant,
    incoming: IncomingRequest,
    cx: &mut App,
) {
    let (caps, custom_rules, cap_mask) = cx.try_global::<AppRuntime>().map_or_else(
        || {
            (
                BridgeCapabilities::default(),
                Vec::new(),
                Arc::new(AtomicU8::new(0)),
            )
        },
        |rt| {
            (
                bridge_capabilities(&rt.settings),
                crate::prod_shield::custom_rules(&rt.settings),
                rt.mcp_bridge.cap_mask.clone(),
            )
        },
    );
    let quitting = window_hub::is_quitting(cx);
    let cancelled = cancel.load(Ordering::Acquire) || incoming.is_cancelled();

    if !caps.sftp_write || caps.is_tool_disabled("sftp_delete") {
        let dur = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        if cx.try_global::<AppRuntime>().is_some() {
            cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.mcp_bridge.audit.record(
                    "sftp_delete",
                    &fallback_summary,
                    AuditDecision::Blocked,
                    dur,
                );
            });
        }
        incoming.respond(BridgeResponse::Error(BridgeError::new(
            BridgeErrorCode::CapabilityDisabled,
            if caps.is_tool_disabled("sftp_delete") {
                "This tool is disabled in Settings."
            } else {
                "MCP SFTP file writes and deletes are disabled in Settings."
            },
        )));
        return;
    }

    let resolved = match resolve_ssh_exec_live_panes(pane_id, bookmark_id.as_deref(), cx) {
        Ok(r) => r,
        Err(err) => {
            let dur = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            if cx.try_global::<AppRuntime>().is_some() {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    rt.mcp_bridge.audit.record(
                        "sftp_delete",
                        &fallback_summary,
                        AuditDecision::Blocked,
                        dur,
                    );
                });
            }
            incoming.respond(BridgeResponse::Error(err));
            return;
        }
    };
    let open_panes = collect_open_observe_panes(cx);
    let (conn, live_target) = finalize_sftp_act_target(
        ActToolKind::SftpDelete,
        resolved,
        bookmark_id.as_deref(),
        &path,
        store_env,
        &open_panes,
    );
    if let Err(err) = verify_pinned_session(None, None, Some(expected_conn_id), Some(conn.id())) {
        let dur = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        if cx.try_global::<AppRuntime>().is_some() {
            cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.mcp_bridge.audit.record(
                    "sftp_delete",
                    &live_target.target_summary,
                    AuditDecision::Blocked,
                    dur,
                );
            });
        }
        incoming.respond(BridgeResponse::Error(err));
        return;
    }

    match recheck_approval_preflight(
        caps.mode,
        quitting,
        caps.block_prod_act,
        cancelled,
        &live_target,
        &custom_rules,
        snapshot,
        false,
    ) {
        Err(err) => {
            let dur = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let dec = if err.code == BridgeErrorCode::Revoked {
                AuditDecision::Revoked
            } else {
                AuditDecision::Blocked
            };
            if cx.try_global::<AppRuntime>().is_some() {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    rt.mcp_bridge.audit.record(
                        "sftp_delete",
                        &live_target.target_summary,
                        dec,
                        dur,
                    );
                });
            }
            incoming.respond(BridgeResponse::Error(err));
        }
        Ok(_) => {
            cx.update_global::<AppRuntime, _>(|rt, _| {
                let req_val = json!({
                    "pane_id": pane_id,
                    "bookmark_id": bookmark_id,
                    "path": path,
                });
                let resp_val = json!({
                    "status": "dispatched",
                    "decision": AuditDecision::Approved.label(),
                });
                rt.mcp_bridge.audit.record_with_trace(
                    "sftp_delete",
                    &live_target.target_summary,
                    AuditDecision::Approved,
                    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    Some(&req_val),
                    Some(&resp_val),
                );
                rt.mcp_bridge.register_cancel(
                    &cancel,
                    live_target.pane_id,
                    live_target.bookmark_id.clone(),
                    Some(conn.id()),
                    CAP_ACT | CAP_SFTP_WRITE,
                );
            });
            let done = crate::root::flight::track_mcp_action(
                live_target.pane_id,
                format!("sftp_delete: {path}"),
                cx,
            );
            spawn_sftp_delete(conn, path, cap_mask, incoming, done);
            notify_all_windows(cx);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_open_session(
    bookmark_id: String,
    focus: bool,
    title: String,
    protocol: String,
    target_summary: &str,
    decision: AuditDecision,
    started: Instant,
    incoming: IncomingRequest,
    cx: &mut App,
) {
    let candidates = ordered_live_roots(cx);

    // 1. Scan ALL open non-closing windows for an existing live non-Private pane matching this
    // bookmark first (multi-window reuse).
    for (_, handle, weak) in &candidates {
        let Some(root) = weak.upgrade() else {
            continue;
        };
        if root.read(cx).is_closing_window() {
            continue;
        }
        if let Some(pid) = root.read(cx).mcp_find_live_bookmark_pane(&bookmark_id, cx) {
            if focus {
                let _ = handle.update(cx, |view, window, cx| {
                    if let Ok(root) = view.downcast::<crate::root::Root>() {
                        root.update(cx, |r, cx| r.mcp_focus_pane(pid, window, cx));
                    }
                });
            }
            let dur = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            cx.update_global::<AppRuntime, _>(|rt, _| {
                let req_val = json!({ "bookmark_id": bookmark_id, "focus": focus });
                let resp_val = json!({ "pane_id": pid.raw(), "status": "connected" });
                rt.mcp_bridge.audit.record_with_trace(
                    "open_session",
                    target_summary,
                    decision,
                    dur,
                    Some(&req_val),
                    Some(&resp_val),
                );
            });
            incoming.respond(BridgeResponse::OpenSession(OpenSessionResult {
                pane_id: Some(pid.raw()),
                bookmark_id,
                title,
                protocol,
                status: "connected".into(),
            }));
            return;
        }
    }

    // 2. Otherwise open a new tab in the active (or first live non-closing) window, respecting
    // `focus` (`Dest::NewTab` vs `Dest::NewTabBehind`).
    let target_window = candidates.into_iter().find_map(|(_, handle, weak)| {
        let root = weak.upgrade()?;
        (!root.read(cx).is_closing_window()).then_some(handle)
    });
    let Some(handle) = target_window else {
        let dur = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        cx.update_global::<AppRuntime, _>(|rt, _| {
            rt.mcp_bridge
                .audit
                .record("open_session", target_summary, AuditDecision::Error, dur);
        });
        incoming.respond(BridgeResponse::Error(BridgeError::new(
            BridgeErrorCode::NotConnected,
            "No open NekoTerm window is available.",
        )));
        return;
    };

    let bm_for_open = bookmark_id.clone();
    let opened = handle
        .update(cx, |view, window, cx| {
            let root = view.downcast::<crate::root::Root>().ok()?;
            root.update(cx, |r, cx| {
                r.mcp_open_new_bookmark_tab(bm_for_open, focus, window, cx);
            });
            Some(())
        })
        .ok()
        .flatten();

    let dur = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match opened {
        Some(()) => {
            cx.update_global::<AppRuntime, _>(|rt, _| {
                let req_val = json!({ "bookmark_id": bookmark_id, "focus": focus });
                let resp_val = json!({ "status": "opening" });
                rt.mcp_bridge.audit.record_with_trace(
                    "open_session",
                    target_summary,
                    decision,
                    dur,
                    Some(&req_val),
                    Some(&resp_val),
                );
            });
            incoming.respond(BridgeResponse::OpenSession(OpenSessionResult {
                pane_id: None,
                bookmark_id,
                title,
                protocol,
                status: "opening".into(),
            }));
        }
        None => {
            cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.mcp_bridge.audit.record(
                    "open_session",
                    target_summary,
                    AuditDecision::Error,
                    dur,
                );
            });
            incoming.respond(BridgeResponse::Error(BridgeError::new(
                BridgeErrorCode::InternalError,
                "Could not open bookmark session in the active window.",
            )));
        }
    }
}

/// Where an MCP action says how it ended, for the pane's flight recorder.
type McpDone = futures::channel::oneshot::Sender<Result<(), String>>;

fn mcp_outcome(resp: &BridgeResponse) -> Result<(), String> {
    match resp {
        BridgeResponse::Error(e) => Err(e.message.clone()),
        BridgeResponse::SshExec(r) if r.timed_out => Err("Timed out.".into()),
        BridgeResponse::SshExec(r) if r.exit_code != Some(0) => Err(match r.exit_code {
            Some(code) => format!("Exit status {code}."),
            None => "Ended without an exit status.".into(),
        }),
        _ => Ok(()),
    }
}

fn spawn_ssh_exec(
    conn: Arc<SshConnection>,
    command: String,
    timeout_secs: u64,
    max_bytes: usize,
    cap_mask: Arc<AtomicU8>,
    incoming: IncomingRequest,
    done: McpDone,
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
    let cancel = incoming.cancel_flag();
    let opts = ExecOptions {
        timeout: Duration::from_secs(timeout_secs),
        max_bytes,
    };
    rt.spawn(async move {
        let resp = match conn.exec_command(&command, opts, cancel.clone()).await {
            Ok(out) => {
                if out.cancelled || cancel.load(Ordering::Acquire) {
                    BridgeResponse::Error(BridgeError::new(
                        BridgeErrorCode::Revoked,
                        "SSH exec was cancelled.",
                    ))
                } else {
                    let stdout = strip_ansi_and_sanitize(&String::from_utf8_lossy(&out.stdout));
                    let stderr = strip_ansi_and_sanitize(&String::from_utf8_lossy(&out.stderr));
                    BridgeResponse::SshExec(SshExecResult {
                        exit_code: out.exit_code,
                        signal: out.signal.map(|s| clean_ansi_line(&s, 32)),
                        stdout,
                        stderr,
                        stdout_truncated: out.stdout_truncated,
                        stderr_truncated: out.stderr_truncated,
                        timed_out: out.timed_out,
                        duration_ms: out.duration_ms,
                    })
                }
            }
            Err(e) => BridgeResponse::Error(BridgeError::new(
                BridgeErrorCode::NotConnected,
                format!("SSH exec failed: {}", clean_ansi_line(&e.to_string(), 240)),
            )),
        };
        let resp = gate_in_flight_response(&cap_mask, CAP_ACT, resp);
        let _ = done.send(mcp_outcome(&resp));
        incoming.respond(resp);
    });
}

fn check_sftp_write_gate(cap_mask: &AtomicU8, cancel: &AtomicBool) -> Result<(), SftpError> {
    if cancel.load(Ordering::Acquire) {
        return Err(SftpError::Cancelled);
    }
    let required = CAP_LIVE | CAP_ACT | CAP_SFTP_WRITE;
    if (cap_mask.load(Ordering::SeqCst) & required) != required {
        return Err(SftpError::Cancelled);
    }
    Ok(())
}

fn map_sftp_mutation_error(op: &str, err: SftpError, cap_mask: &AtomicU8) -> BridgeError {
    match err {
        SftpError::Cancelled => {
            let bits = cap_mask.load(Ordering::SeqCst);
            if bits & CAP_LIVE == 0 {
                BridgeError::new(
                    BridgeErrorCode::BridgeDisabled,
                    "Live MCP bridge is disabled in Settings.",
                )
            } else if (bits & (CAP_ACT | CAP_SFTP_WRITE)) != (CAP_ACT | CAP_SFTP_WRITE) {
                BridgeError::new(
                    BridgeErrorCode::CapabilityDisabled,
                    "MCP SFTP file writes and deletes were disabled in Settings.",
                )
            } else {
                BridgeError::new(BridgeErrorCode::Revoked, format!("{op} was cancelled."))
            }
        }
        SftpError::InvalidName { .. }
        | SftpError::Unsupported { .. }
        | SftpError::Exists { .. }
        | SftpError::ReplaceUnavailable { .. }
        | SftpError::NoReplaceUnavailable { .. } => BridgeError::new(
            BridgeErrorCode::InvalidParams,
            clean_ansi_line(&err.to_string(), 240),
        ),
        SftpError::ConnectionLost(_) | SftpError::Ssh(_) | SftpError::SessionClosed => {
            BridgeError::new(
                BridgeErrorCode::NotConnected,
                format!("{op} failed: {}", clean_ansi_line(&err.to_string(), 240)),
            )
        }
        other => BridgeError::new(
            BridgeErrorCode::InternalError,
            format!("{op} failed: {}", clean_ansi_line(&other.to_string(), 240)),
        ),
    }
}

fn spawn_sftp_write_file(
    conn: Arc<SshConnection>,
    path: String,
    content: String,
    overwrite: bool,
    cap_mask: Arc<AtomicU8>,
    incoming: IncomingRequest,
    done: McpDone,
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
    let cancel = incoming.cancel_flag();
    rt.spawn(async move {
        let resp = match tokio::time::timeout(SFTP_OP_TIMEOUT, async {
            check_sftp_write_gate(&cap_mask, &cancel)?;
            let sftp = SftpClient::open(&conn, sftp_list_options()).await?;
            let remote_path = RemotePath::from(path.as_str());
            let out = write_file_atomic(&sftp, remote_path, content.as_bytes(), overwrite, || {
                check_sftp_write_gate(&cap_mask, &cancel)
            })
            .await?;
            Ok::<_, SftpError>(SftpWriteResult {
                path: clean_ansi_line(&path, 4096),
                bytes_written: out.bytes_written,
                overwritten: out.overwritten,
            })
        })
        .await
        {
            Ok(Ok(res)) => BridgeResponse::SftpWrite(res),
            Ok(Err(err)) => {
                BridgeResponse::Error(map_sftp_mutation_error("SFTP write", err, &cap_mask))
            }
            Err(_) => BridgeResponse::Error(BridgeError::new(
                BridgeErrorCode::InternalError,
                "SFTP file write timed out after 15 seconds.",
            )),
        };
        let resp = gate_in_flight_response(&cap_mask, CAP_ACT | CAP_SFTP_WRITE, resp);
        let _ = done.send(mcp_outcome(&resp));
        incoming.respond(resp);
    });
}

fn spawn_sftp_delete(
    conn: Arc<SshConnection>,
    path: String,
    cap_mask: Arc<AtomicU8>,
    incoming: IncomingRequest,
    done: McpDone,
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
    let cancel = incoming.cancel_flag();
    rt.spawn(async move {
        let resp = match tokio::time::timeout(SFTP_OP_TIMEOUT, async {
            check_sftp_write_gate(&cap_mask, &cancel)?;
            let sftp = SftpClient::open(&conn, sftp_list_options()).await?;
            let remote_path = RemotePath::from(path.as_str());
            delete_regular_file(&sftp, remote_path, || {
                check_sftp_write_gate(&cap_mask, &cancel)
            })
            .await?;
            Ok::<_, SftpError>(SftpDeleteResult {
                path: clean_ansi_line(&path, 4096),
                deleted: true,
            })
        })
        .await
        {
            Ok(Ok(res)) => BridgeResponse::SftpDelete(res),
            Ok(Err(err)) => {
                BridgeResponse::Error(map_sftp_mutation_error("SFTP delete", err, &cap_mask))
            }
            Err(_) => BridgeResponse::Error(BridgeError::new(
                BridgeErrorCode::InternalError,
                "SFTP file delete timed out after 15 seconds.",
            )),
        };
        let resp = gate_in_flight_response(&cap_mask, CAP_ACT | CAP_SFTP_WRITE, resp);
        let _ = done.send(mcp_outcome(&resp));
        incoming.respond(resp);
    });
}

// ---------------------------------------------------------------------------
// Read Helpers (unchanged behavior from PR 1 & PR 2)
// ---------------------------------------------------------------------------

pub(crate) fn list_panes_across_windows(cx: &App) -> Vec<PaneSummary> {
    collect_live_panes(cx)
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

pub(crate) fn read_pane_output_across_windows(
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

pub(crate) fn read_last_command_across_windows(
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
            "No active non-Private SSH connection for this bookmark. Open the bookmark first.",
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

fn sftp_list_options() -> SftpOptions {
    SftpOptions {
        handshake_timeout: Duration::from_secs(10),
        request_timeout: SFTP_OP_TIMEOUT,
        ..SftpOptions::default()
    }
}

fn sftp_preview_options(max_bytes: usize) -> PreviewReadOptions {
    PreviewReadOptions {
        probe_bytes: PREVIEW_PROBE_BYTES.min(max_bytes.max(MIN_IMAGE_SNIFF_PROBE_BYTES)),
        max_text_bytes: max_bytes,
        max_image_bytes: 0,
        timeout: SFTP_OP_TIMEOUT,
    }
}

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
    mut cfg: DiscoveryConfig,
    svc: Option<crate::app::Services>,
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
                    let _permit = permit;
                    if let Some(svc) = svc.as_ref() {
                        crate::host_discovery_ui::lease_discovery_tokens(svc, &mut cfg);
                    }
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

fn bridge_request_tool_name(req: &BridgeRequest) -> Option<&'static str> {
    match req {
        BridgeRequest::GetStatus => None,
        BridgeRequest::ListPanes => Some("list_panes"),
        BridgeRequest::ReadPaneOutput { .. } => Some("read_pane_output"),
        BridgeRequest::ReadLastCommand { .. } => Some("read_last_command"),
        BridgeRequest::SftpList { .. } => Some("sftp_list"),
        BridgeRequest::SftpReadFile { .. } => Some("sftp_read_file"),
        BridgeRequest::ListDiscoveredHosts { .. } => Some("list_discovered_hosts"),
        BridgeRequest::ListTunnels => Some("list_tunnels"),
        BridgeRequest::GetFleetDiff => Some("get_fleet_diff"),
        BridgeRequest::ListResources => Some("list_resources"),
        BridgeRequest::ReadResource { .. } => Some("read_resource"),
        BridgeRequest::OpenSession { .. } => Some("open_session"),
        BridgeRequest::SshExec { .. } => Some("ssh_exec"),
        BridgeRequest::SendToPane { .. } => Some("send_to_pane"),
        BridgeRequest::SftpWriteFile { .. } => Some("sftp_write_file"),
        BridgeRequest::SftpDelete { .. } => Some("sftp_delete"),
    }
}

fn record_bridge_trace(
    tool: &str,
    target: &str,
    decision: AuditDecision,
    started: Instant,
    req_val: Option<&serde_json::Value>,
    resp_val: Option<&serde_json::Value>,
    cx: &mut App,
) {
    if cx.try_global::<AppRuntime>().is_none() {
        return;
    }
    let dur = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    cx.update_global::<AppRuntime, _>(|rt, _| {
        rt.mcp_bridge
            .audit
            .record_with_trace(tool, target, decision, dur, req_val, resp_val);
    });
}

fn handle_incoming_request(incoming: IncomingRequest, cx: &mut App) {
    let started = Instant::now();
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
    let quitting = window_hub::is_quitting(cx);
    if let Err(err) = preflight_request(caps.mode, quitting) {
        incoming.respond(BridgeResponse::Error(err));
        return;
    }
    if let Some(tool_name) = bridge_request_tool_name(&incoming.request)
        && caps.is_tool_disabled(tool_name)
    {
        let req_v = json!({ "tool": tool_name });
        let resp_v = json!({ "error": "capability_disabled", "message": "This tool is disabled in Settings." });
        record_bridge_trace(
            tool_name,
            "disabled in Settings",
            AuditDecision::Blocked,
            started,
            Some(&req_v),
            Some(&resp_v),
            cx,
        );
        incoming.respond(BridgeResponse::Error(BridgeError::new(
            BridgeErrorCode::CapabilityDisabled,
            "This tool is disabled in Settings.",
        )));
        return;
    }

    match incoming.request.clone() {
        BridgeRequest::GetStatus => {
            incoming.respond(BridgeResponse::Status(caps.status()));
        }
        BridgeRequest::ListPanes => {
            let panes = collect_live_panes(cx);
            let req_v = json!({});
            let resp_v = json!({ "pane_count": panes.len(), "panes": &panes });
            record_bridge_trace(
                "list_panes",
                &format!("{} pane(s)", panes.len()),
                AuditDecision::Allowed,
                started,
                Some(&req_v),
                Some(&resp_v),
                cx,
            );
            incoming.respond(BridgeResponse::Panes { panes });
        }
        BridgeRequest::ReadPaneOutput {
            pane_id,
            max_lines,
            max_bytes,
            raw_ansi,
        } => {
            let req_v = json!({
                "pane_id": pane_id,
                "max_lines": max_lines,
                "max_bytes": max_bytes,
                "raw_ansi": raw_ansi,
            });
            let resp = match read_pane_output_across_windows(
                pane_id, max_lines, max_bytes, raw_ansi, cx,
            ) {
                Ok(out) => {
                    let resp_v = serde_json::to_value(&out).unwrap_or_else(|_| json!({}));
                    record_bridge_trace(
                        "read_pane_output",
                        &format!("pane {pane_id}"),
                        AuditDecision::Allowed,
                        started,
                        Some(&req_v),
                        Some(&resp_v),
                        cx,
                    );
                    BridgeResponse::PaneOutput(out)
                }
                Err(err) => {
                    // Private panes return PaneNotFound; record only the error code, never payload.
                    let resp_v = json!({ "error": err.code.as_str() });
                    record_bridge_trace(
                        "read_pane_output",
                        &format!("pane {pane_id}"),
                        AuditDecision::Blocked,
                        started,
                        Some(&req_v),
                        Some(&resp_v),
                        cx,
                    );
                    BridgeResponse::Error(err)
                }
            };
            incoming.respond(resp);
        }
        BridgeRequest::ReadLastCommand {
            pane_id,
            max_bytes,
            raw_ansi,
        } => {
            let req_v = json!({
                "pane_id": pane_id,
                "max_bytes": max_bytes,
                "raw_ansi": raw_ansi,
            });
            let resp = match read_last_command_across_windows(pane_id, max_bytes, raw_ansi, cx) {
                Ok(out) => {
                    let resp_v = serde_json::to_value(&out).unwrap_or_else(|_| json!({}));
                    record_bridge_trace(
                        "read_last_command",
                        &format!("pane {pane_id}"),
                        AuditDecision::Allowed,
                        started,
                        Some(&req_v),
                        Some(&resp_v),
                        cx,
                    );
                    BridgeResponse::LastCommand(out)
                }
                Err(err) => {
                    let resp_v = json!({ "error": err.code.as_str() });
                    record_bridge_trace(
                        "read_last_command",
                        &format!("pane {pane_id}"),
                        AuditDecision::Blocked,
                        started,
                        Some(&req_v),
                        Some(&resp_v),
                        cx,
                    );
                    BridgeResponse::Error(err)
                }
            };
            incoming.respond(resp);
        }
        BridgeRequest::SftpList {
            pane_id,
            bookmark_id,
            path,
            max_entries,
        } => {
            let req_v = json!({
                "pane_id": pane_id,
                "bookmark_id": bookmark_id,
                "path": path,
                "max_entries": max_entries,
            });
            if !caps.sftp_read {
                let resp_v = json!({ "error": "capability_disabled" });
                record_bridge_trace(
                    "sftp_list",
                    &path,
                    AuditDecision::Blocked,
                    started,
                    Some(&req_v),
                    Some(&resp_v),
                    cx,
                );
                incoming.respond(BridgeResponse::Error(BridgeError::new(
                    BridgeErrorCode::CapabilityDisabled,
                    "SFTP read-only access is disabled in Settings.",
                )));
                return;
            }
            if let Err(err) = validate_sftp_path(&path) {
                let resp_v = json!({ "error": err.code.as_str() });
                record_bridge_trace(
                    "sftp_list",
                    &path,
                    AuditDecision::Error,
                    started,
                    Some(&req_v),
                    Some(&resp_v),
                    cx,
                );
                incoming.respond(BridgeResponse::Error(err));
                return;
            }
            let conn = match resolve_sftp_connection(pane_id, bookmark_id.as_deref(), cx) {
                Ok(c) => c,
                Err(err) => {
                    let resp_v = json!({ "error": err.code.as_str() });
                    record_bridge_trace(
                        "sftp_list",
                        &path,
                        AuditDecision::Blocked,
                        started,
                        Some(&req_v),
                        Some(&resp_v),
                        cx,
                    );
                    incoming.respond(BridgeResponse::Error(err));
                    return;
                }
            };
            let resp_v = json!({ "status": "dispatched" });
            record_bridge_trace(
                "sftp_list",
                &path,
                AuditDecision::Allowed,
                started,
                Some(&req_v),
                Some(&resp_v),
                cx,
            );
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
            let req_v = json!({
                "pane_id": pane_id,
                "bookmark_id": bookmark_id,
                "path": path,
                "max_bytes": max_bytes,
            });
            if !caps.sftp_read {
                let resp_v = json!({ "error": "capability_disabled" });
                record_bridge_trace(
                    "sftp_read_file",
                    &path,
                    AuditDecision::Blocked,
                    started,
                    Some(&req_v),
                    Some(&resp_v),
                    cx,
                );
                incoming.respond(BridgeResponse::Error(BridgeError::new(
                    BridgeErrorCode::CapabilityDisabled,
                    "SFTP read-only access is disabled in Settings.",
                )));
                return;
            }
            if let Err(err) = validate_sftp_path(&path) {
                let resp_v = json!({ "error": err.code.as_str() });
                record_bridge_trace(
                    "sftp_read_file",
                    &path,
                    AuditDecision::Error,
                    started,
                    Some(&req_v),
                    Some(&resp_v),
                    cx,
                );
                incoming.respond(BridgeResponse::Error(err));
                return;
            }
            let conn = match resolve_sftp_connection(pane_id, bookmark_id.as_deref(), cx) {
                Ok(c) => c,
                Err(err) => {
                    let resp_v = json!({ "error": err.code.as_str() });
                    record_bridge_trace(
                        "sftp_read_file",
                        &path,
                        AuditDecision::Blocked,
                        started,
                        Some(&req_v),
                        Some(&resp_v),
                        cx,
                    );
                    incoming.respond(BridgeResponse::Error(err));
                    return;
                }
            };
            let resp_v = json!({ "status": "dispatched" });
            record_bridge_trace(
                "sftp_read_file",
                &path,
                AuditDecision::Allowed,
                started,
                Some(&req_v),
                Some(&resp_v),
                cx,
            );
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
            let resp_v = json!({ "status": "dispatched", "source": source });
            record_bridge_trace(
                "list_discovered_hosts",
                source.as_deref().unwrap_or("all"),
                AuditDecision::Allowed,
                started,
                Some(&json!({ "source": source })),
                Some(&resp_v),
                cx,
            );
            let svc = crate::app::services(cx);
            spawn_host_discovery(cfg, svc, permit, cap_mask, incoming);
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
            record_bridge_trace(
                "list_tunnels",
                &format!("{} tunnel(s)", tunnels.len()),
                AuditDecision::Allowed,
                started,
                Some(&json!({})),
                Some(&json!({ "tunnels": &tunnels })),
                cx,
            );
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
            record_bridge_trace(
                "get_fleet_diff",
                if result.active { "active" } else { "idle" },
                AuditDecision::Allowed,
                started,
                Some(&json!({})),
                Some(&serde_json::to_value(&result).unwrap_or_else(|_| json!({}))),
                cx,
            );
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
            record_bridge_trace(
                "list_resources",
                &format!("{} resource(s)", resources.len()),
                AuditDecision::Allowed,
                started,
                Some(&json!({})),
                Some(&json!({ "count": resources.len() })),
                cx,
            );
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
            let req_v = json!({ "uri": &uri });
            match parsed {
                ResourceUri::Bookmarks => {
                    let Some(store) = cx.try_global::<Services>().map(|svc| svc.store().clone())
                    else {
                        incoming.respond(BridgeResponse::Error(BridgeError::new(
                            BridgeErrorCode::NotConnected,
                            "Bookmark store is not ready.",
                        )));
                        return;
                    };
                    record_bridge_trace(
                        "read_resource",
                        &uri,
                        AuditDecision::Allowed,
                        started,
                        Some(&req_v),
                        Some(&json!({ "status": "dispatched" })),
                        cx,
                    );
                    spawn_bookmarks_resource(store, uri, cap_mask, incoming);
                }
                ResourceUri::Panes => {
                    let panes = collect_live_panes(cx);
                    let text =
                        encode_bounded_resource_list(&panes, "panes", false, HARD_READ_MAX_BYTES);
                    record_bridge_trace(
                        "read_resource",
                        &uri,
                        AuditDecision::Allowed,
                        started,
                        Some(&req_v),
                        Some(&json!({ "mime_type": "application/json", "bytes": text.len() })),
                        cx,
                    );
                    incoming.respond(BridgeResponse::ResourceRead(ResourceReadResult {
                        uri,
                        mime_type: "application/json".into(),
                        text,
                    }));
                }
                ResourceUri::PaneOutput(pane_id) => {
                    let resp = match read_pane_output_across_windows(pane_id, None, None, false, cx)
                    {
                        Ok(out) => {
                            record_bridge_trace(
                                "read_resource",
                                &uri,
                                AuditDecision::Allowed,
                                started,
                                Some(&req_v),
                                Some(&json!({ "mime_type": "text/plain", "text": &out.text })),
                                cx,
                            );
                            BridgeResponse::ResourceRead(ResourceReadResult {
                                uri,
                                mime_type: "text/plain".into(),
                                text: out.text,
                            })
                        }
                        Err(err) => {
                            record_bridge_trace(
                                "read_resource",
                                &uri,
                                AuditDecision::Blocked,
                                started,
                                Some(&req_v),
                                Some(&json!({ "error": err.code.as_str() })),
                                cx,
                            );
                            BridgeResponse::Error(err)
                        }
                    };
                    incoming.respond(resp);
                }
                ResourceUri::PaneLastCommand(pane_id) => {
                    let resp = match read_last_command_across_windows(pane_id, None, false, cx) {
                        Ok(out) => match serde_json::to_string_pretty(&out) {
                            Ok(text) => {
                                record_bridge_trace(
                                    "read_resource",
                                    &uri,
                                    AuditDecision::Allowed,
                                    started,
                                    Some(&req_v),
                                    Some(
                                        &json!({ "mime_type": "application/json", "text": &text }),
                                    ),
                                    cx,
                                );
                                BridgeResponse::ResourceRead(ResourceReadResult {
                                    uri,
                                    mime_type: "application/json".into(),
                                    text,
                                })
                            }
                            Err(e) => BridgeResponse::Error(BridgeError::new(
                                BridgeErrorCode::InternalError,
                                e.to_string(),
                            )),
                        },
                        Err(err) => {
                            record_bridge_trace(
                                "read_resource",
                                &uri,
                                AuditDecision::Blocked,
                                started,
                                Some(&req_v),
                                Some(&json!({ "error": err.code.as_str() })),
                                cx,
                            );
                            BridgeResponse::Error(err)
                        }
                    };
                    incoming.respond(resp);
                }
            }
        }
        BridgeRequest::OpenSession { bookmark_id, focus } => {
            let started = Instant::now();
            if caps.mode != BridgeMode::Act {
                incoming.respond(BridgeResponse::Error(BridgeError::new(
                    BridgeErrorCode::CapabilityDisabled,
                    "Read + Act mode is disabled in Settings.",
                )));
                return;
            }
            let bm_id = bookmark_id.trim().to_string();
            if bm_id.is_empty() || bm_id.len() > 128 || bm_id.chars().any(char::is_control) {
                incoming.respond(BridgeResponse::Error(BridgeError::new(
                    BridgeErrorCode::InvalidParams,
                    "Invalid bookmark_id.",
                )));
                return;
            }
            let Some(svc) = app::services(cx) else {
                incoming.respond(BridgeResponse::Error(BridgeError::new(
                    BridgeErrorCode::NotConnected,
                    "Bookmark store is not ready.",
                )));
                return;
            };
            let (settings, profiles) = cx
                .try_global::<AppRuntime>()
                .map(|rt| (rt.settings.clone(), rt.profiles.clone()))
                .unwrap_or_else(|| (Arc::new(AppSettings::default()), Arc::new(Vec::new())));
            let store = svc.store().clone();
            let bm_for_bg = bm_id.clone();
            let rx = spawn_store_io("mcp-open-lookup", move || {
                lookup_open_session_in_store(&store, &settings, &profiles, &bm_for_bg)
            });
            cx.spawn(async move |cx| {
                let lookup = rx.await.unwrap_or_else(|_| {
                    Err(BridgeError::new(
                        BridgeErrorCode::InternalError,
                        "Bookmark lookup worker terminated unexpectedly.",
                    ))
                });
                let _ = cx.update(|cx| {
                    continue_open_session_request(
                        bm_id,
                        focus.unwrap_or(true),
                        lookup,
                        started,
                        incoming,
                        cx,
                    );
                });
            })
            .detach();
        }
        BridgeRequest::SshExec {
            pane_id,
            bookmark_id,
            command,
            timeout_secs,
            max_bytes,
        } => {
            let started = Instant::now();
            if caps.mode != BridgeMode::Act {
                incoming.respond(BridgeResponse::Error(BridgeError::new(
                    BridgeErrorCode::CapabilityDisabled,
                    "Read + Act mode is disabled in Settings.",
                )));
                return;
            }
            if command.trim().is_empty()
                || command.len() > MAX_SSH_EXEC_COMMAND_BYTES
                || command.contains('\0')
            {
                incoming.respond(BridgeResponse::Error(BridgeError::new(
                    BridgeErrorCode::InvalidParams,
                    "Command must be non-empty, at most 16384 bytes, and contain no NUL bytes.",
                )));
                return;
            }
            let timeout_secs = clamp_exec_timeout_secs(timeout_secs);
            let max_bytes = clamp_exec_max_bytes(max_bytes);
            let live_pane = match resolve_ssh_exec_live_panes(pane_id, bookmark_id.as_deref(), cx) {
                Ok(r) => r,
                Err(err) => {
                    let label = bookmark_id
                        .as_deref()
                        .map(|b| format!("bookmark:{b}"))
                        .or_else(|| pane_id.map(|p| format!("pane:{p}")))
                        .unwrap_or_else(|| "unknown".into());
                    cx.update_global::<AppRuntime, _>(|rt, _| {
                        rt.mcp_bridge
                            .audit
                            .record("ssh_exec", &label, AuditDecision::Blocked, 0);
                    });
                    incoming.respond(BridgeResponse::Error(err));
                    return;
                }
            };
            let effective_bm = live_pane
                .bookmark_id
                .clone()
                .or_else(|| bookmark_id.clone());
            if let Some(bm_for_bg) = effective_bm
                && let Some(svc) = app::services(cx)
            {
                let (settings, profiles) = cx
                    .try_global::<AppRuntime>()
                    .map(|rt| (rt.settings.clone(), rt.profiles.clone()))
                    .unwrap_or_else(|| (Arc::new(AppSettings::default()), Arc::new(Vec::new())));
                let store = svc.store().clone();
                let rx = spawn_store_io("mcp-exec-env", move || {
                    bookmark_env_is_prod_in_store(&store, &settings, &profiles, &bm_for_bg)
                });
                cx.spawn(async move |cx| {
                    let store_env = rx.await.ok().flatten();
                    let _ = cx.update(|cx| {
                        continue_ssh_exec_request(
                            pane_id,
                            bookmark_id,
                            command,
                            timeout_secs,
                            max_bytes,
                            store_env,
                            started,
                            incoming,
                            cx,
                        );
                    });
                })
                .detach();
            } else {
                continue_ssh_exec_request(
                    pane_id,
                    bookmark_id,
                    command,
                    timeout_secs,
                    max_bytes,
                    None,
                    started,
                    incoming,
                    cx,
                );
            }
        }
        BridgeRequest::SendToPane {
            pane_id,
            text,
            press_enter,
        } => {
            let started = Instant::now();
            if caps.mode != BridgeMode::Act || !caps.send_to_pane {
                incoming.respond(BridgeResponse::Error(BridgeError::new(
                    BridgeErrorCode::CapabilityDisabled,
                    "MCP input into live terminal panes (send_to_pane) is disabled in Settings.",
                )));
                return;
            }
            if pane_id == 0 {
                incoming.respond(BridgeResponse::Error(BridgeError::new(
                    BridgeErrorCode::InvalidParams,
                    "Invalid send_to_pane pane_id.",
                )));
                return;
            }
            let text = match normalize_mcp_pane_input(&text, press_enter) {
                Ok(normalized) => normalized,
                Err(msg) => {
                    incoming.respond(BridgeResponse::Error(BridgeError::new(
                        BridgeErrorCode::InvalidParams,
                        msg,
                    )));
                    return;
                }
            };
            let live_pane = match resolve_input_pane(pane_id, cx) {
                Ok(r) => r,
                Err(err) => {
                    cx.update_global::<AppRuntime, _>(|rt, _| {
                        rt.mcp_bridge.audit.record(
                            "send_to_pane",
                            &format!("pane:{pane_id}"),
                            AuditDecision::Blocked,
                            0,
                        );
                    });
                    incoming.respond(BridgeResponse::Error(err));
                    return;
                }
            };
            if let Some(bm_for_bg) = live_pane.bookmark_id.clone()
                && let Some(svc) = app::services(cx)
            {
                let (settings, profiles) = cx
                    .try_global::<AppRuntime>()
                    .map(|rt| (rt.settings.clone(), rt.profiles.clone()))
                    .unwrap_or_else(|| (Arc::new(AppSettings::default()), Arc::new(Vec::new())));
                let store = svc.store().clone();
                let rx = spawn_store_io("mcp-send-env", move || {
                    bookmark_env_is_prod_in_store(&store, &settings, &profiles, &bm_for_bg)
                });
                cx.spawn(async move |cx| {
                    let store_env = rx.await.ok().flatten();
                    let _ = cx.update(|cx| {
                        continue_send_to_pane_request(
                            pane_id,
                            text,
                            press_enter,
                            store_env,
                            started,
                            incoming,
                            cx,
                        );
                    });
                })
                .detach();
            } else {
                continue_send_to_pane_request(
                    pane_id,
                    text,
                    press_enter,
                    None,
                    started,
                    incoming,
                    cx,
                );
            }
        }
        BridgeRequest::SftpWriteFile {
            pane_id,
            bookmark_id,
            path,
            content,
            overwrite,
        } => {
            let started = Instant::now();
            if caps.mode != BridgeMode::Act || !caps.sftp_write {
                incoming.respond(BridgeResponse::Error(BridgeError::new(
                    BridgeErrorCode::CapabilityDisabled,
                    "MCP SFTP file writes and deletes are disabled in Settings.",
                )));
                return;
            }
            if let Err(err) = validate_sftp_file_mutation_path(&path) {
                incoming.respond(BridgeResponse::Error(err));
                return;
            }
            if content.len() > MAX_SFTP_WRITE_BYTES {
                incoming.respond(BridgeResponse::Error(BridgeError::new(
                    BridgeErrorCode::InvalidParams,
                    "SFTP file content exceeds maximum 256 KiB limit.",
                )));
                return;
            }
            let live_pane = match resolve_ssh_exec_live_panes(pane_id, bookmark_id.as_deref(), cx) {
                Ok(r) => r,
                Err(err) => {
                    let label = bookmark_id
                        .as_deref()
                        .map(|b| format!("bookmark:{b}"))
                        .or_else(|| pane_id.map(|p| format!("pane:{p}")))
                        .unwrap_or_else(|| "unknown".into());
                    cx.update_global::<AppRuntime, _>(|rt, _| {
                        rt.mcp_bridge.audit.record(
                            "sftp_write_file",
                            &label,
                            AuditDecision::Blocked,
                            0,
                        );
                    });
                    incoming.respond(BridgeResponse::Error(err));
                    return;
                }
            };
            let effective_bm = live_pane
                .bookmark_id
                .clone()
                .or_else(|| bookmark_id.clone());
            if let Some(bm_for_bg) = effective_bm
                && let Some(svc) = app::services(cx)
            {
                let (settings, profiles) = cx
                    .try_global::<AppRuntime>()
                    .map(|rt| (rt.settings.clone(), rt.profiles.clone()))
                    .unwrap_or_else(|| (Arc::new(AppSettings::default()), Arc::new(Vec::new())));
                let store = svc.store().clone();
                let rx = spawn_store_io("mcp-sftpw-env", move || {
                    bookmark_env_is_prod_in_store(&store, &settings, &profiles, &bm_for_bg)
                });
                cx.spawn(async move |cx| {
                    let store_env = rx.await.ok().flatten();
                    let _ = cx.update(|cx| {
                        continue_sftp_write_file_request(
                            pane_id,
                            bookmark_id,
                            path,
                            content,
                            overwrite,
                            store_env,
                            started,
                            incoming,
                            cx,
                        );
                    });
                })
                .detach();
            } else {
                continue_sftp_write_file_request(
                    pane_id,
                    bookmark_id,
                    path,
                    content,
                    overwrite,
                    None,
                    started,
                    incoming,
                    cx,
                );
            }
        }
        BridgeRequest::SftpDelete {
            pane_id,
            bookmark_id,
            path,
        } => {
            let started = Instant::now();
            if caps.mode != BridgeMode::Act || !caps.sftp_write {
                incoming.respond(BridgeResponse::Error(BridgeError::new(
                    BridgeErrorCode::CapabilityDisabled,
                    "MCP SFTP file writes and deletes are disabled in Settings.",
                )));
                return;
            }
            if let Err(err) = validate_sftp_file_mutation_path(&path) {
                incoming.respond(BridgeResponse::Error(err));
                return;
            }
            let live_pane = match resolve_ssh_exec_live_panes(pane_id, bookmark_id.as_deref(), cx) {
                Ok(r) => r,
                Err(err) => {
                    let label = bookmark_id
                        .as_deref()
                        .map(|b| format!("bookmark:{b}"))
                        .or_else(|| pane_id.map(|p| format!("pane:{p}")))
                        .unwrap_or_else(|| "unknown".into());
                    cx.update_global::<AppRuntime, _>(|rt, _| {
                        rt.mcp_bridge.audit.record(
                            "sftp_delete",
                            &label,
                            AuditDecision::Blocked,
                            0,
                        );
                    });
                    incoming.respond(BridgeResponse::Error(err));
                    return;
                }
            };
            let effective_bm = live_pane
                .bookmark_id
                .clone()
                .or_else(|| bookmark_id.clone());
            if let Some(bm_for_bg) = effective_bm
                && let Some(svc) = app::services(cx)
            {
                let (settings, profiles) = cx
                    .try_global::<AppRuntime>()
                    .map(|rt| (rt.settings.clone(), rt.profiles.clone()))
                    .unwrap_or_else(|| (Arc::new(AppSettings::default()), Arc::new(Vec::new())));
                let store = svc.store().clone();
                let rx = spawn_store_io("mcp-sftpd-env", move || {
                    bookmark_env_is_prod_in_store(&store, &settings, &profiles, &bm_for_bg)
                });
                cx.spawn(async move |cx| {
                    let store_env = rx.await.ok().flatten();
                    let _ = cx.update(|cx| {
                        continue_sftp_delete_request(
                            pane_id,
                            bookmark_id,
                            path,
                            store_env,
                            started,
                            incoming,
                            cx,
                        );
                    });
                })
                .detach();
            } else {
                continue_sftp_delete_request(
                    pane_id,
                    bookmark_id,
                    path,
                    None,
                    started,
                    incoming,
                    cx,
                );
            }
        }
    }
}

fn continue_open_session_request(
    bm_id: String,
    focus: bool,
    lookup: Result<StoreOpenSessionInfo, BridgeError>,
    started: Instant,
    incoming: IncomingRequest,
    cx: &mut App,
) {
    if incoming.is_cancelled() {
        incoming.respond(BridgeResponse::Error(BridgeError::new(
            BridgeErrorCode::Revoked,
            "Request was cancelled before execution.",
        )));
        return;
    }
    let (caps, custom_rules) = cx.try_global::<AppRuntime>().map_or_else(
        || (BridgeCapabilities::default(), Vec::new()),
        |rt| {
            (
                bridge_capabilities(&rt.settings),
                crate::prod_shield::custom_rules(&rt.settings),
            )
        },
    );
    let quitting = window_hub::is_quitting(cx);
    let info = match lookup {
        Ok(i) => i,
        Err(err) => {
            if cx.try_global::<AppRuntime>().is_some() {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    rt.mcp_bridge
                        .audit
                        .record("open_session", &bm_id, AuditDecision::Blocked, 0);
                });
            }
            incoming.respond(BridgeResponse::Error(err));
            return;
        }
    };
    let open_panes = collect_open_observe_panes(cx);
    let target = build_open_session_target(&bm_id, &info, &open_panes);
    let decision = cx
        .try_global::<AppRuntime>()
        .map(|rt| {
            evaluate_act_policy(
                caps.mode,
                quitting,
                caps.block_prod_act,
                &target,
                &custom_rules,
                &rt.mcp_bridge.grants,
            )
        })
        .unwrap_or_else(|| {
            ActPolicyDecision::Block(BridgeError::new(
                BridgeErrorCode::NotConnected,
                "Runtime unavailable.",
            ))
        });
    match decision {
        ActPolicyDecision::Block(err) => {
            if cx.try_global::<AppRuntime>().is_some() {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    rt.mcp_bridge.audit.record(
                        "open_session",
                        &target.target_summary,
                        AuditDecision::Blocked,
                        0,
                    );
                });
            }
            incoming.respond(BridgeResponse::Error(err));
        }
        ActPolicyDecision::AutoAllowByGrant { .. } => {
            execute_open_session(
                bm_id,
                focus,
                info.title,
                info.protocol,
                &target.target_summary,
                AuditDecision::Allowed,
                started,
                incoming,
                cx,
            );
        }
        ActPolicyDecision::Prompt {
            danger,
            allow_session_grant,
            firewall_reason,
            ..
        } => {
            let cancel = incoming.cancel_flag();
            let snapshot = ApprovalSnapshot {
                was_prod: target.is_prod,
                was_dangerous: danger,
            };
            let expected_target = info.target_pin();
            let pending = PendingApproval {
                started,
                target,
                snapshot,
                danger,
                allow_session_grant,
                firewall_reason,
                action: PendingActAction::OpenSession {
                    bookmark_id: bm_id,
                    focus,
                    title: info.title,
                    protocol: info.protocol,
                    expected_target: Box::new(expected_target),
                },
                incoming,
            };
            enqueue_and_maybe_show(cancel, pending, cx);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn continue_ssh_exec_request(
    pane_id: Option<u64>,
    bookmark_id: Option<String>,
    command: String,
    timeout_secs: u64,
    max_bytes: usize,
    store_env: Option<(bool, Option<String>)>,
    started: Instant,
    incoming: IncomingRequest,
    cx: &mut App,
) {
    if incoming.is_cancelled() {
        incoming.respond(BridgeResponse::Error(BridgeError::new(
            BridgeErrorCode::Revoked,
            "Request was cancelled before execution.",
        )));
        return;
    }
    let (caps, cap_mask, custom_rules) = cx.try_global::<AppRuntime>().map_or_else(
        || {
            (
                BridgeCapabilities::default(),
                Arc::new(AtomicU8::new(0)),
                Vec::new(),
            )
        },
        |rt| {
            (
                bridge_capabilities(&rt.settings),
                rt.mcp_bridge.cap_mask.clone(),
                crate::prod_shield::custom_rules(&rt.settings),
            )
        },
    );
    let quitting = window_hub::is_quitting(cx);
    // Re-resolve live panes and Observe state AFTER the off-thread store lookup so any pane
    // close, Observe toggle, or mode drop during the background lookup is respected immediately.
    let resolved = match resolve_ssh_exec_live_panes(pane_id, bookmark_id.as_deref(), cx) {
        Ok(r) => r,
        Err(err) => {
            let label = bookmark_id
                .as_deref()
                .map(|b| format!("bookmark:{b}"))
                .or_else(|| pane_id.map(|p| format!("pane:{p}")))
                .unwrap_or_else(|| "unknown".into());
            if cx.try_global::<AppRuntime>().is_some() {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    rt.mcp_bridge
                        .audit
                        .record("ssh_exec", &label, AuditDecision::Blocked, 0);
                });
            }
            incoming.respond(BridgeResponse::Error(err));
            return;
        }
    };
    let open_panes = collect_open_observe_panes(cx);
    let (conn, target) = finalize_ssh_exec_target(
        resolved,
        bookmark_id.as_deref(),
        &command,
        store_env,
        &open_panes,
    );
    let decision = cx
        .try_global::<AppRuntime>()
        .map(|rt| {
            evaluate_act_policy(
                caps.mode,
                quitting,
                caps.block_prod_act,
                &target,
                &custom_rules,
                &rt.mcp_bridge.grants,
            )
        })
        .unwrap_or_else(|| {
            ActPolicyDecision::Block(BridgeError::new(
                BridgeErrorCode::NotConnected,
                "Runtime unavailable.",
            ))
        });
    match decision {
        ActPolicyDecision::Block(err) => {
            if cx.try_global::<AppRuntime>().is_some() {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    rt.mcp_bridge.audit.record(
                        "ssh_exec",
                        &target.target_summary,
                        AuditDecision::Blocked,
                        0,
                    );
                });
            }
            incoming.respond(BridgeResponse::Error(err));
        }
        ActPolicyDecision::AutoAllowByGrant { .. } => {
            let cancel = incoming.cancel_flag();
            cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.mcp_bridge.audit.record(
                    "ssh_exec",
                    &target.target_summary,
                    AuditDecision::Allowed,
                    0,
                );
                rt.mcp_bridge.register_cancel(
                    &cancel,
                    target.pane_id,
                    target.bookmark_id.clone(),
                    Some(conn.id()),
                    CAP_ACT,
                );
            });
            let done = crate::root::flight::track_mcp_action(
                target.pane_id,
                format!("ssh_exec: {command}"),
                cx,
            );
            spawn_ssh_exec(
                conn,
                command,
                timeout_secs,
                max_bytes,
                cap_mask,
                incoming,
                done,
            );
        }
        ActPolicyDecision::Prompt {
            danger,
            allow_session_grant,
            firewall_reason,
            ..
        } => {
            let cancel = incoming.cancel_flag();
            let snapshot = ApprovalSnapshot {
                was_prod: target.is_prod,
                was_dangerous: danger,
            };
            let pending = PendingApproval {
                started,
                target,
                snapshot,
                danger,
                allow_session_grant,
                firewall_reason,
                action: PendingActAction::SshExec {
                    pane_id,
                    bookmark_id,
                    expected_conn_id: conn.id(),
                    command,
                    timeout_secs,
                    max_bytes,
                },
                incoming,
            };
            enqueue_and_maybe_show(cancel, pending, cx);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn continue_send_to_pane_request(
    pane_id: u64,
    text: String,
    press_enter: bool,
    store_env: Option<(bool, Option<String>)>,
    started: Instant,
    incoming: IncomingRequest,
    cx: &mut App,
) {
    if incoming.is_cancelled() {
        incoming.respond(BridgeResponse::Error(BridgeError::new(
            BridgeErrorCode::Revoked,
            "Request was cancelled before execution.",
        )));
        return;
    }
    let (caps, custom_rules) = cx.try_global::<AppRuntime>().map_or_else(
        || (BridgeCapabilities::default(), Vec::new()),
        |rt| {
            (
                bridge_capabilities(&rt.settings),
                crate::prod_shield::custom_rules(&rt.settings),
            )
        },
    );
    if !caps.send_to_pane {
        incoming.respond(BridgeResponse::Error(BridgeError::new(
            BridgeErrorCode::CapabilityDisabled,
            "MCP input into live terminal panes (send_to_pane) is disabled in Settings.",
        )));
        return;
    }
    let quitting = window_hub::is_quitting(cx);
    let resolved = match resolve_input_pane(pane_id, cx) {
        Ok(r) => r,
        Err(err) => {
            if cx.try_global::<AppRuntime>().is_some() {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    rt.mcp_bridge.audit.record(
                        "send_to_pane",
                        &format!("pane:{pane_id}"),
                        AuditDecision::Blocked,
                        0,
                    );
                });
            }
            incoming.respond(BridgeResponse::Error(err));
            return;
        }
    };
    let session_token = resolved.session_token;
    let ssh_conn_id = resolved.ssh_conn_id;
    let open_panes = collect_open_observe_panes(cx);
    let target = finalize_send_to_pane_target(resolved, &text, store_env, &open_panes);
    let decision = cx
        .try_global::<AppRuntime>()
        .map(|rt| {
            evaluate_act_policy(
                caps.mode,
                quitting,
                caps.block_prod_act,
                &target,
                &custom_rules,
                &rt.mcp_bridge.grants,
            )
        })
        .unwrap_or_else(|| {
            ActPolicyDecision::Block(BridgeError::new(
                BridgeErrorCode::NotConnected,
                "Runtime unavailable.",
            ))
        });
    match decision {
        ActPolicyDecision::Block(err) => {
            if cx.try_global::<AppRuntime>().is_some() {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    rt.mcp_bridge.audit.record(
                        "send_to_pane",
                        &target.target_summary,
                        AuditDecision::Blocked,
                        0,
                    );
                });
            }
            incoming.respond(BridgeResponse::Error(err));
        }
        ActPolicyDecision::AutoAllowByGrant { .. } => {
            execute_send_to_pane(
                pane_id,
                Some(session_token),
                text,
                press_enter,
                &target.target_summary,
                AuditDecision::Allowed,
                started,
                incoming,
                cx,
            );
        }
        ActPolicyDecision::Prompt {
            danger,
            allow_session_grant,
            firewall_reason,
            ..
        } => {
            let cancel = incoming.cancel_flag();
            let snapshot = ApprovalSnapshot {
                was_prod: target.is_prod,
                was_dangerous: danger,
            };
            let pending = PendingApproval {
                started,
                target,
                snapshot,
                danger,
                allow_session_grant,
                firewall_reason,
                action: PendingActAction::SendToPane {
                    pane_id,
                    expected_session_token: session_token,
                    expected_ssh_conn_id: ssh_conn_id,
                    text,
                    press_enter,
                },
                incoming,
            };
            enqueue_and_maybe_show(cancel, pending, cx);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn continue_sftp_write_file_request(
    pane_id: Option<u64>,
    bookmark_id: Option<String>,
    path: String,
    content: String,
    overwrite: bool,
    store_env: Option<(bool, Option<String>)>,
    started: Instant,
    incoming: IncomingRequest,
    cx: &mut App,
) {
    if incoming.is_cancelled() {
        incoming.respond(BridgeResponse::Error(BridgeError::new(
            BridgeErrorCode::Revoked,
            "Request was cancelled before execution.",
        )));
        return;
    }
    let (caps, cap_mask, custom_rules) = cx.try_global::<AppRuntime>().map_or_else(
        || {
            (
                BridgeCapabilities::default(),
                Arc::new(AtomicU8::new(0)),
                Vec::new(),
            )
        },
        |rt| {
            (
                bridge_capabilities(&rt.settings),
                rt.mcp_bridge.cap_mask.clone(),
                crate::prod_shield::custom_rules(&rt.settings),
            )
        },
    );
    if !caps.sftp_write {
        incoming.respond(BridgeResponse::Error(BridgeError::new(
            BridgeErrorCode::CapabilityDisabled,
            "MCP SFTP file writes and deletes are disabled in Settings.",
        )));
        return;
    }
    let quitting = window_hub::is_quitting(cx);
    let resolved = match resolve_ssh_exec_live_panes(pane_id, bookmark_id.as_deref(), cx) {
        Ok(r) => r,
        Err(err) => {
            let label = bookmark_id
                .as_deref()
                .map(|b| format!("bookmark:{b}"))
                .or_else(|| pane_id.map(|p| format!("pane:{p}")))
                .unwrap_or_else(|| "unknown".into());
            if cx.try_global::<AppRuntime>().is_some() {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    rt.mcp_bridge.audit.record(
                        "sftp_write_file",
                        &label,
                        AuditDecision::Blocked,
                        0,
                    );
                });
            }
            incoming.respond(BridgeResponse::Error(err));
            return;
        }
    };
    let open_panes = collect_open_observe_panes(cx);
    let (conn, target) = finalize_sftp_act_target(
        ActToolKind::SftpWriteFile,
        resolved,
        bookmark_id.as_deref(),
        &path,
        store_env,
        &open_panes,
    );
    let decision = cx
        .try_global::<AppRuntime>()
        .map(|rt| {
            evaluate_act_policy(
                caps.mode,
                quitting,
                caps.block_prod_act,
                &target,
                &custom_rules,
                &rt.mcp_bridge.grants,
            )
        })
        .unwrap_or_else(|| {
            ActPolicyDecision::Block(BridgeError::new(
                BridgeErrorCode::NotConnected,
                "Runtime unavailable.",
            ))
        });
    match decision {
        ActPolicyDecision::Block(err) => {
            if cx.try_global::<AppRuntime>().is_some() {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    rt.mcp_bridge.audit.record(
                        "sftp_write_file",
                        &target.target_summary,
                        AuditDecision::Blocked,
                        0,
                    );
                });
            }
            incoming.respond(BridgeResponse::Error(err));
        }
        ActPolicyDecision::AutoAllowByGrant { .. } => {
            let cancel = incoming.cancel_flag();
            cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.mcp_bridge.audit.record(
                    "sftp_write_file",
                    &target.target_summary,
                    AuditDecision::Allowed,
                    0,
                );
                rt.mcp_bridge.register_cancel(
                    &cancel,
                    target.pane_id,
                    target.bookmark_id.clone(),
                    Some(conn.id()),
                    CAP_ACT | CAP_SFTP_WRITE,
                );
            });
            let done = crate::root::flight::track_mcp_action(
                target.pane_id,
                format!("sftp_write_file: {path}"),
                cx,
            );
            spawn_sftp_write_file(conn, path, content, overwrite, cap_mask, incoming, done);
        }
        ActPolicyDecision::Prompt {
            danger,
            allow_session_grant,
            firewall_reason,
            ..
        } => {
            let cancel = incoming.cancel_flag();
            let snapshot = ApprovalSnapshot {
                was_prod: target.is_prod,
                was_dangerous: danger,
            };
            let pending = PendingApproval {
                started,
                target,
                snapshot,
                danger,
                allow_session_grant,
                firewall_reason,
                action: PendingActAction::SftpWriteFile {
                    pane_id,
                    bookmark_id,
                    expected_conn_id: conn.id(),
                    path,
                    content,
                    overwrite,
                },
                incoming,
            };
            enqueue_and_maybe_show(cancel, pending, cx);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn continue_sftp_delete_request(
    pane_id: Option<u64>,
    bookmark_id: Option<String>,
    path: String,
    store_env: Option<(bool, Option<String>)>,
    started: Instant,
    incoming: IncomingRequest,
    cx: &mut App,
) {
    if incoming.is_cancelled() {
        incoming.respond(BridgeResponse::Error(BridgeError::new(
            BridgeErrorCode::Revoked,
            "Request was cancelled before execution.",
        )));
        return;
    }
    let (caps, custom_rules) = cx.try_global::<AppRuntime>().map_or_else(
        || (BridgeCapabilities::default(), Vec::new()),
        |rt| {
            (
                bridge_capabilities(&rt.settings),
                crate::prod_shield::custom_rules(&rt.settings),
            )
        },
    );
    if !caps.sftp_write {
        incoming.respond(BridgeResponse::Error(BridgeError::new(
            BridgeErrorCode::CapabilityDisabled,
            "MCP SFTP file writes and deletes are disabled in Settings.",
        )));
        return;
    }
    let quitting = window_hub::is_quitting(cx);
    let resolved = match resolve_ssh_exec_live_panes(pane_id, bookmark_id.as_deref(), cx) {
        Ok(r) => r,
        Err(err) => {
            let label = bookmark_id
                .as_deref()
                .map(|b| format!("bookmark:{b}"))
                .or_else(|| pane_id.map(|p| format!("pane:{p}")))
                .unwrap_or_else(|| "unknown".into());
            if cx.try_global::<AppRuntime>().is_some() {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    rt.mcp_bridge
                        .audit
                        .record("sftp_delete", &label, AuditDecision::Blocked, 0);
                });
            }
            incoming.respond(BridgeResponse::Error(err));
            return;
        }
    };
    let open_panes = collect_open_observe_panes(cx);
    let (conn, target) = finalize_sftp_act_target(
        ActToolKind::SftpDelete,
        resolved,
        bookmark_id.as_deref(),
        &path,
        store_env,
        &open_panes,
    );
    let expected_conn_id = conn.id();
    let decision = cx
        .try_global::<AppRuntime>()
        .map(|rt| {
            evaluate_act_policy(
                caps.mode,
                quitting,
                caps.block_prod_act,
                &target,
                &custom_rules,
                &rt.mcp_bridge.grants,
            )
        })
        .unwrap_or_else(|| {
            ActPolicyDecision::Block(BridgeError::new(
                BridgeErrorCode::NotConnected,
                "Runtime unavailable.",
            ))
        });
    match decision {
        ActPolicyDecision::Block(err) => {
            if cx.try_global::<AppRuntime>().is_some() {
                cx.update_global::<AppRuntime, _>(|rt, _| {
                    rt.mcp_bridge.audit.record(
                        "sftp_delete",
                        &target.target_summary,
                        AuditDecision::Blocked,
                        0,
                    );
                });
            }
            incoming.respond(BridgeResponse::Error(err));
        }
        ActPolicyDecision::AutoAllowByGrant { .. } => {
            // Unreachable because `evaluate_act_policy` never auto-allows `SftpDelete`; fail safe
            // by prompting anyway if ever returned.
            let cancel = incoming.cancel_flag();
            let snapshot = ApprovalSnapshot {
                was_prod: target.is_prod,
                was_dangerous: true,
            };
            let pending = PendingApproval {
                started,
                target,
                snapshot,
                danger: true,
                allow_session_grant: false,
                firewall_reason: None,
                action: PendingActAction::SftpDelete {
                    pane_id,
                    bookmark_id,
                    expected_conn_id,
                    path,
                },
                incoming,
            };
            enqueue_and_maybe_show(cancel, pending, cx);
        }
        ActPolicyDecision::Prompt {
            danger,
            firewall_reason,
            ..
        } => {
            let cancel = incoming.cancel_flag();
            let snapshot = ApprovalSnapshot {
                was_prod: target.is_prod,
                was_dangerous: danger,
            };
            let pending = PendingApproval {
                started,
                target,
                snapshot,
                danger,
                allow_session_grant: false,
                firewall_reason,
                action: PendingActAction::SftpDelete {
                    pane_id,
                    bookmark_id,
                    expected_conn_id,
                    path,
                },
                incoming,
            };
            enqueue_and_maybe_show(cancel, pending, cx);
        }
    }
}

fn enqueue_and_maybe_show(cancel: Arc<AtomicBool>, pending: PendingApproval, cx: &mut App) {
    // Prune any already-expired / already-cancelled items before checking capacity.
    tick_approval_queue(cx);
    let enq = cx.update_global::<AppRuntime, _>(|rt, _| {
        rt.mcp_bridge
            .approvals
            .enqueue(Instant::now(), cancel, pending)
    });
    match enq {
        Ok((_id, became_active)) => {
            if became_active {
                // Defer opening the modal so callers that hold a window borrow (including GPUI
                // tests inside `vcx.update`) never trip `handle.update` re-entrancy failure.
                ensure_queue_timer(cx);
                cx.defer(show_active_approval);
            } else {
                ensure_queue_timer(cx);
                notify_all_windows(cx);
            }
        }
        Err(boxed) => {
            let (err, p) = *boxed;
            cx.update_global::<AppRuntime, _>(|rt, _| {
                rt.mcp_bridge.audit.record(
                    p.target.tool.as_str(),
                    &p.target.target_summary,
                    AuditDecision::Blocked,
                    0,
                );
            });
            p.incoming.respond(BridgeResponse::Error(err));
        }
    }
}

#[cfg(all(test, not(windows)))]
pub(crate) fn enqueue_open_session_approval_for_test(
    bookmark_id: &str,
    title: &str,
    cx: &mut App,
) -> mpsc::Receiver<BridgeResponse> {
    let (incoming, rx) = IncomingRequest::new_in_memory(BridgeRequest::OpenSession {
        bookmark_id: bookmark_id.to_string(),
        focus: Some(false),
    });
    let cancel = incoming.cancel_flag();
    let info = app::services(cx).and_then(|svc| {
        let (settings, profiles) = cx
            .try_global::<AppRuntime>()
            .map(|rt| (rt.settings.clone(), rt.profiles.clone()))
            .unwrap_or_else(|| (Arc::new(AppSettings::default()), Arc::new(Vec::new())));
        lookup_open_session_in_store(svc.store(), &settings, &profiles, bookmark_id).ok()
    });
    let (target_summary, action_title, protocol, expected_target) = match info {
        Some(i) => {
            let pin = i.target_pin();
            (i.target_summary, i.title, i.protocol, pin)
        }
        None => {
            let fallback_bm = nekoterm_store::Bookmark::ssh(title, "demo.example", "ops");
            let summary = format!("{title} (ops@demo.example)");
            let pin = OpenSessionTargetPin {
                protocol: "ssh".to_string(),
                destination_key: fallback_bm.session.destination_key(),
                target_summary: summary.clone(),
                session: fallback_bm.session,
            };
            (summary, title.to_string(), "ssh".to_string(), pin)
        }
    };
    let target = ActTargetInfo {
        tool: ActToolKind::OpenSession,
        target_summary,
        grant_key: SessionGrantKey::bookmark(GrantScope::OpenSession, bookmark_id),
        pane_id: None,
        bookmark_id: Some(bookmark_id.to_string()),
        is_private: false,
        is_observe: false,
        is_prod: false,
        env_label: None,
        command: None,
    };
    let pending = PendingApproval {
        started: Instant::now(),
        target,
        snapshot: ApprovalSnapshot {
            was_prod: false,
            was_dangerous: false,
        },
        danger: false,
        allow_session_grant: true,
        firewall_reason: None,
        action: PendingActAction::OpenSession {
            bookmark_id: bookmark_id.to_string(),
            focus: false,
            title: action_title,
            protocol,
            expected_target: Box::new(expected_target),
        },
        incoming,
    };
    enqueue_and_maybe_show(cancel, pending, cx);
    rx
}

#[cfg(all(test, not(windows)))]
pub(crate) fn grant_for_test(key: SessionGrantKey, label: &str, cx: &mut App) {
    cx.update_global::<AppRuntime, _>(|rt, _| {
        rt.mcp_bridge
            .grants
            .grant(key, label.to_string(), policy::unix_now_secs());
    });
}

#[cfg(all(test, not(windows)))]
pub(crate) fn has_grant_for_test(
    scope: GrantScope,
    pane_id: Option<u64>,
    bookmark_id: Option<&str>,
    cx: &App,
) -> bool {
    cx.try_global::<AppRuntime>()
        .is_some_and(|rt| rt.mcp_bridge.grants.covers(scope, pane_id, bookmark_id))
}

#[cfg(all(test, not(windows)))]
pub(crate) fn pending_approvals_count_for_test(cx: &App) -> usize {
    cx.try_global::<AppRuntime>()
        .map_or(0, |rt| rt.mcp_bridge.approvals.total_len())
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
        assert!(!bridge_block_prod_act(&s));
        assert!(!bridge_send_to_pane(&s));
        assert!(!bridge_sftp_write(&s));
        assert_eq!(bridge_capabilities(&s), BridgeCapabilities::default());

        // Enabling sub-flags while mode is Off leaves effective capabilities disabled.
        crate::host_discovery_ui::set_bool_key(&mut s, MCP_BRIDGE_SFTP_READ_KEY, false, true);
        crate::host_discovery_ui::set_bool_key(&mut s, MCP_BRIDGE_OPS_META_KEY, false, true);
        crate::host_discovery_ui::set_bool_key(&mut s, MCP_BRIDGE_RESOURCES_KEY, false, true);
        crate::host_discovery_ui::set_bool_key(&mut s, MCP_BRIDGE_BLOCK_PROD_ACT_KEY, false, true);
        crate::host_discovery_ui::set_bool_key(&mut s, MCP_BRIDGE_SEND_TO_PANE_KEY, false, true);
        crate::host_discovery_ui::set_bool_key(&mut s, MCP_BRIDGE_SFTP_WRITE_KEY, false, true);
        assert!(bridge_sftp_read(&s));
        assert!(bridge_block_prod_act(&s));
        assert!(bridge_send_to_pane(&s));
        assert!(bridge_sftp_write(&s));
        assert_eq!(bridge_capabilities(&s), BridgeCapabilities::default());

        // Enabling Read mode activates Read optional capabilities, while Act-only toggles stay off.
        s.extra.insert(MCP_BRIDGE_MODE_KEY.into(), "read".into());
        let caps = bridge_capabilities(&s);
        assert_eq!(caps.mode, BridgeMode::Read);
        assert!(caps.sftp_read);
        assert!(caps.ops_meta);
        assert!(caps.resources);
        assert!(caps.block_prod_act);
        assert!(!caps.send_to_pane);
        assert!(!caps.sftp_write);
        let st = caps.status();
        assert!(st.live_connected);
        assert!(st.sftp_read);
        assert!(st.ops_meta);
        assert!(st.resources);
        assert!(st.block_prod_act);
        assert!(!st.send_to_pane);
        assert!(!st.sftp_write);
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
        assert_eq!(caps.to_mask() & CAP_ACT, 0);
        assert_eq!(caps.to_mask() & CAP_SEND_TO_PANE, 0);
        assert_eq!(caps.to_mask() & CAP_SFTP_WRITE, 0);

        // Enabling Act mode adds live_act, send_to_pane, sftp_write and their mask bits.
        s.extra.insert(MCP_BRIDGE_MODE_KEY.into(), "act".into());
        let act_caps = bridge_capabilities(&s);
        assert_eq!(act_caps.mode, BridgeMode::Act);
        assert!(act_caps.send_to_pane);
        assert!(act_caps.sftp_write);
        assert_ne!(act_caps.to_mask() & CAP_ACT, 0);
        assert_ne!(act_caps.to_mask() & CAP_SEND_TO_PANE, 0);
        assert_ne!(act_caps.to_mask() & CAP_SFTP_WRITE, 0);
        let act_st = act_caps.status();
        assert!(act_st.capabilities.contains(&"live_act".to_string()));
        assert!(act_st.capabilities.contains(&"send_to_pane".to_string()));
        assert!(act_st.capabilities.contains(&"sftp_write".to_string()));

        // Turning off a boolean removes the extra key (default == absent).
        crate::host_discovery_ui::set_bool_key(&mut s, MCP_BRIDGE_OPS_META_KEY, false, false);
        assert!(!s.extra.contains_key(MCP_BRIDGE_OPS_META_KEY));
        assert!(!bridge_capabilities(&s).ops_meta);

        // Unrecognized modes map to Off.
        s.extra.insert(MCP_BRIDGE_MODE_KEY.into(), "invalid".into());
        assert_eq!(bridge_mode(&s), BridgeMode::Off);
    }

    #[test]
    fn kill_switch_runtime_stop_atomically_clears_caps_cancels_in_flight_and_grants() {
        let mut rt = BridgeRuntime::default();
        rt.caps = BridgeCapabilities {
            mode: BridgeMode::Act,
            sftp_read: true,
            ops_meta: true,
            resources: true,
            block_prod_act: false,
            send_to_pane: true,
            sftp_write: true,
            disabled_tools: Vec::new(),
        };
        rt.cap_mask.store(rt.caps.to_mask(), Ordering::SeqCst);
        rt.grants.grant(
            SessionGrantKey::bookmark(GrantScope::SshExec, "bm-1"),
            "stg".into(),
            1,
        );
        let in_flight = Arc::new(AtomicBool::new(false));
        rt.register_cancel(&in_flight, Some(10), Some("bm-1".into()), Some(42), CAP_ACT);

        let _ = rt.stop("Kill Switch");
        assert_eq!(rt.cap_mask.load(Ordering::SeqCst), 0);
        assert_eq!(rt.caps.mode, BridgeMode::Off);
        assert!(in_flight.load(Ordering::Acquire));
        assert!(rt.grants.is_empty());
        assert!(rt.approvals.is_empty());
    }

    #[test]
    fn bookmark_env_is_prod_in_store_resolves_bookmark_folder_and_profile_hierarchy() {
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let prod_grp = store.create_group("Production", None).unwrap();
        store
            .set_group_env_label(&prod_grp.id, Some(env_label::PRODUCTION))
            .unwrap();

        let mut bm_in_prod_folder =
            nekoterm_store::Bookmark::ssh("Web", "web.example.invalid", "ops");
        bm_in_prod_folder.group_id = Some(prod_grp.id.clone());
        let bm_in_prod_folder = store.create_bookmark(bm_in_prod_folder).unwrap();

        let bm_plain = store
            .create_bookmark(nekoterm_store::Bookmark::ssh(
                "Dev",
                "dev.example.invalid",
                "ops",
            ))
            .unwrap();

        let settings = AppSettings::default();
        assert_eq!(
            bookmark_env_is_prod_in_store(&store, &settings, &[], &bm_in_prod_folder.id),
            Some((true, Some("Production".into())))
        );
        assert_eq!(
            bookmark_env_is_prod_in_store(&store, &settings, &[], &bm_plain.id),
            Some((false, None))
        );
        assert_eq!(
            bookmark_env_is_prod_in_store(&store, &settings, &[], "missing"),
            None
        );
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
        assert_eq!(clamp_exec_timeout_secs(None), DEFAULT_SSH_EXEC_TIMEOUT_SECS);
        assert_eq!(clamp_exec_timeout_secs(Some(0)), 1);
        assert_eq!(
            clamp_exec_timeout_secs(Some(9999)),
            MAX_SSH_EXEC_TIMEOUT_SECS
        );
        assert_eq!(clamp_exec_max_bytes(None), DEFAULT_SSH_EXEC_MAX_BYTES);
        assert_eq!(clamp_exec_max_bytes(Some(0)), 1);
        assert_eq!(
            clamp_exec_max_bytes(Some(10_000_000)),
            MAX_SSH_EXEC_MAX_BYTES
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

        let mut bytes = "\x1b[31mhi\x1b[0m\u{202E}🐱".as_bytes().to_vec();
        bytes.pop();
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
            ..DiscoveryConfig::default()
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
        assert_eq!(res.summary["latest_round"]["completed_count"], 2);
        assert_eq!(res.summary["latest_round"]["outlier_count"], 1);
    }

    #[test]
    fn in_flight_capability_gate_refuses_when_module_or_bridge_disabled_mid_flight() {
        let caps = BridgeCapabilities {
            mode: BridgeMode::Act,
            sftp_read: true,
            ops_meta: true,
            resources: true,
            block_prod_act: false,
            send_to_pane: true,
            sftp_write: true,
            disabled_tools: Vec::new(),
        };
        let mask = AtomicU8::new(caps.to_mask());
        let data = BridgeResponse::SftpRead(SftpReadResult {
            path: "/etc/hosts".into(),
            text: "ok".into(),
            is_binary: false,
            truncated: false,
            total_size: Some(2),
        });

        assert!(matches!(
            gate_in_flight_response(&mask, CAP_SFTP_READ, data.clone()),
            BridgeResponse::SftpRead(_)
        ));
        assert!(matches!(
            gate_in_flight_response(&mask, CAP_ACT | CAP_SFTP_WRITE, data.clone()),
            BridgeResponse::SftpRead(_)
        ));
        assert!(matches!(
            gate_in_flight_response(&mask, CAP_ACT | CAP_SEND_TO_PANE, data.clone()),
            BridgeResponse::SftpRead(_)
        ));

        // Disabling only sftp_write while staying in Act gates CAP_ACT | CAP_SFTP_WRITE immediately!
        mask.store(
            BridgeCapabilities {
                sftp_write: false,
                ..caps.clone()
            }
            .to_mask(),
            Ordering::SeqCst,
        );
        match gate_in_flight_response(&mask, CAP_ACT | CAP_SFTP_WRITE, data.clone()) {
            BridgeResponse::Error(err) => assert_eq!(err.code, BridgeErrorCode::CapabilityDisabled),
            other => panic!("expected CapabilityDisabled for CAP_SFTP_WRITE, got {other:?}"),
        }
        assert!(matches!(
            gate_in_flight_response(&mask, CAP_ACT | CAP_SEND_TO_PANE, data.clone()),
            BridgeResponse::SftpRead(_)
        ));

        mask.store(
            BridgeCapabilities {
                mode: BridgeMode::Read,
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
        match gate_in_flight_response(&mask, CAP_ACT, data.clone()) {
            BridgeResponse::Error(err) => assert_eq!(err.code, BridgeErrorCode::CapabilityDisabled),
            other => panic!("expected CapabilityDisabled for CAP_ACT, got {other:?}"),
        }

        mask.store(0, Ordering::SeqCst);
        match gate_in_flight_response(&mask, CAP_SFTP_READ, data) {
            BridgeResponse::Error(err) => assert_eq!(err.code, BridgeErrorCode::BridgeDisabled),
            other => panic!("expected BridgeDisabled, got {other:?}"),
        }
    }

    #[test]
    fn sftp_list_options_and_batch_truncation_never_fail_on_large_batches() {
        assert!(sftp_list_options().max_dir_entries >= SftpOptions::default().max_dir_entries);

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
    }

    #[test]
    fn discovery_permit_caps_concurrency_and_releases_on_drop() {
        let active = Arc::new(AtomicUsize::new(0));
        let p1 = DiscoveryPermit::try_acquire(&active, MAX_CONCURRENT_DISCOVERIES).unwrap();
        let p2 = DiscoveryPermit::try_acquire(&active, MAX_CONCURRENT_DISCOVERIES).unwrap();
        assert!(DiscoveryPermit::try_acquire(&active, MAX_CONCURRENT_DISCOVERIES).is_none());
        drop(p1);
        let p3 = DiscoveryPermit::try_acquire(&active, MAX_CONCURRENT_DISCOVERIES).unwrap();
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
        assert!(encoded.len() <= 4096);
        let val: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(val["truncated"], true);
        assert_eq!(val["total_count"], 500);
    }

    #[test]
    fn clean_ansi_line_leaves_zero_csi_or_osc_residue_and_probe_floor_sniffs_images() {
        let cleaned = clean_ansi_line("\x1b[31mred\x1b[0m\x1b]0;evil-title\x07ok", 100);
        assert_eq!(cleaned, "redok");
        assert_eq!(
            sftp_preview_options(5).probe_bytes,
            MIN_IMAGE_SNIFF_PROBE_BYTES
        );
    }

    #[test]
    fn local_origin_maps_to_expected_protocol_labels() {
        assert_eq!(classify_local_protocol(&LocalOrigin::DefaultShell), "local");
        assert_eq!(
            classify_local_protocol(&LocalOrigin::ShellProfile {
                id: "wsl:Ubuntu".into(),
                name: "Ubuntu".into(),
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
        assert_eq!(
            preflight_request(BridgeMode::Read, true).unwrap_err().code,
            BridgeErrorCode::NotConnected
        );
        assert_eq!(
            preflight_request(BridgeMode::Off, false).unwrap_err().code,
            BridgeErrorCode::BridgeDisabled
        );
        assert!(preflight_request(BridgeMode::Read, false).is_ok());
        assert!(preflight_request(BridgeMode::Act, false).is_ok());
    }

    #[test]
    fn kill_switch_guard_prevents_stale_reload_from_reviving_bridge() {
        let mut reloaded = AppSettings::default();
        reloaded
            .extra
            .insert(MCP_BRIDGE_MODE_KEY.into(), serde_json::json!("act"));
        assert_eq!(bridge_mode(&reloaded), BridgeMode::Act);

        // While kill_persist_pending is true, stale reload must be clamped back to Off.
        apply_kill_guard_to_reloaded(&mut reloaded, true);
        assert_eq!(bridge_mode(&reloaded), BridgeMode::Off);
        assert!(!reloaded.extra.contains_key(MCP_BRIDGE_MODE_KEY));

        // Once kill_persist_pending clears, a fresh user re-enable reload is preserved.
        reloaded
            .extra
            .insert(MCP_BRIDGE_MODE_KEY.into(), serde_json::json!("read"));
        apply_kill_guard_to_reloaded(&mut reloaded, false);
        assert_eq!(bridge_mode(&reloaded), BridgeMode::Read);
    }

    #[test]
    fn open_session_store_lookup_and_live_observe_recheck_compose_cleanly() {
        let store = nekoterm_store::Store::open_in_memory().expect("store");
        let mut bm = nekoterm_store::Bookmark::ssh("App Server", "app.example", "deploy");
        env_label::set_extra(&mut bm.extra, Some(env_label::PRODUCTION));
        let bm = store.create_bookmark(bm).expect("create");

        let info = lookup_open_session_in_store(&store, &AppSettings::default(), &[], &bm.id)
            .expect("lookup");
        assert!(info.is_prod);
        assert_eq!(info.title, "App Server");
        assert_eq!(info.protocol, "ssh");

        // Live Observe pane appearing during the off-thread store lookup is caught when building
        // the target back on the UI thread.
        let live_panes = vec![OpenPaneObserveInfo {
            pane_id: 55,
            bookmark_id: Some(bm.id.clone()),
            ssh_conn_id: Some(900),
            observe_mode: true,
        }];
        let target = build_open_session_target(&bm.id, &info, &live_panes);
        assert!(target.is_prod);
        assert!(target.is_observe);
        let dec = evaluate_act_policy(
            BridgeMode::Act,
            false,
            false,
            &target,
            &[],
            &GrantStore::default(),
        );
        assert!(
            matches!(dec, ActPolicyDecision::Block(ref e) if e.code == BridgeErrorCode::ObserveMode)
        );
    }

    #[test]
    fn observe_and_capability_toggle_cancel_matching_in_flight_tasks() {
        let mut rt = BridgeRuntime::default();
        let exec_flag = Arc::new(AtomicBool::new(false));
        let sftp_flag = Arc::new(AtomicBool::new(false));
        let other_flag = Arc::new(AtomicBool::new(false));

        rt.register_cancel(
            &exec_flag,
            Some(10),
            Some("bm-a".into()),
            Some(500),
            CAP_ACT,
        );
        rt.register_cancel(
            &sftp_flag,
            Some(11),
            Some("bm-b".into()),
            Some(600),
            CAP_ACT | CAP_SFTP_WRITE,
        );
        rt.register_cancel(
            &other_flag,
            Some(12),
            Some("bm-c".into()),
            Some(700),
            CAP_ACT,
        );

        // Observe enabled on conn 500 cancels exec_flag only.
        rt.trip_cancels_matching_observe(&[], &[], Some(500));
        assert!(exec_flag.load(Ordering::Acquire));
        assert!(!sftp_flag.load(Ordering::Acquire));
        assert!(!other_flag.load(Ordering::Acquire));

        // Disabling CAP_SFTP_WRITE cancels sftp_flag only, leaving other_flag running.
        rt.trip_cancels_missing_mask(CAP_LIVE | CAP_ACT);
        assert!(sftp_flag.load(Ordering::Acquire));
        assert!(!other_flag.load(Ordering::Acquire));
    }

    #[test]
    fn sftp_mutation_path_validation_and_error_mapping_enforce_guards() {
        assert!(validate_sftp_file_mutation_path("/tmp/config.toml").is_ok());
        assert!(validate_sftp_file_mutation_path("notes.txt").is_ok());
        for bad in [
            "",
            "   ",
            "/",
            "/tmp/",
            "/tmp/.",
            "/tmp/..",
            "/tmp/a\nb",
            "/tmp/a\0b",
        ] {
            assert_eq!(
                validate_sftp_file_mutation_path(bad).unwrap_err().code,
                BridgeErrorCode::InvalidParams,
                "{bad:?}"
            );
        }

        let mask_live = AtomicU8::new(CAP_LIVE | CAP_ACT | CAP_SFTP_WRITE);
        assert_eq!(
            map_sftp_mutation_error("SFTP write", SftpError::Cancelled, &mask_live).code,
            BridgeErrorCode::Revoked
        );
        let mask_no_write = AtomicU8::new(CAP_LIVE | CAP_ACT);
        assert_eq!(
            map_sftp_mutation_error("SFTP write", SftpError::Cancelled, &mask_no_write).code,
            BridgeErrorCode::CapabilityDisabled
        );
        let mask_off = AtomicU8::new(0);
        assert_eq!(
            map_sftp_mutation_error("SFTP write", SftpError::Cancelled, &mask_off).code,
            BridgeErrorCode::BridgeDisabled
        );
        assert_eq!(
            map_sftp_mutation_error(
                "SFTP write",
                SftpError::Unsupported {
                    what: "replacing a symbolic link",
                },
                &mask_live,
            )
            .code,
            BridgeErrorCode::InvalidParams
        );
    }

    fn make_pending_for_test(
        tool: ActToolKind,
        pane_id: Option<u64>,
        bookmark_id: Option<&str>,
        is_prod: bool,
        action: PendingActAction,
    ) -> (PendingApproval, mpsc::Receiver<BridgeResponse>) {
        let (incoming, rx) = IncomingRequest::new_in_memory(BridgeRequest::GetStatus);
        let scope = match tool {
            ActToolKind::OpenSession => GrantScope::OpenSession,
            ActToolKind::SshExec => GrantScope::SshExec,
            ActToolKind::SendToPane => GrantScope::SendToPane,
            ActToolKind::SftpWriteFile | ActToolKind::SftpDelete => GrantScope::SftpWrite,
        };
        let grant_key = bookmark_id
            .map(|bm| SessionGrantKey::bookmark(scope, bm))
            .unwrap_or_else(|| SessionGrantKey::pane(scope, pane_id.unwrap_or(1)));
        let pending = PendingApproval {
            started: Instant::now(),
            target: ActTargetInfo {
                tool,
                target_summary: "test-target".into(),
                grant_key,
                pane_id,
                bookmark_id: bookmark_id.map(str::to_string),
                is_private: false,
                is_observe: false,
                is_prod,
                env_label: is_prod.then(|| "Production".into()),
                command: None,
            },
            snapshot: ApprovalSnapshot {
                was_prod: is_prod,
                was_dangerous: is_prod,
            },
            danger: is_prod,
            allow_session_grant: !is_prod,
            firewall_reason: None,
            action,
            incoming,
        };
        (pending, rx)
    }

    /// Regression for High #1, Medium #5, and Low #7: toggling capabilities or `block_prod_act`
    /// in Settings revokes matching pending approvals with the exact error code
    /// (`CapabilityDisabled` / `ProdBlocked`, never `Revoked`), clears matching scope grants, and
    /// Observe / pane close revoke matching pending approvals with `ObserveMode` / `NotConnected`.
    #[test]
    fn settings_toggle_observe_and_pane_close_revoke_pending_approvals_with_exact_error_codes() {
        let now = Instant::now();
        let mut rt = BridgeRuntime::default();
        let full_act = BridgeCapabilities {
            mode: BridgeMode::Act,
            sftp_read: true,
            ops_meta: true,
            resources: true,
            block_prod_act: false,
            send_to_pane: true,
            sftp_write: true,
            disabled_tools: Vec::new(),
        };
        rt.caps = full_act.clone();
        rt.cap_mask.store(full_act.to_mask(), Ordering::SeqCst);

        // Seed grants for send_to_pane, sftp_write, and ssh_exec.
        rt.grants.grant(
            SessionGrantKey::pane(GrantScope::SendToPane, 10),
            "pane-10".into(),
            1,
        );
        rt.grants.grant(
            SessionGrantKey::bookmark(GrantScope::SftpWrite, "bm-stg"),
            "stg".into(),
            2,
        );
        rt.grants.grant(
            SessionGrantKey::bookmark(GrantScope::SshExec, "bm-stg"),
            "stg".into(),
            3,
        );

        // Enqueue 4 pending approvals: SendToPane (pane 10), SftpWriteFile (conn 500), PROD SshExec
        // (conn 600), and non-PROD SshExec (pane 20, conn 700).
        let (p_send, rx_send) = make_pending_for_test(
            ActToolKind::SendToPane,
            Some(10),
            None,
            false,
            PendingActAction::SendToPane {
                pane_id: 10,
                expected_session_token: 1,
                expected_ssh_conn_id: None,
                text: "echo hi".into(),
                press_enter: true,
            },
        );
        let (p_sftp, rx_sftp) = make_pending_for_test(
            ActToolKind::SftpWriteFile,
            Some(11),
            Some("bm-stg"),
            false,
            PendingActAction::SftpWriteFile {
                pane_id: Some(11),
                bookmark_id: Some("bm-stg".into()),
                expected_conn_id: 500,
                path: "/tmp/a".into(),
                content: "x".into(),
                overwrite: false,
            },
        );
        let (p_prod, rx_prod) = make_pending_for_test(
            ActToolKind::SshExec,
            Some(12),
            Some("bm-prod"),
            true,
            PendingActAction::SshExec {
                pane_id: Some(12),
                bookmark_id: Some("bm-prod".into()),
                expected_conn_id: 600,
                command: "uptime".into(),
                timeout_secs: 30,
                max_bytes: 1024,
            },
        );
        let (p_obs, rx_obs) = make_pending_for_test(
            ActToolKind::SshExec,
            Some(20),
            Some("bm-obs"),
            false,
            PendingActAction::SshExec {
                pane_id: Some(20),
                bookmark_id: Some("bm-obs".into()),
                expected_conn_id: 700,
                command: "whoami".into(),
                timeout_secs: 30,
                max_bytes: 1024,
            },
        );

        let c1 = p_send.incoming.cancel_flag();
        let c2 = p_sftp.incoming.cancel_flag();
        let c3 = p_prod.incoming.cancel_flag();
        let c4 = p_obs.incoming.cancel_flag();
        assert!(rt.approvals.enqueue(now, c1, p_send).is_ok());
        assert!(rt.approvals.enqueue(now, c2, p_sftp).is_ok());
        assert!(rt.approvals.enqueue(now, c3, p_prod).is_ok());
        assert!(rt.approvals.enqueue(now, c4, p_obs).is_ok());

        // 1. Toggle send_to_pane off -> CapabilityDisabled for p_send, SendToPane grant cleared,
        //    other grants & approvals remain intact.
        let no_send = BridgeCapabilities {
            send_to_pane: false,
            ..full_act
        };
        let (_, ticks1) = rt.apply_caps_transition(no_send.clone(), now);
        for t in ticks1 {
            respond_tick_items(
                &mut rt.audit,
                t.tick.timed_out,
                t.tick.cancelled,
                t.cancel_code,
                t.cancel_message,
                t.cancel_audit,
            );
        }
        match rx_send.try_recv().expect("send_to_pane revoked") {
            BridgeResponse::Error(err) => {
                assert_eq!(err.code, BridgeErrorCode::CapabilityDisabled);
                assert!(err.message.contains("Settings"));
            }
            other => panic!("expected CapabilityDisabled, got {other:?}"),
        }
        assert!(!rt.grants.covers(GrantScope::SendToPane, Some(10), None));
        assert!(
            rt.grants
                .covers(GrantScope::SftpWrite, None, Some("bm-stg"))
        );
        assert!(rt.grants.covers(GrantScope::SshExec, None, Some("bm-stg")));

        // 2. Toggle sftp_write off AND enable block_prod_act -> CapabilityDisabled for p_sftp,
        //    ProdBlocked for p_prod, SftpWrite grant cleared, SshExec grant kept.
        let no_sftp_block_prod = BridgeCapabilities {
            sftp_write: false,
            block_prod_act: true,
            ..no_send
        };
        let (_, ticks2) = rt.apply_caps_transition(no_sftp_block_prod, now);
        for t in ticks2 {
            respond_tick_items(
                &mut rt.audit,
                t.tick.timed_out,
                t.tick.cancelled,
                t.cancel_code,
                t.cancel_message,
                t.cancel_audit,
            );
        }
        match rx_sftp.try_recv().expect("sftp_write revoked") {
            BridgeResponse::Error(err) => assert_eq!(err.code, BridgeErrorCode::CapabilityDisabled),
            other => panic!("expected CapabilityDisabled, got {other:?}"),
        }
        match rx_prod.try_recv().expect("prod blocked") {
            BridgeResponse::Error(err) => assert_eq!(err.code, BridgeErrorCode::ProdBlocked),
            other => panic!("expected ProdBlocked, got {other:?}"),
        }
        assert!(
            !rt.grants
                .covers(GrantScope::SftpWrite, None, Some("bm-stg"))
        );
        assert!(rt.grants.covers(GrantScope::SshExec, None, Some("bm-stg")));

        // 3. Observe mode enabled on conn 700 revokes p_obs with ObserveMode.
        let obs_tick = rt
            .approvals
            .revoke_where(|p| p.matches_observe(&[], &[], Some(700)), now);
        respond_tick_items(
            &mut rt.audit,
            obs_tick.timed_out,
            obs_tick.cancelled,
            BridgeErrorCode::ObserveMode,
            "Target session entered Observe mode while approval was pending.",
            AuditDecision::Blocked,
        );
        match rx_obs.try_recv().expect("observe revoked") {
            BridgeResponse::Error(err) => assert_eq!(err.code, BridgeErrorCode::ObserveMode),
            other => panic!("expected ObserveMode, got {other:?}"),
        }
        assert!(rt.approvals.is_empty());

        // 4. Pane close revokes pending approval on that pane with NotConnected.
        let (p_close, rx_close) = make_pending_for_test(
            ActToolKind::SendToPane,
            Some(99),
            None,
            false,
            PendingActAction::SendToPane {
                pane_id: 99,
                expected_session_token: 5,
                expected_ssh_conn_id: None,
                text: "ls".into(),
                press_enter: true,
            },
        );
        let c5 = p_close.incoming.cancel_flag();
        assert!(rt.approvals.enqueue(now, c5, p_close).is_ok());
        let close_tick = rt
            .approvals
            .revoke_where(|p| p.target.pane_id == Some(99), now);
        respond_tick_items(
            &mut rt.audit,
            close_tick.timed_out,
            close_tick.cancelled,
            BridgeErrorCode::NotConnected,
            "Target pane closed while approval was pending.",
            AuditDecision::Blocked,
        );
        match rx_close.try_recv().expect("pane close revoked") {
            BridgeResponse::Error(err) => assert_eq!(err.code, BridgeErrorCode::NotConnected),
            other => panic!("expected NotConnected, got {other:?}"),
        }
    }

    #[test]
    fn should_suppress_reloaded_mode_guards_stale_generations_after_persist_finishes() {
        let mut rt = BridgeRuntime::default();
        // Before any Kill Switch, normal reload generations (>= 1) are not suppressed.
        assert!(!rt.should_suppress_reloaded_mode(1));

        // Kill Switch fires while reload generation 5 is in flight and persist is pending.
        rt.kill_reload_gen = 5;
        rt.kill_persist_pending = 1;
        assert!(rt.should_suppress_reloaded_mode(4));
        assert!(rt.should_suppress_reloaded_mode(5));
        assert!(rt.should_suppress_reloaded_mode(6));

        // A reload (generation 6) starts while kill persist is still in flight, so when persist
        // finishes current_read_gen is 6. Generations <= 6 stay suppressed because they may have
        // read pre-kill settings; generation 7 started after persist completion is allowed.
        rt.finish_kill_persist(6);
        assert!(!rt.is_kill_persist_pending());
        assert!(rt.should_suppress_reloaded_mode(4));
        assert!(rt.should_suppress_reloaded_mode(5));
        assert!(rt.should_suppress_reloaded_mode(6));
        assert!(!rt.should_suppress_reloaded_mode(7));
    }

    #[test]
    fn verify_pinned_open_session_rejects_modified_destination() {
        let store = nekoterm_store::Store::open_in_memory().expect("store");
        let bm = store
            .create_bookmark(nekoterm_store::Bookmark::ssh(
                "Staging Box",
                "staging.example",
                "dev",
            ))
            .expect("create");
        let initial = lookup_open_session_in_store(&store, &AppSettings::default(), &[], &bm.id)
            .expect("initial lookup");
        let pinned = initial.target_pin();

        // Non-destination metadata change (description) keeps destination intact -> passes.
        let mut meta_only = bm.clone();
        meta_only.description = "updated note".into();
        store.update_bookmark(&meta_only).expect("meta update");
        let after_meta = lookup_open_session_in_store(&store, &AppSettings::default(), &[], &bm.id)
            .expect("meta lookup");
        assert!(verify_pinned_open_session(&pinned, &after_meta.target_pin()).is_ok());

        // Host changed -> refused with Revoked.
        let mut changed_host = meta_only.clone();
        if let nekoterm_store::Session::Ssh(ref mut ssh) = changed_host.session {
            ssh.host = "prod.example".into();
        }
        store.update_bookmark(&changed_host).expect("host update");
        let live_host = lookup_open_session_in_store(&store, &AppSettings::default(), &[], &bm.id)
            .expect("host lookup");
        assert_eq!(
            verify_pinned_open_session(&pinned, &live_host.target_pin())
                .unwrap_err()
                .code,
            BridgeErrorCode::Revoked
        );

        // Port changed -> refused with Revoked.
        let mut changed_port = meta_only.clone();
        if let nekoterm_store::Session::Ssh(ref mut ssh) = changed_port.session {
            ssh.port = 2222;
        }
        store.update_bookmark(&changed_port).expect("port update");
        let live_port = lookup_open_session_in_store(&store, &AppSettings::default(), &[], &bm.id)
            .expect("port lookup");
        assert_eq!(
            verify_pinned_open_session(&pinned, &live_port.target_pin())
                .unwrap_err()
                .code,
            BridgeErrorCode::Revoked
        );

        // Username changed -> refused with Revoked.
        let mut changed_user = meta_only.clone();
        if let nekoterm_store::Session::Ssh(ref mut ssh) = changed_user.session {
            ssh.username = "root".into();
        }
        store.update_bookmark(&changed_user).expect("user update");
        let live_user = lookup_open_session_in_store(&store, &AppSettings::default(), &[], &bm.id)
            .expect("user lookup");
        assert_eq!(
            verify_pinned_open_session(&pinned, &live_user.target_pin())
                .unwrap_err()
                .code,
            BridgeErrorCode::Revoked
        );

        // Protocol changed (SSH -> RDP with identical title/host/user) -> refused with Revoked.
        let mut changed_proto = meta_only.clone();
        changed_proto.session =
            nekoterm_store::Bookmark::rdp("Staging Box", "staging.example", "dev").session;
        store.update_bookmark(&changed_proto).expect("proto update");
        let live_proto = lookup_open_session_in_store(&store, &AppSettings::default(), &[], &bm.id)
            .expect("proto lookup");
        assert_eq!(
            verify_pinned_open_session(&pinned, &live_proto.target_pin())
                .unwrap_err()
                .code,
            BridgeErrorCode::Revoked
        );
    }

    #[test]
    fn trip_cancels_for_pane_cancels_only_matching_pane_tasks() {
        let mut rt = BridgeRuntime::default();
        let pane10_a = Arc::new(AtomicBool::new(false));
        let pane10_b = Arc::new(AtomicBool::new(false));
        let pane11 = Arc::new(AtomicBool::new(false));
        let no_pane = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));

        rt.register_cancel(&pane10_a, Some(10), Some("bm-1".into()), Some(100), CAP_ACT);
        rt.register_cancel(
            &pane10_b,
            Some(10),
            None,
            Some(100),
            CAP_ACT | CAP_SFTP_WRITE,
        );
        rt.register_cancel(&pane11, Some(11), Some("bm-2".into()), Some(200), CAP_ACT);
        rt.register_cancel(&no_pane, None, Some("bm-3".into()), Some(300), CAP_ACT);
        rt.register_cancel(&dropped, Some(12), None, None, CAP_ACT);
        drop(dropped);

        rt.trip_cancels_for_pane(10);

        assert!(pane10_a.load(Ordering::SeqCst));
        assert!(pane10_b.load(Ordering::SeqCst));
        assert!(!pane11.load(Ordering::SeqCst));
        assert!(!no_pane.load(Ordering::SeqCst));
        assert_eq!(rt.in_flight_cancels.len(), 2);
    }

    /// H3 regression test: disabling an individual Act tool in `apply_caps_transition`
    /// invalidates its session grant and revokes matching pending approvals with
    /// `CapabilityDisabled` while leaving unaffected Act tools intact.
    #[test]
    fn per_tool_disable_revokes_matching_pending_approval_and_grant() {
        let now = Instant::now();
        let mut rt = BridgeRuntime::default();
        let full_act = BridgeCapabilities {
            mode: BridgeMode::Act,
            sftp_read: true,
            ops_meta: true,
            resources: true,
            block_prod_act: false,
            send_to_pane: true,
            sftp_write: true,
            disabled_tools: Vec::new(),
        };
        rt.caps = full_act.clone();
        rt.cap_mask.store(full_act.to_mask(), Ordering::SeqCst);

        rt.grants.grant(
            SessionGrantKey::bookmark(GrantScope::SshExec, "bm-1"),
            "bm-1".into(),
            1,
        );
        rt.grants.grant(
            SessionGrantKey::pane(GrantScope::SendToPane, 20),
            "pane-20".into(),
            1,
        );

        let (p_exec, rx_exec) = make_pending_for_test(
            ActToolKind::SshExec,
            Some(10),
            Some("bm-1"),
            false,
            PendingActAction::SshExec {
                pane_id: Some(10),
                bookmark_id: Some("bm-1".into()),
                expected_conn_id: 100,
                command: "uptime".into(),
                timeout_secs: 30,
                max_bytes: 1024,
            },
        );
        let (p_send, rx_send) = make_pending_for_test(
            ActToolKind::SendToPane,
            Some(20),
            None,
            false,
            PendingActAction::SendToPane {
                pane_id: 20,
                expected_session_token: 1,
                expected_ssh_conn_id: None,
                text: "ls".into(),
                press_enter: true,
            },
        );
        let c1 = Arc::new(AtomicBool::new(false));
        let c2 = Arc::new(AtomicBool::new(false));
        assert!(rt.approvals.enqueue(now, c1.clone(), p_exec).is_ok());
        assert!(rt.approvals.enqueue(now, c2.clone(), p_send).is_ok());

        let mut disable_exec = full_act;
        disable_exec.disabled_tools = vec!["ssh_exec".into()];
        let (_, ticks) = rt.apply_caps_transition(disable_exec, now);
        for t in ticks {
            respond_tick_items(
                &mut rt.audit,
                t.tick.timed_out,
                t.tick.cancelled,
                t.cancel_code,
                t.cancel_message,
                t.cancel_audit,
            );
        }

        // ssh_exec was revoked with CapabilityDisabled and its grant cleared.
        match rx_exec.try_recv().expect("ssh_exec must be revoked") {
            BridgeResponse::Error(err) => assert_eq!(err.code, BridgeErrorCode::CapabilityDisabled),
            other => panic!("expected CapabilityDisabled, got {other:?}"),
        }
        assert!(c1.load(Ordering::Acquire));
        assert!(!rt.grants.covers(GrantScope::SshExec, None, Some("bm-1")));

        // send_to_pane was untouched and promoted to active.
        assert!(rx_send.try_recv().is_err());
        assert!(!c2.load(Ordering::Acquire));
        assert!(rt.grants.covers(GrantScope::SendToPane, Some(20), None));
    }
}
