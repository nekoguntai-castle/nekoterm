//! Authenticated local bidirectional IPC bridge between the running NekoTerm GUI and
//! `nekoterm --mcp`.
//!
//! Architecture:
//! * Platform-specific transport & peer authentication live behind one OS seam (`unix.rs` /
//!   `windows.rs`), mirroring `single_instance`.
//! * Framing is line-delimited JSON bounded to [`MAX_BRIDGE_LINE_BYTES`] (1 MiB) in both
//!   directions.
//! * Connections are persistent and bidirectional: requests are serialized per client connection
//!   (and handled concurrently across multiple clients), while the server can deliver asynchronous
//!   [`BridgePush`] events (`ToolsChanged`, `Revoked`) at any time.

use futures::channel::mpsc as futures_mpsc;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::io::{self, BufRead, BufReader, Write};
use std::net::Shutdown;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as backend;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as backend;

/// Maximum length of a single JSON frame line over the bridge (1 MiB).
pub const MAX_BRIDGE_LINE_BYTES: usize = 1024 * 1024;
/// Wire envelope version.
pub const BRIDGE_PROTOCOL_VERSION: u32 = 1;
/// Maximum simultaneous authenticated clients connected to one NekoTerm instance.
pub const MAX_ACTIVE_CLIENTS: usize = 8;
/// Maximum time a server connection thread waits for the UI thread (or async handler) to answer a
/// single Read request. Strictly between the 15 s SFTP / host-discovery inner timeouts and the 19 s
/// client I/O call timeout so structured errors arrive cleanly before transport timeouts fire.
pub const SERVER_DISPATCH_TIMEOUT: Duration = Duration::from_secs(17);
/// Maximum time a server connection thread waits for a Read + Act request (`open_session` or
/// `ssh_exec`), covering up to 60 s approval wait plus up to 300 s bounded remote execution.
/// Strictly below the 380 s client Act call timeout.
pub const ACT_DISPATCH_TIMEOUT: Duration = Duration::from_secs(370);
/// Poll slice while awaiting a handler reply so client disconnect or server stop trips `cancel`
/// promptly without waiting for the full dispatch timeout.
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// Bounded server-side write timeout so a stalled client that stops reading never blocks
/// broadcasts or shutdown.
const SERVER_WRITE_TIMEOUT: Duration = Duration::from_millis(500);
/// Poll interval for the non-blocking accept loop so shutdown never hangs even if wake() fails.
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Live MCP bridge operating mode (stored in machine-local setting `ui.mcp_bridge_mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BridgeMode {
    #[default]
    Off,
    Read,
    Act,
}

impl BridgeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Read => "read",
            Self::Act => "act",
        }
    }

    pub fn from_setting_str(raw: &str) -> Self {
        match raw.trim() {
            "read" => Self::Read,
            "act" => Self::Act,
            _ => Self::Off,
        }
    }
}

/// Bridge availability and capability summary returned by `get_bridge_status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeStatus {
    pub live_connected: bool,
    pub mode: BridgeMode,
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub sftp_read: bool,
    #[serde(default)]
    pub ops_meta: bool,
    #[serde(default)]
    pub resources: bool,
    #[serde(default)]
    pub block_prod_act: bool,
    #[serde(default)]
    pub send_to_pane: bool,
    #[serde(default)]
    pub sftp_write: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_tools: Vec<String>,
}

/// Machine-readable error codes returned by live bridge tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BridgeErrorCode {
    BridgeDisabled,
    CapabilityDisabled,
    NotConnected,
    PaneNotFound,
    PrivatePane,
    HiddenInput,
    ObserveMode,
    ProdBlocked,
    UserDeclined,
    ApprovalTimedOut,
    QueueFull,
    Revoked,
    InvalidTarget,
    Busy,
    InvalidParams,
    InternalError,
}

impl BridgeErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BridgeDisabled => "bridge_disabled",
            Self::CapabilityDisabled => "capability_disabled",
            Self::NotConnected => "not_connected",
            Self::PaneNotFound => "pane_not_found",
            Self::PrivatePane => "private_pane",
            Self::HiddenInput => "hidden_input",
            Self::ObserveMode => "observe_mode",
            Self::ProdBlocked => "prod_blocked",
            Self::UserDeclined => "user_declined",
            Self::ApprovalTimedOut => "approval_timed_out",
            Self::QueueFull => "queue_full",
            Self::Revoked => "revoked",
            Self::InvalidTarget => "invalid_target",
            Self::Busy => "busy",
            Self::InvalidParams => "invalid_params",
            Self::InternalError => "internal_error",
        }
    }
}

/// Structured tool error returned over the bridge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeError {
    pub code: BridgeErrorCode,
    pub message: String,
}

impl BridgeError {
    pub fn new(code: BridgeErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// Non-Private pane metadata returned by `list_panes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneSummary {
    pub pane_id: u64,
    pub window_number: usize,
    pub tab_title: String,
    pub protocol: String,
    pub bookmark_id: Option<String>,
    pub host: Option<String>,
    pub user: Option<String>,
    pub env_label: Option<String>,
    pub observe_mode: bool,
    pub cwd: Option<String>,
    pub last_exit_code: Option<i32>,
    pub connected: bool,
}

/// Bounded terminal output returned by `read_pane_output`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneOutputResult {
    pub pane_id: u64,
    pub text: String,
    pub truncated: bool,
    pub lines_returned: usize,
}

/// Last finished command output (OSC 133) returned by `read_last_command`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastCommandResult {
    pub pane_id: u64,
    pub has_mark: bool,
    pub exit_code: Option<i32>,
    pub text: String,
    pub truncated: bool,
}

/// One sanitized SFTP directory entry returned by `sftp_list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SftpEntrySummary {
    pub name: String,
    pub file_type: String,
    pub size: Option<u64>,
    pub mtime: Option<u32>,
    pub permissions: Option<String>,
}

/// Bounded SFTP directory listing returned by `sftp_list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SftpListResult {
    pub path: String,
    pub entries: Vec<SftpEntrySummary>,
    pub truncated: bool,
}

/// Bounded in-memory SFTP file preview returned by `sftp_read_file`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SftpReadResult {
    pub path: String,
    pub text: String,
    pub is_binary: bool,
    pub truncated: bool,
    pub total_size: Option<u64>,
}

/// Sanitized non-secret discovered host summary returned by `list_discovered_hosts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredHostSummary {
    pub source: String,
    pub name: String,
    pub address: String,
    pub port: Option<u16>,
    pub user: Option<String>,
    pub online: bool,
    pub tags: Vec<String>,
    pub kind: String,
}

/// Result of `list_discovered_hosts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredHostsResult {
    pub hosts: Vec<DiscoveredHostSummary>,
    pub warnings: Vec<String>,
}

/// Active SSH port forward summary returned by `list_tunnels`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelSummary {
    pub pane_id: u64,
    pub bookmark_id: Option<String>,
    pub host: String,
    pub kind: String,
    pub bind_host: String,
    pub bind_port: u16,
    pub dest_host: Option<String>,
    pub dest_port: Option<u16>,
    pub active_connections: usize,
    pub state: String,
}

/// Result of `list_tunnels`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelsResult {
    pub tunnels: Vec<TunnelSummary>,
}

/// Sanitized Fleet Diff status and latest round summary returned by `get_fleet_diff`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetDiffResult {
    pub active: bool,
    pub summary: serde_json::Value,
}

/// Descriptor for one MCP Resource returned by `list_resources`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpResourceInfo {
    pub uri: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

/// Result of `list_resources`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourcesListResult {
    pub resources: Vec<McpResourceInfo>,
}

/// Result of `read_resource`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceReadResult {
    pub uri: String,
    pub mime_type: String,
    pub text: String,
}

/// Result of `open_session`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenSessionResult {
    pub pane_id: Option<u64>,
    pub bookmark_id: String,
    pub title: String,
    pub protocol: String,
    pub status: String,
}

/// Bounded sanitized result of `ssh_exec`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshExecResult {
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub timed_out: bool,
    pub duration_ms: u64,
}

/// Result of `send_to_pane`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendToPaneResult {
    pub pane_id: u64,
    pub bytes_sent: usize,
    pub pressed_enter: bool,
}

/// Result of `sftp_write_file`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SftpWriteResult {
    pub path: String,
    pub bytes_written: usize,
    pub overwritten: bool,
}

/// Result of `sftp_delete`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SftpDeleteResult {
    pub path: String,
    pub deleted: bool,
}

/// Requests sent from `nekoterm --mcp` to the running NekoTerm GUI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum BridgeRequest {
    GetStatus,
    ListPanes,
    ReadPaneOutput {
        pane_id: u64,
        #[serde(default)]
        max_lines: Option<usize>,
        #[serde(default)]
        max_bytes: Option<usize>,
        #[serde(default)]
        raw_ansi: bool,
    },
    ReadLastCommand {
        pane_id: u64,
        #[serde(default)]
        max_bytes: Option<usize>,
        #[serde(default)]
        raw_ansi: bool,
    },
    SftpList {
        #[serde(default)]
        pane_id: Option<u64>,
        #[serde(default)]
        bookmark_id: Option<String>,
        path: String,
        #[serde(default)]
        max_entries: Option<usize>,
    },
    SftpReadFile {
        #[serde(default)]
        pane_id: Option<u64>,
        #[serde(default)]
        bookmark_id: Option<String>,
        path: String,
        #[serde(default)]
        max_bytes: Option<usize>,
    },
    ListDiscoveredHosts {
        #[serde(default)]
        source: Option<String>,
    },
    ListTunnels,
    GetFleetDiff,
    ListResources,
    ReadResource {
        uri: String,
    },
    OpenSession {
        bookmark_id: String,
        #[serde(default)]
        focus: Option<bool>,
    },
    SshExec {
        #[serde(default)]
        pane_id: Option<u64>,
        #[serde(default)]
        bookmark_id: Option<String>,
        command: String,
        #[serde(default)]
        timeout_secs: Option<u64>,
        #[serde(default)]
        max_bytes: Option<usize>,
    },
    SendToPane {
        pane_id: u64,
        text: String,
        #[serde(default)]
        press_enter: bool,
    },
    SftpWriteFile {
        #[serde(default)]
        pane_id: Option<u64>,
        #[serde(default)]
        bookmark_id: Option<String>,
        path: String,
        content: String,
        #[serde(default)]
        overwrite: bool,
    },
    SftpDelete {
        #[serde(default)]
        pane_id: Option<u64>,
        #[serde(default)]
        bookmark_id: Option<String>,
        path: String,
    },
}

impl BridgeRequest {
    pub fn is_act(&self) -> bool {
        matches!(
            self,
            Self::OpenSession { .. }
                | Self::SshExec { .. }
                | Self::SendToPane { .. }
                | Self::SftpWriteFile { .. }
                | Self::SftpDelete { .. }
        )
    }

    pub fn dispatch_timeout(&self) -> Duration {
        if self.is_act() {
            ACT_DISPATCH_TIMEOUT
        } else {
            SERVER_DISPATCH_TIMEOUT
        }
    }
}

/// Responses sent from the running NekoTerm GUI back to `nekoterm --mcp`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BridgeResponse {
    Status(BridgeStatus),
    Panes { panes: Vec<PaneSummary> },
    PaneOutput(PaneOutputResult),
    LastCommand(LastCommandResult),
    SftpList(SftpListResult),
    SftpRead(SftpReadResult),
    DiscoveredHosts(DiscoveredHostsResult),
    Tunnels(TunnelsResult),
    FleetDiff(FleetDiffResult),
    ResourcesList(ResourcesListResult),
    ResourceRead(ResourceReadResult),
    OpenSession(OpenSessionResult),
    SshExec(SshExecResult),
    SendToPane(SendToPaneResult),
    SftpWrite(SftpWriteResult),
    SftpDelete(SftpDeleteResult),
    Error(BridgeError),
}

/// Asynchronous server-to-client push notifications over the bridge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum BridgePush {
    ToolsChanged {
        mode: BridgeMode,
        #[serde(default)]
        sftp_read: bool,
        #[serde(default)]
        ops_meta: bool,
        #[serde(default)]
        resources: bool,
        #[serde(default)]
        block_prod_act: bool,
        #[serde(default)]
        send_to_pane: bool,
        #[serde(default)]
        sftp_write: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        disabled_tools: Vec<String>,
    },
    Revoked {
        reason: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WireClientMsg {
    v: u32,
    id: u64,
    request: BridgeRequest,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireServerMsg {
    Response { id: u64, response: BridgeResponse },
    Push { push: BridgePush },
}

/// Read one `\n`-delimited UTF-8 line bounded to `max_bytes`.
///
/// Returns `Ok(None)` on clean EOF with zero buffered bytes. Returns `InvalidData` when the line
/// exceeds `max_bytes` or is not valid UTF-8, never allocating unboundedly.
fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let avail = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if avail.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(nl) = avail.iter().position(|&b| b == b'\n') {
            if buf.len().saturating_add(nl) > max_bytes {
                reader.consume(nl + 1);
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "bridge frame exceeded 1 MiB limit",
                ));
            }
            buf.extend_from_slice(&avail[..nl]);
            reader.consume(nl + 1);
            break;
        }
        let len = avail.len();
        if buf.len().saturating_add(len) > max_bytes {
            reader.consume(len);
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "bridge frame exceeded 1 MiB limit",
            ));
        }
        buf.extend_from_slice(avail);
        reader.consume(len);
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    String::from_utf8(buf).map(Some).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "bridge frame is not valid UTF-8",
        )
    })
}

#[cfg_attr(not(windows), allow(dead_code))]
fn hmac_hex(token: &str, domain: &[u8], parts: &[&str]) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    let Ok(mut m) = <Hmac<sha2::Sha256> as KeyInit>::new_from_slice(token.as_bytes()) else {
        return String::new();
    };
    m.update(domain);
    for p in parts {
        m.update(&[0u8]);
        m.update(p.as_bytes());
    }
    m.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Server proof of token knowledge for the Windows mutual HMAC-SHA256 handshake.
#[cfg_attr(not(windows), allow(dead_code))]
fn server_challenge_response(token: &str, client_nonce: &str) -> String {
    hmac_hex(token, b"nekoterm-mcp-bridge-v1-server", &[client_nonce])
}

/// Client proof of token knowledge bound to both nonces for the Windows mutual handshake.
#[cfg_attr(not(windows), allow(dead_code))]
fn client_challenge_response(token: &str, server_nonce: &str, client_nonce: &str) -> String {
    hmac_hex(
        token,
        b"nekoterm-mcp-bridge-v1-client",
        &[server_nonce, client_nonce],
    )
}

#[cfg_attr(not(windows), allow(dead_code))]
fn constant_time_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

// ---------------------------------------------------------------------------
// Server side (running inside the NekoTerm GUI process)
// ---------------------------------------------------------------------------

/// One authenticated request delivered to the GUI dispatcher, paired with a one-shot reply sink
/// and a cooperative cancellation flag that trips automatically if the client disconnects, the
/// server shuts down / drops clients, or the dispatch timeout expires.
pub struct IncomingRequest {
    pub request: BridgeRequest,
    reply: mpsc::SyncSender<BridgeResponse>,
    cancel: Arc<AtomicBool>,
}

impl IncomingRequest {
    /// Construct an in-memory request/response pair (useful for unit and GUI integration tests).
    pub fn new_in_memory(request: BridgeRequest) -> (Self, mpsc::Receiver<BridgeResponse>) {
        let (reply, rx) = mpsc::sync_channel(1);
        (
            Self {
                request,
                reply,
                cancel: Arc::new(AtomicBool::new(false)),
            },
            rx,
        )
    }

    pub fn respond(self, response: BridgeResponse) {
        let _ = self.reply.send(response);
    }

    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        self.cancel.clone()
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }
}

struct ClientSlot {
    writer: Arc<Mutex<backend::Conn>>,
    disconnected: AtomicBool,
    active_cancel: Mutex<Option<Arc<AtomicBool>>>,
}

impl ClientSlot {
    fn set_active_cancel(&self, cancel: Option<Arc<AtomicBool>>) {
        *self
            .active_cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = cancel;
    }

    fn write_msg(&self, msg: &WireServerMsg) -> io::Result<()> {
        let line = serde_json::to_string(msg)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        if line.len() > MAX_BRIDGE_LINE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "outgoing bridge frame exceeded 1 MiB limit",
            ));
        }
        let payload = format!("{line}\n");
        let bytes = payload.as_bytes();
        let deadline = std::time::Instant::now() + SERVER_WRITE_TIMEOUT;
        let mut w = self
            .writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut written = 0;
        while written < bytes.len() {
            match w.write(&bytes[written..]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "bridge socket closed during write",
                    ));
                }
                Ok(n) => written += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if std::time::Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "bridge write timed out",
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(e) => return Err(e),
            }
        }
        w.flush()
    }

    fn shutdown(&self) {
        self.disconnected.store(true, Ordering::SeqCst);
        if let Some(cancel) = self
            .active_cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            cancel.store(true, Ordering::SeqCst);
        }
        let w = self
            .writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = w.shutdown(Shutdown::Both);
    }
}

/// Live IPC bridge listener owned by `AppRuntime`.
///
/// Dropping the server disconnects all active clients, wakes and joins the accept thread, and
/// removes the socket or handoff file.
pub struct BridgeServer {
    stop: Arc<AtomicBool>,
    wake: backend::WakeTarget,
    clients: Arc<Mutex<HashMap<u64, Arc<ClientSlot>>>>,
    accept_thread: Option<std::thread::JoinHandle<()>>,
}

impl BridgeServer {
    pub fn start(
        data_dir: &Path,
    ) -> io::Result<(Self, futures_mpsc::UnboundedReceiver<IncomingRequest>)> {
        let listener = backend::listen(data_dir)?;
        let wake = listener.wake_target();
        let stop = Arc::new(AtomicBool::new(false));
        let clients: Arc<Mutex<HashMap<u64, Arc<ClientSlot>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let (tx, rx) = futures_mpsc::unbounded();

        let stop_t = stop.clone();
        let clients_t = clients.clone();
        let accept_thread = std::thread::Builder::new()
            .name("mcp-bridge-accept".into())
            .spawn(move || accept_loop(listener, stop_t, clients_t, tx))
            .map_err(|e| io::Error::other(format!("cannot start MCP bridge thread: {e}")))?;

        Ok((
            Self {
                stop,
                wake,
                clients,
                accept_thread: Some(accept_thread),
            },
            rx,
        ))
    }

    /// Broadcast an asynchronous push event to all currently connected clients.
    pub fn broadcast(&self, push: BridgePush) {
        let snapshot: Vec<(u64, Arc<ClientSlot>)> = {
            let guard = self
                .clients
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.iter().map(|(&id, c)| (id, c.clone())).collect()
        };
        let msg = WireServerMsg::Push { push };
        let mut dead = Vec::new();
        for (id, slot) in snapshot {
            if slot.write_msg(&msg).is_err() {
                slot.shutdown();
                dead.push(id);
            }
        }
        if !dead.is_empty() {
            let mut guard = self
                .clients
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for id in dead {
                guard.remove(&id);
            }
        }
    }

    /// Immediately disconnect every connected client.
    pub fn disconnect_all(&self) {
        let slots: Vec<Arc<ClientSlot>> = {
            let mut guard = self
                .clients
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.drain().map(|(_, c)| c).collect()
        };
        for slot in slots {
            slot.shutdown();
        }
    }

    /// Number of currently authenticated connected clients.
    pub fn client_count(&self) -> usize {
        self.clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }
}

impl Drop for BridgeServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.disconnect_all();
        let _ = self.wake.wake();
        if let Some(t) = self.accept_thread.take() {
            let _ = t.join();
        }
    }
}

fn accept_loop(
    listener: backend::Listener,
    stop: Arc<AtomicBool>,
    clients: Arc<Mutex<HashMap<u64, Arc<ClientSlot>>>>,
    tx: futures_mpsc::UnboundedSender<IncomingRequest>,
) {
    let greeter = listener.greeter();
    let active = Arc::new(AtomicUsize::new(0));
    let next_client_id = AtomicU64::new(1);

    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let accepted = listener.accept();
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let conn = match accepted {
            Ok(c) => c,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(ACCEPT_POLL_INTERVAL);
                continue;
            }
            Err(_) => {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
        };
        if active.fetch_add(1, Ordering::SeqCst) >= MAX_ACTIVE_CLIENTS {
            active.fetch_sub(1, Ordering::SeqCst);
            let _ = conn.shutdown(Shutdown::Both);
            continue;
        }
        let client_id = next_client_id.fetch_add(1, Ordering::Relaxed);
        let greeter_t = greeter.clone();
        let stop_t = stop.clone();
        let clients_t = clients.clone();
        let tx_t = tx.clone();
        let active_t = active.clone();

        let spawned = std::thread::Builder::new()
            .name(format!("mcp-bridge-c{client_id}"))
            .spawn(move || {
                serve_client(client_id, &greeter_t, conn, &stop_t, &clients_t, &tx_t);
                active_t.fetch_sub(1, Ordering::SeqCst);
            });
        if spawned.is_err() {
            active.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

fn serve_client(
    client_id: u64,
    greeter: &backend::Greeter,
    conn: backend::Conn,
    stop: &AtomicBool,
    clients: &Mutex<HashMap<u64, Arc<ClientSlot>>>,
    tx: &futures_mpsc::UnboundedSender<IncomingRequest>,
) {
    let Ok(conn) = greeter.greet(conn) else {
        return;
    };
    if stop.load(Ordering::SeqCst) {
        let _ = conn.shutdown(Shutdown::Both);
        return;
    }
    let Ok(write_half) = conn.try_clone() else {
        let _ = conn.shutdown(Shutdown::Both);
        return;
    };
    let _ = write_half.set_write_timeout(Some(SERVER_WRITE_TIMEOUT));
    let slot = Arc::new(ClientSlot {
        writer: Arc::new(Mutex::new(write_half)),
        disconnected: AtomicBool::new(false),
        active_cancel: Mutex::new(None),
    });
    {
        let mut guard = clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if stop.load(Ordering::SeqCst) {
            slot.shutdown();
            return;
        }
        guard.insert(client_id, slot.clone());
    }

    let mut reader = BufReader::new(conn);
    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let line = match read_bounded_line(&mut reader, MAX_BRIDGE_LINE_BYTES) {
            Ok(Some(l)) => l,
            Ok(None) => break,
            Err(_) => break,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg = match serde_json::from_str::<WireClientMsg>(trimmed) {
            Ok(m) if m.v == BRIDGE_PROTOCOL_VERSION => m,
            Ok(m) => {
                let err = WireServerMsg::Response {
                    id: m.id,
                    response: BridgeResponse::Error(BridgeError::new(
                        BridgeErrorCode::InvalidParams,
                        "Unsupported bridge protocol version.",
                    )),
                };
                if slot.write_msg(&err).is_err() {
                    break;
                }
                continue;
            }
            Err(_) => break,
        };

        let dispatch_timeout = msg.request.dispatch_timeout();
        let cancel = Arc::new(AtomicBool::new(false));
        slot.set_active_cancel(Some(cancel.clone()));
        if stop.load(Ordering::SeqCst) || slot.disconnected.load(Ordering::SeqCst) {
            cancel.store(true, Ordering::SeqCst);
            slot.set_active_cancel(None);
            break;
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let incoming = IncomingRequest {
            request: msg.request,
            reply: reply_tx,
            cancel: cancel.clone(),
        };
        let mut peer_gone = false;
        let response = if tx.unbounded_send(incoming).is_err() {
            cancel.store(true, Ordering::SeqCst);
            BridgeResponse::Error(BridgeError::new(
                BridgeErrorCode::NotConnected,
                "NekoTerm window is closing.",
            ))
        } else {
            let deadline = std::time::Instant::now() + dispatch_timeout;
            loop {
                let now = std::time::Instant::now();
                let remaining = deadline.saturating_duration_since(now);
                let wait = remaining.min(CANCEL_POLL_INTERVAL);
                match reply_rx.recv_timeout(wait) {
                    Ok(resp) => break resp,
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        cancel.store(true, Ordering::SeqCst);
                        break BridgeResponse::Error(BridgeError::new(
                            BridgeErrorCode::NotConnected,
                            "NekoTerm window closed.",
                        ));
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if stop.load(Ordering::SeqCst)
                            || slot.disconnected.load(Ordering::SeqCst)
                            || backend::peer_closed(reader.get_ref())
                        {
                            cancel.store(true, Ordering::SeqCst);
                            peer_gone = true;
                            break BridgeResponse::Error(BridgeError::new(
                                BridgeErrorCode::Revoked,
                                "Client disconnected.",
                            ));
                        }
                        if std::time::Instant::now() >= deadline {
                            cancel.store(true, Ordering::SeqCst);
                            break BridgeResponse::Error(BridgeError::new(
                                BridgeErrorCode::InternalError,
                                "Timed out waiting for NekoTerm window response.",
                            ));
                        }
                    }
                }
            }
        };
        slot.set_active_cancel(None);
        if peer_gone {
            break;
        }

        let out = WireServerMsg::Response {
            id: msg.id,
            response,
        };
        match slot.write_msg(&out) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                let fallback = WireServerMsg::Response {
                    id: msg.id,
                    response: BridgeResponse::Error(BridgeError::new(
                        BridgeErrorCode::InternalError,
                        "Response exceeded IPC frame size limit.",
                    )),
                };
                if slot.write_msg(&fallback).is_err() {
                    break;
                }
            }
            Err(_) => break,
        }
    }

    {
        let mut guard = clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.remove(&client_id);
    }
    slot.shutdown();
}

// ---------------------------------------------------------------------------
// Client side (running inside `nekoterm --mcp`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeClientError {
    Disconnected,
    Timeout,
    Oversized,
    Io(String),
}

impl fmt::Display for BridgeClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disconnected => write!(f, "MCP live bridge disconnected"),
            Self::Timeout => write!(f, "MCP live bridge request timed out"),
            Self::Oversized => write!(f, "MCP live bridge request exceeded 1 MiB limit"),
            Self::Io(e) => write!(f, "MCP live bridge I/O error: {e}"),
        }
    }
}

impl std::error::Error for BridgeClientError {}

type PendingMap = HashMap<u64, mpsc::SyncSender<BridgeResponse>>;

/// Persistent authenticated client handle to the running NekoTerm GUI bridge.
pub struct BridgeClient {
    writer: Mutex<backend::Conn>,
    pending: Arc<Mutex<PendingMap>>,
    connected: Arc<AtomicBool>,
    next_id: AtomicU64,
    reader_thread: Option<std::thread::JoinHandle<()>>,
}

impl BridgeClient {
    /// Connect and authenticate to the live bridge in `data_dir`.
    ///
    /// Returns the client handle and a channel delivering asynchronous [`BridgePush`] events
    /// (the channel closes when the connection disconnects).
    pub fn connect(data_dir: &Path) -> io::Result<(Self, mpsc::Receiver<BridgePush>)> {
        let conn = backend::connect(data_dir)?;
        let read_half = conn.try_clone()?;
        let pending: Arc<Mutex<PendingMap>> = Arc::new(Mutex::new(HashMap::new()));
        let connected = Arc::new(AtomicBool::new(true));
        let (push_tx, push_rx) = mpsc::channel();

        let pending_t = pending.clone();
        let connected_t = connected.clone();
        let reader_thread = std::thread::Builder::new()
            .name("mcp-bridge-client".into())
            .spawn(move || client_read_loop(read_half, pending_t, connected_t, push_tx))
            .map_err(|e| io::Error::other(format!("cannot start MCP bridge reader: {e}")))?;

        Ok((
            Self {
                writer: Mutex::new(conn),
                pending,
                connected,
                next_id: AtomicU64::new(1),
                reader_thread: Some(reader_thread),
            },
            push_rx,
        ))
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    pub fn call(
        &self,
        request: BridgeRequest,
        timeout: Duration,
    ) -> Result<BridgeResponse, BridgeClientError> {
        if !self.is_connected() {
            return Err(BridgeClientError::Disconnected);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let msg = WireClientMsg {
            v: BRIDGE_PROTOCOL_VERSION,
            id,
            request,
        };
        let line = serde_json::to_string(&msg)
            .map_err(|e| BridgeClientError::Io(format!("serialize: {e}")))?;
        if line.len() > MAX_BRIDGE_LINE_BYTES {
            return Err(BridgeClientError::Oversized);
        }

        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        {
            let mut map = self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !self.is_connected() {
                return Err(BridgeClientError::Disconnected);
            }
            map.insert(id, resp_tx);
        }

        let write_res = {
            let mut w = self
                .writer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            writeln!(w, "{line}").and_then(|()| w.flush())
        };
        if let Err(e) = write_res {
            self.pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&id);
            self.connected.store(false, Ordering::SeqCst);
            return Err(BridgeClientError::Io(e.to_string()));
        }

        match resp_rx.recv_timeout(timeout) {
            Ok(resp) => Ok(resp),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&id);
                Err(BridgeClientError::Timeout)
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(BridgeClientError::Disconnected),
        }
    }
}

impl Drop for BridgeClient {
    fn drop(&mut self) {
        self.connected.store(false, Ordering::SeqCst);
        {
            let w = self
                .writer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let _ = w.shutdown(Shutdown::Both);
        }
        if let Some(t) = self.reader_thread.take() {
            let _ = t.join();
        }
    }
}

fn client_read_loop(
    conn: backend::Conn,
    pending: Arc<Mutex<PendingMap>>,
    connected: Arc<AtomicBool>,
    push_tx: mpsc::Sender<BridgePush>,
) {
    let mut reader = BufReader::new(conn);
    while let Ok(Some(line)) = read_bounded_line(&mut reader, MAX_BRIDGE_LINE_BYTES) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: WireServerMsg = match serde_json::from_str(trimmed) {
            Ok(m) => m,
            Err(_) => break,
        };
        match msg {
            WireServerMsg::Response { id, response } => {
                let waiter = pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&id);
                if let Some(tx) = waiter {
                    let _ = tx.send(response);
                }
            }
            WireServerMsg::Push { push } => {
                let _ = push_tx.send(push);
            }
        }
    }
    connected.store(false, Ordering::SeqCst);
    // Dropping all pending senders wakes every in-flight call() with Disconnected.
    pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
    drop(push_tx);
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use std::io::Cursor;

    #[test]
    fn mutual_hmac_challenges_are_domain_separated_and_constant_time() {
        let s1 = server_challenge_response("secret-token", "nonce-a");
        let s2 = server_challenge_response("secret-token", "nonce-b");
        let c1 = client_challenge_response("secret-token", "srv-1", "nonce-a");
        let c2 = client_challenge_response("secret-token", "srv-2", "nonce-a");
        assert_eq!(s1.len(), 64);
        assert_eq!(c1.len(), 64);
        assert_ne!(s1, s2);
        assert_ne!(c1, c2);
        assert_ne!(s1, c1);
        assert!(!s1.contains("secret-token"));
        assert!(!c1.contains("secret-token"));
        assert!(constant_time_eq(&s1, &s1));
        assert!(!constant_time_eq(&s1, &s2));
        assert!(!constant_time_eq("abc", "abcd"));
    }

    #[test]
    fn bounded_line_reader_rejects_oversized_frame() {
        let mut ok_cur = Cursor::new(b"{\"hello\":1}\nnext\n".as_slice());
        assert_eq!(
            read_bounded_line(&mut ok_cur, 64).unwrap().as_deref(),
            Some("{\"hello\":1}")
        );
        assert_eq!(
            read_bounded_line(&mut ok_cur, 64).unwrap().as_deref(),
            Some("next")
        );
        assert_eq!(read_bounded_line(&mut ok_cur, 64).unwrap(), None);

        let huge = format!("{}\n", "a".repeat(200));
        let mut bad_cur = Cursor::new(huge.as_bytes());
        let err = read_bounded_line(&mut bad_cur, 128).expect_err("must reject oversized line");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn persistent_roundtrip_multiple_requests_and_push_notifications() {
        let dir = tempfile::tempdir().expect("dir");
        let (server, mut rx) = BridgeServer::start(dir.path()).expect("start bridge");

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
                                pane_id: 42,
                                window_number: 1,
                                tab_title: "web-01".into(),
                                protocol: "ssh".into(),
                                bookmark_id: Some("bm-1".into()),
                                host: Some("web-01.example.invalid".into()),
                                user: Some("ops".into()),
                                env_label: Some("Production".into()),
                                observe_mode: true,
                                cwd: Some("/srv/app".into()),
                                last_exit_code: Some(0),
                                connected: true,
                            }],
                        },
                        BridgeRequest::ReadPaneOutput { pane_id, .. } => {
                            BridgeResponse::PaneOutput(PaneOutputResult {
                                pane_id,
                                text: "hello world".into(),
                                truncated: false,
                                lines_returned: 1,
                            })
                        }
                        BridgeRequest::ReadLastCommand { pane_id, .. } => {
                            BridgeResponse::LastCommand(LastCommandResult {
                                pane_id,
                                has_mark: true,
                                exit_code: Some(0),
                                text: "ok".into(),
                                truncated: false,
                            })
                        }
                        BridgeRequest::SftpList { path, .. } => {
                            BridgeResponse::SftpList(SftpListResult {
                                path,
                                entries: vec![SftpEntrySummary {
                                    name: "readme.txt".into(),
                                    file_type: "file".into(),
                                    size: Some(12),
                                    mtime: Some(1_700_000_000),
                                    permissions: Some("0644".into()),
                                }],
                                truncated: false,
                            })
                        }
                        BridgeRequest::SftpReadFile { path, .. } => {
                            BridgeResponse::SftpRead(SftpReadResult {
                                path,
                                text: "hello".into(),
                                is_binary: false,
                                truncated: false,
                                total_size: Some(5),
                            })
                        }
                        BridgeRequest::ListDiscoveredHosts { .. } => {
                            BridgeResponse::DiscoveredHosts(DiscoveredHostsResult {
                                hosts: vec![],
                                warnings: vec![],
                            })
                        }
                        BridgeRequest::ListTunnels => {
                            BridgeResponse::Tunnels(TunnelsResult { tunnels: vec![] })
                        }
                        BridgeRequest::GetFleetDiff => BridgeResponse::FleetDiff(FleetDiffResult {
                            active: false,
                            summary: serde_json::json!({"rounds_recorded": 0}),
                        }),
                        BridgeRequest::ListResources => {
                            BridgeResponse::ResourcesList(ResourcesListResult { resources: vec![] })
                        }
                        BridgeRequest::ReadResource { uri } => {
                            BridgeResponse::ResourceRead(ResourceReadResult {
                                uri,
                                mime_type: "application/json".into(),
                                text: "[]".into(),
                            })
                        }
                        BridgeRequest::OpenSession { bookmark_id, .. } => {
                            BridgeResponse::OpenSession(OpenSessionResult {
                                pane_id: Some(77),
                                bookmark_id,
                                title: "staging".into(),
                                protocol: "ssh".into(),
                                status: "opening".into(),
                            })
                        }
                        BridgeRequest::SshExec { command, .. } => {
                            BridgeResponse::SshExec(SshExecResult {
                                exit_code: Some(0),
                                signal: None,
                                stdout: format!("ran:{command}"),
                                stderr: String::new(),
                                stdout_truncated: false,
                                stderr_truncated: false,
                                timed_out: false,
                                duration_ms: 4,
                            })
                        }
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
                    };
                    req.respond(resp);
                }
            });
        });

        let (client, push_rx) = BridgeClient::connect(dir.path()).expect("connect");
        assert!(client.is_connected());

        // Multiple sequential requests over one persistent connection.
        let r1 = client
            .call(BridgeRequest::GetStatus, Duration::from_secs(3))
            .expect("status");
        assert!(matches!(
            r1,
            BridgeResponse::Status(BridgeStatus {
                live_connected: true,
                mode: BridgeMode::Read,
                ..
            })
        ));

        let r2 = client
            .call(BridgeRequest::ListPanes, Duration::from_secs(3))
            .expect("list panes");
        match r2 {
            BridgeResponse::Panes { panes } => {
                assert_eq!(panes.len(), 1);
                assert_eq!(panes[0].pane_id, 42);
                assert!(panes[0].observe_mode);
            }
            other => panic!("unexpected response: {other:?}"),
        }

        let r3 = client
            .call(
                BridgeRequest::ReadPaneOutput {
                    pane_id: 42,
                    max_lines: Some(50),
                    max_bytes: Some(4096),
                    raw_ansi: false,
                },
                Duration::from_secs(3),
            )
            .expect("read pane output");
        match r3 {
            BridgeResponse::PaneOutput(out) => {
                assert_eq!(out.text, "hello world");
                assert_eq!(out.lines_returned, 1);
            }
            other => panic!("unexpected response: {other:?}"),
        }

        // Push notification delivery while idle.
        server.broadcast(BridgePush::ToolsChanged {
            mode: BridgeMode::Read,
            sftp_read: true,
            ops_meta: false,
            resources: true,
            block_prod_act: false,
            send_to_pane: false,
            sftp_write: false,
            disabled_tools: Vec::new(),
        });
        let push = push_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("push event");
        assert_eq!(
            push,
            BridgePush::ToolsChanged {
                mode: BridgeMode::Read,
                sftp_read: true,
                ops_meta: false,
                resources: true,
                block_prod_act: false,
                send_to_pane: false,
                sftp_write: false,
                disabled_tools: Vec::new(),
            }
        );

        server.broadcast(BridgePush::Revoked {
            reason: "disabled".into(),
        });
        let push2 = push_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("revoked push");
        assert_eq!(
            push2,
            BridgePush::Revoked {
                reason: "disabled".into()
            }
        );

        // Clean shutdown disconnects client and cleans up transport artifacts.
        drop(server);
        assert!(
            matches!(
                push_rx.recv_timeout(Duration::from_secs(2)),
                Err(mpsc::RecvTimeoutError::Disconnected)
            ),
            "push channel closes when server drops"
        );
        assert!(!client.is_connected());
        assert_eq!(
            client.call(BridgeRequest::GetStatus, Duration::from_secs(1)),
            Err(BridgeClientError::Disconnected)
        );
        assert!(
            BridgeClient::connect(dir.path()).is_err(),
            "listener cleaned up on drop"
        );

        drop(client);
        let _ = dispatcher.join();
    }

    #[test]
    fn server_tracks_clean_client_disconnect() {
        let dir = tempfile::tempdir().expect("dir");
        let (server, _rx) = BridgeServer::start(dir.path()).expect("start bridge");
        let (client, _push_rx) = BridgeClient::connect(dir.path()).expect("connect");

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while server.client_count() != 1 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(server.client_count(), 1);

        drop(client);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while server.client_count() != 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(server.client_count(), 0);
    }

    #[test]
    fn server_drops_client_that_sends_oversized_line() {
        let dir = tempfile::tempdir().expect("dir");
        let (server, _rx) = BridgeServer::start(dir.path()).expect("start bridge");
        let mut raw = backend::connect(dir.path()).expect("raw connect");

        // Wait until registered.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while server.client_count() != 1 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(server.client_count(), 1);

        // Send > 1 MiB line; server must reject and close the connection.
        let chunk = vec![b'x'; 64 * 1024];
        for _ in 0..18 {
            if raw.write_all(&chunk).is_err() {
                break;
            }
        }
        let _ = raw.write_all(b"\n");
        let _ = raw.flush();

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while server.client_count() != 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(server.client_count(), 0);
    }

    #[test]
    fn stalled_non_reading_client_never_blocks_broadcast_or_teardown() {
        let dir = tempfile::tempdir().expect("dir");
        let (server, _rx) = BridgeServer::start(dir.path()).expect("start bridge");
        // Authenticate via raw backend::connect and NEVER read from the socket.
        let _stalled = backend::connect(dir.path()).expect("raw connect");

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while server.client_count() != 1 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(server.client_count(), 1);

        // Push large payloads until the OS send buffer fills and the bounded write timeout fires
        // (ejecting the stalled client), then drop the server.
        let big_reason = "x".repeat(64 * 1024);
        let started = std::time::Instant::now();
        for _ in 0..64 {
            server.broadcast(BridgePush::Revoked {
                reason: big_reason.clone(),
            });
            if server.client_count() == 0 {
                break;
            }
        }
        drop(server);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "broadcast + teardown took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn rapid_server_restart_loop_keeps_final_listener_intact() {
        let dir = tempfile::tempdir().expect("dir");
        let stop_probe = Arc::new(AtomicBool::new(false));
        let probe_dir = dir.path().to_path_buf();
        let stop_t = stop_probe.clone();
        let probe = std::thread::spawn(move || {
            while !stop_t.load(Ordering::Relaxed) {
                if let Ok((client, _rx)) = BridgeClient::connect(&probe_dir) {
                    drop(client);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });

        for _ in 0..12 {
            let (srv, _rx) = BridgeServer::start(dir.path()).expect("start");
            drop(srv);
        }

        // Start the final server and stop the hammering probe.
        let (final_srv, mut rx) = BridgeServer::start(dir.path()).expect("final start");
        stop_probe.store(true, Ordering::Relaxed);
        let _ = probe.join();

        let dispatcher = std::thread::spawn(move || {
            futures::executor::block_on(async move {
                if let Some(req) = rx.next().await {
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

        let (client, _push_rx) =
            BridgeClient::connect(dir.path()).expect("final server must accept connections");
        let resp = client
            .call(BridgeRequest::GetStatus, Duration::from_secs(3))
            .expect("status");
        assert!(matches!(resp, BridgeResponse::Status(_)));
        drop(client);
        drop(final_srv);
        let _ = dispatcher.join();
    }

    #[test]
    fn status_and_push_deserialize_backwards_compatibly_with_default_flags() {
        let old_status = r#"{"live_connected":true,"mode":"read","capabilities":["offline_metadata","live_read"]}"#;
        let parsed: BridgeStatus = serde_json::from_str(old_status).expect("parse old status");
        assert!(parsed.live_connected);
        assert_eq!(parsed.mode, BridgeMode::Read);
        assert!(!parsed.sftp_read);
        assert!(!parsed.ops_meta);
        assert!(!parsed.resources);
        assert!(!parsed.block_prod_act);
        assert!(!parsed.send_to_pane);
        assert!(!parsed.sftp_write);

        let old_push = r#"{"event":"tools_changed","mode":"read"}"#;
        let parsed_push: BridgePush = serde_json::from_str(old_push).expect("parse old push");
        assert_eq!(
            parsed_push,
            BridgePush::ToolsChanged {
                mode: BridgeMode::Read,
                sftp_read: false,
                ops_meta: false,
                resources: false,
                block_prod_act: false,
                send_to_pane: false,
                sftp_write: false,
                disabled_tools: Vec::new(),
            }
        );
        assert_eq!(BridgeMode::from_setting_str("act"), BridgeMode::Act);
        assert_eq!(BridgeMode::Act.as_str(), "act");
        assert_eq!(
            BridgeErrorCode::CapabilityDisabled.as_str(),
            "capability_disabled"
        );
        assert_eq!(BridgeErrorCode::ObserveMode.as_str(), "observe_mode");
        assert_eq!(BridgeErrorCode::ProdBlocked.as_str(), "prod_blocked");
        assert_eq!(BridgeErrorCode::UserDeclined.as_str(), "user_declined");
        assert_eq!(
            BridgeErrorCode::ApprovalTimedOut.as_str(),
            "approval_timed_out"
        );
        assert_eq!(BridgeErrorCode::QueueFull.as_str(), "queue_full");
        assert_eq!(BridgeErrorCode::Revoked.as_str(), "revoked");
        assert_eq!(BridgeErrorCode::InvalidTarget.as_str(), "invalid_target");
        assert_eq!(BridgeErrorCode::Busy.as_str(), "busy");
    }

    #[test]
    fn oversized_response_returns_internal_error_and_keeps_connection_alive() {
        let dir = tempfile::tempdir().expect("dir");
        let (server, mut rx) = BridgeServer::start(dir.path()).expect("start bridge");
        let dispatcher = std::thread::spawn(move || {
            futures::executor::block_on(async move {
                while let Some(req) = rx.next().await {
                    let resp = match req.request {
                        BridgeRequest::ReadPaneOutput { pane_id, .. } => {
                            BridgeResponse::PaneOutput(PaneOutputResult {
                                pane_id,
                                text: "x".repeat(MAX_BRIDGE_LINE_BYTES + 4096),
                                truncated: false,
                                lines_returned: 1,
                            })
                        }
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
                        _ => BridgeResponse::Error(BridgeError::new(
                            BridgeErrorCode::InternalError,
                            "unexpected",
                        )),
                    };
                    req.respond(resp);
                }
            });
        });

        let (client, _push_rx) = BridgeClient::connect(dir.path()).expect("connect");
        let oversized = client
            .call(
                BridgeRequest::ReadPaneOutput {
                    pane_id: 1,
                    max_lines: None,
                    max_bytes: None,
                    raw_ansi: false,
                },
                Duration::from_secs(3),
            )
            .expect("must receive structured error instead of socket drop");
        match oversized {
            BridgeResponse::Error(err) => {
                assert_eq!(err.code, BridgeErrorCode::InternalError);
                assert!(err.message.contains("frame size"));
            }
            other => panic!("expected InternalError for oversized response, got {other:?}"),
        }
        assert!(client.is_connected(), "connection must remain alive");

        let follow_up = client
            .call(BridgeRequest::GetStatus, Duration::from_secs(3))
            .expect("follow-up GetStatus must succeed on the same connection");
        assert!(matches!(follow_up, BridgeResponse::Status(_)));

        drop(client);
        drop(server);
        let _ = dispatcher.join();
    }

    #[test]
    fn timed_out_slow_request_does_not_wedge_subsequent_client_get_status() {
        let dir = tempfile::tempdir().expect("dir");
        let (server, mut rx) = BridgeServer::start(dir.path()).expect("start bridge");
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let dispatcher = std::thread::spawn(move || {
            futures::executor::block_on(async move {
                while let Some(req) = rx.next().await {
                    match req.request {
                        BridgeRequest::ListPanes => {
                            // Hold this request open until the test releases it, simulating a
                            // slow handler on client #1.
                            let _ = release_rx.recv_timeout(Duration::from_secs(2));
                            req.respond(BridgeResponse::Panes { panes: vec![] });
                        }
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
                            }));
                        }
                        _ => req.respond(BridgeResponse::Error(BridgeError::new(
                            BridgeErrorCode::InternalError,
                            "unexpected",
                        ))),
                    }
                }
            });
        });

        let (slow_client, _push1) = BridgeClient::connect(dir.path()).expect("connect 1");
        let err = slow_client
            .call(BridgeRequest::ListPanes, Duration::from_millis(80))
            .expect_err("slow request must time out");
        assert_eq!(err, BridgeClientError::Timeout);
        drop(slow_client);

        // A fresh client connects while the earlier slow handler is released and answers promptly.
        let _ = release_tx.send(());
        let (fast_client, _push2) = BridgeClient::connect(dir.path()).expect("connect 2");
        let st = fast_client
            .call(BridgeRequest::GetStatus, Duration::from_secs(2))
            .expect("fresh client GetStatus must not be wedged");
        assert!(matches!(st, BridgeResponse::Status(_)));

        drop(fast_client);
        drop(server);
        let _ = dispatcher.join();
    }

    #[test]
    fn client_disconnect_and_server_disconnect_all_trip_request_cancel_flag() {
        let dir = tempfile::tempdir().expect("dir");
        let (server, mut rx) = BridgeServer::start(dir.path()).expect("start bridge");

        let (flag_tx, flag_rx) = mpsc::channel::<Arc<AtomicBool>>();
        let (hold_tx, hold_rx) = mpsc::channel::<()>();
        let dispatcher = std::thread::spawn(move || {
            futures::executor::block_on(async move {
                while let Some(req) = rx.next().await {
                    let cancel = req.cancel_flag();
                    let _ = flag_tx.send(cancel);
                    // Keep the request alive until the test releases it or the server closes.
                    let _ = hold_rx.recv_timeout(Duration::from_secs(3));
                    req.respond(BridgeResponse::Error(BridgeError::new(
                        BridgeErrorCode::Revoked,
                        "cancelled",
                    )));
                }
            });
        });

        // Case 1: Client drops its connection while an Act request is pending.
        let (client1, _push1) = BridgeClient::connect(dir.path()).expect("connect 1");
        let c1_thread = std::thread::spawn(move || {
            let _ = client1.call(
                BridgeRequest::SshExec {
                    pane_id: Some(1),
                    bookmark_id: None,
                    command: "sleep 60".into(),
                    timeout_secs: Some(30),
                    max_bytes: None,
                },
                Duration::from_millis(80),
            );
            drop(client1);
        });
        let cancel1 = flag_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("flag 1");
        c1_thread.join().expect("c1 join");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !cancel1.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            cancel1.load(Ordering::Acquire),
            "client disconnect must trip request cancel flag"
        );
        let _ = hold_tx.send(());

        // Case 2: Server calls disconnect_all() (Kill Switch) while an Act request is pending.
        let (client2, _push2) = BridgeClient::connect(dir.path()).expect("connect 2");
        let c2_thread = std::thread::spawn(move || {
            client2.call(
                BridgeRequest::OpenSession {
                    bookmark_id: "bm-1".into(),
                    focus: Some(true),
                },
                Duration::from_secs(5),
            )
        });
        let cancel2 = flag_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("flag 2");
        assert!(!cancel2.load(Ordering::Acquire));
        server.disconnect_all();
        assert!(
            cancel2.load(Ordering::Acquire),
            "disconnect_all must trip active request cancel flag synchronously"
        );
        let res2 = c2_thread.join().expect("c2 join");
        assert_eq!(res2, Err(BridgeClientError::Disconnected));

        let _ = hold_tx.send(());
        drop(server);
        let _ = dispatcher.join();
    }

    #[test]
    fn act_requests_have_longer_dispatch_timeout_than_read_requests() {
        assert!(
            BridgeRequest::OpenSession {
                bookmark_id: "bm-1".into(),
                focus: None,
            }
            .is_act()
        );
        assert!(
            BridgeRequest::SshExec {
                pane_id: Some(1),
                bookmark_id: None,
                command: "id".into(),
                timeout_secs: None,
                max_bytes: None,
            }
            .is_act()
        );
        assert!(
            BridgeRequest::SendToPane {
                pane_id: 1,
                text: "echo hi".into(),
                press_enter: true,
            }
            .is_act()
        );
        assert!(
            BridgeRequest::SftpWriteFile {
                pane_id: Some(1),
                bookmark_id: None,
                path: "/tmp/test.txt".into(),
                content: "hello".into(),
                overwrite: false,
            }
            .is_act()
        );
        assert!(
            BridgeRequest::SftpDelete {
                pane_id: Some(1),
                bookmark_id: None,
                path: "/tmp/test.txt".into(),
            }
            .is_act()
        );
        assert!(!BridgeRequest::ListPanes.is_act());
        assert_eq!(
            BridgeRequest::ListPanes.dispatch_timeout(),
            SERVER_DISPATCH_TIMEOUT
        );
        assert_eq!(
            BridgeRequest::OpenSession {
                bookmark_id: "bm-1".into(),
                focus: None,
            }
            .dispatch_timeout(),
            ACT_DISPATCH_TIMEOUT
        );
        assert!(ACT_DISPATCH_TIMEOUT > SERVER_DISPATCH_TIMEOUT);
    }

    #[test]
    fn peer_closed_detects_idle_buffered_unread_and_closed_without_consuming_bytes() {
        use std::io::Read;
        let dir = tempfile::tempdir().expect("dir");
        let listener = backend::listen(dir.path()).expect("listen");
        let greeter = listener.greeter();
        let acceptor = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            loop {
                match listener.accept() {
                    Ok(c) => return greeter.greet(c),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "timed out waiting for peer"
                        );
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => return Err(e),
                }
            }
        });
        let mut client = backend::connect(dir.path()).expect("connect");
        let mut server = acceptor.join().expect("join").expect("greet");

        // 1. Idle open connection: not closed.
        assert!(!backend::peer_closed(&server), "idle socket must be open");

        // 2. Buffered unread bytes from peer: not closed AND peek does not consume them.
        client.write_all(b"second-request\n").expect("write");
        client.flush().expect("flush");
        std::thread::sleep(Duration::from_millis(20));
        assert!(
            !backend::peer_closed(&server),
            "socket with unread buffered bytes must be open"
        );
        let mut read_back = [0u8; 15];
        server.read_exact(&mut read_back).expect("read back");
        assert_eq!(
            &read_back, b"second-request\n",
            "peer_closed must not consume unread bytes"
        );

        // 3. Peer drops connection: detected as closed.
        drop(client);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !backend::peer_closed(&server) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            backend::peer_closed(&server),
            "peer_closed must return true after peer disconnects"
        );
    }
}
