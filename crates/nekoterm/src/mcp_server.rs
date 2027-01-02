//! Headless stdio MCP server backed by [`nekoterm_store::Store`] and the optional live IPC bridge
//! to a running NekoTerm window.
//!
//! Security posture:
//! * Offline metadata tools (`list_bookmarks`, `search_bookmarks`, `list_profiles`,
//!   `list_quick_commands`) expose strictly non-secret metadata and NEVER touch the password vault,
//!   OS keychain, private key paths, proxy commands, or bookmark `extra`/`overrides`.
//! * When the user enables the machine-local Live MCP bridge (`ui.mcp_bridge_mode = "read"`),
//!   connects over the authenticated local bridge (`nekoterm_ipc::mcp_bridge`) to expose
//!   `list_panes`, `read_pane_output`, and `read_last_command` on non-Private tabs.
//! * Gracefully falls back to offline metadata whenever no GUI window is running or the bridge is
//!   disabled/disconnected, emitting `notifications/tools/list_changed` cleanly via a single
//!   serialized stdout writer only after MCP `initialize` has succeeded and never during teardown.
//! * Logs diagnostics only to `stderr`; `stdout` is strictly line-delimited JSON-RPC 2.0.

use nekoterm_store::model::SshTransport;
use std::collections::HashMap;
use std::io::{self, BufReader, BufWriter};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::Duration;

use nekoterm_core::mcp::{
    McpBookmark, McpBridgeMode, McpBridgeStatus, McpDataSource, McpDiscoveredHost,
    McpDiscoveredHosts, McpFleetDiff, McpLastCommand, McpLiveProvider, McpOpenSessionResult,
    McpPaneOutput, McpPaneSummary, McpProfile, McpQuickCommand, McpResource, McpResourceContent,
    McpSendToPaneResult, McpServer, McpSftpDeleteResult, McpSftpEntry, McpSftpList, McpSftpRead,
    McpSftpWriteResult, McpSshExecResult, McpToolError, McpTunnel,
    resources_list_changed_notification, tools_list_changed_notification,
    write_notification_if_initialized,
};
use nekoterm_ipc::mcp_bridge::{
    BridgeClient, BridgeClientError, BridgeErrorCode, BridgeMode, BridgePush, BridgeRequest,
    BridgeResponse, BridgeStatus, DiscoveredHostSummary, DiscoveredHostsResult, FleetDiffResult,
    LastCommandResult, McpResourceInfo, OpenSessionResult, PaneOutputResult, PaneSummary,
    ResourceReadResult, SendToPaneResult, SftpDeleteResult, SftpEntrySummary, SftpListResult,
    SftpReadResult, SftpWriteResult, SshExecResult, TunnelSummary,
};
use nekoterm_store::{Bookmark, Session, Store};

const BRIDGE_STATUS_TIMEOUT: Duration = Duration::from_secs(2);
const BRIDGE_CALL_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const BRIDGE_IO_CALL_TIMEOUT: Duration = Duration::from_secs(19);
pub(crate) const BRIDGE_ACT_CALL_TIMEOUT: Duration = Duration::from_secs(380);
const BRIDGE_RECONNECT_INTERVAL: Duration = Duration::from_secs(2);

pub struct StoreDataSource {
    store: Store,
}

fn group_map_for_store(store: &Store) -> HashMap<String, String> {
    store
        .list_groups()
        .unwrap_or_default()
        .into_iter()
        .map(|g| (g.id, g.name))
        .collect()
}

fn scrub_bookmark_for_mcp(b: &Bookmark, groups: &HashMap<String, String>) -> McpBookmark {
    let port = match &b.session {
        Session::Ssh(s) => Some(s.port),
        Session::Telnet(t) => Some(t.port),
        Session::Rdp(r) => Some(r.port),
        Session::Vnc(v) => Some(v.port),
        Session::Local(_) | Session::Serial(_) | Session::Unknown(_) => None,
    };
    let group = b.group_id.as_ref().and_then(|id| groups.get(id).cloned());
    McpBookmark {
        id: b.id.clone(),
        title: b.title.clone(),
        protocol: b.session.kind_str(),
        host: b.session.host().to_string(),
        port,
        user: b.session.username().to_string(),
        group,
        tags: b.tags.clone(),
        transport: match &b.session {
            // A transport of a newer version is not named: its text is not ours to pass on.
            Session::Ssh(s) => match s.transport {
                SshTransport::Mosh | SshTransport::EternalTerminal => {
                    Some(s.transport.tag().to_string())
                }
                SshTransport::Ssh | SshTransport::Unknown(_) => None,
            },
            _ => None,
        },
    }
}

/// Strictly non-secret bookmark metadata listing shared between `nekoterm --mcp` and in-process
/// AI panel built-in tools. Blocking SQLite read: call off the UI thread.
pub(crate) fn list_bookmarks_scrubbed(store: &Store) -> Result<Vec<McpBookmark>, String> {
    let groups = group_map_for_store(store);
    let list = store.list_bookmarks().map_err(|e| e.to_string())?;
    Ok(list
        .iter()
        .map(|b| scrub_bookmark_for_mcp(b, &groups))
        .collect())
}

/// Strictly non-secret bookmark metadata search shared between `nekoterm --mcp` and in-process
/// AI panel built-in tools. Blocking SQLite read: call off the UI thread.
pub(crate) fn search_bookmarks_scrubbed(
    store: &Store,
    query: &str,
) -> Result<Vec<McpBookmark>, String> {
    let groups = group_map_for_store(store);
    let q = query.trim().to_lowercase();
    let list = store.list_bookmarks().map_err(|e| e.to_string())?;
    Ok(list
        .iter()
        .filter(|b| {
            if q.is_empty() {
                return true;
            }
            let group_name = b
                .group_id
                .as_ref()
                .and_then(|id| groups.get(id))
                .map(String::as_str)
                .unwrap_or("");
            b.title.to_lowercase().contains(&q)
                || b.session.host().to_lowercase().contains(&q)
                || b.session.username().to_lowercase().contains(&q)
                || b.session.kind_str().to_lowercase().contains(&q)
                || group_name.to_lowercase().contains(&q)
                || b.tags.iter().any(|t| t.to_lowercase().contains(&q))
        })
        .map(|b| scrub_bookmark_for_mcp(b, &groups))
        .collect())
}

impl StoreDataSource {
    pub fn new(store: Store) -> Self {
        Self { store }
    }
}

impl McpDataSource for StoreDataSource {
    fn list_bookmarks(&self) -> Result<Vec<McpBookmark>, String> {
        list_bookmarks_scrubbed(&self.store)
    }

    fn search_bookmarks(&self, query: &str) -> Result<Vec<McpBookmark>, String> {
        search_bookmarks_scrubbed(&self.store, query)
    }

    fn list_profiles(&self) -> Result<Vec<McpProfile>, String> {
        let list = self.store.list_profiles().map_err(|e| e.to_string())?;
        Ok(list
            .into_iter()
            .map(|p| McpProfile {
                id: p.id,
                name: p.name,
                theme_id: p
                    .values
                    .get("theme_id")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                font_family: p
                    .values
                    .get("font_family")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                font_size: p
                    .values
                    .get("font_size")
                    .and_then(|v| v.as_f64())
                    .map(|n| n as f32),
            })
            .collect())
    }

    fn list_quick_commands(&self) -> Result<Vec<McpQuickCommand>, String> {
        let list = self
            .store
            .list_quick_commands()
            .map_err(|e| e.to_string())?;
        Ok(list
            .into_iter()
            .map(|q| McpQuickCommand {
                id: q.id,
                name: q.name,
                description: q.description,
                press_enter: q.enter,
            })
            .collect())
    }

    fn disabled_tools(&self) -> Vec<String> {
        self.store
            .settings()
            .map(|s| crate::mcp_bridge::bridge_disabled_tools(&s))
            .unwrap_or_default()
    }
}

// ---------------------------------------------------------------------------
// Live IPC Bridge Provider
// ---------------------------------------------------------------------------

fn map_mode(mode: BridgeMode) -> McpBridgeMode {
    match mode {
        BridgeMode::Off => McpBridgeMode::Off,
        BridgeMode::Read => McpBridgeMode::Read,
        BridgeMode::Act => McpBridgeMode::Act,
    }
}

fn map_status(st: BridgeStatus) -> McpBridgeStatus {
    McpBridgeStatus {
        live_connected: st.live_connected,
        mode: map_mode(st.mode),
        capabilities: st.capabilities,
        sftp_read: st.sftp_read,
        ops_meta: st.ops_meta,
        resources: st.resources,
        block_prod_act: st.block_prod_act,
        send_to_pane: st.send_to_pane,
        sftp_write: st.sftp_write,
        disabled_tools: st.disabled_tools,
    }
}

fn map_open_session(r: OpenSessionResult) -> McpOpenSessionResult {
    McpOpenSessionResult {
        pane_id: r.pane_id,
        bookmark_id: r.bookmark_id,
        title: r.title,
        protocol: r.protocol,
        status: r.status,
    }
}

fn map_ssh_exec(r: SshExecResult) -> McpSshExecResult {
    McpSshExecResult {
        exit_code: r.exit_code,
        signal: r.signal,
        stdout: r.stdout,
        stderr: r.stderr,
        stdout_truncated: r.stdout_truncated,
        stderr_truncated: r.stderr_truncated,
        timed_out: r.timed_out,
        duration_ms: r.duration_ms,
    }
}

fn map_send_to_pane(r: SendToPaneResult) -> McpSendToPaneResult {
    McpSendToPaneResult {
        pane_id: r.pane_id,
        bytes_sent: r.bytes_sent,
        pressed_enter: r.pressed_enter,
    }
}

fn map_sftp_write(r: SftpWriteResult) -> McpSftpWriteResult {
    McpSftpWriteResult {
        path: r.path,
        bytes_written: r.bytes_written,
        overwritten: r.overwritten,
    }
}

fn map_sftp_delete(r: SftpDeleteResult) -> McpSftpDeleteResult {
    McpSftpDeleteResult {
        path: r.path,
        deleted: r.deleted,
    }
}

fn map_sftp_entry(e: SftpEntrySummary) -> McpSftpEntry {
    McpSftpEntry {
        name: e.name,
        file_type: e.file_type,
        size: e.size,
        mtime: e.mtime,
        permissions: e.permissions,
    }
}

fn map_sftp_list(r: SftpListResult) -> McpSftpList {
    McpSftpList {
        path: r.path,
        entries: r.entries.into_iter().map(map_sftp_entry).collect(),
        truncated: r.truncated,
    }
}

fn map_sftp_read(r: SftpReadResult) -> McpSftpRead {
    McpSftpRead {
        path: r.path,
        text: r.text,
        is_binary: r.is_binary,
        truncated: r.truncated,
        total_size: r.total_size,
    }
}

fn map_discovered_host(h: DiscoveredHostSummary) -> McpDiscoveredHost {
    McpDiscoveredHost {
        source: h.source,
        name: h.name,
        address: h.address,
        port: h.port,
        user: h.user,
        online: h.online,
        tags: h.tags,
        kind: h.kind,
    }
}

fn map_discovered_hosts(r: DiscoveredHostsResult) -> McpDiscoveredHosts {
    McpDiscoveredHosts {
        hosts: r.hosts.into_iter().map(map_discovered_host).collect(),
        warnings: r.warnings,
    }
}

fn map_tunnel(t: TunnelSummary) -> McpTunnel {
    McpTunnel {
        pane_id: t.pane_id,
        bookmark_id: t.bookmark_id,
        host: t.host,
        kind: t.kind,
        bind_host: t.bind_host,
        bind_port: t.bind_port,
        dest_host: t.dest_host,
        dest_port: t.dest_port,
        active_connections: t.active_connections,
        state: t.state,
    }
}

fn map_fleet_diff(f: FleetDiffResult) -> McpFleetDiff {
    McpFleetDiff {
        active: f.active,
        summary: f.summary,
    }
}

fn map_resource(r: McpResourceInfo) -> McpResource {
    McpResource {
        uri: r.uri,
        name: r.name,
        description: r.description,
        mime_type: r.mime_type,
    }
}

fn map_resource_content(r: ResourceReadResult) -> McpResourceContent {
    McpResourceContent {
        uri: r.uri,
        mime_type: r.mime_type,
        text: r.text,
    }
}

/// Which MCP list notifications should be emitted after a live bridge capability transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ListChange {
    pub tools: bool,
    pub resources: bool,
}

impl ListChange {
    pub fn any(self) -> bool {
        self.tools || self.resources
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct LiveCaps {
    mode: McpBridgeMode,
    sftp_read: bool,
    ops_meta: bool,
    resources: bool,
    send_to_pane: bool,
    sftp_write: bool,
    disabled_tools: Vec<String>,
}

impl LiveCaps {
    fn from_parts(
        mode: McpBridgeMode,
        sftp_read: bool,
        ops_meta: bool,
        resources: bool,
        send_to_pane: bool,
        sftp_write: bool,
        disabled_tools: Vec<String>,
    ) -> Self {
        if mode == McpBridgeMode::Off {
            Self {
                disabled_tools,
                ..Self::default()
            }
        } else {
            let act = mode == McpBridgeMode::Act;
            Self {
                mode,
                sftp_read,
                ops_meta,
                resources,
                send_to_pane: act && send_to_pane,
                sftp_write: act && sftp_write,
                disabled_tools,
            }
        }
    }

    fn from_status(st: &McpBridgeStatus) -> Self {
        if !st.live_connected {
            Self {
                disabled_tools: st.disabled_tools.clone(),
                ..Self::default()
            }
        } else {
            Self::from_parts(
                st.mode,
                st.sftp_read,
                st.ops_meta,
                st.resources,
                st.send_to_pane,
                st.sftp_write,
                st.disabled_tools.clone(),
            )
        }
    }

    fn diff(&self, next: &Self) -> ListChange {
        let tools = (
            self.mode,
            self.sftp_read,
            self.ops_meta,
            self.send_to_pane,
            self.sftp_write,
        ) != (
            next.mode,
            next.sftp_read,
            next.ops_meta,
            next.send_to_pane,
            next.sftp_write,
        ) || self.disabled_tools != next.disabled_tools;
        let resources = self.resources != next.resources;
        ListChange { tools, resources }
    }
}

fn map_pane(p: PaneSummary) -> McpPaneSummary {
    McpPaneSummary {
        pane_id: p.pane_id,
        window_number: p.window_number,
        tab_title: p.tab_title,
        protocol: p.protocol,
        bookmark_id: p.bookmark_id,
        host: p.host,
        user: p.user,
        env_label: p.env_label,
        observe_mode: p.observe_mode,
        cwd: p.cwd,
        last_exit_code: p.last_exit_code,
        connected: p.connected,
    }
}

fn map_output(o: PaneOutputResult) -> McpPaneOutput {
    McpPaneOutput {
        pane_id: o.pane_id,
        text: o.text,
        truncated: o.truncated,
        lines_returned: o.lines_returned,
    }
}

fn map_last_cmd(c: LastCommandResult) -> McpLastCommand {
    McpLastCommand {
        pane_id: c.pane_id,
        has_mark: c.has_mark,
        exit_code: c.exit_code,
        text: c.text,
        truncated: c.truncated,
    }
}

struct LiveConnState {
    conn_gen: u64,
    client: Option<Arc<BridgeClient>>,
    caps: LiveCaps,
    pending_push_rx: Option<(u64, mpsc::Receiver<BridgePush>)>,
    stopped: bool,
}

struct LiveBridgeInner {
    data_dir: PathBuf,
    reconnect_interval: Duration,
    state: Mutex<LiveConnState>,
    wake: Condvar,
    on_list_changed: Arc<dyn Fn(ListChange) + Send + Sync>,
}

impl LiveBridgeInner {
    /// Ensure a live bridge connection exists, returning `(conn_gen, client, fresh_status)`.
    ///
    /// When a brand-new connection is established, `fresh_status` carries the `BridgeStatus`
    /// already fetched during connect so callers like `bridge_status()` avoid a duplicate RPC.
    fn try_connect(
        &self,
        notify_on_connect: bool,
    ) -> Option<(u64, Arc<BridgeClient>, Option<McpBridgeStatus>)> {
        {
            let guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.stopped {
                return None;
            }
            if let Some(c) = &guard.client
                && c.is_connected()
            {
                return Some((guard.conn_gen, c.clone(), None));
            }
        }

        let Ok((client, push_rx)) = BridgeClient::connect(&self.data_dir) else {
            return None;
        };
        let status = match client.call(BridgeRequest::GetStatus, BRIDGE_STATUS_TIMEOUT) {
            Ok(BridgeResponse::Status(st)) => map_status(st),
            _ => return None,
        };
        let client = Arc::new(client);

        let (result, change_to_notify) = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.stopped {
                (None, ListChange::default())
            } else if let Some(existing) = &guard.client
                && existing.is_connected()
            {
                // Another thread already installed a live connection while we were connecting;
                // keep the active one instead of clobbering it.
                (
                    Some((guard.conn_gen, existing.clone(), None)),
                    ListChange::default(),
                )
            } else {
                let prev_caps = guard.caps.clone();
                let next_caps = LiveCaps::from_status(&status);
                guard.conn_gen += 1;
                let conn_gen = guard.conn_gen;
                guard.client = Some(client.clone());
                guard.caps = next_caps.clone();
                guard.pending_push_rx = Some((conn_gen, push_rx));
                self.wake.notify_all();
                let change = if notify_on_connect {
                    prev_caps.diff(&next_caps)
                } else {
                    ListChange::default()
                };
                (Some((conn_gen, client, Some(status))), change)
            }
        };
        if change_to_notify.any() {
            (self.on_list_changed)(change_to_notify);
        }
        result
    }

    /// Update cached live capabilities for `expected_gen` and emit `on_list_changed` whenever the
    /// effective tool or resource lists changed (outside the lock, suppressed once stopped).
    fn apply_caps(&self, expected_gen: u64, next_caps: LiveCaps) {
        let change = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.stopped || guard.conn_gen != expected_gen {
                return;
            }
            let diff = guard.caps.diff(&next_caps);
            guard.caps = next_caps;
            diff
        };
        if change.any() {
            (self.on_list_changed)(change);
        }
    }

    /// Clear the active connection ONLY if it still belongs to `expected_gen`.
    fn clear_connection(&self, expected_gen: u64, notify: bool) {
        let change_to_notify = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.conn_gen != expected_gen {
                return;
            }
            let was_stopped = guard.stopped;
            let default_caps = LiveCaps::default();
            let change = guard.caps.diff(&default_caps);
            guard.client = None;
            guard.caps = default_caps;
            guard.pending_push_rx = None;
            if notify && !was_stopped {
                change
            } else {
                ListChange::default()
            }
        };
        if change_to_notify.any() {
            (self.on_list_changed)(change_to_notify);
        }
    }

    fn call_bridge(
        &self,
        req: BridgeRequest,
        timeout: Duration,
    ) -> Result<BridgeResponse, McpToolError> {
        let Some((conn_gen, client, _)) = self.try_connect(true) else {
            return Err(McpToolError::new(
                "not_connected",
                "Live MCP bridge is not connected to a running NekoTerm window.",
            ));
        };
        match client.call(req, timeout) {
            Ok(resp) => Ok(resp),
            Err(BridgeClientError::Disconnected) => {
                self.clear_connection(conn_gen, true);
                Err(McpToolError::new(
                    "not_connected",
                    "Live MCP bridge disconnected from the NekoTerm window.",
                ))
            }
            Err(BridgeClientError::Timeout) => {
                // Drop the timed-out connection slot so a wedged server handler cannot stall
                // subsequent fast `GetStatus` calls; the next request or watcher reconnects cleanly.
                self.clear_connection(conn_gen, true);
                Err(McpToolError::new(
                    "internal_error",
                    "Timed out waiting for the NekoTerm window.",
                ))
            }
            Err(BridgeClientError::Oversized) => Err(McpToolError::new(
                "invalid_params",
                "Request exceeded maximum bridge frame size.",
            )),
            Err(BridgeClientError::Io(why)) => {
                self.clear_connection(conn_gen, true);
                Err(McpToolError::new("not_connected", why))
            }
        }
    }
}

/// Live workspace bridge client backing [`McpServer`] in `nekoterm --mcp`.
pub struct LiveBridgeProvider {
    inner: Arc<LiveBridgeInner>,
    watcher: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl LiveBridgeProvider {
    pub fn start(
        data_dir: PathBuf,
        on_list_changed: Arc<dyn Fn(ListChange) + Send + Sync>,
    ) -> Self {
        Self::start_with_interval(data_dir, BRIDGE_RECONNECT_INTERVAL, on_list_changed)
    }

    fn start_with_interval(
        data_dir: PathBuf,
        reconnect_interval: Duration,
        on_list_changed: Arc<dyn Fn(ListChange) + Send + Sync>,
    ) -> Self {
        let inner = Arc::new(LiveBridgeInner {
            data_dir,
            reconnect_interval,
            state: Mutex::new(LiveConnState {
                conn_gen: 0,
                client: None,
                caps: LiveCaps::default(),
                pending_push_rx: None,
                stopped: false,
            }),
            wake: Condvar::new(),
            on_list_changed,
        });
        // Attempt an initial connection before serving requests so the first `tools/list`
        // immediately reflects a running GUI bridge without emitting a pre-initialize notification.
        let _ = inner.try_connect(false);

        let watch_inner = inner.clone();
        let watcher = std::thread::Builder::new()
            .name("mcp-bridge-watch".into())
            .spawn(move || watch_loop(watch_inner))
            .ok();

        Self {
            inner,
            watcher: Mutex::new(watcher),
        }
    }
}

impl Drop for LiveBridgeProvider {
    fn drop(&mut self) {
        {
            let mut guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.stopped = true;
            guard.caps = LiveCaps::default();
            guard.client = None;
            guard.pending_push_rx = None;
            self.inner.wake.notify_all();
        }
        if let Some(handle) = self
            .watcher
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = handle.join();
        }
    }
}

fn watch_loop(inner: Arc<LiveBridgeInner>) {
    let mut active_rx: Option<(u64, mpsc::Receiver<BridgePush>)> = None;
    loop {
        if active_rx.is_none() {
            let mut guard = inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.stopped {
                return;
            }
            if let Some(rx) = guard.pending_push_rx.take() {
                active_rx = Some(rx);
            } else {
                let (g, _) = inner
                    .wake
                    .wait_timeout(guard, inner.reconnect_interval)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard = g;
                if guard.stopped {
                    return;
                }
                if let Some(rx) = guard.pending_push_rx.take() {
                    active_rx = Some(rx);
                } else {
                    drop(guard);
                    let _ = inner.try_connect(true);
                    let mut g2 = inner
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if g2.stopped {
                        return;
                    }
                    active_rx = g2.pending_push_rx.take();
                }
            }
        }

        if let Some((active_gen, rx)) = active_rx.as_ref() {
            let active_gen = *active_gen;
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(BridgePush::ToolsChanged {
                    mode,
                    sftp_read,
                    ops_meta,
                    resources,
                    send_to_pane,
                    sftp_write,
                    disabled_tools,
                    ..
                }) => {
                    let next = LiveCaps::from_parts(
                        map_mode(mode),
                        sftp_read,
                        ops_meta,
                        resources,
                        send_to_pane,
                        sftp_write,
                        disabled_tools,
                    );
                    inner.apply_caps(active_gen, next);
                }
                Ok(BridgePush::Revoked { .. }) => {
                    active_rx = None;
                    inner.clear_connection(active_gen, true);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let mut guard = inner
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if guard.stopped {
                        return;
                    }
                    if let Some(newer) = guard.pending_push_rx.take() {
                        active_rx = Some(newer);
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    active_rx = None;
                    inner.clear_connection(active_gen, true);
                }
            }
        }
    }
}

impl McpLiveProvider for LiveBridgeProvider {
    fn bridge_status(&self) -> McpBridgeStatus {
        let Some((conn_gen, client, fresh_status)) = self.inner.try_connect(true) else {
            return McpBridgeStatus::offline();
        };
        if let Some(st) = fresh_status {
            return st;
        }
        match client.call(BridgeRequest::GetStatus, BRIDGE_STATUS_TIMEOUT) {
            Ok(BridgeResponse::Status(st)) => {
                let mapped = map_status(st);
                self.inner
                    .apply_caps(conn_gen, LiveCaps::from_status(&mapped));
                mapped
            }
            Ok(BridgeResponse::Error(err)) => {
                if matches!(
                    err.code,
                    BridgeErrorCode::BridgeDisabled | BridgeErrorCode::NotConnected
                ) {
                    self.inner.clear_connection(conn_gen, true);
                } else {
                    self.inner.apply_caps(conn_gen, LiveCaps::default());
                }
                McpBridgeStatus::offline()
            }
            _ => {
                self.inner.clear_connection(conn_gen, true);
                McpBridgeStatus::offline()
            }
        }
    }

    fn list_panes(&self) -> Result<Vec<McpPaneSummary>, McpToolError> {
        match self
            .inner
            .call_bridge(BridgeRequest::ListPanes, BRIDGE_CALL_TIMEOUT)?
        {
            BridgeResponse::Panes { panes } => Ok(panes.into_iter().map(map_pane).collect()),
            BridgeResponse::Error(err) => Err(McpToolError::new(err.code.as_str(), err.message)),
            _ => Err(McpToolError::new(
                "internal_error",
                "Unexpected response from live MCP bridge.",
            )),
        }
    }

    fn read_pane_output(
        &self,
        pane_id: u64,
        max_lines: Option<usize>,
        max_bytes: Option<usize>,
        raw_ansi: bool,
    ) -> Result<McpPaneOutput, McpToolError> {
        match self.inner.call_bridge(
            BridgeRequest::ReadPaneOutput {
                pane_id,
                max_lines,
                max_bytes,
                raw_ansi,
            },
            BRIDGE_CALL_TIMEOUT,
        )? {
            BridgeResponse::PaneOutput(out) => Ok(map_output(out)),
            BridgeResponse::Error(err) => Err(McpToolError::new(err.code.as_str(), err.message)),
            _ => Err(McpToolError::new(
                "internal_error",
                "Unexpected response from live MCP bridge.",
            )),
        }
    }

    fn read_last_command(
        &self,
        pane_id: u64,
        max_bytes: Option<usize>,
        raw_ansi: bool,
    ) -> Result<McpLastCommand, McpToolError> {
        match self.inner.call_bridge(
            BridgeRequest::ReadLastCommand {
                pane_id,
                max_bytes,
                raw_ansi,
            },
            BRIDGE_CALL_TIMEOUT,
        )? {
            BridgeResponse::LastCommand(cmd) => Ok(map_last_cmd(cmd)),
            BridgeResponse::Error(err) => Err(McpToolError::new(err.code.as_str(), err.message)),
            _ => Err(McpToolError::new(
                "internal_error",
                "Unexpected response from live MCP bridge.",
            )),
        }
    }

    fn sftp_list(
        &self,
        pane_id: Option<u64>,
        bookmark_id: Option<&str>,
        path: &str,
        max_entries: Option<usize>,
    ) -> Result<McpSftpList, McpToolError> {
        match self.inner.call_bridge(
            BridgeRequest::SftpList {
                pane_id,
                bookmark_id: bookmark_id.map(str::to_string),
                path: path.to_string(),
                max_entries,
            },
            BRIDGE_IO_CALL_TIMEOUT,
        )? {
            BridgeResponse::SftpList(res) => Ok(map_sftp_list(res)),
            BridgeResponse::Error(err) => Err(McpToolError::new(err.code.as_str(), err.message)),
            _ => Err(McpToolError::new(
                "internal_error",
                "Unexpected response from live MCP bridge.",
            )),
        }
    }

    fn sftp_read_file(
        &self,
        pane_id: Option<u64>,
        bookmark_id: Option<&str>,
        path: &str,
        max_bytes: Option<usize>,
    ) -> Result<McpSftpRead, McpToolError> {
        match self.inner.call_bridge(
            BridgeRequest::SftpReadFile {
                pane_id,
                bookmark_id: bookmark_id.map(str::to_string),
                path: path.to_string(),
                max_bytes,
            },
            BRIDGE_IO_CALL_TIMEOUT,
        )? {
            BridgeResponse::SftpRead(res) => Ok(map_sftp_read(res)),
            BridgeResponse::Error(err) => Err(McpToolError::new(err.code.as_str(), err.message)),
            _ => Err(McpToolError::new(
                "internal_error",
                "Unexpected response from live MCP bridge.",
            )),
        }
    }

    fn list_discovered_hosts(
        &self,
        source: Option<&str>,
    ) -> Result<McpDiscoveredHosts, McpToolError> {
        match self.inner.call_bridge(
            BridgeRequest::ListDiscoveredHosts {
                source: source.map(str::to_string),
            },
            BRIDGE_IO_CALL_TIMEOUT,
        )? {
            BridgeResponse::DiscoveredHosts(res) => Ok(map_discovered_hosts(res)),
            BridgeResponse::Error(err) => Err(McpToolError::new(err.code.as_str(), err.message)),
            _ => Err(McpToolError::new(
                "internal_error",
                "Unexpected response from live MCP bridge.",
            )),
        }
    }

    fn list_tunnels(&self) -> Result<Vec<McpTunnel>, McpToolError> {
        match self
            .inner
            .call_bridge(BridgeRequest::ListTunnels, BRIDGE_CALL_TIMEOUT)?
        {
            BridgeResponse::Tunnels(res) => Ok(res.tunnels.into_iter().map(map_tunnel).collect()),
            BridgeResponse::Error(err) => Err(McpToolError::new(err.code.as_str(), err.message)),
            _ => Err(McpToolError::new(
                "internal_error",
                "Unexpected response from live MCP bridge.",
            )),
        }
    }

    fn get_fleet_diff(&self) -> Result<McpFleetDiff, McpToolError> {
        match self
            .inner
            .call_bridge(BridgeRequest::GetFleetDiff, BRIDGE_CALL_TIMEOUT)?
        {
            BridgeResponse::FleetDiff(res) => Ok(map_fleet_diff(res)),
            BridgeResponse::Error(err) => Err(McpToolError::new(err.code.as_str(), err.message)),
            _ => Err(McpToolError::new(
                "internal_error",
                "Unexpected response from live MCP bridge.",
            )),
        }
    }

    fn list_resources(&self) -> Result<Vec<McpResource>, McpToolError> {
        match self
            .inner
            .call_bridge(BridgeRequest::ListResources, BRIDGE_CALL_TIMEOUT)?
        {
            BridgeResponse::ResourcesList(res) => {
                Ok(res.resources.into_iter().map(map_resource).collect())
            }
            BridgeResponse::Error(err) => Err(McpToolError::new(err.code.as_str(), err.message)),
            _ => Err(McpToolError::new(
                "internal_error",
                "Unexpected response from live MCP bridge.",
            )),
        }
    }

    fn read_resource(&self, uri: &str) -> Result<McpResourceContent, McpToolError> {
        match self.inner.call_bridge(
            BridgeRequest::ReadResource {
                uri: uri.to_string(),
            },
            BRIDGE_CALL_TIMEOUT,
        )? {
            BridgeResponse::ResourceRead(res) => Ok(map_resource_content(res)),
            BridgeResponse::Error(err) => Err(McpToolError::new(err.code.as_str(), err.message)),
            _ => Err(McpToolError::new(
                "internal_error",
                "Unexpected response from live MCP bridge.",
            )),
        }
    }

    fn open_session(
        &self,
        bookmark_id: &str,
        focus: Option<bool>,
    ) -> Result<McpOpenSessionResult, McpToolError> {
        match self.inner.call_bridge(
            BridgeRequest::OpenSession {
                bookmark_id: bookmark_id.to_string(),
                focus,
            },
            BRIDGE_ACT_CALL_TIMEOUT,
        )? {
            BridgeResponse::OpenSession(res) => Ok(map_open_session(res)),
            BridgeResponse::Error(err) => Err(McpToolError::new(err.code.as_str(), err.message)),
            _ => Err(McpToolError::new(
                "internal_error",
                "Unexpected response from live MCP bridge.",
            )),
        }
    }

    fn ssh_exec(
        &self,
        pane_id: Option<u64>,
        bookmark_id: Option<&str>,
        command: &str,
        timeout_secs: Option<u64>,
        max_bytes: Option<usize>,
    ) -> Result<McpSshExecResult, McpToolError> {
        match self.inner.call_bridge(
            BridgeRequest::SshExec {
                pane_id,
                bookmark_id: bookmark_id.map(str::to_string),
                command: command.to_string(),
                timeout_secs,
                max_bytes,
            },
            BRIDGE_ACT_CALL_TIMEOUT,
        )? {
            BridgeResponse::SshExec(res) => Ok(map_ssh_exec(res)),
            BridgeResponse::Error(err) => Err(McpToolError::new(err.code.as_str(), err.message)),
            _ => Err(McpToolError::new(
                "internal_error",
                "Unexpected response from live MCP bridge.",
            )),
        }
    }

    fn send_to_pane(
        &self,
        pane_id: u64,
        text: &str,
        press_enter: bool,
    ) -> Result<McpSendToPaneResult, McpToolError> {
        match self.inner.call_bridge(
            BridgeRequest::SendToPane {
                pane_id,
                text: text.to_string(),
                press_enter,
            },
            BRIDGE_ACT_CALL_TIMEOUT,
        )? {
            BridgeResponse::SendToPane(res) => Ok(map_send_to_pane(res)),
            BridgeResponse::Error(err) => Err(McpToolError::new(err.code.as_str(), err.message)),
            _ => Err(McpToolError::new(
                "internal_error",
                "Unexpected response from live MCP bridge.",
            )),
        }
    }

    fn sftp_write_file(
        &self,
        pane_id: Option<u64>,
        bookmark_id: Option<&str>,
        path: &str,
        content: &str,
        overwrite: bool,
    ) -> Result<McpSftpWriteResult, McpToolError> {
        match self.inner.call_bridge(
            BridgeRequest::SftpWriteFile {
                pane_id,
                bookmark_id: bookmark_id.map(str::to_string),
                path: path.to_string(),
                content: content.to_string(),
                overwrite,
            },
            BRIDGE_ACT_CALL_TIMEOUT,
        )? {
            BridgeResponse::SftpWrite(res) => Ok(map_sftp_write(res)),
            BridgeResponse::Error(err) => Err(McpToolError::new(err.code.as_str(), err.message)),
            _ => Err(McpToolError::new(
                "internal_error",
                "Unexpected response from live MCP bridge.",
            )),
        }
    }

    fn sftp_delete(
        &self,
        pane_id: Option<u64>,
        bookmark_id: Option<&str>,
        path: &str,
    ) -> Result<McpSftpDeleteResult, McpToolError> {
        match self.inner.call_bridge(
            BridgeRequest::SftpDelete {
                pane_id,
                bookmark_id: bookmark_id.map(str::to_string),
                path: path.to_string(),
            },
            BRIDGE_ACT_CALL_TIMEOUT,
        )? {
            BridgeResponse::SftpDelete(res) => Ok(map_sftp_delete(res)),
            BridgeResponse::Error(err) => Err(McpToolError::new(err.code.as_str(), err.message)),
            _ => Err(McpToolError::new(
                "internal_error",
                "Unexpected response from live MCP bridge.",
            )),
        }
    }
}

/// Entry point for `nekoterm --mcp`: opens the store, connects to the live bridge when available,
/// and serves stdio JSON-RPC 2.0.
pub fn run_stdio() -> ExitCode {
    let dir = match nekoterm_store::default_data_dir() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("nekoterm --mcp: could not locate data folder: {e}");
            return ExitCode::FAILURE;
        }
    };
    let store = match Store::open_in_dir(&dir) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("nekoterm --mcp: could not open store: {e}");
            return ExitCode::FAILURE;
        }
    };

    let stdout_writer = Arc::new(Mutex::new(BufWriter::new(io::stdout())));
    let initialized = Arc::new(AtomicBool::new(false));
    let notify_writer = stdout_writer.clone();
    let notify_init = initialized.clone();
    let on_list_changed: Arc<dyn Fn(ListChange) + Send + Sync> = Arc::new(move |change| {
        if change.tools {
            let line = tools_list_changed_notification();
            let _ = write_notification_if_initialized(&notify_writer, &notify_init, &line);
        }
        if change.resources {
            let line = resources_list_changed_notification();
            let _ = write_notification_if_initialized(&notify_writer, &notify_init, &line);
        }
    });

    let live = Arc::new(LiveBridgeProvider::start(dir, on_list_changed));
    let srv =
        McpServer::with_live(StoreDataSource::new(store), live).with_initialized_flag(initialized);
    let stdin = io::stdin();
    if let Err(e) = srv.serve_stdio_with_writer(BufReader::new(stdin.lock()), &stdout_writer) {
        eprintln!("nekoterm --mcp: stdio error: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use nekoterm_ipc::mcp_bridge::{BridgeError, BridgeServer};
    use nekoterm_store::{Bookmark, SecretKey, SecretString, Session};
    use serde_json::Value;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn store_data_source_scrubs_secrets_and_private_key_paths() {
        let store = Store::open_in_memory().unwrap();
        let vault = store
            .vault()
            .with_params(nekoterm_store::crypto::KdfParams::weak_for_tests());
        vault.init("master-pw-1234").unwrap();

        let grp = store.create_group("Ops", None).unwrap();
        let mut bm = Bookmark::ssh("Bastion", "bastion.example.invalid", "ops");
        bm.group_id = Some(grp.id.clone());
        bm.tags = vec!["prod".into()];
        if let Session::Ssh(ref mut ssh) = bm.session {
            ssh.port = 2222;
            ssh.key_path = Some("/home/owner/.ssh/secret_id_ed25519".into());
            ssh.startup_input = Some("echo super-secret-startup".into());
        } else {
            panic!("expected ssh");
        }
        let bm = store.create_bookmark(bm).unwrap();
        store
            .save_secret(
                &vault,
                &SecretKey::password(&bm.id),
                &SecretString::new("hunter2-ssh-pw"),
                None,
            )
            .unwrap();
        // Lock the vault to prove MCP server works with a locked vault and never reads secrets.
        vault.lock();

        let ds = StoreDataSource::new(store);
        let list = ds.list_bookmarks().unwrap();
        assert_eq!(list.len(), 1);
        let item = &list[0];
        assert_eq!(item.title, "Bastion");
        assert_eq!(item.protocol, "ssh");
        assert_eq!(item.host, "bastion.example.invalid");
        assert_eq!(item.port, Some(2222));
        assert_eq!(item.user, "ops");
        assert_eq!(item.group.as_deref(), Some("Ops"));
        assert_eq!(item.tags, vec!["prod".to_string()]);

        let json = serde_json::to_string(&list).unwrap();
        assert!(!json.contains("hunter2-ssh-pw"));
        assert!(!json.contains("secret_id_ed25519"));
        assert!(!json.contains("super-secret-startup"));

        let hits = ds.search_bookmarks("ops").unwrap();
        assert_eq!(hits.len(), 1);
        assert!(ds.search_bookmarks("nonexistent").unwrap().is_empty());
    }

    #[test]
    fn quick_command_text_never_leaves_over_mcp() {
        let store = Store::open_in_memory().unwrap();
        store
            .create_quick_command(&nekoterm_store::QuickCommandInput {
                name: "Deploy".into(),
                text: "echo hunter2-token".into(),
                enter: true,
                description: "Runs the deploy".into(),
                ..Default::default()
            })
            .unwrap();
        let srv = McpServer::new(StoreDataSource::new(store));
        let reply = srv
            .handle_message(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_quick_commands","arguments":{}}}"#,
            )
            .unwrap();
        assert!(!reply.contains("hunter2-token"), "{reply}");
        assert!(reply.contains("Deploy"));
        assert!(reply.contains("Runs the deploy"));
    }

    #[test]
    fn live_bridge_provider_roundtrips_and_falls_back_cleanly_on_disconnect() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let _ = store
            .create_bookmark(Bookmark::ssh("Web", "web.example.invalid", "ops"))
            .unwrap();

        let (bridge, mut rx) = BridgeServer::start(dir.path()).unwrap();
        let dispatcher = std::thread::spawn(move || {
            futures::executor::block_on(async move {
                while let Some(req) = rx.next().await {
                    let resp = match req.request.clone() {
                        BridgeRequest::GetStatus => BridgeResponse::Status(BridgeStatus {
                            live_connected: true,
                            mode: BridgeMode::Read,
                            capabilities: vec!["offline_metadata".into(), "live_read".into()],
                            sftp_read: false,
                            ops_meta: false,
                            resources: false,
                            block_prod_act: false,
                            send_to_pane: false,
                            sftp_write: false,
                            disabled_tools: Vec::new(),
                        }),
                        BridgeRequest::ListPanes => BridgeResponse::Panes {
                            panes: vec![PaneSummary {
                                pane_id: 11,
                                window_number: 1,
                                tab_title: "web".into(),
                                protocol: "ssh".into(),
                                bookmark_id: None,
                                host: Some("web.example.invalid".into()),
                                user: Some("ops".into()),
                                env_label: Some("Production".into()),
                                observe_mode: false,
                                cwd: Some("/srv".into()),
                                last_exit_code: Some(0),
                                connected: true,
                            }],
                        },
                        BridgeRequest::ReadPaneOutput { pane_id: 11, .. } => {
                            BridgeResponse::PaneOutput(PaneOutputResult {
                                pane_id: 11,
                                text: "ready".into(),
                                truncated: false,
                                lines_returned: 1,
                            })
                        }
                        BridgeRequest::ReadPaneOutput { pane_id: 22, .. } => {
                            BridgeResponse::Error(BridgeError::new(
                                BridgeErrorCode::HiddenInput,
                                "Password prompt active.",
                            ))
                        }
                        BridgeRequest::ReadPaneOutput { .. } => BridgeResponse::Error(
                            BridgeError::new(BridgeErrorCode::PaneNotFound, "Pane not found."),
                        ),
                        BridgeRequest::ReadLastCommand { pane_id: 11, .. } => {
                            BridgeResponse::LastCommand(LastCommandResult {
                                pane_id: 11,
                                has_mark: false,
                                exit_code: None,
                                text: String::new(),
                                truncated: false,
                            })
                        }
                        BridgeRequest::ReadLastCommand { .. } => BridgeResponse::Error(
                            BridgeError::new(BridgeErrorCode::PaneNotFound, "Pane not found."),
                        ),
                        _ => BridgeResponse::Error(BridgeError::new(
                            BridgeErrorCode::CapabilityDisabled,
                            "Optional module disabled.",
                        )),
                    };
                    req.respond(resp);
                }
            });
        });

        let (notif_tx, notif_rx) = mpsc::channel::<ListChange>();
        let live = Arc::new(LiveBridgeProvider::start(
            dir.path().to_path_buf(),
            Arc::new(move |change| {
                let _ = notif_tx.send(change);
            }),
        ));
        let srv = McpServer::with_live(StoreDataSource::new(store), live);

        // Live tools are listed (optional modules remain hidden).
        let list: Value = serde_json::from_str(
            &srv.handle_message(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
                .unwrap(),
        )
        .unwrap();
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"list_panes"));
        assert!(names.contains(&"read_pane_output"));
        assert!(names.contains(&"read_last_command"));
        assert!(!names.contains(&"sftp_list"));
        assert!(!names.contains(&"list_tunnels"));

        // list_panes works.
        let panes_resp: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_panes","arguments":{}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(panes_resp["result"]["isError"], false);
        assert!(
            panes_resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("web.example.invalid")
        );

        // Hidden input returns structured isError payload.
        let hidden_resp: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"read_pane_output","arguments":{"pane_id":22}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(hidden_resp["result"]["isError"], true);
        assert!(
            hidden_resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("hidden_input")
        );

        // Shutting down the GUI bridge notifies tools/list_changed and falls back to offline metadata.
        drop(bridge);
        let change = notif_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("disconnect must trigger tools/list_changed");
        assert!(change.tools);
        assert!(!change.resources);

        let offline_list: Value = serde_json::from_str(
            &srv.handle_message(r#"{"jsonrpc":"2.0","id":4,"method":"tools/list"}"#)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(offline_list["result"]["tools"].as_array().unwrap().len(), 5);

        // Offline bookmark queries still succeed after GUI disconnect.
        let bm_resp: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"list_bookmarks","arguments":{}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(bm_resp["result"]["isError"], false);
        assert!(
            bm_resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("web.example.invalid")
        );

        drop(srv);
        let _ = dispatcher.join();
    }

    #[test]
    fn stale_disconnect_for_old_conn_gen_does_not_clobber_active_connection() {
        let dir = tempfile::tempdir().unwrap();
        let (bridge, mut rx) = BridgeServer::start(dir.path()).unwrap();
        let dispatcher = std::thread::spawn(move || {
            futures::executor::block_on(async move {
                while let Some(req) = rx.next().await {
                    req.respond(BridgeResponse::Status(BridgeStatus {
                        live_connected: true,
                        mode: BridgeMode::Read,
                        capabilities: vec!["offline_metadata".into(), "live_read".into()],
                        sftp_read: false,
                        ops_meta: false,
                        resources: false,
                        block_prod_act: false,
                        send_to_pane: false,
                        sftp_write: false,
                        disabled_tools: Vec::new(),
                    }));
                }
            });
        });

        let notif_count = Arc::new(AtomicUsize::new(0));
        let count_cb = notif_count.clone();
        let live = LiveBridgeProvider::start(
            dir.path().to_path_buf(),
            Arc::new(move |_| {
                count_cb.fetch_add(1, Ordering::SeqCst);
            }),
        );

        // Simulate connection #2 already active (`conn_gen == 2`), then a stale clear for #1.
        let active_gen = {
            let mut g = live.inner.state.lock().unwrap();
            assert!(g.client.is_some());
            g.conn_gen += 1;
            g.conn_gen
        };
        assert!(active_gen >= 2);

        live.inner.clear_connection(active_gen - 1, true);
        assert_eq!(
            notif_count.load(Ordering::SeqCst),
            0,
            "stale clear_connection must emit no notification"
        );
        {
            let g = live.inner.state.lock().unwrap();
            assert!(
                g.client.is_some(),
                "active connection #2 must remain intact"
            );
            assert_eq!(g.caps.mode, McpBridgeMode::Read);
        }

        drop(live);
        drop(bridge);
        let _ = dispatcher.join();
    }

    #[test]
    fn dropping_active_live_bridge_provider_emits_zero_notifications() {
        let dir = tempfile::tempdir().unwrap();
        let (bridge, mut rx) = BridgeServer::start(dir.path()).unwrap();
        let dispatcher = std::thread::spawn(move || {
            futures::executor::block_on(async move {
                while let Some(req) = rx.next().await {
                    req.respond(BridgeResponse::Status(BridgeStatus {
                        live_connected: true,
                        mode: BridgeMode::Read,
                        capabilities: vec!["offline_metadata".into(), "live_read".into()],
                        sftp_read: false,
                        ops_meta: false,
                        resources: false,
                        block_prod_act: false,
                        send_to_pane: false,
                        sftp_write: false,
                        disabled_tools: Vec::new(),
                    }));
                }
            });
        });

        let notif_count = Arc::new(AtomicUsize::new(0));
        let count_cb = notif_count.clone();
        let live = LiveBridgeProvider::start(
            dir.path().to_path_buf(),
            Arc::new(move |_| {
                count_cb.fetch_add(1, Ordering::SeqCst);
            }),
        );
        assert!(live.bridge_status().live_connected);

        drop(live);
        assert_eq!(
            notif_count.load(Ordering::SeqCst),
            0,
            "dropping an active LiveBridgeProvider must emit zero notifications"
        );

        drop(bridge);
        let _ = dispatcher.join();
    }

    #[test]
    fn bridge_disabled_status_resets_mode_and_reports_offline() {
        let dir = tempfile::tempdir().unwrap();
        let (bridge, mut rx) = BridgeServer::start(dir.path()).unwrap();
        let disabled = Arc::new(AtomicBool::new(false));
        let disabled_t = disabled.clone();
        let dispatcher = std::thread::spawn(move || {
            futures::executor::block_on(async move {
                while let Some(req) = rx.next().await {
                    if disabled_t.load(Ordering::SeqCst) {
                        req.respond(BridgeResponse::Error(BridgeError::new(
                            BridgeErrorCode::BridgeDisabled,
                            "Live MCP bridge is disabled in Settings.",
                        )));
                    } else {
                        req.respond(BridgeResponse::Status(BridgeStatus {
                            live_connected: true,
                            mode: BridgeMode::Read,
                            capabilities: vec!["offline_metadata".into(), "live_read".into()],
                            sftp_read: false,
                            ops_meta: false,
                            resources: false,
                            block_prod_act: false,
                            send_to_pane: false,
                            sftp_write: false,
                            disabled_tools: Vec::new(),
                        }));
                    }
                }
            });
        });

        let live = LiveBridgeProvider::start(dir.path().to_path_buf(), Arc::new(|_| {}));
        assert_eq!(live.bridge_status().mode, McpBridgeMode::Read);

        disabled.store(true, Ordering::SeqCst);
        let st = live.bridge_status();
        assert!(!st.live_connected);
        assert_eq!(st.mode, McpBridgeMode::Off);
        {
            let g = live.inner.state.lock().unwrap();
            assert_eq!(g.caps.mode, McpBridgeMode::Off);
            assert!(g.client.is_none());
        }

        drop(live);
        drop(bridge);
        let _ = dispatcher.join();
    }

    #[test]
    fn live_bridge_provider_handles_tools_changed_revoked_and_reconnect_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let (notif_tx, notif_rx) = mpsc::channel::<ListChange>();
        let live = LiveBridgeProvider::start_with_interval(
            dir.path().to_path_buf(),
            Duration::from_millis(60),
            Arc::new(move |change| {
                let _ = notif_tx.send(change);
            }),
        );
        // Starts offline when no GUI server is running.
        assert!(!live.bridge_status().live_connected);

        // Start GUI server #1 -> watcher auto-connects and notifies.
        let (srv1, mut rx1) = BridgeServer::start(dir.path()).unwrap();
        let d1 = std::thread::spawn(move || {
            futures::executor::block_on(async move {
                while let Some(req) = rx1.next().await {
                    req.respond(BridgeResponse::Status(BridgeStatus {
                        live_connected: true,
                        mode: BridgeMode::Read,
                        capabilities: vec!["offline_metadata".into(), "live_read".into()],
                        sftp_read: false,
                        ops_meta: false,
                        resources: false,
                        block_prod_act: false,
                        send_to_pane: false,
                        sftp_write: false,
                        disabled_tools: Vec::new(),
                    }));
                }
            });
        });
        assert_eq!(
            notif_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("initial reconnect notifies"),
            ListChange {
                tools: true,
                resources: false
            }
        );
        assert!(live.bridge_status().live_connected);

        // Toggling sftp_read emits tools/list_changed.
        srv1.broadcast(BridgePush::ToolsChanged {
            mode: BridgeMode::Read,
            sftp_read: true,
            ops_meta: false,
            resources: false,
            block_prod_act: false,
            send_to_pane: false,
            sftp_write: false,
            disabled_tools: Vec::new(),
        });
        assert_eq!(
            notif_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("sftp_read toggle notifies tools"),
            ListChange {
                tools: true,
                resources: false
            }
        );

        // Toggling ops_meta emits tools/list_changed.
        srv1.broadcast(BridgePush::ToolsChanged {
            mode: BridgeMode::Read,
            sftp_read: true,
            ops_meta: true,
            resources: false,
            block_prod_act: false,
            send_to_pane: false,
            sftp_write: false,
            disabled_tools: Vec::new(),
        });
        assert_eq!(
            notif_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("ops_meta toggle notifies tools"),
            ListChange {
                tools: true,
                resources: false
            }
        );

        // Toggling resources emits resources/list_changed.
        srv1.broadcast(BridgePush::ToolsChanged {
            mode: BridgeMode::Read,
            sftp_read: true,
            ops_meta: true,
            resources: true,
            block_prod_act: false,
            send_to_pane: false,
            sftp_write: false,
            disabled_tools: Vec::new(),
        });
        assert_eq!(
            notif_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("resources toggle notifies resources"),
            ListChange {
                tools: false,
                resources: true
            }
        );

        // Push ToolsChanged(Off) -> notifies both tools and resources since resources was active.
        srv1.broadcast(BridgePush::ToolsChanged {
            mode: BridgeMode::Off,
            sftp_read: false,
            ops_meta: false,
            resources: false,
            block_prod_act: false,
            send_to_pane: false,
            sftp_write: false,
            disabled_tools: Vec::new(),
        });
        assert_eq!(
            notif_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("ToolsChanged(Off) notifies"),
            ListChange {
                tools: true,
                resources: true
            }
        );

        // Push ToolsChanged(Read) -> updates mode and notifies.
        srv1.broadcast(BridgePush::ToolsChanged {
            mode: BridgeMode::Read,
            sftp_read: false,
            ops_meta: false,
            resources: false,
            block_prod_act: false,
            send_to_pane: false,
            sftp_write: false,
            disabled_tools: Vec::new(),
        });
        assert_eq!(
            notif_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("ToolsChanged(Read) notifies"),
            ListChange {
                tools: true,
                resources: false
            }
        );

        // Push Revoked -> clears connection and notifies.
        srv1.broadcast(BridgePush::Revoked {
            reason: "disabled".into(),
        });
        assert_eq!(
            notif_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("Revoked notifies"),
            ListChange {
                tools: true,
                resources: false
            }
        );
        drop(srv1);
        let _ = d1.join();

        // Start GUI server #2 -> watcher automatically reconnects and notifies.
        let (srv2, mut rx2) = BridgeServer::start(dir.path()).unwrap();
        let d2 = std::thread::spawn(move || {
            futures::executor::block_on(async move {
                while let Some(req) = rx2.next().await {
                    req.respond(BridgeResponse::Status(BridgeStatus {
                        live_connected: true,
                        mode: BridgeMode::Read,
                        capabilities: vec!["offline_metadata".into(), "live_read".into()],
                        sftp_read: false,
                        ops_meta: false,
                        resources: false,
                        block_prod_act: false,
                        send_to_pane: false,
                        sftp_write: false,
                        disabled_tools: Vec::new(),
                    }));
                }
            });
        });
        notif_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("reconnect after GUI restart notifies");
        assert!(live.bridge_status().live_connected);

        drop(live);
        drop(srv2);
        let _ = d2.join();
    }

    #[test]
    fn optional_modules_and_resources_roundtrip_over_authenticated_bridge() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let (bridge, mut rx) = BridgeServer::start(dir.path()).unwrap();

        let dispatcher = std::thread::spawn(move || {
            futures::executor::block_on(async move {
                while let Some(req) = rx.next().await {
                    let resp = match req.request.clone() {
                        BridgeRequest::GetStatus => BridgeResponse::Status(BridgeStatus {
                            live_connected: true,
                            mode: BridgeMode::Read,
                            capabilities: vec![
                                "offline_metadata".into(),
                                "live_read".into(),
                                "sftp_read".into(),
                                "ops_meta".into(),
                                "resources".into(),
                            ],
                            sftp_read: true,
                            ops_meta: true,
                            resources: true,
                            block_prod_act: false,
                            send_to_pane: false,
                            sftp_write: false,
                            disabled_tools: Vec::new(),
                        }),
                        BridgeRequest::SftpList {
                            pane_id: Some(99), ..
                        } => BridgeResponse::Error(BridgeError::new(
                            BridgeErrorCode::PaneNotFound,
                            "Pane not found.",
                        )),
                        BridgeRequest::SftpList {
                            bookmark_id: Some(_),
                            ..
                        } => BridgeResponse::Error(BridgeError::new(
                            BridgeErrorCode::NotConnected,
                            "No active SSH connection for this bookmark.",
                        )),
                        BridgeRequest::SftpList { path, .. } => {
                            BridgeResponse::SftpList(SftpListResult {
                                path,
                                entries: vec![SftpEntrySummary {
                                    name: "hosts".into(),
                                    file_type: "file".into(),
                                    size: Some(42),
                                    mtime: Some(1_700_000_000),
                                    permissions: Some("0644".into()),
                                }],
                                truncated: false,
                            })
                        }
                        BridgeRequest::SftpReadFile { path, .. } => {
                            BridgeResponse::SftpRead(SftpReadResult {
                                path,
                                text: "127.0.0.1 localhost\n".into(),
                                is_binary: false,
                                truncated: false,
                                total_size: Some(20),
                            })
                        }
                        BridgeRequest::ListDiscoveredHosts { .. } => {
                            BridgeResponse::DiscoveredHosts(DiscoveredHostsResult {
                                hosts: vec![DiscoveredHostSummary {
                                    source: "tailscale".into(),
                                    name: "db-01".into(),
                                    address: "100.64.0.9".into(),
                                    port: Some(22),
                                    user: Some("ops".into()),
                                    online: true,
                                    tags: vec!["tag:db".into()],
                                    kind: "ssh".into(),
                                }],
                                warnings: vec![],
                            })
                        }
                        BridgeRequest::ListTunnels => {
                            BridgeResponse::Tunnels(nekoterm_ipc::mcp_bridge::TunnelsResult {
                                tunnels: vec![TunnelSummary {
                                    pane_id: 11,
                                    bookmark_id: Some("bm-1".into()),
                                    host: "db-01.example.invalid".into(),
                                    kind: "local".into(),
                                    bind_host: "127.0.0.1".into(),
                                    bind_port: 15432,
                                    dest_host: Some("127.0.0.1".into()),
                                    dest_port: Some(5432),
                                    active_connections: 2,
                                    state: "active".into(),
                                }],
                            })
                        }
                        BridgeRequest::GetFleetDiff => BridgeResponse::FleetDiff(FleetDiffResult {
                            active: true,
                            summary: serde_json::json!({
                                "rounds_recorded": 1,
                                "latest_round": { "outlier_count": 0 }
                            }),
                        }),
                        BridgeRequest::ListResources => BridgeResponse::ResourcesList(
                            nekoterm_ipc::mcp_bridge::ResourcesListResult {
                                resources: vec![McpResourceInfo {
                                    uri: "nekoterm://bookmarks".into(),
                                    name: "Saved Bookmarks".into(),
                                    description: None,
                                    mime_type: Some("application/json".into()),
                                }],
                            },
                        ),
                        BridgeRequest::ReadResource { uri } => match uri.as_str() {
                            "nekoterm://bookmarks" => {
                                BridgeResponse::ResourceRead(ResourceReadResult {
                                    uri,
                                    mime_type: "application/json".into(),
                                    text: "[]".into(),
                                })
                            }
                            "nekoterm://panes/99/output" => BridgeResponse::Error(
                                BridgeError::new(BridgeErrorCode::PaneNotFound, "Pane not found."),
                            ),
                            "nekoterm://panes/22/output" => {
                                BridgeResponse::Error(BridgeError::new(
                                    BridgeErrorCode::HiddenInput,
                                    "Password prompt active.",
                                ))
                            }
                            _ => BridgeResponse::Error(BridgeError::new(
                                BridgeErrorCode::InvalidParams,
                                "Unknown resource URI.",
                            )),
                        },
                        _ => BridgeResponse::Error(BridgeError::new(
                            BridgeErrorCode::InternalError,
                            "unexpected",
                        )),
                    };
                    req.respond(resp);
                }
            });
        });

        let stdout_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let initialized = Arc::new(AtomicBool::new(false));
        let w_cb = stdout_buf.clone();
        let i_cb = initialized.clone();
        let live = Arc::new(LiveBridgeProvider::start(
            dir.path().to_path_buf(),
            Arc::new(move |change| {
                if change.tools {
                    let _ = write_notification_if_initialized(
                        &w_cb,
                        &i_cb,
                        &tools_list_changed_notification(),
                    );
                }
                if change.resources {
                    let _ = write_notification_if_initialized(
                        &w_cb,
                        &i_cb,
                        &resources_list_changed_notification(),
                    );
                }
            }),
        ));
        let srv = McpServer::with_live(StoreDataSource::new(store), live)
            .with_initialized_flag(initialized);

        // Pre-initialize notification suppression check.
        bridge.broadcast(BridgePush::ToolsChanged {
            mode: BridgeMode::Read,
            sftp_read: true,
            ops_meta: true,
            resources: false,
            block_prod_act: false,
            send_to_pane: false,
            sftp_write: false,
            disabled_tools: Vec::new(),
        });
        std::thread::sleep(Duration::from_millis(120));
        assert!(
            stdout_buf.lock().unwrap().is_empty(),
            "notifications must be suppressed before initialize"
        );

        // Initialize -> now notifications flow.
        let _ = srv.handle_message(r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{}}"#);
        bridge.broadcast(BridgePush::ToolsChanged {
            mode: BridgeMode::Read,
            sftp_read: true,
            ops_meta: true,
            resources: true,
            block_prod_act: false,
            send_to_pane: false,
            sftp_write: false,
            disabled_tools: Vec::new(),
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while stdout_buf.lock().unwrap().is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let emitted = String::from_utf8(stdout_buf.lock().unwrap().clone()).unwrap();
        assert!(
            emitted.contains("notifications/resources/list_changed"),
            "expected resources list_changed notification, got: {emitted}"
        );

        // SFTP list + read + Private refusal + unconnected bookmark refusal.
        let sftp_list: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"sftp_list","arguments":{"pane_id":11,"path":"/etc"}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(sftp_list["result"]["isError"], false);
        assert!(
            sftp_list["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("hosts")
        );

        let sftp_priv: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"sftp_list","arguments":{"pane_id":99,"path":"/etc"}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(sftp_priv["result"]["isError"], true);
        assert!(
            sftp_priv["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("pane_not_found")
        );

        let sftp_unconn: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"sftp_list","arguments":{"bookmark_id":"bm-offline","path":"/etc"}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(sftp_unconn["result"]["isError"], true);
        assert!(
            sftp_unconn["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("not_connected")
        );

        let sftp_read: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"sftp_read_file","arguments":{"pane_id":11,"path":"/etc/hosts"}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(sftp_read["result"]["isError"], false);
        assert!(
            sftp_read["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("127.0.0.1")
        );

        // Live ops metadata tools.
        let hosts: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"list_discovered_hosts","arguments":{}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(hosts["result"]["isError"], false);
        assert!(
            hosts["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("db-01")
        );

        let tunnels: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"list_tunnels","arguments":{}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(tunnels["result"]["isError"], false);
        assert!(
            tunnels["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("15432")
        );

        let fleet: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"get_fleet_diff","arguments":{}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(fleet["result"]["isError"], false);
        assert!(
            fleet["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("rounds_recorded")
        );

        // Resources list & read (including Private -> pane_not_found, hidden_input, malformed URI).
        let res_list: Value = serde_json::from_str(
            &srv.handle_message(r#"{"jsonrpc":"2.0","id":8,"method":"resources/list"}"#)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(res_list["result"]["resources"].as_array().unwrap().len(), 1);

        let res_bm: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":9,"method":"resources/read","params":{"uri":"nekoterm://bookmarks"}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(res_bm["result"]["contents"][0]["text"], "[]");

        let res_priv: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":10,"method":"resources/read","params":{"uri":"nekoterm://panes/99/output"}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(res_priv["error"]["data"]["code"], "pane_not_found");

        let res_hidden: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":11,"method":"resources/read","params":{"uri":"nekoterm://panes/22/output"}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(res_hidden["error"]["data"]["code"], "hidden_input");

        let res_bad: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":12,"method":"resources/read","params":{"uri":"nekoterm://unknown"}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(res_bad["error"]["data"]["code"], "invalid_params");

        drop(srv);
        drop(bridge);
        let _ = dispatcher.join();
    }

    #[test]
    fn bridge_status_disconnect_emits_list_changed_once() {
        let dir = tempfile::tempdir().unwrap();
        let (bridge, mut rx) = BridgeServer::start(dir.path()).unwrap();
        let dispatcher = std::thread::spawn(move || {
            futures::executor::block_on(async move {
                while let Some(req) = rx.next().await {
                    req.respond(BridgeResponse::Status(BridgeStatus {
                        live_connected: true,
                        mode: BridgeMode::Read,
                        capabilities: vec![
                            "offline_metadata".into(),
                            "live_read".into(),
                            "resources".into(),
                        ],
                        sftp_read: false,
                        ops_meta: false,
                        resources: true,
                        block_prod_act: false,
                        send_to_pane: false,
                        sftp_write: false,
                        disabled_tools: Vec::new(),
                    }));
                }
            });
        });

        let (notif_tx, notif_rx) = mpsc::channel::<ListChange>();
        let live = LiveBridgeProvider::start(
            dir.path().to_path_buf(),
            Arc::new(move |change| {
                let _ = notif_tx.send(change);
            }),
        );
        assert!(live.bridge_status().live_connected);

        // Drop the bridge and immediately poll `bridge_status()` before `watch_loop` wakes up:
        // the disconnect notification must be emitted ONCE (not silently swallowed, not duplicated).
        drop(bridge);
        let _ = dispatcher.join();
        let st = live.bridge_status();
        assert!(!st.live_connected);

        let first = notif_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("bridge_status disconnect must emit list_changed");
        assert_eq!(
            first,
            ListChange {
                tools: true,
                resources: true
            }
        );
        assert!(
            notif_rx.recv_timeout(Duration::from_millis(150)).is_err(),
            "disconnect notification must not be duplicated"
        );

        drop(live);
    }

    #[test]
    fn bridge_status_observing_toggle_before_push_emits_list_changed_once() {
        let dir = tempfile::tempdir().unwrap();
        let (bridge, mut rx) = BridgeServer::start(dir.path()).unwrap();
        let sftp_on = Arc::new(AtomicBool::new(false));
        let sftp_t = sftp_on.clone();
        let dispatcher = std::thread::spawn(move || {
            futures::executor::block_on(async move {
                while let Some(req) = rx.next().await {
                    let sftp = sftp_t.load(Ordering::SeqCst);
                    let mut caps = vec!["offline_metadata".into(), "live_read".into()];
                    if sftp {
                        caps.push("sftp_read".into());
                    }
                    req.respond(BridgeResponse::Status(BridgeStatus {
                        live_connected: true,
                        mode: BridgeMode::Read,
                        capabilities: caps,
                        sftp_read: sftp,
                        ops_meta: false,
                        resources: false,
                        block_prod_act: false,
                        send_to_pane: false,
                        sftp_write: false,
                        disabled_tools: Vec::new(),
                    }));
                }
            });
        });

        let (notif_tx, notif_rx) = mpsc::channel::<ListChange>();
        let live = LiveBridgeProvider::start(
            dir.path().to_path_buf(),
            Arc::new(move |change| {
                let _ = notif_tx.send(change);
            }),
        );
        assert!(!live.bridge_status().sftp_read);

        // Toggle sftp_read on server BEFORE broadcasting ToolsChanged; bridge_status() sees it first.
        sftp_on.store(true, Ordering::SeqCst);
        assert!(live.bridge_status().sftp_read);
        assert_eq!(
            notif_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("bridge_status must emit tools/list_changed when capability flips"),
            ListChange {
                tools: true,
                resources: false
            }
        );

        // Now deliver the matching ToolsChanged push -> must NOT emit a duplicate notification.
        bridge.broadcast(BridgePush::ToolsChanged {
            mode: BridgeMode::Read,
            sftp_read: true,
            ops_meta: false,
            resources: false,
            block_prod_act: false,
            send_to_pane: false,
            sftp_write: false,
            disabled_tools: Vec::new(),
        });
        assert!(
            notif_rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "subsequent matching ToolsChanged push must not duplicate notification"
        );

        drop(live);
        drop(bridge);
        let _ = dispatcher.join();
    }

    #[test]
    fn timeout_constants_are_strictly_ordered_and_client_timeout_clears_wedged_connection() {
        assert!(
            crate::mcp_bridge::SFTP_OP_TIMEOUT < nekoterm_ipc::mcp_bridge::SERVER_DISPATCH_TIMEOUT
        );
        assert!(
            crate::mcp_bridge::DISCOVERY_OP_TIMEOUT
                < nekoterm_ipc::mcp_bridge::SERVER_DISPATCH_TIMEOUT
        );
        assert!(nekoterm_ipc::mcp_bridge::SERVER_DISPATCH_TIMEOUT < BRIDGE_IO_CALL_TIMEOUT);

        let dir = tempfile::tempdir().unwrap();
        let (bridge, mut rx) = BridgeServer::start(dir.path()).unwrap();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let dispatcher = std::thread::spawn(move || {
            futures::executor::block_on(async move {
                while let Some(req) = rx.next().await {
                    match req.request {
                        BridgeRequest::GetStatus => {
                            req.respond(BridgeResponse::Status(BridgeStatus {
                                live_connected: true,
                                mode: BridgeMode::Read,
                                capabilities: vec!["offline_metadata".into(), "live_read".into()],
                                sftp_read: false,
                                ops_meta: false,
                                resources: false,
                                block_prod_act: false,
                                send_to_pane: false,
                                sftp_write: false,
                                disabled_tools: Vec::new(),
                            }))
                        }
                        BridgeRequest::ListPanes => {
                            let _ = release_rx.recv_timeout(Duration::from_secs(2));
                            req.respond(BridgeResponse::Panes { panes: vec![] });
                        }
                        _ => req.respond(BridgeResponse::Error(BridgeError::new(
                            BridgeErrorCode::InternalError,
                            "unexpected",
                        ))),
                    }
                }
            });
        });

        let live = LiveBridgeProvider::start(dir.path().to_path_buf(), Arc::new(|_| {}));
        assert!(live.bridge_status().live_connected);

        // Call with a short timeout that expires -> must clear the wedged connection slot.
        let err = live
            .inner
            .call_bridge(BridgeRequest::ListPanes, Duration::from_millis(60))
            .unwrap_err();
        assert_eq!(err.code, "internal_error");
        {
            let g = live.inner.state.lock().unwrap();
            assert!(
                g.client.is_none(),
                "timed-out call_bridge must clear the wedged connection"
            );
        }

        // Release the blocked handler and confirm a fresh GetStatus reconnects cleanly.
        let _ = release_tx.send(());
        assert!(live.bridge_status().live_connected);

        drop(live);
        drop(bridge);
        let _ = dispatcher.join();
    }

    #[test]
    fn act_mode_open_session_and_ssh_exec_roundtrip_and_timeout_ordering() {
        // Timeout ordering invariant:
        // Read: SFTP/discovery (15s) < SERVER_DISPATCH_TIMEOUT (17s) < BRIDGE_IO_CALL_TIMEOUT (19s)
        // Act:  60s approval + 300s exec (360s) < ACT_DISPATCH_TIMEOUT (370s) < BRIDGE_ACT_CALL_TIMEOUT (380s)
        assert!(
            crate::mcp_bridge::SFTP_OP_TIMEOUT < nekoterm_ipc::mcp_bridge::SERVER_DISPATCH_TIMEOUT
        );
        assert!(nekoterm_ipc::mcp_bridge::SERVER_DISPATCH_TIMEOUT < BRIDGE_IO_CALL_TIMEOUT);
        assert!(
            crate::mcp_bridge::APPROVAL_TIMEOUT + nekoterm_core::ssh::MAX_EXEC_TIMEOUT
                < nekoterm_ipc::mcp_bridge::ACT_DISPATCH_TIMEOUT
        );
        assert!(nekoterm_ipc::mcp_bridge::ACT_DISPATCH_TIMEOUT < BRIDGE_ACT_CALL_TIMEOUT);

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let (bridge, mut rx) = BridgeServer::start(dir.path()).unwrap();

        let dispatcher = std::thread::spawn(move || {
            futures::executor::block_on(async move {
                while let Some(req) = rx.next().await {
                    let resp = match req.request.clone() {
                        BridgeRequest::GetStatus => BridgeResponse::Status(BridgeStatus {
                            live_connected: true,
                            mode: BridgeMode::Act,
                            capabilities: vec![
                                "offline_metadata".into(),
                                "live_read".into(),
                                "live_act".into(),
                            ],
                            sftp_read: false,
                            ops_meta: false,
                            resources: false,
                            block_prod_act: true,
                            send_to_pane: false,
                            sftp_write: false,
                            disabled_tools: Vec::new(),
                        }),
                        BridgeRequest::OpenSession { bookmark_id, .. } => {
                            BridgeResponse::OpenSession(OpenSessionResult {
                                pane_id: Some(77),
                                bookmark_id,
                                title: "Staging".into(),
                                protocol: "ssh".into(),
                                status: "connected".into(),
                            })
                        }
                        BridgeRequest::SshExec { command, .. } => {
                            BridgeResponse::SshExec(SshExecResult {
                                exit_code: Some(0),
                                signal: None,
                                stdout: format!("\x1b[32m{command}\x1b[0m\n"),
                                stderr: String::new(),
                                stdout_truncated: false,
                                stderr_truncated: false,
                                timed_out: false,
                                duration_ms: 15,
                            })
                        }
                        _ => BridgeResponse::Error(BridgeError::new(
                            BridgeErrorCode::InternalError,
                            "unexpected",
                        )),
                    };
                    req.respond(resp);
                }
            });
        });

        let (notif_tx, notif_rx) = mpsc::channel::<ListChange>();
        let live = Arc::new(LiveBridgeProvider::start(
            dir.path().to_path_buf(),
            Arc::new(move |change| {
                let _ = notif_tx.send(change);
            }),
        ));
        let srv = McpServer::with_live(StoreDataSource::new(store), live);

        let list: Value = serde_json::from_str(
            &srv.handle_message(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
                .unwrap(),
        )
        .unwrap();
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"open_session"));
        assert!(names.contains(&"ssh_exec"));

        let open_resp: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"open_session","arguments":{"bookmark_id":"bm-1","focus":true}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(open_resp["result"]["isError"], false);
        assert!(
            open_resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("connected")
        );

        let exec_resp: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"ssh_exec","arguments":{"pane_id":77,"command":"uptime"}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(exec_resp["result"]["isError"], false);
        let exec_json: Value =
            serde_json::from_str(exec_resp["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(exec_json["stdout"], "uptime\n");
        assert_eq!(exec_json["exit_code"], 0);

        // Mode drop push (Act -> Read) triggers tools/list_changed.
        bridge.broadcast(BridgePush::ToolsChanged {
            mode: BridgeMode::Read,
            sftp_read: false,
            ops_meta: false,
            resources: false,
            block_prod_act: false,
            send_to_pane: false,
            sftp_write: false,
            disabled_tools: Vec::new(),
        });
        let ch = notif_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("Act -> Read must emit tools/list_changed");
        assert!(ch.tools);

        drop(bridge);
        let _ = dispatcher.join();
    }

    #[test]
    fn live_provider_forwards_send_to_pane_and_sftp_writes_and_notifies_on_toggle() {
        use futures::StreamExt;
        use nekoterm_ipc::mcp_bridge::{BridgeError, BridgeServer};
        use serde_json::Value;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let (bridge, mut rx) = BridgeServer::start(dir.path()).unwrap();

        let dispatcher = std::thread::spawn(move || {
            futures::executor::block_on(async move {
                while let Some(req) = rx.next().await {
                    let resp = match req.request.clone() {
                        BridgeRequest::GetStatus => BridgeResponse::Status(BridgeStatus {
                            live_connected: true,
                            mode: BridgeMode::Act,
                            capabilities: vec![
                                "offline_metadata".into(),
                                "live_read".into(),
                                "live_act".into(),
                                "send_to_pane".into(),
                                "sftp_write".into(),
                            ],
                            sftp_read: false,
                            ops_meta: false,
                            resources: false,
                            block_prod_act: false,
                            send_to_pane: true,
                            sftp_write: true,
                            disabled_tools: Vec::new(),
                        }),
                        BridgeRequest::SendToPane {
                            pane_id,
                            text,
                            press_enter,
                        } => BridgeResponse::SendToPane(SendToPaneResult {
                            pane_id,
                            bytes_sent: text.len() + usize::from(press_enter),
                            pressed_enter: press_enter,
                        }),
                        BridgeRequest::SftpWriteFile {
                            path,
                            content,
                            overwrite,
                            ..
                        } => BridgeResponse::SftpWrite(SftpWriteResult {
                            path,
                            bytes_written: content.len(),
                            overwritten: overwrite,
                        }),
                        BridgeRequest::SftpDelete { path, .. } => {
                            BridgeResponse::SftpDelete(SftpDeleteResult {
                                path,
                                deleted: true,
                            })
                        }
                        _ => BridgeResponse::Error(BridgeError::new(
                            BridgeErrorCode::InternalError,
                            "unexpected",
                        )),
                    };
                    req.respond(resp);
                }
            });
        });

        let (notif_tx, notif_rx) = mpsc::channel::<ListChange>();
        let live = Arc::new(LiveBridgeProvider::start(
            dir.path().to_path_buf(),
            Arc::new(move |change| {
                let _ = notif_tx.send(change);
            }),
        ));
        let srv = McpServer::with_live(StoreDataSource::new(store), live);

        let list: Value = serde_json::from_str(
            &srv.handle_message(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
                .unwrap(),
        )
        .unwrap();
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"send_to_pane"));
        assert!(names.contains(&"sftp_write_file"));
        assert!(names.contains(&"sftp_delete"));

        let send_resp: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"send_to_pane","arguments":{"pane_id":9,"text":"echo ok","press_enter":true}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(send_resp["result"]["isError"], false);

        let write_resp: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"sftp_write_file","arguments":{"pane_id":9,"path":"/tmp/a.txt","content":"abc","overwrite":true}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(write_resp["result"]["isError"], false);

        let del_resp: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"sftp_delete","arguments":{"bookmark_id":"bm-1","path":"/tmp/a.txt"}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(del_resp["result"]["isError"], false);

        // Toggle send_to_pane off -> emits tools/list_changed.
        bridge.broadcast(BridgePush::ToolsChanged {
            mode: BridgeMode::Act,
            sftp_read: false,
            ops_meta: false,
            resources: false,
            block_prod_act: false,
            send_to_pane: false,
            sftp_write: true,
            disabled_tools: Vec::new(),
        });
        let ch1 = notif_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("send_to_pane toggle must emit tools/list_changed");
        assert!(ch1.tools);
        assert!(!ch1.resources);

        // Toggle sftp_write off -> emits tools/list_changed.
        bridge.broadcast(BridgePush::ToolsChanged {
            mode: BridgeMode::Act,
            sftp_read: false,
            ops_meta: false,
            resources: false,
            block_prod_act: false,
            send_to_pane: false,
            sftp_write: false,
            disabled_tools: Vec::new(),
        });
        let ch2 = notif_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("sftp_write toggle must emit tools/list_changed");
        assert!(ch2.tools);
        assert!(!ch2.resources);

        drop(bridge);
        let _ = dispatcher.join();
    }

    /// H2 regression test: offline `StoreDataSource` enforces `ui.mcp_bridge_disabled_tools`
    /// for metadata tools in both `tools/list` and `tools/call`.
    #[test]
    fn offline_store_data_source_enforces_disabled_metadata_tools() {
        let store = nekoterm_store::Store::open_in_memory().expect("store");
        store
            .update_settings(|s| {
                s.extra.insert(
                    crate::mcp_bridge::MCP_BRIDGE_DISABLED_TOOLS_KEY.into(),
                    serde_json::json!(r#"["list_bookmarks","get_bridge_status"]"#),
                );
            })
            .expect("update settings");

        let ds = StoreDataSource::new(store);
        let srv = McpServer::new(ds);
        let list_resp: serde_json::Value = serde_json::from_str(
            &srv.handle_message(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
                .unwrap(),
        )
        .unwrap();
        let names: Vec<&str> = list_resp["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(!names.contains(&"list_bookmarks"));
        assert!(names.contains(&"get_bridge_status"));
        assert!(names.contains(&"search_bookmarks"));

        let call_resp: serde_json::Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_bookmarks","arguments":{}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(call_resp["result"]["isError"], true);
        let txt = call_resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(txt.contains("capability_disabled"), "{txt}");
    }
}

#[cfg(test)]
mod transport_tests {
    use super::*;

    #[test]
    fn a_listing_names_mosh_and_et_and_nothing_else() {
        let mut b = Bookmark::ssh("m", "box", "alice");
        let groups = HashMap::new();
        for (transport, want) in [
            (SshTransport::Ssh, None),
            (SshTransport::Mosh, Some("mosh")),
            (SshTransport::EternalTerminal, Some("et")),
            (SshTransport::Unknown("x y".into()), None),
        ] {
            let Session::Ssh(s) = &mut b.session else {
                unreachable!()
            };
            s.transport = transport;
            let got = scrub_bookmark_for_mcp(&b, &groups);
            assert_eq!(got.transport.as_deref(), want);
            assert_eq!(got.protocol, "ssh");
        }
    }
}
