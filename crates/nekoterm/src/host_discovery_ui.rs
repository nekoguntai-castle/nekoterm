//! Dynamic host discovery dialog (`DialogKind::HostDiscovery`, `Action::DiscoverHosts`).
//!
//! Queries enabled discovery providers (Tailscale, opt-in AWS EC2/SSM, and local VMs:
//! WSL / Multipass / Lima) lazily off the UI thread when opened or refreshed, lets the user
//! filter by text, source, or online status, connect via SSH or local PTY, or prefill a new
//! bookmark in the editor (never inventing passwords).

use crate::app::{AppRequest, DialogKind, EditTarget, SettingsSection, bg};
use crate::ui::display::display_text;
use crate::ui::flex::LayoutExt;
use crate::ui::modal::{ModalKey, dialog_footer_centered, dialog_key, dialog_root, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::scale::{R_CONTROL, T_CAPTION, T_SMALL};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{Btn, checkbox, message, section_title, segment, segmented};
use gpui::{
    AnyElement, App, AppContext, Context, ElementId, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, KeyDownEvent, ListAlignment, ListState, ParentElement, Render,
    Styled, Subscription, Window, div, px,
};
use nekoterm_core::host_discovery::{
    self, DiscoveredHost, DiscoveryConfig, DiscoverySnapshot, HostConnect, HostPlatform,
    HostSource, SourceStatus, local_spawn_spec, validate_aws_cli_value, validate_host_or_ip,
    validate_username,
};
use nekoterm_store::model::{Bookmark, LocalSession, Session, SshSession};
use nekoterm_store::settings::AppSettings;

pub const KEY_TAILSCALE: &str = "ui.discovery_tailscale";
pub const KEY_LOCAL_VMS: &str = "ui.discovery_local_vms";
pub const KEY_AWS_EC2: &str = "ui.discovery_aws_ec2";
pub const KEY_AWS_SSM: &str = "ui.discovery_aws_ssm";
pub const KEY_AWS_PROFILE: &str = "ui.discovery_aws_profile";
pub const KEY_AWS_REGION: &str = "ui.discovery_aws_region";
pub const KEY_GCP: &str = "ui.discovery_gcp";
pub const KEY_GCP_PROJECT: &str = "ui.discovery_gcp_project";
pub const KEY_GCP_ZONE: &str = "ui.discovery_gcp_zone";
pub const KEY_AZURE: &str = "ui.discovery_azure";
pub const KEY_AZURE_SUBSCRIPTION: &str = "ui.discovery_azure_subscription";
pub const KEY_AZURE_RESOURCE_GROUP: &str = "ui.discovery_azure_resource_group";
pub const KEY_ANSIBLE: &str = "ui.discovery_ansible";
pub const KEY_ANSIBLE_PATHS: &str = "ui.discovery_ansible_paths";
pub const KEY_PROXMOX: &str = "ui.discovery_proxmox";
pub const KEY_PROXMOX_URL: &str = "ui.discovery_proxmox_url";
pub const KEY_NETBOX: &str = "ui.discovery_netbox";
pub const KEY_NETBOX_URL: &str = "ui.discovery_netbox_url";

fn extra_trimmed_string(s: &AppSettings, key: &str) -> String {
    s.extra
        .get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("")
        .to_string()
}

/// Read a boolean discovery toggle from `AppSettings::extra` with its registry default.
pub fn tailscale_enabled(s: &AppSettings) -> bool {
    crate::app::extra_bool(s, KEY_TAILSCALE).unwrap_or(true)
}

pub fn local_vms_enabled(s: &AppSettings) -> bool {
    crate::app::extra_bool(s, KEY_LOCAL_VMS).unwrap_or(true)
}

pub fn aws_ec2_enabled(s: &AppSettings) -> bool {
    crate::app::extra_bool(s, KEY_AWS_EC2).unwrap_or(false)
}

pub fn aws_ssm_enabled(s: &AppSettings) -> bool {
    crate::app::extra_bool(s, KEY_AWS_SSM).unwrap_or(false)
}

pub fn aws_profile(s: &AppSettings) -> String {
    extra_trimmed_string(s, KEY_AWS_PROFILE)
}

pub fn aws_region(s: &AppSettings) -> String {
    extra_trimmed_string(s, KEY_AWS_REGION)
}

pub fn gcp_enabled(s: &AppSettings) -> bool {
    crate::app::extra_bool(s, KEY_GCP).unwrap_or(false)
}

pub fn gcp_project(s: &AppSettings) -> String {
    extra_trimmed_string(s, KEY_GCP_PROJECT)
}

pub fn gcp_zone(s: &AppSettings) -> String {
    extra_trimmed_string(s, KEY_GCP_ZONE)
}

pub fn azure_enabled(s: &AppSettings) -> bool {
    crate::app::extra_bool(s, KEY_AZURE).unwrap_or(false)
}

pub fn azure_subscription(s: &AppSettings) -> String {
    extra_trimmed_string(s, KEY_AZURE_SUBSCRIPTION)
}

pub fn azure_resource_group(s: &AppSettings) -> String {
    extra_trimmed_string(s, KEY_AZURE_RESOURCE_GROUP)
}

pub fn ansible_enabled(s: &AppSettings) -> bool {
    crate::app::extra_bool(s, KEY_ANSIBLE).unwrap_or(false)
}

pub fn ansible_paths(s: &AppSettings) -> Vec<String> {
    s.extra
        .get(KEY_ANSIBLE_PATHS)
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .take(host_discovery::ansible::MAX_INVENTORY_FILES)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub fn proxmox_enabled(s: &AppSettings) -> bool {
    crate::app::extra_bool(s, KEY_PROXMOX).unwrap_or(false)
}

pub fn proxmox_url(s: &AppSettings) -> String {
    extra_trimmed_string(s, KEY_PROXMOX_URL)
}

pub fn netbox_enabled(s: &AppSettings) -> bool {
    crate::app::extra_bool(s, KEY_NETBOX).unwrap_or(false)
}

pub fn netbox_url(s: &AppSettings) -> String {
    extra_trimmed_string(s, KEY_NETBOX_URL)
}

pub fn set_bool_key(s: &mut AppSettings, key: &str, default: bool, value: bool) {
    if value == default {
        s.extra.remove(key);
    } else {
        s.extra.insert(key.to_string(), value.into());
    }
}

pub fn set_text_key(s: &mut AppSettings, key: &str, raw: &str) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        s.extra.remove(key);
    } else {
        s.extra.insert(key.to_string(), trimmed.into());
    }
}

pub fn set_string_list_key(s: &mut AppSettings, key: &str, list: &[String]) {
    if list.is_empty() {
        s.extra.remove(key);
    } else {
        s.extra.insert(
            key.to_string(),
            serde_json::Value::Array(
                list.iter()
                    .map(|p| serde_json::Value::String(p.clone()))
                    .collect(),
            ),
        );
    }
}

pub fn set_aws_text_key(s: &mut AppSettings, key: &str, raw: &str) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        s.extra.remove(key);
    } else if validate_aws_cli_value(trimmed) {
        s.extra.insert(key.to_string(), trimmed.into());
    }
}

/// Build a non-secret [`DiscoveryConfig`] from machine-local `AppSettings`.
///
/// API tokens (`proxmox_token`, `netbox_token`) are NEVER placed here; they are leased fresh in
/// the background discovery worker right before `host_discovery::discover_all`.
pub fn config_from_settings(s: &AppSettings) -> DiscoveryConfig {
    let opt = |v: String| (!v.is_empty()).then_some(v);
    DiscoveryConfig {
        tailscale: tailscale_enabled(s),
        local_vms: local_vms_enabled(s),
        aws_ec2: aws_ec2_enabled(s),
        aws_ssm: aws_ssm_enabled(s),
        aws_profile: opt(aws_profile(s)),
        aws_region: opt(aws_region(s)),
        gcp: gcp_enabled(s),
        gcp_project: opt(gcp_project(s)),
        gcp_zone: opt(gcp_zone(s)),
        azure: azure_enabled(s),
        azure_subscription: opt(azure_subscription(s)),
        azure_resource_group: opt(azure_resource_group(s)),
        ansible: ansible_enabled(s),
        ansible_paths: ansible_paths(s)
            .into_iter()
            .map(std::path::PathBuf::from)
            .collect(),
        proxmox: proxmox_enabled(s),
        proxmox_url: opt(proxmox_url(s)),
        proxmox_token: None,
        netbox: netbox_enabled(s),
        netbox_url: opt(netbox_url(s)),
        netbox_token: None,
    }
}

/// Lease Proxmox VE and NetBox API tokens fresh from the active secret backend into `cfg`
/// right before a background `host_discovery::discover_all` run.
///
/// Reused by both [`HostDiscoveryDialog`] and the Live MCP Bridge (`list_discovered_hosts`) so
/// tokens are never cached on UI state or settings.
pub fn lease_discovery_tokens(svc: &crate::app::Services, cfg: &mut DiscoveryConfig) {
    let lease_tok = |provider: &str| -> Option<zeroize::Zeroizing<String>> {
        let once = || {
            let secrets = svc.secret_store()?;
            svc.store().lease_discovery_token(&*secrets, provider)
        };
        let leased = match once() {
            Err(nekoterm_store::Error::BackendChanged) => {
                svc.forget_secret_store();
                once().ok().flatten()
            }
            Ok(v) => v,
            Err(_) => None,
        };
        leased.and_then(|l| l.with(|s| zeroize::Zeroizing::new(s.as_str().to_string())))
    };
    if cfg.proxmox {
        cfg.proxmox_token = lease_tok("proxmox");
    }
    if cfg.netbox {
        cfg.netbox_token = lease_tok("netbox");
    }
}

/// Source filter chip in [`HostDiscoveryDialog`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceFilter {
    All,
    Tailscale,
    Cloud,
    Inventory,
    LocalVm,
}

impl SourceFilter {
    pub fn matches(self, source: HostSource) -> bool {
        match self {
            SourceFilter::All => true,
            SourceFilter::Tailscale => source == HostSource::Tailscale,
            SourceFilter::Cloud => matches!(
                source,
                HostSource::AwsEc2 | HostSource::AwsSsm | HostSource::Gcp | HostSource::Azure
            ),
            SourceFilter::Inventory => matches!(
                source,
                HostSource::Ansible | HostSource::Proxmox | HostSource::NetBox
            ),
            SourceFilter::LocalVm => source == HostSource::LocalVm,
        }
    }
}

fn host_matches(h: &DiscoveredHost, q: &str, source: SourceFilter, online_only: bool) -> bool {
    if !source.matches(h.source) || (online_only && !h.online) {
        return false;
    }
    if q.is_empty() {
        return true;
    }
    h.name.to_lowercase().contains(q)
        || h.address.to_lowercase().contains(q)
        || h.detail.to_lowercase().contains(q)
        || h.id.to_lowercase().contains(q)
        || h.source.label().to_lowercase().contains(q)
        || h.tags.iter().any(|t| t.to_lowercase().contains(q))
}

fn source_slot(source: HostSource) -> usize {
    match source {
        HostSource::Tailscale => 0,
        HostSource::AwsEc2 => 1,
        HostSource::AwsSsm => 2,
        HostSource::Gcp => 3,
        HostSource::Azure => 4,
        HostSource::Ansible => 5,
        HostSource::Proxmox => 6,
        HostSource::NetBox => 7,
        HostSource::LocalVm => 8,
    }
}

/// Cached filtered indices and per-source totals for [`HostDiscoveryDialog`].
#[derive(Clone, Debug, PartialEq, Eq)]
struct HostFilterCache {
    has_snapshot: bool,
    snapshot_gen: u64,
    hosts_sig: (usize, usize),
    query: String,
    source_filter: SourceFilter,
    online_only: bool,
    source_counts: [usize; 9],
    filtered_indices: Vec<usize>,
}

impl Default for HostFilterCache {
    fn default() -> Self {
        Self {
            has_snapshot: false,
            snapshot_gen: 0,
            hosts_sig: (0, 0),
            query: String::new(),
            source_filter: SourceFilter::All,
            online_only: false,
            source_counts: [0; 9],
            filtered_indices: Vec::new(),
        }
    }
}

impl HostFilterCache {
    fn source_count(&self, source: HostSource) -> usize {
        self.source_counts[source_slot(source)]
    }

    /// Recompute cached per-source counts and/or filtered indices when inputs changed.
    /// Returns `true` when `filtered_indices` was rebuilt (so `ListState` should be reset).
    fn sync(
        &mut self,
        snapshot_gen: u64,
        hosts: Option<&[DiscoveredHost]>,
        query: &str,
        source_filter: SourceFilter,
        online_only: bool,
    ) -> bool {
        let Some(hosts) = hosts else {
            if !self.has_snapshot {
                return false;
            }
            self.has_snapshot = false;
            self.snapshot_gen = snapshot_gen;
            self.hosts_sig = (0, 0);
            self.source_counts = [0; 9];
            self.filtered_indices.clear();
            return true;
        };

        let sig = (hosts.as_ptr() as usize, hosts.len());
        let data_changed =
            !self.has_snapshot || self.snapshot_gen != snapshot_gen || self.hosts_sig != sig;
        let filter_changed = data_changed
            || self.query != query
            || self.source_filter != source_filter
            || self.online_only != online_only;
        if !filter_changed {
            return false;
        }

        if data_changed {
            let mut counts = [0usize; 9];
            for h in hosts {
                counts[source_slot(h.source)] += 1;
            }
            self.source_counts = counts;
            self.snapshot_gen = snapshot_gen;
            self.hosts_sig = sig;
            self.has_snapshot = true;
        }

        let q = query.trim().to_lowercase();
        self.filtered_indices.clear();
        for (ix, h) in hosts.iter().enumerate() {
            if host_matches(h, &q, source_filter, online_only) {
                self.filtered_indices.push(ix);
            }
        }
        self.query.clear();
        self.query.push_str(query);
        self.source_filter = source_filter;
        self.online_only = online_only;
        true
    }
}

/// Filter discovered hosts by source chip, online-only toggle, and case-insensitive search text.
#[cfg(test)]
pub fn filter_hosts<'a>(
    hosts: &'a [DiscoveredHost],
    query: &str,
    source: SourceFilter,
    online_only: bool,
) -> Vec<&'a DiscoveredHost> {
    let q = query.trim().to_lowercase();
    hosts
        .iter()
        .filter(|h| host_matches(h, &q, source, online_only))
        .collect()
}

/// Format a validated SSH quick-connect target string (`[user@]host[:port]`) so it flows
/// through NekoTerm's standard quick-connect path (`~/.ssh/config`, `ask_user`, host keys).
pub fn quick_connect_target(host: &str, port: u16, user: Option<&str>) -> Option<String> {
    if !validate_host_or_ip(host) || port == 0 {
        return None;
    }
    if let Some(u) = user
        && !validate_username(u)
    {
        return None;
    }
    let host_part = if host.contains(':') {
        if port != 22 {
            format!("[{host}]:{port}")
        } else {
            format!("[{host}]")
        }
    } else if port != 22 {
        format!("{host}:{port}")
    } else {
        host.to_string()
    };
    Some(match user {
        Some(u) => format!("{u}@{host_part}"),
        None => host_part,
    })
}

/// Construct a prefilled [`Bookmark`] for "Save as bookmark" (never invents passwords).
pub fn bookmark_for_host(host: &DiscoveredHost) -> Option<Bookmark> {
    let title = host_discovery::sanitize_text(
        if host.name.is_empty() {
            &host.address
        } else {
            &host.name
        },
        128,
    );
    let title = if title.is_empty() {
        host.source.label().to_string()
    } else {
        title
    };

    let session = match &host.connect {
        HostConnect::Ssh {
            host: ssh_host,
            port,
            user,
        } => {
            if !validate_host_or_ip(ssh_host) || *port == 0 {
                return None;
            }
            if let Some(u) = user.as_deref()
                && !validate_username(u)
            {
                return None;
            }
            Session::Ssh(SshSession {
                host: ssh_host.clone(),
                port: *port,
                username: user.clone().unwrap_or_default(),
                ..Default::default()
            })
        }
        HostConnect::LocalPty { program, args } => {
            // Re-validate against structured command allow-list before prefilling.
            let _ = local_spawn_spec(&host.connect, 80, 24).ok()?;
            Session::Local(LocalSession {
                shell: Some(program.clone()),
                args: args.clone(),
                ..Default::default()
            })
        }
    };

    let mut bm = Bookmark::new(title, session);
    bm.description = host_discovery::sanitize_text(&description_for(host), 256);
    let mut tags: Vec<String> = Vec::new();
    let src_tag = match host.source {
        HostSource::Tailscale => "tailscale",
        HostSource::AwsEc2 => "aws-ec2",
        HostSource::AwsSsm => "aws-ssm",
        HostSource::Gcp => "gcp",
        HostSource::Azure => "azure",
        HostSource::Ansible => "ansible",
        HostSource::Proxmox => "proxmox",
        HostSource::NetBox => "netbox",
        HostSource::LocalVm => "local-vm",
    };
    tags.push(src_tag.to_string());
    // The instance is what the bookmark is *of*; its address changes when it is stopped and started.
    if let Some(instance) = ec2_instance(host) {
        tags.push(format!("{EC2_TAG_PREFIX}{instance}"));
    }
    if host.platform == HostPlatform::Windows && matches!(bm.session, Session::Local(_)) {
        tags.push(WINDOWS_TAG.to_string());
    }
    for t in &host.tags {
        let clean = host_discovery::sanitize_text(t, 48);
        // Markers the bookmark writes itself are never copied from what a server supplied.
        if is_reserved_tag(&clean) {
            continue;
        }
        if !clean.is_empty() && !tags.iter().any(|x| x == &clean) && tags.len() < 8 {
            tags.push(clean);
        }
    }
    bm.tags = tags;
    Some(bm)
}

/// Tags this module writes to say what a bookmark is of; a copied host tag never gets one.
fn is_reserved_tag(t: &str) -> bool {
    t.to_ascii_lowercase().starts_with(EC2_TAG_PREFIX) || t.eq_ignore_ascii_case(WINDOWS_TAG)
}

/// Tag on a bookmark made from an EC2 row: `ec2:<instance id>`, the row's own id.
const EC2_TAG_PREFIX: &str = "ec2:";

/// The instance id of an EC2 row.
fn ec2_instance(host: &DiscoveredHost) -> Option<&str> {
    if host.source != HostSource::AwsEc2 {
        return None;
    }
    host.id.strip_prefix(EC2_TAG_PREFIX)
}

/// The description a bookmark made from `host` gets. An EC2 listing's state word ("running")
/// is a fact about the moment of listing, so it is left out of what is saved.
fn description_for(host: &DiscoveredHost) -> String {
    if host.source != HostSource::AwsEc2 {
        return host.detail.clone();
    }
    const STATES: [&str; 6] = [
        "pending",
        "running",
        "shutting-down",
        "terminated",
        "stopping",
        "stopped",
    ];
    host.detail
        .split(" \u{b7} ")
        .filter(|p| !STATES.iter().any(|s| p.eq_ignore_ascii_case(s)))
        .collect::<Vec<_>>()
        .join(" \u{b7} ")
}

/// The arguments of a saved local command in the form discovery builds today (a WSL bookmark
/// saved with the old two-argument command is the same distro).
fn canonical_local(program: &str, args: &[String]) -> (String, Vec<String>) {
    let file = program.rsplit(['/', '\\']).next().unwrap_or(program);
    if file.eq_ignore_ascii_case("wsl.exe") {
        let args = match args {
            [d, name] if d == "-d" => nekoterm_core::shell::wsl_args(name),
            _ => args.to_vec(),
        };
        return ("wsl.exe".to_string(), args);
    }
    (program.to_string(), args.to_vec())
}

/// What a saved bookmark connects to, in the terms a discovered host is matched by.
#[derive(Clone, Debug, PartialEq, Eq)]
enum SavedTarget {
    Ssh {
        /// Lowercased host name or address.
        host: String,
        port: u16,
        username: String,
    },
    Local {
        program: String,
        args: Vec<String>,
    },
}

/// A saved bookmark reduced to its connection identity, for the dialog's "Saved as" mark.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedBookmark {
    pub id: String,
    pub title: String,
    /// The EC2 instance the bookmark was made from (its `ec2:` tag), when it has one.
    instance: Option<String>,
    target: SavedTarget,
}

/// The connection identities of the current bookmarks (SSH and local-command ones only).
pub fn saved_bookmarks(bookmarks: &[Bookmark]) -> Vec<SavedBookmark> {
    bookmarks
        .iter()
        .filter_map(|b| {
            let target = match &b.session {
                Session::Ssh(s) => SavedTarget::Ssh {
                    host: s.host.trim().to_ascii_lowercase(),
                    port: s.port,
                    username: s.username.trim().to_string(),
                },
                Session::Local(l) => {
                    let (program, args) = canonical_local(l.shell.as_deref()?, &l.args);
                    SavedTarget::Local { program, args }
                }
                _ => return None,
            };
            Some(SavedBookmark {
                id: b.id.clone(),
                title: b.title.clone(),
                instance: b
                    .tags
                    .iter()
                    .find(|t| t.starts_with("ec2:i-"))
                    .map(|t| t[EC2_TAG_PREFIX.len()..].to_string()),
                target,
            })
        })
        .collect()
}

/// The bookmark a discovered host is already saved as, matched by what it connects to (host and
/// port, or the exact local command including any AWS `--profile` / `--region`), never by name
/// or by the listing it came from. Derived on every draw from the dialog's current bookmarks.
pub fn saved_match<'a>(
    host: &DiscoveredHost,
    saved: &'a [SavedBookmark],
) -> Option<&'a SavedBookmark> {
    // An EC2 row is matched by its instance first: the address is only where it is today.
    if let Some(instance) = ec2_instance(host)
        && let Some(s) = saved
            .iter()
            .find(|s| s.instance.as_deref() == Some(instance))
    {
        return Some(s);
    }
    saved.iter().find(|s| match (&host.connect, &s.target) {
        (
            HostConnect::Ssh {
                host: h,
                port,
                user,
            },
            SavedTarget::Ssh {
                host: sh,
                port: sp,
                username,
            },
            // A bookmark of another instance is not this row's, whatever address it was given.
        ) if !(ec2_instance(host).is_some() && s.instance.is_some()) => {
            h.trim().eq_ignore_ascii_case(sh)
                && port == sp
                && user
                    .as_deref()
                    .is_none_or(|u| username.is_empty() || u == username)
        }
        (
            HostConnect::LocalPty { program, args },
            SavedTarget::Local {
                program: sp,
                args: sa,
            },
        ) => program == sp && args == sa,
        _ => false,
    })
}

/// An EC2 row whose instance is saved under another address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddressUpdate {
    /// The bookmark to change.
    pub id: String,
    /// Its title when the row was read (the question names it).
    pub title: String,
    /// The instance the row is.
    pub instance: String,
    /// The host the bookmark had when the row was read: the write refuses if it changed since.
    pub was: String,
    /// The address the instance has now.
    pub host: String,
}

/// The address change to offer for an EC2 row: its bookmark was found by instance id and
/// points at another host than the row's connect host. Never applied without the user asking.
pub fn address_update(host: &DiscoveredHost, saved: &[SavedBookmark]) -> Option<AddressUpdate> {
    let instance = ec2_instance(host)?;
    let s = saved
        .iter()
        .find(|s| s.instance.as_deref() == Some(instance))?;
    let (HostConnect::Ssh { host: now, .. }, SavedTarget::Ssh { host: was, .. }) =
        (&host.connect, &s.target)
    else {
        return None;
    };
    (!now.trim().eq_ignore_ascii_case(was)).then(|| AddressUpdate {
        id: s.id.clone(),
        title: s.title.clone(),
        instance: instance.to_string(),
        was: was.clone(),
        host: now.trim().to_string(),
    })
}

/// Tag on a bookmark made from a Windows SSM row: its shell is PowerShell.
pub const WINDOWS_TAG: &str = "platform:windows";

/// The shell kind a local bookmark made from a discovery row needs, when the program alone does
/// not say (an SSM session to a Windows instance).
pub fn bookmark_shell_kind(bm: &Bookmark) -> Option<nekoterm_core::shell::ShellKind> {
    let Session::Local(l) = &bm.session else {
        return None;
    };
    let (program, _) = canonical_local(l.shell.as_deref()?, &l.args);
    (program == "aws" && bm.tags.iter().any(|t| t == WINDOWS_TAG))
        .then_some(nekoterm_core::shell::ShellKind::PowerShell)
}

/// The write of "Update address", decided on the bookmark as stored: it must still be the
/// instance's bookmark and still point where the row saw it.
pub fn check_address_update(
    stored: &Bookmark,
    up: &AddressUpdate,
) -> Result<Bookmark, &'static str> {
    let tag = format!("{EC2_TAG_PREFIX}{}", up.instance);
    if !stored.tags.contains(&tag) {
        return Err("the bookmark is no longer this instance's");
    }
    match &stored.session {
        Session::Ssh(s) if s.host.trim().eq_ignore_ascii_case(&up.was) => {}
        Session::Ssh(_) => return Err("the bookmark's host was changed meanwhile"),
        _ => return Err("not an SSH bookmark"),
    }
    with_address(stored, &up.host).ok_or("not a valid address")
}

/// `bm` with its SSH host replaced (everything else kept). None: not an SSH bookmark, or `host`
/// is not a valid address.
pub fn with_address(bm: &Bookmark, host: &str) -> Option<Bookmark> {
    if !validate_host_or_ip(host) {
        return None;
    }
    let Session::Ssh(s) = &bm.session else {
        return None;
    };
    let mut out = bm.clone();
    out.session = Session::Ssh(SshSession {
        host: host.to_string(),
        ..s.clone()
    });
    Some(out)
}

/// What the "Update address" write did besides changing the host.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AddressWritten {
    /// How many saved passwords of the bookmark were forgotten (they were bound to the old
    /// address and are never sent to the new one).
    pub forgotten_secrets: usize,
    /// The keychain copy could not be removed now (it waits on the pending list).
    pub keychain_warning: Option<String>,
}

/// Write the address change inside the store and see to what it dropped: secrets bound to the
/// old address leave the vault in the same write, and their copies in the OS keychain are
/// removed through the same purge as a bookmark delete (queued on the pending list when the
/// keychain does not answer). Runs on a worker thread (the keychain may block).
pub fn write_address_update(
    store: &nekoterm_store::Store,
    up: &AddressUpdate,
) -> Result<AddressWritten, String> {
    let (dropped, proven) = match store
        .update_bookmark_merged_proven(&up.id, |stored, _| check_address_update(stored, up))
    {
        Ok(Ok((_, dropped, proven))) => (dropped, proven),
        Ok(Err(why)) => return Err(why.to_string()),
        Err(e) => {
            return Err(format!(
                "the bookmark could not be written: {}",
                crate::app::describe_store_error(&e)
            ));
        }
    };
    // The same purge as a bookmark delete: every key while the keychain is the backend, the
    // proven ones otherwise; a keychain that is down leaves them on the pending list.
    let mut purge = store.keychain_keys_of_deleted(&dropped, &proven);
    // A key saved again since the write is not the old copy: leave it.
    if let Ok(again) = store.keys_with_binding(&purge) {
        purge.retain(|k| !again.contains(k));
    }
    let keychain_warning = (!purge.is_empty())
        .then(|| store.purge_keychain_keys(&purge).err())
        .flatten()
        .map(|e| {
            format!(
                "saved passwords could not be removed from the keychain: {}",
                crate::app::describe_store_error(&e)
            )
        });
    Ok(AddressWritten {
        forgotten_secrets: proven.len(),
        keychain_warning,
    })
}

/// How many saved passwords the address change would forget, as the store has them now: the keys
/// the new address unbinds that have a binding record. Read off the UI thread when the question
/// is asked, so the question says what is true instead of a worst case.
pub fn secrets_forgotten_by(
    store: &nekoterm_store::Store,
    up: &AddressUpdate,
) -> Result<usize, String> {
    let stored = store
        .get_bookmark(&up.id)
        .map_err(|e| crate::app::describe_store_error(&e))?;
    let moved = with_address(&stored, &up.host).ok_or("not a valid address")?;
    let keys = nekoterm_store::secrets::unbound_secret_keys(&stored, &moved);
    store
        .keys_with_binding(&keys)
        .map(|k| k.len())
        .map_err(|e| crate::app::describe_store_error(&e))
}

/// The toast after a successful "Update address".
pub fn address_updated_toast(w: &AddressWritten) -> (crate::ui::toast::ToastLevel, String) {
    let mut text = String::from("Bookmark address updated.");
    match w.forgotten_secrets {
        0 => {}
        1 => text.push_str(
            " 1 saved password for the old address was forgotten; you will be asked for it again.",
        ),
        n => text.push_str(&format!(
            " {n} saved passwords for the old address were forgotten; you will be asked for them again."
        )),
    }
    match &w.keychain_warning {
        Some(why) => (
            crate::ui::toast::ToastLevel::Warning,
            format!("{text} But {why}"),
        ),
        None => (crate::ui::toast::ToastLevel::Success, text),
    }
}

/// What Connect does for one row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectIntent {
    /// The row is saved: open that bookmark, so its user, key, jump host, forwards, profile and
    /// start directory apply (the normal bookmark connect path).
    Bookmark(String),
    /// An EC2 row whose bookmark points at another address than the instance has now: Connect
    /// asks first (update the address and connect, connect to the saved address, or cancel)
    /// instead of opening the old address while the row shows the new one.
    MovedAddress(AddressUpdate),
    /// An unsaved SSH row: quick connect.
    Quick(String),
    /// An unsaved local-command row (SSM, WSL, Multipass, Lima).
    Local {
        title: String,
        connect: HostConnect,
        platform: HostPlatform,
    },
}

/// The one decision from a row and the current bookmarks to what Connect opens. `Err` is the
/// message to show when the row cannot be connected at all.
pub fn connect_intent(
    host: &DiscoveredHost,
    saved: &[SavedBookmark],
) -> Result<ConnectIntent, String> {
    if let Some(bm) = saved_match(host, saved) {
        if let Some(up) = address_update(host, saved) {
            return Ok(ConnectIntent::MovedAddress(up));
        }
        return Ok(ConnectIntent::Bookmark(bm.id.clone()));
    }
    match &host.connect {
        HostConnect::Ssh {
            host: ssh_host,
            port,
            user,
        } => quick_connect_target(ssh_host, *port, user.as_deref())
            .map(ConnectIntent::Quick)
            .ok_or_else(|| "Host address is not valid for SSH.".to_string()),
        HostConnect::LocalPty { .. } => {
            local_spawn_spec(&host.connect, 80, 24).map_err(|e| e.to_string())?;
            let title = if host.name.is_empty() {
                host.address.clone()
            } else {
                host.name.clone()
            };
            Ok(ConnectIntent::Local {
                title,
                connect: host.connect.clone(),
                platform: host.platform,
            })
        }
    }
}

/// The question Connect asks for an EC2 row whose bookmark points at an old address.
///
/// `forgets`: how many saved passwords the update would forget (`secrets_forgotten_by`), or None
/// while that is still being read, when the question says it only conditionally.
pub fn moved_address_question(up: &AddressUpdate, forgets: Option<usize>) -> String {
    let cost = match forgets {
        Some(0) => String::new(),
        Some(1) => " Updating it forgets the 1 saved password for the old address.".to_string(),
        Some(n) => format!(" Updating it forgets the {n} saved passwords for the old address."),
        None => " Updating it forgets a saved password for the old address, if there is one."
            .to_string(),
    };
    format!(
        "Saved bookmark {} ({}) points at {}; the instance is now at {}.{cost}",
        display_text(&up.title, 64),
        display_text(&up.instance, 32),
        display_text(&up.was, 64),
        display_text(&up.host, 64)
    )
}

/// Does the question still describe the world? It does only while some listed row of the same
/// instance still yields exactly this address change against the current bookmarks (the row is
/// gone, the bookmark deleted, edited or already updated, or the instance moved again: it does
/// not). Unrelated changes leave it alone.
pub fn moved_ask_still_holds(
    ask: &AddressUpdate,
    hosts: &[DiscoveredHost],
    saved: &[SavedBookmark],
) -> bool {
    hosts
        .iter()
        .any(|h| address_update(h, saved).as_ref() == Some(ask))
}

/// The text of one source's line in the Sources list for an `Ok` or `Error` status (a `Disabled`
/// line is built in `render`). An AWS line names the context the listing ran in, when known.
pub fn source_line(
    source: HostSource,
    status: &SourceStatus,
    count: usize,
    cut: bool,
    aws: Option<&host_discovery::aws::AwsContext>,
) -> String {
    let context = match (aws, source) {
        (Some(ctx), HostSource::AwsEc2 | HostSource::AwsSsm) => {
            format!(" ({})", aws_context_label(ctx))
        }
        _ => String::new(),
    };
    match status {
        SourceStatus::Ok => format!(
            "{}: {} {}{}{context}",
            source.label(),
            count,
            if count == 1 { "host" } else { "hosts" },
            cut_suffix(cut),
        ),
        SourceStatus::Partial(failed) => format!(
            "{}: {} {}{}{context}; not listed: {}",
            source.label(),
            count,
            if count == 1 { "host" } else { "hosts" },
            cut_suffix(cut),
            display_text(failed, 160),
        ),
        SourceStatus::Error(err) => {
            format!("{}: {}{context}", source.label(), display_text(err, 160))
        }
        SourceStatus::Unavailable(why) => format!("{}: {}", source.label(), display_text(why, 120)),
        SourceStatus::Disabled => format!("{}: disabled", source.label()),
    }
}

/// Whether a listing made with `used` (None: never listed) is for other settings than `now`.
pub fn listing_is_stale(used: Option<&DiscoveryConfig>, now: &DiscoveryConfig) -> bool {
    used != Some(now)
}

/// What a source line adds when its list was cut at the cap.
fn cut_suffix(cut: bool) -> String {
    if cut {
        format!(" (first {} shown)", host_discovery::MAX_ITEMS)
    } else {
        String::new()
    }
}

/// How often a dialog showing a listing redraws, so its age line does not stay at "just now".
pub const AGE_TICK: std::time::Duration = std::time::Duration::from_secs(30);

/// The task that redraws a dialog every [`AGE_TICK`]. The dialog keeps it in one field: dropping
/// the dialog drops the task (the loop ends), and a field that is already set is not set again
/// (one loop at a time).
pub fn ensure_age_tick<V: 'static>(slot: &mut Option<gpui::Task<()>>, cx: &mut Context<V>) {
    if slot.is_some() {
        return;
    }
    *slot = Some(cx.spawn(async move |this, cx| {
        loop {
            cx.background_executor().timer(AGE_TICK).await;
            if this.update(cx, |_, cx| cx.notify()).is_err() {
                break;
            }
        }
    }));
}

/// How old a listing is, for the dialogs' footers. A listing never says "now" once it is older.
pub fn listing_age_text(age: std::time::Duration) -> String {
    let secs = age.as_secs();
    match secs {
        0..=9 => "Listed just now".to_string(),
        10..=59 => format!("Listed {secs} s ago"),
        60..=3599 => format!("Listed {} min ago", secs / 60),
        _ => format!("Listed {} h ago", secs / 3600),
    }
}

/// The problem with a value that is already stored (loaded when Settings opens, not typed): it
/// was not refused on entry, it is refused when the listing and connect read it.
pub fn aws_stored_problem(raw: &str, label: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() || validate_aws_cli_value(t) {
        return None;
    }
    Some(format!(
        "This stored {label} is refused by the listing and connect: a {label} is 1–128 characters with no spaces and no leading '-'."
    ))
}

/// How the dialog names the AWS context a listing ran in.
pub fn aws_context_label(ctx: &host_discovery::aws::AwsContext) -> String {
    let profile = match &ctx.profile {
        Some(p) => format!("profile {}", display_text(p, 64)),
        None => "default profile".to_string(),
    };
    let region = match &ctx.region {
        Some(r) => format!("region {}", display_text(r, 64)),
        None => "region from the AWS config".to_string(),
    };
    format!("{profile}, {region}")
}

pub struct HostDiscoveryDialog {
    filter: Entity<TextField>,
    source_filter: SourceFilter,
    online_only: bool,
    loading: bool,
    refresh_gen: u64,
    in_flight: crate::ui::in_flight::InFlight,
    snapshot: Option<DiscoverySnapshot>,
    snapshot_gen: u64,
    cache: HostFilterCache,
    /// When the shown snapshot arrived: the footer says how old the listing is.
    listed_at: Option<std::time::Instant>,
    /// The configuration the latest listing was started with: a different one now (the store
    /// became ready and loaded the real settings) means the shown list is for other settings.
    listing_cfg: Option<DiscoveryConfig>,
    /// Redraws the footer's age line while a listing is shown ([`ensure_age_tick`]).
    age_tick: Option<gpui::Task<()>>,
    /// The current bookmarks' connection identities, the only input of the "Saved as" mark.
    /// Written only by [`Self::reload_saved`] (on open and on every bookmarks change), never
    /// by a discovery refresh.
    saved: Vec<SavedBookmark>,
    saved_gen: u64,
    /// The moved-address question Connect is asking (see [`ConnectIntent::MovedAddress`]).
    moved_ask: Option<AddressUpdate>,
    /// What the moved-address question's update would forget, read when it was asked (the
    /// question it belongs to is kept with it).
    moved_forgets: Option<(AddressUpdate, usize)>,
    list_state: ListState,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl EventEmitter<AppRequest> for HostDiscoveryDialog {}

impl Focusable for HostDiscoveryDialog {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl HostDiscoveryDialog {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let filter = cx.new(|cx| {
            TextField::new("host-discovery-filter", cx)
                .placeholder("Filter hosts by name, IP, source, or tag...")
        });
        let mut subs = Vec::new();
        subs.push(
            cx.subscribe(&filter, |this, _f, ev: &FieldEvent, cx| match ev {
                FieldEvent::Changed => {
                    this.sync_cache(cx);
                    cx.notify();
                }
                FieldEvent::Submit => {}
                FieldEvent::Cancel => cx.emit(AppRequest::CloseDialog),
            }),
        );
        subs.push(cx.observe_global::<crate::app::SettingsGlobal>(|this, cx| {
            this.relist_if_settings_changed(cx);
        }));
        filter.update(cx, |f, _| f.focus(window));
        let mut d = HostDiscoveryDialog {
            filter,
            source_filter: SourceFilter::All,
            online_only: false,
            loading: false,
            refresh_gen: 0,
            in_flight: Default::default(),
            snapshot: None,
            snapshot_gen: 0,
            cache: HostFilterCache::default(),
            listed_at: None,
            listing_cfg: None,
            age_tick: None,
            saved: Vec::new(),
            saved_gen: 0,
            moved_ask: None,
            moved_forgets: None,
            list_state: ListState::new(0, ListAlignment::Top, px(200.0)),
            focus: cx.focus_handle(),
            _subs: subs,
        };
        d.refresh(cx);
        d.reload_saved(cx);
        d
    }

    /// Reload the bookmarks the "Saved as" mark is derived from. Root calls it on every
    /// bookmarks change; a slower earlier load never overwrites a newer one.
    pub fn reload_saved(&mut self, cx: &mut Context<Self>) {
        self.saved_gen = self.saved_gen.wrapping_add(1);
        let generation = self.saved_gen;
        crate::app::with_store(
            cx,
            |svc| svc.store().list_bookmarks().ok(),
            move |this, list, cx| {
                if let Some(Some(list)) = list {
                    this.apply_saved(generation, &list, cx);
                }
            },
        );
    }

    /// Titles of the bookmarks the marks are derived from (tests in other modules).
    #[cfg(all(test, not(windows)))]
    pub(crate) fn saved_titles(&self) -> Vec<String> {
        self.saved.iter().map(|s| s.title.clone()).collect()
    }

    /// Drop the moved-address question when it no longer holds ([`moved_ask_still_holds`]).
    fn recheck_moved_ask(&mut self) {
        let hosts = self.snapshot.as_ref().map_or(&[][..], |s| &s.hosts[..]);
        if let Some(ask) = &self.moved_ask
            && !moved_ask_still_holds(ask, hosts, &self.saved)
        {
            self.moved_ask = None;
        }
    }

    fn sync_cache(&mut self, cx: &App) {
        let query = self.filter.read(cx).text().to_string();
        let hosts = self.snapshot.as_ref().map(|s| s.hosts.as_slice());
        if self.cache.sync(
            self.snapshot_gen,
            hosts,
            &query,
            self.source_filter,
            self.online_only,
        ) {
            self.list_state.reset(self.cache.filtered_indices.len());
        }
    }

    fn apply_saved(&mut self, generation: u64, bookmarks: &[Bookmark], cx: &mut Context<Self>) {
        if self.saved_gen != generation {
            return;
        }
        self.saved = saved_bookmarks(bookmarks);
        self.recheck_moved_ask();
        // Rows may gain or lose the "Saved as" line; invalidate cached row heights while preserving scroll.
        let n = self.list_state.item_count();
        if n > 0 {
            let top = self.list_state.logical_scroll_top();
            self.list_state.splice(0..n, n);
            self.list_state.scroll_to(top);
        }
        cx.notify();
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.refresh_gen = self.refresh_gen.wrapping_add(1);
        let generation = self.refresh_gen;
        let cfg = config_from_settings(&crate::app::settings(cx));
        self.listing_cfg = Some(cfg.clone());
        self.loading = true;
        cx.notify();
        let svc = crate::app::services(cx);
        bg(
            cx,
            move || {
                let mut run_cfg = cfg;
                if let Some(svc) = svc.as_ref() {
                    lease_discovery_tokens(svc, &mut run_cfg);
                }
                host_discovery::discover_all(&run_cfg)
            },
            move |this, snapshot, cx| {
                this.apply_snapshot(generation, snapshot, cx);
            },
        );
    }

    /// Re-run discovery after vault unlock when an API-token provider (Proxmox / NetBox) is on.
    pub fn vault_unlocked(&mut self, cx: &mut Context<Self>) {
        let s = crate::app::settings(cx);
        if proxmox_enabled(&s) || netbox_enabled(&s) {
            self.refresh(cx);
        }
    }

    /// Re-run discovery after secret storage changes (e.g. a Proxmox/NetBox token saved or moved).
    pub fn storage_changed(&mut self, cx: &mut Context<Self>) {
        let s = crate::app::settings(cx);
        if proxmox_enabled(&s) || netbox_enabled(&s) {
            self.refresh(cx);
        }
    }

    /// Apply a completed background snapshot only if its generation is still current.
    fn apply_snapshot(
        &mut self,
        generation: u64,
        snapshot: DiscoverySnapshot,
        cx: &mut Context<Self>,
    ) {
        if self.refresh_gen != generation {
            return;
        }
        self.loading = false;
        self.snapshot = Some(snapshot);
        self.snapshot_gen = self.snapshot_gen.wrapping_add(1);
        self.sync_cache(cx);
        self.recheck_moved_ask();
        self.listed_at = Some(std::time::Instant::now());
        ensure_age_tick(&mut self.age_tick, cx);
        cx.notify();
    }

    /// List again when the settings now in force are not the ones the latest listing used. Root
    /// calls it when the store becomes ready: a dialog opened before that listed with the
    /// defaults, and nothing else would ask again.
    pub fn relist_if_settings_changed(&mut self, cx: &mut Context<Self>) {
        let now = config_from_settings(&crate::app::settings(cx));
        if listing_is_stale(self.listing_cfg.as_ref(), &now) {
            self.refresh(cx);
        }
    }

    fn connect_host(&mut self, host: &DiscoveredHost, cx: &mut Context<Self>) {
        let intent = match connect_intent(host, &self.saved) {
            Ok(intent) => intent,
            Err(message) => {
                cx.emit(AppRequest::Toast(
                    crate::ui::toast::ToastLevel::Error,
                    message,
                ));
                return;
            }
        };
        if let ConnectIntent::MovedAddress(up) = intent {
            self.ask_moved_address(up, cx);
            return;
        }
        if !self.in_flight.begin() {
            return;
        }
        match intent {
            ConnectIntent::MovedAddress(_) => {}
            ConnectIntent::Bookmark(id) => {
                cx.emit(AppRequest::Run(crate::actions::Action::OpenBookmark { id }))
            }
            ConnectIntent::Quick(target) => cx.emit(AppRequest::ConnectQuick(target)),
            ConnectIntent::Local {
                title,
                connect,
                platform,
            } => cx.emit(AppRequest::OpenDiscoveredLocal {
                title,
                connect,
                platform,
            }),
        }
        cx.emit(AppRequest::CloseDialog);
    }

    fn save_as_bookmark(&mut self, host: &DiscoveredHost, cx: &mut Context<Self>) {
        let Some(bm) = bookmark_for_host(host) else {
            cx.emit(AppRequest::Toast(
                crate::ui::toast::ToastLevel::Error,
                "Could not build a bookmark from this discovered host.".into(),
            ));
            return;
        };
        if !self.in_flight.begin() {
            return;
        }
        // Emit Open BEFORE CloseDialog: Root::remove_modal drops the modal's subscription on
        // CloseDialog, so emitting CloseDialog first would drop the subsequent Open event.
        cx.emit(AppRequest::Open(DialogKind::Editor(EditTarget::New {
            group_id: None,
            prefill: Some(Box::new(bm)),
        })));
        cx.emit(AppRequest::CloseDialog);
    }

    /// Point an EC2 row's bookmark at the instance's current address (asked for by the user; the
    /// stored bookmark is re-read inside the write, so nothing else about it is overwritten).
    fn update_address(&mut self, up: AddressUpdate, connect_after: bool, cx: &mut Context<Self>) {
        if !self.in_flight.begin() {
            return;
        }
        self.moved_ask = None;
        let ask = up.clone();
        crate::app::with_store(
            cx,
            move |svc| write_address_update(svc.store(), &up),
            move |this, done, cx| this.finish_update(ask, connect_after, done, cx),
        );
    }

    /// The end of "Update address" / "Update and connect". A failed "Update and connect" puts the
    /// question back, so it stays on screen with the toast.
    fn finish_update(
        &mut self,
        ask: AddressUpdate,
        connect_after: bool,
        done: Option<Result<AddressWritten, String>>,
        cx: &mut Context<Self>,
    ) {
        self.in_flight.finish();
        let ok = matches!(done, Some(Ok(_)));
        let (level, message) = match done {
            Some(Ok(written)) => address_updated_toast(&written),
            Some(Err(why)) => (
                crate::ui::toast::ToastLevel::Error,
                format!("Address not updated: {}.", why.trim_end_matches('.')),
            ),
            None => (
                crate::ui::toast::ToastLevel::Error,
                "Could not update the bookmark's address.".to_string(),
            ),
        };
        cx.emit(AppRequest::Toast(level, message));
        self.reload_saved(cx);
        if connect_after && ok {
            cx.emit(AppRequest::Run(crate::actions::Action::OpenBookmark {
                id: ask.id,
            }));
            cx.emit(AppRequest::CloseDialog);
        } else if connect_after {
            // Put back: what it would forget is read again (the failed write may have changed it).
            self.ask_moved_address(ask, cx);
        }
    }

    /// Show the moved-address question and read, off the UI thread, how many saved passwords
    /// saying yes would forget (the question says it only conditionally until that returns).
    fn ask_moved_address(&mut self, up: AddressUpdate, cx: &mut Context<Self>) {
        self.moved_ask = Some(up.clone());
        self.moved_forgets = None;
        let ask = up.clone();
        crate::app::with_store(
            cx,
            move |svc| secrets_forgotten_by(svc.store(), &up).ok(),
            move |this, n, cx| {
                if let Some(Some(n)) = n
                    && this.moved_ask.as_ref() == Some(&ask)
                {
                    this.moved_forgets = Some((ask, n));
                    cx.notify();
                }
            },
        );
        cx.notify();
    }

    /// Escape: dismiss the moved-address question first, close the dialog on the next press.
    fn cancel_pressed(&mut self, cx: &mut Context<Self>) {
        if self.moved_ask.take().is_some() {
            cx.notify();
        } else {
            cx.emit(AppRequest::CloseDialog);
        }
    }

    fn open_discovery_settings(&mut self, cx: &mut Context<Self>) {
        if !self.in_flight.begin() {
            return;
        }
        // Emit Open BEFORE CloseDialog so Root receives Open before unsubscribing this modal.
        cx.emit(AppRequest::Open(DialogKind::Settings(
            SettingsSection::Connections,
        )));
        cx.emit(AppRequest::CloseDialog);
    }

    fn open_discovery_sources(&mut self, cx: &mut Context<Self>) {
        // Stack DiscoverySources on top of HostDiscovery without closing it so saving settings
        // or API tokens returns directly to an automatically refreshed host list.
        cx.emit(AppRequest::Open(DialogKind::DiscoverySources));
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            self.cancel_pressed(cx);
            cx.stop_propagation();
        }
    }

    fn render_host_row(
        &mut self,
        i: usize,
        p: palette::Palette,
        services_ready: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(&host_ix) = self.cache.filtered_indices.get(i) else {
            return div().into_any_element();
        };
        let Some(host) = self.snapshot.as_ref().and_then(|s| s.hosts.get(host_ix)) else {
            return div().into_any_element();
        };

        let dot_color = if host.online { p.ok } else { p.text_dim };
        let meta = if host.detail.is_empty() {
            format!(
                "{} \u{b7} {}",
                host.source.label(),
                display_text(&host.address, 64)
            )
        } else {
            format!(
                "{} \u{b7} {} \u{b7} {}",
                host.source.label(),
                display_text(&host.address, 64),
                display_text(&host.detail, 80)
            )
        };
        let tags_line = if host.tags.is_empty() {
            None
        } else {
            let joined = host
                .tags
                .iter()
                .take(4)
                .map(|t| display_text(t, 32))
                .collect::<Vec<_>>()
                .join(" \u{b7} ");
            Some(joined)
        };

        let mut info_col = div()
            .flex_1()
            .min_w_0()
            .vbox()
            .gap(px(2.0))
            .child(
                div()
                    .hbox_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .w(px(7.0))
                            .h(px(7.0))
                            .rounded_full()
                            .flex_shrink_0()
                            .bg(hsla(dot_color)),
                    )
                    .child(div().truncate().child(display_text(&host.name, 64))),
            )
            .child(
                div()
                    .truncate()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child(meta),
            );

        if let Some(tags) = tags_line {
            info_col = info_col.child(
                div()
                    .truncate()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child(tags),
            );
        }
        let saved_as = saved_match(host, &self.saved);
        if let Some(saved) = saved_as {
            info_col = info_col.child(
                div()
                    .id(("hd-saved-as", i))
                    .truncate()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.ok))
                    .child(format!("Saved as {}", display_text(&saved.title, 64))),
            );
        }

        let mut actions = div().hbox_center().gap(px(6.0));
        if services_ready && saved_as.is_none() {
            actions = actions.child(
                Btn::secondary(ElementId::Name(format!("hd-save-{i}").into()), "Save", &p)
                    .enabled(!self.in_flight.is_running())
                    .on(cx.listener(move |this, _e, _w, cx| {
                        if let Some(host) = this
                            .snapshot
                            .as_ref()
                            .and_then(|s| s.hosts.get(host_ix))
                            .cloned()
                        {
                            this.save_as_bookmark(&host, cx);
                        }
                    })),
            );
        }
        if services_ready && let Some(up) = address_update(host, &self.saved) {
            actions =
                actions.child(
                    Btn::secondary(
                        ElementId::Name(format!("hd-update-address-{i}").into()),
                        "Update address",
                        &p,
                    )
                    .enabled(!self.in_flight.is_running())
                    .on(cx.listener(move |this, _e, _w, cx| {
                        this.update_address(up.clone(), false, cx)
                    })),
                );
        }
        actions = actions.child(
            Btn::primary(
                ElementId::Name(format!("hd-connect-{i}").into()),
                "Connect",
                &p,
            )
            .enabled(!self.in_flight.is_running())
            .on(cx.listener(move |this, _e, _w, cx| {
                if let Some(host) = this
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.hosts.get(host_ix))
                    .cloned()
                {
                    this.connect_host(&host, cx);
                }
            })),
        );

        div()
            .pb(px(8.0))
            .pr(px(crate::ui::list::SCROLLBAR_GUTTER))
            .child(
                div()
                    .id(("hd-host-row", i))
                    .hbox_center()
                    .gap(px(8.0))
                    .px(px(8.0))
                    .py(px(6.0))
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(hsla(p.border))
                    .child(info_col)
                    .child(actions),
            )
            .into_any_element()
    }
}

const HOST_ROW_ESTIMATE_H: f32 = 96.0;
const HOST_LIST_MAX_H: f32 = 340.0;

impl Render for HostDiscoveryDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        let locale = crate::i18n::from_settings(&crate::app::settings(cx));
        let services_ready = crate::app::services(cx).is_some();
        self.filter.update(cx, |f, _| f.set_palette(p));
        self.sync_cache(cx);

        let source_segs = vec![
            segment(
                "hd-src-all",
                "All",
                self.source_filter == SourceFilter::All,
                &p,
                cx.listener(|this, _e, _w, cx| {
                    this.source_filter = SourceFilter::All;
                    this.sync_cache(cx);
                    cx.notify();
                }),
            ),
            segment(
                "hd-src-ts",
                "Tailscale",
                self.source_filter == SourceFilter::Tailscale,
                &p,
                cx.listener(|this, _e, _w, cx| {
                    this.source_filter = SourceFilter::Tailscale;
                    this.sync_cache(cx);
                    cx.notify();
                }),
            ),
            segment(
                "hd-src-cloud",
                "Cloud",
                self.source_filter == SourceFilter::Cloud,
                &p,
                cx.listener(|this, _e, _w, cx| {
                    this.source_filter = SourceFilter::Cloud;
                    this.sync_cache(cx);
                    cx.notify();
                }),
            ),
            segment(
                "hd-src-inv",
                "Inventory",
                self.source_filter == SourceFilter::Inventory,
                &p,
                cx.listener(|this, _e, _w, cx| {
                    this.source_filter = SourceFilter::Inventory;
                    this.sync_cache(cx);
                    cx.notify();
                }),
            ),
            segment(
                "hd-src-vm",
                "Local VMs",
                self.source_filter == SourceFilter::LocalVm,
                &p,
                cx.listener(|this, _e, _w, cx| {
                    this.source_filter = SourceFilter::LocalVm;
                    this.sync_cache(cx);
                    cx.notify();
                }),
            ),
        ];

        let controls = div()
            .hbox()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(segmented("hd-source-filter", &p, source_segs))
            .child(checkbox(
                "hd-online-only",
                "Online only",
                self.online_only,
                true,
                &p,
                cx.listener(|this, _e, _w, cx| {
                    this.online_only = !this.online_only;
                    this.sync_cache(cx);
                    cx.notify();
                }),
            ));

        let mut sources_section: Option<AnyElement> = None;
        let hosts_section: AnyElement = match &self.snapshot {
            None => div()
                .id("host-discovery-list")
                .text_color(hsla(p.text_dim))
                .child("Discovering hosts...")
                .into_any_element(),
            Some(snap) => {
                let mut status_box = div().vbox().gap(px(4.0));
                let mut disabled_opt_in: Vec<&'static str> = Vec::new();
                for (source, status) in &snap.statuses {
                    if !self.source_filter.matches(*source) {
                        continue;
                    }
                    let is_opt_in = !matches!(source, HostSource::Tailscale | HostSource::LocalVm);
                    if matches!(status, SourceStatus::Disabled) && is_opt_in {
                        disabled_opt_in.push(source.label());
                        continue;
                    }
                    let count = self.cache.source_count(*source);
                    let cut = snap.cut.contains(source);
                    let (summary, color) = match status {
                        SourceStatus::Ok => (
                            source_line(*source, status, count, cut, snap.aws.as_ref()),
                            p.text_dim,
                        ),
                        SourceStatus::Partial(_) => (
                            source_line(*source, status, count, cut, snap.aws.as_ref()),
                            p.warn,
                        ),
                        SourceStatus::Disabled => {
                            (format!("{}: disabled", source.label()), p.text_dim)
                        }
                        SourceStatus::Unavailable(why) => (
                            format!("{}: {}", source.label(), display_text(why, 120)),
                            p.text_dim,
                        ),
                        SourceStatus::Error(_) => (
                            source_line(*source, status, count, cut, snap.aws.as_ref()),
                            p.warn,
                        ),
                    };

                    status_box = status_box.child(
                        div()
                            .hbox_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(div().flex_1().min_w_0().child(message(summary, color))),
                    );
                }
                if !disabled_opt_in.is_empty() {
                    let mut row = div().hbox_center().justify_between().gap(px(8.0)).child(
                        div().flex_1().min_w_0().child(message(
                            format!("Opt-in (disabled): {}", disabled_opt_in.join(", ")),
                            p.text_dim,
                        )),
                    );
                    if services_ready {
                        row =
                            row.child(
                                Btn::secondary("hd-open-sources-inline", "Sources...", &p)
                                    .enabled(!self.in_flight.is_running())
                                    .on(cx.listener(|this, _e, _w, cx| {
                                        this.open_discovery_sources(cx)
                                    })),
                            );
                    }
                    status_box = status_box.child(row);
                }
                sources_section = Some(
                    div()
                        .flex_none()
                        .vbox()
                        .gap(px(6.0))
                        .child(section_title("Sources", &p))
                        .child(status_box)
                        .child(section_title("Hosts", &p))
                        .into_any_element(),
                );

                let shown_len = self.cache.filtered_indices.len();
                if shown_len == 0 {
                    div()
                        .id("host-discovery-list")
                        .text_size(px(T_SMALL))
                        .text_color(hsla(p.text_dim))
                        .child("No discovered hosts match the current filter.")
                        .into_any_element()
                } else {
                    let this = cx.entity();
                    let desired_h = (shown_len as f32 * HOST_ROW_ESTIMATE_H).min(HOST_LIST_MAX_H);
                    div()
                        .id("host-discovery-list")
                        .relative()
                        .flex_1()
                        .min_h(px(80.0))
                        .flex_shrink()
                        .h(px(desired_h))
                        .w_full()
                        .child(
                            gpui::list(self.list_state.clone(), move |ix, _w, cx| {
                                this.update(cx, |d, cx| {
                                    d.render_host_row(ix, p, services_ready, cx)
                                })
                            })
                            .size_full(),
                        )
                        .child(crate::ui::list::list_thumb_overlay(
                            self.list_state.clone(),
                            p,
                        ))
                        .into_any_element()
                }
            }
        };

        let moved_forgets = self.moved_forgets.clone();
        let body = div()
            .vbox()
            .flex_1()
            .min_h_0()
            .gap(px(8.0))
            .child(self.filter.clone())
            .child(controls)
            .children(self.moved_ask.clone().map(|up| {
                let (up_update, up_saved) = (up.clone(), up.clone());
                let forgets = moved_forgets
                    .as_ref()
                    .filter(|(a, _)| *a == up)
                    .map(|(_, n)| *n);
                div()
                    .id("hd-moved-ask")
                    .vbox()
                    .gap(px(6.0))
                    .p(px(8.0))
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(hsla(p.border))
                    .child(div().child(moved_address_question(&up, forgets)))
                    .child(
                        div()
                            .hbox_center()
                            .gap(px(6.0))
                            .child(
                                Btn::primary("hd-moved-update", "Update and connect", &p)
                                    .enabled(!self.in_flight.is_running())
                                    .on(cx.listener(move |this, _e, _w, cx| {
                                        this.update_address(up_update.clone(), true, cx)
                                    })),
                            )
                            .child(
                                Btn::secondary(
                                    "hd-moved-saved",
                                    "Connect to the saved address",
                                    &p,
                                )
                                .enabled(!self.in_flight.is_running())
                                .on(cx.listener(
                                    move |this, _e, _w, cx| {
                                        if !this.in_flight.begin() {
                                            return;
                                        }
                                        this.moved_ask = None;
                                        cx.emit(AppRequest::Run(
                                            crate::actions::Action::OpenBookmark {
                                                id: up_saved.id.clone(),
                                            },
                                        ));
                                        cx.emit(AppRequest::CloseDialog);
                                    },
                                )),
                            )
                            .child(Btn::ghost("hd-moved-cancel", "Cancel", &p).on(cx.listener(
                                |this, _e, _w, cx| {
                                    this.moved_ask = None;
                                    cx.notify();
                                },
                            ))),
                    )
            }))
            .children(sources_section)
            .child(hosts_section);

        let mut footer = dialog_footer_centered();
        if let Some(at) = self.listed_at {
            footer = footer.child(
                div()
                    .id("host-discovery-age")
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child(listing_age_text(at.elapsed())),
            );
        }
        if services_ready {
            footer = footer
                .child(
                    Btn::secondary("host-discovery-sources", "Sources...", &p)
                        .enabled(!self.in_flight.is_running())
                        .on(cx.listener(|this, _e, _w, cx| this.open_discovery_sources(cx))),
                )
                .child(
                    Btn::secondary("host-discovery-settings", "Settings...", &p)
                        .enabled(!self.in_flight.is_running())
                        .on(cx.listener(|this, _e, _w, cx| this.open_discovery_settings(cx))),
                );
        }
        footer = footer
            .child(
                Btn::secondary(
                    "host-discovery-refresh",
                    if self.loading {
                        "Refreshing..."
                    } else {
                        crate::i18n::t(locale, crate::i18n::Msg::BtnRefresh)
                    },
                    &p,
                )
                .enabled(!self.loading)
                .on(cx.listener(|this, _e, _w, cx| this.refresh(cx))),
            )
            .child(
                Btn::primary(
                    "host-discovery-close",
                    crate::i18n::t(locale, crate::i18n::Msg::BtnClose),
                    &p,
                )
                .on(cx.listener(|_this, _e, _w, cx| cx.emit(AppRequest::CloseDialog))),
            );

        dialog_root(
            "host-discovery-dialog",
            &self.focus,
            cx.listener(Self::on_key),
        )
        .child(modal_frame(
            &p,
            window,
            crate::i18n::t(locale, crate::i18n::Msg::HostDiscoveryTitle),
            660.0,
            body.into_any_element(),
            Some(footer.into_any_element()),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_hosts() -> Vec<DiscoveredHost> {
        vec![
            DiscoveredHost {
                source: HostSource::Tailscale,
                id: "ts:1".into(),
                name: "web-01".into(),
                address: "100.64.0.10".into(),
                detail: "linux".into(),
                tags: vec!["tag:prod".into()],
                online: true,
                platform: HostPlatform::Unix,
                connect: HostConnect::Ssh {
                    host: "web-01.tailnet.ts.net".into(),
                    port: 22,
                    user: None,
                },
            },
            DiscoveredHost {
                source: HostSource::AwsEc2,
                id: "ec2:i-0123456789abcdef0".into(),
                name: "api-east".into(),
                address: "203.0.113.5".into(),
                detail: "Linux/UNIX".into(),
                tags: vec!["env=staging".into()],
                online: true,
                platform: HostPlatform::Unix,
                connect: HostConnect::Ssh {
                    host: "203.0.113.5".into(),
                    port: 22,
                    user: None,
                },
            },
            DiscoveredHost {
                source: HostSource::AwsSsm,
                id: "ssm:mi-01234567".into(),
                name: "bastion".into(),
                address: "10.0.1.9".into(),
                detail: "Ubuntu · SSM Online".into(),
                tags: vec!["ssm".into()],
                online: true,
                platform: HostPlatform::Unix,
                connect: HostConnect::LocalPty {
                    program: "aws".into(),
                    args: vec![
                        "ssm".into(),
                        "start-session".into(),
                        "--target".into(),
                        "mi-01234567".into(),
                    ],
                },
            },
            DiscoveredHost {
                source: HostSource::LocalVm,
                id: "wsl:Debian".into(),
                name: "Debian".into(),
                address: "wsl".into(),
                detail: "WSL 2 · Stopped".into(),
                tags: vec!["wsl".into()],
                online: false,
                platform: HostPlatform::Unix,
                connect: HostConnect::LocalPty {
                    program: "wsl.exe".into(),
                    args: nekoterm_core::shell::wsl_args("Debian"),
                },
            },
        ]
    }

    #[test]
    fn filters_hosts_by_source_online_and_query() {
        let hosts = sample_hosts();
        assert_eq!(filter_hosts(&hosts, "", SourceFilter::All, false).len(), 4);
        assert_eq!(filter_hosts(&hosts, "", SourceFilter::All, true).len(), 3);
        assert_eq!(
            filter_hosts(&hosts, "", SourceFilter::Tailscale, false).len(),
            1
        );
        assert_eq!(
            filter_hosts(&hosts, "", SourceFilter::Cloud, false).len(),
            2
        );
        assert_eq!(
            filter_hosts(&hosts, "", SourceFilter::LocalVm, true).len(),
            0
        );
        assert_eq!(
            filter_hosts(&hosts, "STAGING", SourceFilter::All, false)[0].name,
            "api-east"
        );
        assert_eq!(
            filter_hosts(&hosts, "100.64.0.10", SourceFilter::All, false)[0].name,
            "web-01"
        );
    }

    #[test]
    fn host_filter_cache_invalidates_on_data_and_filter_changes_with_exact_parity() {
        let mut hosts = sample_hosts();
        let mut cache = HostFilterCache::default();

        // First sync computes per-source counts and filtered indices.
        assert!(cache.sync(1, Some(&hosts), "", SourceFilter::All, false));
        assert_eq!(cache.source_count(HostSource::Tailscale), 1);
        assert_eq!(cache.source_count(HostSource::AwsEc2), 1);
        assert_eq!(cache.source_count(HostSource::AwsSsm), 1);
        assert_eq!(cache.source_count(HostSource::LocalVm), 1);
        assert_eq!(cache.filtered_indices, vec![0, 1, 2, 3]);

        // Unchanged inputs hit cache without rebuilding.
        assert!(!cache.sync(1, Some(&hosts), "", SourceFilter::All, false));

        // Filter changes invalidate and match `filter_hosts`.
        for (q, src, online) in [
            ("", SourceFilter::All, true),
            ("", SourceFilter::Cloud, false),
            ("", SourceFilter::Inventory, false),
            ("staging", SourceFilter::All, false),
            ("wsl", SourceFilter::LocalVm, true),
        ] {
            assert!(cache.sync(1, Some(&hosts), q, src, online));
            assert!(!cache.sync(1, Some(&hosts), q, src, online));
            let expected: Vec<&str> = filter_hosts(&hosts, q, src, online)
                .into_iter()
                .map(|h| h.id.as_str())
                .collect();
            let got: Vec<&str> = cache
                .filtered_indices
                .iter()
                .map(|&ix| hosts[ix].id.as_str())
                .collect();
            assert_eq!(
                got, expected,
                "parity mismatch for ({q:?}, {src:?}, {online})"
            );
        }

        // Data change bumps counts and invalidates even with the same filter.
        hosts.pop();
        assert!(cache.sync(2, Some(&hosts), "wsl", SourceFilter::LocalVm, true));
        assert_eq!(cache.source_count(HostSource::LocalVm), 0);
        assert!(cache.filtered_indices.is_empty());

        // Clearing snapshot resets cache once, then stays clean.
        assert!(cache.sync(3, None, "wsl", SourceFilter::LocalVm, true));
        assert!(!cache.sync(3, None, "wsl", SourceFilter::LocalVm, true));
        assert_eq!(cache.source_count(HostSource::Tailscale), 0);
    }

    #[test]
    fn quick_connect_target_handles_ipv4_ipv6_ports_and_rejects_bad_input() {
        assert_eq!(
            quick_connect_target("web.tailnet.ts.net", 22, None).as_deref(),
            Some("web.tailnet.ts.net")
        );
        assert_eq!(
            quick_connect_target("100.64.0.10", 2222, Some("ubuntu")).as_deref(),
            Some("ubuntu@100.64.0.10:2222")
        );
        assert_eq!(
            quick_connect_target("fd7a:115c:a1e0::1", 22, None).as_deref(),
            Some("[fd7a:115c:a1e0::1]")
        );
        assert_eq!(
            quick_connect_target("fd7a:115c:a1e0::1", 2222, Some("root")).as_deref(),
            Some("root@[fd7a:115c:a1e0::1]:2222")
        );
        assert_eq!(quick_connect_target("-oProxyCommand=evil", 22, None), None);
        assert_eq!(quick_connect_target("100.64.0.10", 0, None), None);
        assert_eq!(quick_connect_target("100.64.0.10", 22, Some("-bad")), None);
    }

    #[test]
    fn bookmark_for_host_prefills_ssh_and_local_without_inventing_passwords() {
        let hosts = sample_hosts();
        let ssh_bm = bookmark_for_host(&hosts[0]).expect("ssh bookmark");
        assert_eq!(ssh_bm.title, "web-01");
        assert!(ssh_bm.tags.contains(&"tailscale".to_string()));
        assert!(matches!(
            ssh_bm.session,
            Session::Ssh(ref s) if s.host == "web-01.tailnet.ts.net" && s.port == 22 && s.username.is_empty()
        ));

        let local_bm = bookmark_for_host(&hosts[2]).expect("ssm bookmark");
        assert_eq!(local_bm.title, "bastion");
        assert!(matches!(
            local_bm.session,
            Session::Local(ref l) if l.shell.as_deref() == Some("aws")
                && l.args == vec!["ssm", "start-session", "--target", "mi-01234567"]
        ));

        // Rejects tampered local commands.
        let bad_local = DiscoveredHost {
            source: HostSource::LocalVm,
            id: "bad".into(),
            name: "bad".into(),
            address: "x".into(),
            detail: String::new(),
            tags: vec![],
            online: true,
            platform: HostPlatform::Unix,
            connect: HostConnect::LocalPty {
                program: "sh".into(),
                args: vec!["-c".into(), "id".into()],
            },
        };
        assert!(bookmark_for_host(&bad_local).is_none());
    }

    #[test]
    fn saved_mark_follows_the_current_bookmarks_by_connection_identity() {
        let hosts = sample_hosts();
        let (web, ssm) = (&hosts[0], &hosts[2]);
        assert!(saved_match(web, &saved_bookmarks(&[])).is_none());

        // Saved under another title, host in another case, with a username: still the same host.
        let mut bm = Bookmark::new(
            "My web",
            Session::Ssh(SshSession {
                host: "WEB-01.tailnet.ts.net".into(),
                port: 22,
                username: "deploy".into(),
                ..Default::default()
            }),
        );
        let saved = saved_bookmarks(std::slice::from_ref(&bm));
        assert_eq!(
            saved_match(web, &saved).map(|s| s.title.as_str()),
            Some("My web")
        );

        // The bookmarks change (renamed, then moved to another port): the mark follows them.
        bm.title = "Web (renamed)".into();
        let saved = saved_bookmarks(std::slice::from_ref(&bm));
        assert_eq!(
            saved_match(web, &saved).map(|s| s.title.as_str()),
            Some("Web (renamed)")
        );
        if let Session::Ssh(s) = &mut bm.session {
            s.port = 2222;
        }
        bm.title = "web-01".into(); // same name as the discovered host, other target
        assert!(saved_match(web, &saved_bookmarks(std::slice::from_ref(&bm))).is_none());

        // SSM: the saved command must be the same, AWS profile and region included.
        let ssm_bm = bookmark_for_host(ssm).expect("ssm bookmark");
        assert!(saved_match(ssm, &saved_bookmarks(std::slice::from_ref(&ssm_bm))).is_some());
        let mut other_account = ssm_bm.clone();
        if let Session::Local(l) = &mut other_account.session {
            l.args
                .extend(["--profile".to_string(), "other".to_string()]);
        }
        assert!(saved_match(ssm, &saved_bookmarks(&[other_account])).is_none());
        // An SSH bookmark never matches a local command and the other way round.
        assert!(saved_match(web, &saved_bookmarks(&[ssm_bm])).is_none());
    }

    #[test]
    fn connect_on_a_saved_row_opens_the_bookmark_id() {
        let hosts = sample_hosts();
        let (web, ssm) = (&hosts[0], &hosts[2]);

        // Unsaved rows keep their own paths.
        assert!(matches!(
            connect_intent(web, &[]),
            Ok(ConnectIntent::Quick(_))
        ));
        assert!(matches!(
            connect_intent(ssm, &[]),
            Ok(ConnectIntent::Local { .. })
        ));

        // Saved rows open the bookmark by id, whatever the row's own command is.
        let web_bm = Bookmark::new(
            "My web",
            Session::Ssh(SshSession {
                host: "web-01.tailnet.ts.net".into(),
                port: 22,
                ..Default::default()
            }),
        );
        let ssm_bm = bookmark_for_host(ssm).expect("ssm bookmark");
        let saved = saved_bookmarks(&[web_bm.clone(), ssm_bm.clone()]);
        assert_eq!(
            connect_intent(web, &saved),
            Ok(ConnectIntent::Bookmark(web_bm.id.clone()))
        );
        assert_eq!(
            connect_intent(ssm, &saved),
            Ok(ConnectIntent::Bookmark(ssm_bm.id.clone()))
        );
    }

    fn ec2_row(instance: &str, ip: &str) -> DiscoveredHost {
        DiscoveredHost {
            source: HostSource::AwsEc2,
            id: format!("ec2:{instance}"),
            name: "api".into(),
            address: ip.into(),
            detail: "Linux/UNIX \u{b7} t3.micro \u{b7} running".into(),
            tags: vec!["Env=prod".into()],
            online: true,
            platform: HostPlatform::Unix,
            connect: HostConnect::Ssh {
                host: ip.into(),
                port: 22,
                user: None,
            },
        }
    }

    /// Audit 3 M-06: the bookmark records which instance it is, and no state word that goes stale.
    #[test]
    fn an_ec2_bookmark_pins_the_instance_and_leaves_the_state_out() {
        let bm = bookmark_for_host(&ec2_row("i-0abc1234567890def", "203.0.113.5")).expect("bm");
        assert!(bm.tags.contains(&"ec2:i-0abc1234567890def".to_string()));
        assert_eq!(bm.description, "Linux/UNIX \u{b7} t3.micro");
        // Other sources keep their description as listed.
        let ts = bookmark_for_host(&sample_hosts()[0]).expect("bm");
        assert!(!ts.tags.iter().any(|t| t.starts_with("ec2:")));
    }

    /// Audit 4 E6: Connect on an EC2 row whose bookmark has the old address must not open the old
    /// address silently; it asks first. At the same address it still opens the bookmark.
    #[test]
    fn connect_on_an_ec2_row_with_a_moved_address_asks_first() {
        let old = ec2_row("i-0abc1234567890def", "203.0.113.5");
        let bm = bookmark_for_host(&old).expect("bm");
        let saved = saved_bookmarks(std::slice::from_ref(&bm));
        let now = ec2_row("i-0abc1234567890def", "198.51.100.9");
        let Ok(ConnectIntent::MovedAddress(up)) = connect_intent(&now, &saved) else {
            panic!("a moved address must ask first");
        };
        assert_eq!(
            (up.id.as_str(), up.was.as_str()),
            (bm.id.as_str(), "203.0.113.5")
        );
        assert_eq!(up.host, "198.51.100.9");
        let q = moved_address_question(&up, None);
        assert!(
            q.contains("203.0.113.5") && q.contains("198.51.100.9"),
            "{q}"
        );
        assert!(
            q.contains(&bm.title) && q.contains("i-0abc1234567890def"),
            "{q}"
        );
        assert_eq!(
            connect_intent(&old, &saved),
            Ok(ConnectIntent::Bookmark(bm.id.clone())),
            "an unmoved row connects at once"
        );
    }

    #[derive(Debug, Default)]
    struct CountingKeychain {
        map: std::sync::Mutex<
            std::collections::HashMap<nekoterm_store::SecretKey, nekoterm_store::SecretString>,
        >,
        calls: std::sync::atomic::AtomicUsize,
        down: std::sync::atomic::AtomicBool,
    }
    impl nekoterm_store::SecretStore for CountingKeychain {
        fn kind(&self) -> nekoterm_store::secrets::BackendKind {
            nekoterm_store::secrets::BackendKind::Keychain
        }
        fn state(&self) -> Result<nekoterm_store::secrets::BackendState, nekoterm_store::Error> {
            Ok(nekoterm_store::secrets::BackendState::Ready)
        }
        fn set(
            &self,
            k: &nekoterm_store::SecretKey,
            v: &nekoterm_store::SecretString,
        ) -> Result<(), nekoterm_store::Error> {
            self.map.lock().unwrap().insert(k.clone(), v.clone());
            Ok(())
        }
        fn get(
            &self,
            k: &nekoterm_store::SecretKey,
        ) -> Result<Option<nekoterm_store::SecretString>, nekoterm_store::Error> {
            Ok(self.map.lock().unwrap().get(k).cloned())
        }
        fn delete(&self, k: &nekoterm_store::SecretKey) -> Result<bool, nekoterm_store::Error> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.down.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(nekoterm_store::Error::KeychainNotRunning);
            }
            Ok(self.map.lock().unwrap().remove(k).is_some())
        }
    }

    /// A store with the EC2 row's bookmark, its keychain password (when `with_password`) and the
    /// profile's current backend as given; returns the offer to move it.
    fn ec2_store(
        with_password: bool,
        to_vault: bool,
    ) -> (
        nekoterm_store::Store,
        std::sync::Arc<CountingKeychain>,
        nekoterm_store::SecretKey,
        AddressUpdate,
    ) {
        use nekoterm_store::secrets::BackendKind;
        use nekoterm_store::settings::SecretBackendChoice;
        let store = nekoterm_store::Store::open_in_memory().unwrap();
        let kc = std::sync::Arc::new(CountingKeychain::default());
        store.set_keychain_for_tests(kc.clone());
        let bm = bookmark_for_host(&ec2_row("i-0abc1234567890def", "203.0.113.5")).expect("bm");
        let bm = store.create_bookmark(bm).unwrap();
        let key = nekoterm_store::SecretKey::password(&bm.id);
        if with_password {
            store
                .update_settings(|c| {
                    c.secret_backend = SecretBackendChoice::Keychain;
                    c.secret_backend_resolved = Some(BackendKind::Keychain);
                })
                .unwrap();
            store
                .save_secret(
                    kc.as_ref(),
                    &key,
                    &nekoterm_store::SecretString::new("pw"),
                    None,
                )
                .unwrap();
            if to_vault {
                store
                    .update_settings(|c| {
                        c.secret_backend = SecretBackendChoice::Vault;
                        c.secret_backend_resolved = Some(BackendKind::Vault);
                    })
                    .unwrap();
            }
        }
        let now = ec2_row("i-0abc1234567890def", "198.51.100.9");
        let up = address_update(&now, &saved_bookmarks(std::slice::from_ref(&bm))).expect("offer");
        (store, kc, key, up)
    }

    /// Update address: a saved password is bound to the old address, so the write forgets it and
    /// its keychain copy must go too (not stay behind with nothing to ever remove it). The
    /// toast says so, and so does the question before it.
    #[test]
    fn ec2_update_address_purges_the_old_keychain_password() {
        use nekoterm_store::SecretStore;
        for to_vault in [false, true] {
            let (store, kc, key, up) = ec2_store(true, to_vault);
            assert_eq!(secrets_forgotten_by(&store, &up), Ok(1));
            let done = write_address_update(&store, &up).expect("written");
            assert!(
                kc.get(&key).unwrap().is_none(),
                "the keychain copy stayed behind (to_vault={to_vault})"
            );
            assert_eq!(done.forgotten_secrets, 1);
            assert_eq!(done.keychain_warning, None);
            let (_, msg) = address_updated_toast(&done);
            assert!(
                msg.contains("1 saved password") && msg.contains("forgotten"),
                "the toast must say it: {msg}"
            );
        }
    }

    /// No saved password: neither the question nor the toast claims one is forgotten, and the
    /// keychain is not asked at all.
    #[test]
    fn an_address_update_without_a_saved_password_claims_nothing_and_never_asks_the_keychain() {
        let (store, kc, _key, up) = ec2_store(false, false);
        assert_eq!(secrets_forgotten_by(&store, &up), Ok(0));
        let q = moved_address_question(&up, Some(0));
        assert!(!q.contains("password"), "{q}");
        let done = write_address_update(&store, &up).expect("written");
        assert_eq!(done.forgotten_secrets, 0);
        let (_, msg) = address_updated_toast(&done);
        assert!(!msg.contains("password"), "{msg}");
        assert_eq!(
            kc.calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the keychain was asked"
        );
    }

    /// A keychain that is down keeps the key on the pending list, and the address still changes.
    #[test]
    fn a_keychain_that_is_down_leaves_the_dropped_key_pending() {
        let (store, kc, key, up) = ec2_store(true, false);
        kc.down.store(true, std::sync::atomic::Ordering::SeqCst);
        let done = write_address_update(&store, &up).expect("written");
        assert_eq!(done.forgotten_secrets, 1);
        assert_eq!(store.keychain_purge_pending(), vec![key]);
    }

    /// The question says what saying yes costs, from what is stored: a count when there is a
    /// saved password, the conditional wording while it is not yet known, nothing when none.
    #[test]
    fn moved_address_question_names_the_saved_password() {
        let (_store, _kc, _key, up) = ec2_store(false, false);
        let one = moved_address_question(&up, Some(1));
        assert!(
            one.contains("1 saved password") && one.contains("forgets"),
            "{one}"
        );
        let two = moved_address_question(&up, Some(2));
        assert!(two.contains("2 saved passwords"), "{two}");
        let unknown = moved_address_question(&up, None);
        assert!(unknown.contains("if there is one"), "{unknown}");
        assert!(!moved_address_question(&up, Some(0)).contains("password"));
    }
    /// The question is kept only while a listed row of that instance still gives the same change.
    #[test]
    fn the_moved_address_question_is_kept_only_while_it_still_holds() {
        let old = ec2_row("i-0abc1234567890def", "203.0.113.5");
        let bm = bookmark_for_host(&old).expect("bm");
        let saved = saved_bookmarks(std::slice::from_ref(&bm));
        let now = ec2_row("i-0abc1234567890def", "198.51.100.9");
        let ask = address_update(&now, &saved).expect("ask");
        let rows = std::slice::from_ref(&now);
        assert!(moved_ask_still_holds(&ask, rows, &saved));
        // An unrelated bookmark appearing changes nothing.
        let other = bookmark_for_host(&ec2_row("i-0fff0000000000000", "192.0.2.1")).expect("bm");
        let both = saved_bookmarks(&[bm.clone(), other]);
        assert!(moved_ask_still_holds(&ask, rows, &both));
        // The row is gone, the instance moved again, the bookmark was deleted, edited or updated.
        assert!(!moved_ask_still_holds(&ask, &[], &saved));
        let again = ec2_row("i-0abc1234567890def", "198.51.100.77");
        assert!(!moved_ask_still_holds(
            &ask,
            std::slice::from_ref(&again),
            &saved
        ));
        assert!(!moved_ask_still_holds(&ask, rows, &[]));
        let mut renamed = bm.clone();
        renamed.title = "Renamed".into();
        assert!(!moved_ask_still_holds(
            &ask,
            rows,
            &saved_bookmarks(&[renamed])
        ));
        let updated = with_address(&bm, "198.51.100.9").expect("ssh");
        assert!(!moved_ask_still_holds(
            &ask,
            rows,
            &saved_bookmarks(&[updated])
        ));
    }

    /// Audit 3 M-06: a stopped and started instance has a new public address; its row still finds
    /// the bookmark, Connect still opens it, and the new address is offered (never applied silently).
    #[test]
    fn an_ec2_row_finds_its_bookmark_by_instance_and_offers_the_new_address() {
        let old = ec2_row("i-0abc1234567890def", "203.0.113.5");
        let bm = bookmark_for_host(&old).expect("bm");
        let saved = saved_bookmarks(std::slice::from_ref(&bm));
        let now = ec2_row("i-0abc1234567890def", "198.51.100.9");
        assert_eq!(
            saved_match(&now, &saved).map(|s| s.id.as_str()),
            Some(bm.id.as_str())
        );
        let up = address_update(&now, &saved).expect("update offered");
        assert_eq!(
            connect_intent(&now, &saved),
            Ok(ConnectIntent::MovedAddress(up.clone()))
        );
        assert_eq!(up.id, bm.id);
        assert_eq!(up.host, "198.51.100.9");
        let moved = with_address(&bm, &up.host).expect("ssh bookmark");
        assert!(matches!(moved.session, Session::Ssh(ref s) if s.host == "198.51.100.9"));
        assert_eq!(moved.id, bm.id);
        // Same address: nothing to offer.
        assert_eq!(address_update(&old, &saved), None);
    }

    /// Audit 3 M-06: an address reused by another instance is not the bookmarked instance.
    #[test]
    fn a_reused_ec2_address_does_not_match_another_instances_bookmark() {
        let bm = bookmark_for_host(&ec2_row("i-0abc1234567890def", "203.0.113.5")).expect("bm");
        let saved = saved_bookmarks(&[bm]);
        let other = ec2_row("i-0fff1234567890def", "203.0.113.5");
        assert!(saved_match(&other, &saved).is_none());
        assert_eq!(address_update(&other, &saved), None);
    }

    /// A bookmark saved before instance ids were recorded still matches by address.
    #[test]
    fn an_ec2_bookmark_without_an_instance_id_still_matches_by_address() {
        let row = ec2_row("i-0abc1234567890def", "203.0.113.5");
        let mut bm = bookmark_for_host(&row).expect("bm");
        bm.tags.retain(|t| !t.starts_with("ec2:"));
        let saved = saved_bookmarks(&[bm]);
        assert!(saved_match(&row, &saved).is_some());
        assert_eq!(address_update(&row, &saved), None);
    }

    /// Audit 3 M-05: a WSL bookmark saved with the old two-argument command is still "Saved as".
    #[test]
    fn a_wsl_bookmark_saved_with_the_old_arguments_still_matches() {
        let row = DiscoveredHost {
            source: HostSource::LocalVm,
            id: "wsl:Ubuntu".into(),
            name: "Ubuntu".into(),
            address: "wsl".into(),
            detail: String::new(),
            tags: vec![],
            online: true,
            platform: HostPlatform::Unix,
            connect: HostConnect::LocalPty {
                program: "wsl.exe".into(),
                args: nekoterm_core::shell::wsl_args("Ubuntu"),
            },
        };
        let old = Bookmark::new(
            "Ubuntu",
            Session::Local(LocalSession {
                shell: Some("wsl.exe".into()),
                args: vec!["-d".into(), "Ubuntu".into()],
                ..Default::default()
            }),
        );
        assert!(saved_match(&row, &saved_bookmarks(&[old])).is_some());
    }

    /// Review fix 1: a tag a server put on an instance never becomes the bookmark's own marker.
    #[test]
    fn a_hostile_ec2_tag_cannot_name_another_instance() {
        let mut row = ec2_row("i-0abc1234567890def", "203.0.113.5");
        row.tags = vec![
            "ec2:i-0fff1234567890def".into(),
            "EC2:i-0eee1234567890def".into(),
            "platform:windows".into(),
            "Env=prod".into(),
        ];
        let bm = bookmark_for_host(&row).expect("bm");
        let ec2: Vec<&String> = bm
            .tags
            .iter()
            .filter(|t| t.to_ascii_lowercase().starts_with("ec2:"))
            .collect();
        assert_eq!(ec2, ["ec2:i-0abc1234567890def"]);
        assert!(!bm.tags.iter().any(|t| t == WINDOWS_TAG));
        assert!(bm.tags.contains(&"Env=prod".to_string()));
        let other = ec2_row("i-0fff1234567890def", "198.51.100.1");
        assert!(saved_match(&other, &saved_bookmarks(&[bm])).is_none());
    }

    /// Review fix 2: Update address refuses when the bookmark changed after the row was read.
    #[test]
    fn update_address_refuses_a_bookmark_edited_since_the_row_was_read() {
        let bm = bookmark_for_host(&ec2_row("i-0abc1234567890def", "203.0.113.5")).expect("bm");
        let now = ec2_row("i-0abc1234567890def", "198.51.100.9");
        let up = address_update(&now, &saved_bookmarks(std::slice::from_ref(&bm))).expect("offer");
        assert_eq!(up.was, "203.0.113.5");
        let ok = check_address_update(&bm, &up).expect("unchanged");
        assert!(matches!(ok.session, Session::Ssh(ref s) if s.host == "198.51.100.9"));
        // The user pointed it somewhere else meanwhile.
        let mut edited = bm.clone();
        if let Session::Ssh(s) = &mut edited.session {
            s.host = "bastion.example".into();
        }
        assert!(check_address_update(&edited, &up).is_err());
        // The instance tag was removed.
        let mut untagged = bm.clone();
        untagged.tags.retain(|t| !t.starts_with("ec2:"));
        assert!(check_address_update(&untagged, &up).is_err());
        // The tag now names another instance.
        let mut swapped = bm.clone();
        swapped.tags = vec!["ec2:i-0fff1234567890def".into()];
        assert!(check_address_update(&swapped, &up).is_err());
    }

    /// Review fix 3: a bookmark saved from a Windows SSM row opens as PowerShell.
    #[test]
    fn a_bookmark_from_a_windows_ssm_row_opens_as_powershell() {
        let mut row = sample_hosts()[2].clone();
        row.platform = HostPlatform::Windows;
        row.tags = vec!["platform:windows".into(), "ssm".into()];
        let bm = bookmark_for_host(&row).expect("bm");
        assert_eq!(bm.tags.iter().filter(|t| *t == WINDOWS_TAG).count(), 1);
        assert_eq!(
            bookmark_shell_kind(&bm),
            Some(nekoterm_core::shell::ShellKind::PowerShell)
        );
        let unix = bookmark_for_host(&sample_hosts()[2]).expect("bm");
        assert_eq!(bookmark_shell_kind(&unix), None);
        // The tag alone changes nothing for a bookmark that is not an SSM command.
        let mut other = bm.clone();
        other.session = Session::Local(LocalSession {
            shell: Some("bash".into()),
            ..Default::default()
        });
        assert_eq!(bookmark_shell_kind(&other), None);
    }

    /// Review fix 6: the WSL program is recognised by file name, in any case and path.
    #[test]
    fn a_wsl_bookmark_with_a_full_path_or_other_case_still_matches() {
        let row = DiscoveredHost {
            source: HostSource::LocalVm,
            id: "wsl:Ubuntu".into(),
            name: "Ubuntu".into(),
            address: "wsl".into(),
            detail: String::new(),
            tags: vec![],
            online: true,
            platform: HostPlatform::Unix,
            connect: HostConnect::LocalPty {
                program: "wsl.exe".into(),
                args: nekoterm_core::shell::wsl_args("Ubuntu"),
            },
        };
        for program in [r"C:\Windows\System32\WSL.EXE", "WSL.exe"] {
            let bm = Bookmark::new(
                "Ubuntu",
                Session::Local(LocalSession {
                    shell: Some(program.into()),
                    args: vec!["-d".into(), "Ubuntu".into()],
                    ..Default::default()
                }),
            );
            assert!(
                saved_match(&row, &saved_bookmarks(&[bm])).is_some(),
                "{program}"
            );
        }
    }

    #[test]
    fn aws_source_lines_name_the_context_on_success_and_on_error() {
        use nekoterm_core::host_discovery::aws::AwsContext;
        let ctx = AwsContext {
            profile: Some("team-a".into()),
            region: Some("eu-west-1".into()),
        };
        assert_eq!(
            source_line(HostSource::AwsEc2, &SourceStatus::Ok, 2, false, Some(&ctx)),
            "AWS EC2: 2 hosts (profile team-a, region eu-west-1)"
        );
        // The error is about this context, so the line must say which one.
        assert_eq!(
            source_line(
                HostSource::AwsSsm,
                &SourceStatus::Error("AccessDenied".into()),
                0,
                false,
                Some(&ctx)
            ),
            "AWS SSM: AccessDenied (profile team-a, region eu-west-1)"
        );
        // Not resolved (bad setting or variable): nothing to name. Other sources never.
        assert_eq!(
            source_line(
                HostSource::AwsSsm,
                &SourceStatus::Error("bad".into()),
                0,
                false,
                None
            ),
            "AWS SSM: bad"
        );
        assert_eq!(
            source_line(
                HostSource::Tailscale,
                &SourceStatus::Error("down".into()),
                0,
                false,
                Some(&ctx)
            ),
            "Tailscale: down"
        );
    }

    #[test]
    fn source_lines_name_what_was_cut_and_what_failed() {
        assert_eq!(
            source_line(HostSource::Tailscale, &SourceStatus::Ok, 512, true, None),
            "Tailscale: 512 hosts (first 512 shown)"
        );
        assert_eq!(
            source_line(HostSource::Tailscale, &SourceStatus::Ok, 3, false, None),
            "Tailscale: 3 hosts"
        );
        assert_eq!(
            source_line(
                HostSource::LocalVm,
                &SourceStatus::Partial("WSL: timed out".into()),
                2,
                false,
                None
            ),
            "Local VMs: 2 hosts; not listed: WSL: timed out"
        );
    }

    #[test]
    fn the_listing_age_never_says_now_once_it_is_older() {
        use std::time::Duration;
        assert_eq!(listing_age_text(Duration::from_secs(2)), "Listed just now");
        assert_eq!(listing_age_text(Duration::from_secs(30)), "Listed 30 s ago");
        assert_eq!(
            listing_age_text(Duration::from_secs(300)),
            "Listed 5 min ago"
        );
        assert_eq!(
            listing_age_text(Duration::from_secs(7300)),
            "Listed 2 h ago"
        );
    }

    #[test]
    fn a_listing_made_before_the_store_was_ready_is_stale_once_settings_load() {
        let defaults = DiscoveryConfig::default();
        let loaded = DiscoveryConfig {
            aws_ec2: true,
            aws_profile: Some("team-a".into()),
            ..DiscoveryConfig::default()
        };
        assert!(listing_is_stale(None, &defaults));
        assert!(listing_is_stale(Some(&defaults), &loaded));
        assert!(!listing_is_stale(Some(&loaded), &loaded));
    }

    /// A value already stored (loaded, not typed) that the listing refuses is not "not saved".
    #[test]
    fn a_stored_invalid_aws_value_is_described_as_stored() {
        let why = aws_stored_problem("two words", "AWS profile").expect("refused");
        assert!(
            why.starts_with("This stored AWS profile is refused by the listing and connect"),
            "{why}"
        );
        assert_eq!(aws_stored_problem("me:x", "AWS profile"), None);
    }

    /// Audit 3 M-10: Settings stores the names the listing and connect accept, and a refused
    /// value is not stored.
    #[test]
    fn settings_stores_the_aws_names_the_core_accepts_and_not_the_others() {
        for ok in ["me@corp:admin", "sso/prod-admin", &"a".repeat(100)] {
            let mut s = AppSettings::default();
            set_aws_text_key(&mut s, KEY_AWS_PROFILE, ok);
            assert_eq!(aws_profile(&s), ok, "the value the check accepts is stored");
        }
        let mut s = AppSettings::default();
        set_aws_text_key(&mut s, KEY_AWS_PROFILE, "two words");
        assert_eq!(aws_profile(&s), "", "a refused value is not stored");
    }

    #[test]
    fn aws_context_label_names_the_profile_and_region_used() {
        use nekoterm_core::host_discovery::aws::AwsContext;
        assert_eq!(
            aws_context_label(&AwsContext {
                profile: Some("team-a".into()),
                region: Some("eu-west-1".into()),
            }),
            "profile team-a, region eu-west-1"
        );
        assert_eq!(
            aws_context_label(&AwsContext::default()),
            "default profile, region from the AWS config"
        );
    }

    #[test]
    fn config_from_settings_reads_defaults_and_overrides() {
        let mut s = AppSettings::default();
        let def = config_from_settings(&s);
        assert!(def.tailscale);
        assert!(def.local_vms);
        assert!(!def.aws_ec2);
        assert!(!def.aws_ssm);
        assert!(def.aws_profile.is_none());
        assert!(def.aws_region.is_none());

        set_bool_key(&mut s, KEY_TAILSCALE, true, false);
        set_bool_key(&mut s, KEY_AWS_EC2, false, true);
        set_aws_text_key(&mut s, KEY_AWS_PROFILE, "prod-ops");
        set_aws_text_key(&mut s, KEY_AWS_REGION, "us-west-2");
        let cfg = config_from_settings(&s);
        assert!(!cfg.tailscale);
        assert!(cfg.aws_ec2);
        assert_eq!(cfg.aws_profile.as_deref(), Some("prod-ops"));
        assert_eq!(cfg.aws_region.as_deref(), Some("us-west-2"));
    }
}

#[cfg(all(test, not(windows)))]
mod ui_tests {
    use super::*;
    use crate::ui::modal::backdrop;
    use gpui::{Bounds, Pixels, TestAppContext, VisualTestContext, point, size};

    struct Host {
        dialog: Entity<HostDiscoveryDialog>,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .relative()
                .child(backdrop(self.dialog.clone(), 0))
        }
    }

    fn inside(inner: &Bounds<Pixels>, outer: &Bounds<Pixels>) -> bool {
        let s = px(0.6);
        inner.left() >= outer.left() - s
            && inner.right() <= outer.right() + s
            && inner.top() >= outer.top() - s
            && inner.bottom() <= outer.bottom() + s
    }

    #[gpui::test]
    fn connect_twice_emits_only_once_and_stale_refresh_is_discarded(cx: &mut TestAppContext) {
        let (dialog, cx): (_, &mut VisualTestContext) =
            cx.add_window_view(HostDiscoveryDialog::new);
        let connects = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let closes = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let c_c = connects.clone();
        let cl_c = closes.clone();
        cx.update(|_, app| {
            app.subscribe(&dialog, move |_d, req: &AppRequest, _cx| match req {
                AppRequest::ConnectQuick(_) => c_c.set(c_c.get() + 1),
                AppRequest::CloseDialog => cl_c.set(cl_c.get() + 1),
                _ => {}
            })
            .detach();
        });

        let host = DiscoveredHost {
            source: HostSource::Tailscale,
            id: "ts:1".into(),
            name: "box".into(),
            address: "100.64.0.5".into(),
            detail: "linux".into(),
            tags: vec![],
            online: true,
            platform: HostPlatform::Unix,
            connect: HostConnect::Ssh {
                host: "100.64.0.5".into(),
                port: 22,
                user: None,
            },
        };
        dialog.update(cx, |d, cx| {
            let stale_gen = d.refresh_gen.wrapping_sub(1);
            d.snapshot = None;
            d.apply_snapshot(
                stale_gen,
                DiscoverySnapshot {
                    statuses: vec![],
                    hosts: vec![host.clone()],
                    cut: vec![],
                    aws: None,
                },
                cx,
            );
            assert!(d.snapshot.is_none(), "stale generation must be discarded");

            d.connect_host(&host, cx);
            d.connect_host(&host, cx);
        });
        cx.run_until_parked();
        assert_eq!(connects.get(), 1);
        assert_eq!(closes.get(), 1);
    }

    #[gpui::test]
    fn a_shown_listing_keeps_one_age_redraw_loop(cx: &mut TestAppContext) {
        let (dialog, cx): (_, &mut VisualTestContext) =
            cx.add_window_view(HostDiscoveryDialog::new);
        dialog.update(cx, |d, cx| {
            let g = d.refresh_gen;
            d.apply_snapshot(
                g,
                DiscoverySnapshot {
                    statuses: vec![],
                    hosts: vec![],
                    cut: vec![],
                    aws: None,
                },
                cx,
            );
            assert!(d.age_tick.is_some(), "a shown listing redraws its age line");
            let first = d.age_tick.is_some();
            let g = d.refresh_gen;
            d.apply_snapshot(
                g,
                DiscoverySnapshot {
                    statuses: vec![],
                    hosts: vec![],
                    cut: vec![],
                    aws: None,
                },
                cx,
            );
            assert!(first && d.age_tick.is_some());
        });
    }

    #[gpui::test]
    fn saved_marks_take_the_newest_bookmark_load_only(cx: &mut TestAppContext) {
        let (dialog, cx): (_, &mut VisualTestContext) =
            cx.add_window_view(HostDiscoveryDialog::new);
        let bm = |port: u16| {
            Bookmark::new(
                "box",
                Session::Ssh(SshSession {
                    host: "100.64.0.5".into(),
                    port,
                    ..Default::default()
                }),
            )
        };
        dialog.update(cx, |d, cx| {
            d.reload_saved(cx);
            let stale = d.saved_gen.wrapping_sub(1);
            let current = d.saved_gen;
            d.apply_saved(current, &[bm(22)], cx);
            assert_eq!(d.saved.len(), 1);
            // An older load finishing late must not bring back what it saw.
            d.apply_saved(stale, &[], cx);
            assert_eq!(d.saved.len(), 1, "stale bookmark load must be discarded");
            d.apply_saved(current, &[bm(2222)], cx);
            assert!(matches!(
                d.saved[0].target,
                SavedTarget::Ssh { port: 2222, .. }
            ));
        });
    }

    #[gpui::test]
    fn save_and_settings_emit_open_before_close_when_close_unsubscribes(cx: &mut TestAppContext) {
        let host = DiscoveredHost {
            source: HostSource::Tailscale,
            id: "ts:1".into(),
            name: "box".into(),
            address: "100.64.0.5".into(),
            detail: "linux".into(),
            tags: vec![],
            online: true,
            platform: HostPlatform::Unix,
            connect: HostConnect::Ssh {
                host: "100.64.0.5".into(),
                port: 22,
                user: None,
            },
        };

        // Case 1: save_as_bookmark delivers Open(Editor) BEFORE CloseDialog drops the subscription.
        {
            let (dialog, vcx): (_, &mut VisualTestContext) =
                cx.add_window_view(HostDiscoveryDialog::new);
            let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::<&'static str>::new()));
            let sub_slot: std::rc::Rc<std::cell::RefCell<Option<Subscription>>> =
                std::rc::Rc::new(std::cell::RefCell::new(None));
            let ev_c = events.clone();
            let sub_c = sub_slot.clone();
            vcx.update(|_, app| {
                let sub = app.subscribe(&dialog, move |_d, req: &AppRequest, _cx| match req {
                    AppRequest::Open(DialogKind::Editor(_)) => {
                        ev_c.borrow_mut().push("open_editor");
                    }
                    AppRequest::CloseDialog => {
                        ev_c.borrow_mut().push("close");
                        // Mirror Root::remove_modal dropping the modal's subscription immediately.
                        let _ = sub_c.borrow_mut().take();
                    }
                    _ => {}
                });
                *sub_slot.borrow_mut() = Some(sub);
            });
            dialog.update(vcx, |d, cx| d.save_as_bookmark(&host, cx));
            vcx.run_until_parked();
            assert_eq!(*events.borrow(), vec!["open_editor", "close"]);
        }

        // Case 2: open_discovery_settings delivers Open(Settings) BEFORE CloseDialog unsubscribes.
        {
            let (dialog, vcx): (_, &mut VisualTestContext) =
                cx.add_window_view(HostDiscoveryDialog::new);
            let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::<&'static str>::new()));
            let sub_slot: std::rc::Rc<std::cell::RefCell<Option<Subscription>>> =
                std::rc::Rc::new(std::cell::RefCell::new(None));
            let ev_c = events.clone();
            let sub_c = sub_slot.clone();
            vcx.update(|_, app| {
                let sub = app.subscribe(&dialog, move |_d, req: &AppRequest, _cx| match req {
                    AppRequest::Open(DialogKind::Settings(SettingsSection::Connections)) => {
                        ev_c.borrow_mut().push("open_settings");
                    }
                    AppRequest::CloseDialog => {
                        ev_c.borrow_mut().push("close");
                        let _ = sub_c.borrow_mut().take();
                    }
                    _ => {}
                });
                *sub_slot.borrow_mut() = Some(sub);
            });
            dialog.update(vcx, |d, cx| d.open_discovery_settings(cx));
            vcx.run_until_parked();
            assert_eq!(*events.borrow(), vec!["open_settings", "close"]);
        }
    }

    #[gpui::test]
    fn invalid_local_connect_toasts_without_closing_or_locking_in_flight(cx: &mut TestAppContext) {
        let (dialog, cx): (_, &mut VisualTestContext) =
            cx.add_window_view(HostDiscoveryDialog::new);
        let toasts = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let opens = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let closes = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let t_c = toasts.clone();
        let o_c = opens.clone();
        let cl_c = closes.clone();
        cx.update(|_, app| {
            app.subscribe(&dialog, move |_d, req: &AppRequest, _cx| match req {
                AppRequest::Toast(crate::ui::toast::ToastLevel::Error, _) => t_c.set(t_c.get() + 1),
                AppRequest::OpenDiscoveredLocal { .. } => o_c.set(o_c.get() + 1),
                AppRequest::CloseDialog => cl_c.set(cl_c.get() + 1),
                _ => {}
            })
            .detach();
        });

        let bad_local = DiscoveredHost {
            source: HostSource::LocalVm,
            id: "bad".into(),
            name: "bad".into(),
            address: "x".into(),
            detail: String::new(),
            tags: vec![],
            online: true,
            platform: HostPlatform::Unix,
            connect: HostConnect::LocalPty {
                program: "sh".into(),
                args: vec!["-c".into(), "id".into()],
            },
        };
        let good_local = DiscoveredHost {
            source: HostSource::LocalVm,
            id: "wsl:Ubuntu".into(),
            name: "Ubuntu".into(),
            address: "wsl".into(),
            detail: "WSL 2".into(),
            tags: vec![],
            online: true,
            platform: HostPlatform::Unix,
            connect: HostConnect::LocalPty {
                program: "wsl.exe".into(),
                args: nekoterm_core::shell::wsl_args("Ubuntu"),
            },
        };
        dialog.update(cx, |d, cx| {
            d.connect_host(&bad_local, cx);
            assert!(
                !d.in_flight.is_running(),
                "invalid local spec must not arm in_flight"
            );
            d.connect_host(&good_local, cx);
        });
        cx.run_until_parked();
        assert_eq!(toasts.get(), 1);
        assert_eq!(opens.get(), 1);
        assert_eq!(closes.get(), 1);
    }

    /// Audit 4 E6: Connect on a moved EC2 row asks first; Esc dismisses the question before it
    /// closes the dialog; "Update and connect" opens the bookmark only when the write worked.
    #[gpui::test]
    fn the_moved_address_question_is_asked_dismissed_and_answered(cx: &mut TestAppContext) {
        let (dialog, cx): (_, &mut VisualTestContext) =
            cx.add_window_view(HostDiscoveryDialog::new);
        let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::<&'static str>::new()));
        let ev = events.clone();
        cx.update(|_, app| {
            app.subscribe(&dialog, move |_d, req: &AppRequest, _cx| match req {
                AppRequest::Run(crate::actions::Action::OpenBookmark { .. }) => {
                    ev.borrow_mut().push("open")
                }
                AppRequest::CloseDialog => ev.borrow_mut().push("close"),
                AppRequest::Toast(..) => ev.borrow_mut().push("toast"),
                _ => {}
            })
            .detach();
        });
        let row = |ip: &str| DiscoveredHost {
            source: HostSource::AwsEc2,
            id: "ec2:i-0abc1234567890def".into(),
            name: "api".into(),
            address: ip.into(),
            detail: String::new(),
            tags: vec![],
            online: true,
            platform: HostPlatform::Unix,
            connect: HostConnect::Ssh {
                host: ip.into(),
                port: 22,
                user: None,
            },
        };
        let bm = bookmark_for_host(&row("203.0.113.5")).expect("bm");
        let now = row("198.51.100.9");
        dialog.update(cx, |d, cx| {
            // A listing in flight must not overwrite the synthetic state.
            d.refresh_gen = d.refresh_gen.wrapping_add(1);
            d.saved_gen = d.saved_gen.wrapping_add(1);
            d.loading = false;
            d.saved = saved_bookmarks(std::slice::from_ref(&bm));
            d.snapshot = Some(DiscoverySnapshot {
                statuses: vec![],
                hosts: vec![now.clone()],
                cut: vec![],
                aws: None,
            });
            d.connect_host(&now, cx);
            assert!(d.moved_ask.is_some(), "Connect must ask");
            assert!(!d.in_flight.is_running());
        });
        cx.run_until_parked();
        assert!(
            events.borrow().is_empty(),
            "asking opens and closes nothing"
        );

        // Esc: the question goes first, the dialog closes on the second press.
        dialog.update(cx, |d, cx| d.cancel_pressed(cx));
        assert!(!dialog.read_with(cx, |d, _| d.moved_ask.is_some()));
        assert!(events.borrow().is_empty());
        dialog.update(cx, |d, cx| d.cancel_pressed(cx));
        cx.run_until_parked();
        assert_eq!(*events.borrow(), vec!["close"]);
        events.borrow_mut().clear();

        // A failed "Update and connect" keeps the question and opens nothing.
        let ask = address_update(&now, &saved_bookmarks(std::slice::from_ref(&bm))).expect("ask");
        dialog.update(cx, |d, cx| {
            assert!(d.in_flight.begin());
            d.finish_update(ask.clone(), true, Some(Err("nope".into())), cx);
            assert!(d.moved_ask.is_some(), "the question stays after a failure");
        });
        cx.run_until_parked();
        assert_eq!(*events.borrow(), vec!["toast"]);
        events.borrow_mut().clear();

        // A successful one opens the bookmark and closes the dialog.
        dialog.update(cx, |d, cx| {
            assert!(d.in_flight.begin());
            d.finish_update(ask.clone(), true, Some(Ok(AddressWritten::default())), cx);
        });
        cx.run_until_parked();
        assert_eq!(*events.borrow(), vec!["toast", "open", "close"]);
    }

    #[gpui::test]
    fn host_discovery_dialog_fits_640x480(cx: &mut TestAppContext) {
        let (host, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            let dialog = cx.new(|cx| {
                let mut d = HostDiscoveryDialog::new(window, cx);
                // Advance refresh_gen so the live background discovery started by `new()` is
                // discarded when it finishes and cannot overwrite our synthetic test snapshot.
                d.refresh_gen = d.refresh_gen.wrapping_add(1);
                d.loading = false;
                d.snapshot = Some(DiscoverySnapshot {
                    statuses: vec![
                        (HostSource::Tailscale, SourceStatus::Ok),
                        (HostSource::AwsEc2, SourceStatus::Disabled),
                        (HostSource::AwsSsm, SourceStatus::Disabled),
                        (HostSource::LocalVm, SourceStatus::Ok),
                    ],
                    hosts: (0..10)
                        .map(|i| DiscoveredHost {
                            source: HostSource::Tailscale,
                            id: format!("ts:{i}"),
                            name: format!("node-{i}"),
                            address: format!("100.64.0.{i}"),
                            detail: "linux".into(),
                            tags: vec!["tag:dev".into()],
                            online: i % 2 == 0,
                            platform: HostPlatform::Unix,
                            connect: HostConnect::Ssh {
                                host: format!("100.64.0.{i}"),
                                port: 22,
                                user: None,
                            },
                        })
                        .collect(),
                    cut: vec![],
                    aws: None,
                });
                d
            });
            Host { dialog }
        });
        cx.simulate_resize(size(px(640.0), px(480.0)));
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        let dialog = host.read_with(cx, |h, _| h.dialog.clone());
        let host_count = dialog.read_with(cx, |d, _| d.snapshot.as_ref().map(|s| s.hosts.len()));
        assert_eq!(
            host_count,
            Some(10),
            "synthetic snapshot must not be overwritten by the initial background refresh"
        );
        let window_bounds = Bounds::new(point(px(0.0), px(0.0)), size(px(640.0), px(480.0)));
        let frame = cx.debug_bounds("modal-frame").expect("modal-frame drawn");
        let body = cx.debug_bounds("modal-body").expect("modal-body drawn");
        let footer = cx.debug_bounds("modal-footer").expect("modal-footer drawn");
        assert!(inside(&frame, &window_bounds));
        assert!(inside(&body, &frame));
        assert!(inside(&footer, &frame));
        assert!(footer.size.height > px(20.0));
    }
}
