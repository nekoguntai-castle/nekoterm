//! Model Context Protocol (MCP) JSON-RPC 2.0 server and opt-in stdio client (UI-free).
//!
//! Security invariants:
//! * Bounded line-delimited JSON-RPC framing (`MAX_MCP_LINE_BYTES = 1 MiB`) so malformed or
//!   unterminated input can never exhaust memory.
//! * Local MCP server (`nekoterm --mcp`) exposes strictly read-only, non-secret metadata
//!   (`list_bookmarks`, `search_bookmarks`, `list_profiles`, `list_quick_commands`) and NEVER
//!   touches vault secrets, passwords, or private key paths.
//! * External stdio MCP servers are opt-in only (`enabled && confirmed`), capped at
//!   `MAX_MCP_SERVERS = 16`, use bounded timeouts (`5s` for `list_tools`), cap tool output at
//!   `MAX_MCP_TOOL_OUTPUT_BYTES = 256 KiB`, and kill/reap child processes on timeout or drop.

use std::fmt;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Maximum single JSON-RPC line size over stdio (1 MiB).
pub const MAX_MCP_LINE_BYTES: usize = 1024 * 1024;
/// Maximum aggregated tool output size returned by `call_tool` (256 KiB).
pub const MAX_MCP_TOOL_OUTPUT_BYTES: usize = 256 * 1024;
/// Maximum number of configured external MCP servers.
pub const MAX_MCP_SERVERS: usize = 16;
/// Timeout for `initialize` and `tools/list`.
pub const MCP_LIST_TOOLS_TIMEOUT: Duration = Duration::from_secs(5);
/// Time allowed for the `initialize` handshake. Longer than a plain request: a server started
/// with `npx -y` or `uvx` downloads and installs itself on its first launch, which takes tens of
/// seconds on a slow link; the child is killed when the time is up, so a hung server costs this
/// long once.
pub const MCP_INITIALIZE_TIMEOUT: Duration = Duration::from_secs(45);
/// Time allowed for one line to be written to a server's stdin (a server that does not read
/// would otherwise block the caller for good once the pipe is full).
pub const MCP_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Timeout for `tools/call`.
pub const MCP_CALL_TOOL_TIMEOUT: Duration = Duration::from_secs(30);
/// MCP protocol revision advertised during `initialize`.
pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

// JSON-RPC 2.0 standard error codes.
pub const ERR_PARSE: i64 = -32700;
pub const ERR_INVALID_REQUEST: i64 = -32600;
pub const ERR_METHOD_NOT_FOUND: i64 = -32601;
pub const ERR_INVALID_PARAMS: i64 = -32602;
pub const ERR_INTERNAL: i64 = -32603;
// MCP server-defined JSON-RPC error codes (-32000..-32099).
pub const ERR_RESOURCE_NOT_FOUND: i64 = -32002;
pub const ERR_CAPABILITY_DISABLED: i64 = -32003;

/// Errors from bounded JSON-RPC line framing.
#[derive(Debug)]
pub enum McpFrameError {
    LineTooLong,
    Utf8,
    Io(std::io::Error),
}

impl fmt::Display for McpFrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            McpFrameError::LineTooLong => write!(
                f,
                "MCP JSON-RPC line exceeded {MAX_MCP_LINE_BYTES} byte limit"
            ),
            McpFrameError::Utf8 => write!(f, "MCP JSON-RPC line is not valid UTF-8"),
            McpFrameError::Io(e) => write!(f, "MCP I/O error: {e}"),
        }
    }
}

impl std::error::Error for McpFrameError {}

/// Read one `\n`-delimited line from `reader`, bounded to `max_bytes`.
///
/// Returns `Ok(None)` on clean EOF with zero trailing bytes. If a line exceeds `max_bytes`,
/// remaining bytes up to the next `\n` (or up to a hard drain cap / EOF) are drained,
/// and `Err(McpFrameError::LineTooLong)` is returned.
pub fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<String>, McpFrameError> {
    read_bounded_line_inner(reader, max_bytes).map_err(|(err, _)| err)
}

/// Inner bounded line reader that also reports `terminated` on error (`true` when the draining
/// step observed `\n` and left the stream aligned for subsequent frames).
fn read_bounded_line_inner<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<String>, (McpFrameError, bool)> {
    let mut buf = Vec::new();
    let mut overflowed = false;
    let mut overflow_drained: usize = 0;
    let mut terminated = false;
    let max_overflow_drain = max_bytes.saturating_mul(2).max(1);
    loop {
        let avail = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err((McpFrameError::Io(e), false)),
        };
        if avail.is_empty() {
            if buf.is_empty() && !overflowed {
                return Ok(None);
            }
            break;
        }
        if let Some(nl) = avail.iter().position(|&b| b == b'\n') {
            let take = nl;
            if !overflowed && buf.len() + take <= max_bytes {
                buf.extend_from_slice(&avail[..take]);
            } else if !overflowed {
                overflowed = true;
                buf.clear();
                buf.shrink_to(0);
            }
            terminated = true;
            reader.consume(nl + 1);
            break;
        }
        let len = avail.len();
        if !overflowed && buf.len() + len <= max_bytes {
            buf.extend_from_slice(avail);
            reader.consume(len);
        } else {
            if !overflowed {
                overflowed = true;
                let keep = max_bytes.saturating_sub(buf.len());
                buf.clear();
                buf.shrink_to(0);
                overflow_drained = overflow_drained.saturating_add(len.saturating_sub(keep));
            } else {
                overflow_drained = overflow_drained.saturating_add(len);
            }
            reader.consume(len);
            if overflow_drained >= max_overflow_drain {
                break;
            }
        }
    }
    if overflowed {
        return Err((McpFrameError::LineTooLong, terminated));
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|_| (McpFrameError::Utf8, true))
}

// ---------------------------------------------------------------------------
// Scrubbed non-secret metadata DTOs & Data Source trait for local server
// ---------------------------------------------------------------------------

/// Strictly non-secret bookmark metadata exposed over MCP.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpBookmark {
    pub id: String,
    pub title: String,
    pub protocol: String,
    pub host: String,
    pub port: Option<u16>,
    pub user: String,
    pub group: Option<String>,
    pub tags: Vec<String>,
}

/// Strictly non-secret terminal profile metadata exposed over MCP.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpProfile {
    pub id: String,
    pub name: String,
    pub theme_id: Option<String>,
    pub font_family: Option<String>,
    pub font_size: Option<f32>,
}

/// Non-secret saved quick command metadata exposed over MCP. The command text is left out on
/// purpose: the store treats it as possibly holding a secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpQuickCommand {
    pub id: String,
    pub name: String,
    pub description: String,
    pub press_enter: bool,
}

/// Read-only, non-secret data source backing [`McpServer`].
pub trait McpDataSource: Send + Sync {
    fn list_bookmarks(&self) -> Result<Vec<McpBookmark>, String>;
    fn search_bookmarks(&self, query: &str) -> Result<Vec<McpBookmark>, String>;
    fn list_profiles(&self) -> Result<Vec<McpProfile>, String>;
    fn list_quick_commands(&self) -> Result<Vec<McpQuickCommand>, String>;
}

// ---------------------------------------------------------------------------
// Live Workspace Bridge DTOs, Trait, and Terminal Output Sanitization
// ---------------------------------------------------------------------------

/// Maximum command length accepted by `ssh_exec` (16 KiB).
pub const MAX_SSH_EXEC_COMMAND_BYTES: usize = 16 * 1024;
/// Maximum input text length accepted by `send_to_pane` (16 KiB).
pub const MAX_SEND_TO_PANE_BYTES: usize = 16 * 1024;
/// Maximum file content length accepted by `sftp_write_file` (256 KiB).
pub const MAX_SFTP_WRITE_BYTES: usize = MAX_MCP_TOOL_OUTPUT_BYTES;

/// Canonical sanitizer and normalizer for MCP `send_to_pane` input, shared across MCP validation,
/// Prod Shield inspection, approval-dialog preview, and PTY delivery so all four layers see the
/// exact same string.
///
/// * Enforces [`MAX_SEND_TO_PANE_BYTES`] (16 KiB).
/// * Normalizes `\r\n` and bare `\r` line breaks to `\n`.
/// * Refuses any C0/C1 control character other than `\n` and `\t` (fail-closed against
///   control-character smuggling such as `r\x01m -rf /` or raw `ESC` injection).
/// * Refuses empty text when `press_enter` is `false`.
pub fn normalize_mcp_pane_input(raw: &str, press_enter: bool) -> Result<String, &'static str> {
    if raw.len() > MAX_SEND_TO_PANE_BYTES {
        return Err("'text' must be at most 16384 bytes");
    }
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    if normalized
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
    {
        return Err(
            "'text' contains disallowed control characters (only printable text, newlines, and tabs are permitted)",
        );
    }
    if normalized.is_empty() && !press_enter {
        return Err("'text' must be non-empty unless 'press_enter' is true");
    }
    Ok(normalized)
}
/// Default wall-clock timeout for `ssh_exec` (30 seconds).
pub const DEFAULT_SSH_EXEC_TIMEOUT_SECS: u64 = 30;
/// Maximum wall-clock timeout for `ssh_exec` (300 seconds).
pub const MAX_SSH_EXEC_TIMEOUT_SECS: u64 = 300;
/// Default output byte cap for `ssh_exec` (64 KiB).
pub const DEFAULT_SSH_EXEC_MAX_BYTES: usize = 65_536;
/// Hard output byte cap for `ssh_exec` (256 KiB).
pub const MAX_SSH_EXEC_MAX_BYTES: usize = MAX_MCP_TOOL_OUTPUT_BYTES;

/// Operating mode of the live MCP bridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpBridgeMode {
    #[default]
    Off,
    Read,
    Act,
}

impl McpBridgeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Read => "read",
            Self::Act => "act",
        }
    }
}

/// Bridge availability and active capability summary returned by `get_bridge_status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpBridgeStatus {
    pub live_connected: bool,
    pub mode: McpBridgeMode,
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
}

impl McpBridgeStatus {
    pub fn offline() -> Self {
        Self {
            live_connected: false,
            mode: McpBridgeMode::Off,
            capabilities: vec!["offline_metadata".into()],
            sftp_read: false,
            ops_meta: false,
            resources: false,
            block_prod_act: false,
            send_to_pane: false,
            sftp_write: false,
        }
    }
}

/// Structured tool execution error returned as an MCP `isError: true` payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpToolError {
    pub code: String,
    pub message: String,
}

impl McpToolError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

/// Non-Private pane metadata returned by `list_panes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpPaneSummary {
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
pub struct McpPaneOutput {
    pub pane_id: u64,
    pub text: String,
    pub truncated: bool,
    pub lines_returned: usize,
}

/// Last finished command output (OSC 133) returned by `read_last_command`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpLastCommand {
    pub pane_id: u64,
    pub has_mark: bool,
    pub exit_code: Option<i32>,
    pub text: String,
    pub truncated: bool,
}

/// One sanitized SFTP directory entry returned by `sftp_list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpSftpEntry {
    pub name: String,
    pub file_type: String,
    pub size: Option<u64>,
    pub mtime: Option<u32>,
    pub permissions: Option<String>,
}

/// Bounded SFTP directory listing returned by `sftp_list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpSftpList {
    pub path: String,
    pub entries: Vec<McpSftpEntry>,
    pub truncated: bool,
}

/// Bounded in-memory SFTP file preview returned by `sftp_read_file`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpSftpRead {
    pub path: String,
    pub text: String,
    pub is_binary: bool,
    pub truncated: bool,
    pub total_size: Option<u64>,
}

/// Non-secret discovered host summary returned by `list_discovered_hosts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpDiscoveredHost {
    pub source: String,
    pub name: String,
    pub address: String,
    pub port: Option<u16>,
    pub user: Option<String>,
    pub online: bool,
    pub tags: Vec<String>,
    pub kind: String,
}

/// Discovered host listing and non-fatal source warnings returned by `list_discovered_hosts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpDiscoveredHosts {
    pub hosts: Vec<McpDiscoveredHost>,
    pub warnings: Vec<String>,
}

/// Active SSH tunnel summary returned by `list_tunnels`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpTunnel {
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

/// Sanitized Fleet Diff summary returned by `get_fleet_diff`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpFleetDiff {
    pub active: bool,
    pub summary: Value,
}

/// Descriptor for one MCP Resource returned by `resources/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpResource {
    pub uri: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, rename = "mimeType", skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

/// Content item returned inside `resources/read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpResourceContent {
    pub uri: String,
    #[serde(rename = "mimeType")]
    pub mime_type: String,
    pub text: String,
}

/// Result returned by `open_session` in `Read + Act` mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpOpenSessionResult {
    pub pane_id: Option<u64>,
    pub bookmark_id: String,
    pub title: String,
    pub protocol: String,
    pub status: String,
}

/// Bounded sanitized result returned by `ssh_exec` in `Read + Act` mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpSshExecResult {
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub timed_out: bool,
    pub duration_ms: u64,
}

/// Result returned by `send_to_pane` in `Read + Act` mode when opted in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpSendToPaneResult {
    pub pane_id: u64,
    pub bytes_sent: usize,
    pub pressed_enter: bool,
}

/// Result returned by `sftp_write_file` in `Read + Act` mode when opted in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpSftpWriteResult {
    pub path: String,
    pub bytes_written: usize,
    pub overwritten: bool,
}

/// Result returned by `sftp_delete` in `Read + Act` mode when opted in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpSftpDeleteResult {
    pub path: String,
    pub deleted: bool,
}

/// Optional live workspace provider backing [`McpServer`] when connected to a running NekoTerm
/// window.
pub trait McpLiveProvider: Send + Sync {
    fn bridge_status(&self) -> McpBridgeStatus;
    fn list_panes(&self) -> Result<Vec<McpPaneSummary>, McpToolError>;
    fn read_pane_output(
        &self,
        pane_id: u64,
        max_lines: Option<usize>,
        max_bytes: Option<usize>,
        raw_ansi: bool,
    ) -> Result<McpPaneOutput, McpToolError>;
    fn read_last_command(
        &self,
        pane_id: u64,
        max_bytes: Option<usize>,
        raw_ansi: bool,
    ) -> Result<McpLastCommand, McpToolError>;

    fn sftp_list(
        &self,
        _pane_id: Option<u64>,
        _bookmark_id: Option<&str>,
        _path: &str,
        _max_entries: Option<usize>,
    ) -> Result<McpSftpList, McpToolError> {
        Err(McpToolError::new(
            "capability_disabled",
            "SFTP read-only access is disabled in Settings.",
        ))
    }

    fn sftp_read_file(
        &self,
        _pane_id: Option<u64>,
        _bookmark_id: Option<&str>,
        _path: &str,
        _max_bytes: Option<usize>,
    ) -> Result<McpSftpRead, McpToolError> {
        Err(McpToolError::new(
            "capability_disabled",
            "SFTP read-only access is disabled in Settings.",
        ))
    }

    fn list_discovered_hosts(
        &self,
        _source: Option<&str>,
    ) -> Result<McpDiscoveredHosts, McpToolError> {
        Err(McpToolError::new(
            "capability_disabled",
            "Live ops metadata is disabled in Settings.",
        ))
    }

    fn list_tunnels(&self) -> Result<Vec<McpTunnel>, McpToolError> {
        Err(McpToolError::new(
            "capability_disabled",
            "Live ops metadata is disabled in Settings.",
        ))
    }

    fn get_fleet_diff(&self) -> Result<McpFleetDiff, McpToolError> {
        Err(McpToolError::new(
            "capability_disabled",
            "Live ops metadata is disabled in Settings.",
        ))
    }

    fn list_resources(&self) -> Result<Vec<McpResource>, McpToolError> {
        Err(McpToolError::new(
            "capability_disabled",
            "MCP Resources are disabled in Settings.",
        ))
    }

    fn read_resource(&self, _uri: &str) -> Result<McpResourceContent, McpToolError> {
        Err(McpToolError::new(
            "capability_disabled",
            "MCP Resources are disabled in Settings.",
        ))
    }

    fn open_session(
        &self,
        _bookmark_id: &str,
        _focus: Option<bool>,
    ) -> Result<McpOpenSessionResult, McpToolError> {
        Err(McpToolError::new(
            "capability_disabled",
            "Read + Act mode is disabled in Settings.",
        ))
    }

    fn ssh_exec(
        &self,
        _pane_id: Option<u64>,
        _bookmark_id: Option<&str>,
        _command: &str,
        _timeout_secs: Option<u64>,
        _max_bytes: Option<usize>,
    ) -> Result<McpSshExecResult, McpToolError> {
        Err(McpToolError::new(
            "capability_disabled",
            "Read + Act mode is disabled in Settings.",
        ))
    }

    fn send_to_pane(
        &self,
        _pane_id: u64,
        _text: &str,
        _press_enter: bool,
    ) -> Result<McpSendToPaneResult, McpToolError> {
        Err(McpToolError::new(
            "capability_disabled",
            "MCP input into live terminal panes (send_to_pane) is disabled in Settings.",
        ))
    }

    fn sftp_write_file(
        &self,
        _pane_id: Option<u64>,
        _bookmark_id: Option<&str>,
        _path: &str,
        _content: &str,
        _overwrite: bool,
    ) -> Result<McpSftpWriteResult, McpToolError> {
        Err(McpToolError::new(
            "capability_disabled",
            "MCP SFTP file writes and deletes are disabled in Settings.",
        ))
    }

    fn sftp_delete(
        &self,
        _pane_id: Option<u64>,
        _bookmark_id: Option<&str>,
        _path: &str,
    ) -> Result<McpSftpDeleteResult, McpToolError> {
        Err(McpToolError::new(
            "capability_disabled",
            "MCP SFTP file writes and deletes are disabled in Settings.",
        ))
    }
}

/// Strip terminal escape sequences (CSI, OSC, DCS/SOS/PM/APC, 2-byte/nF ESC), C0/C1 controls
/// (preserving `\n` and `\t`, normalizing `\r\n` to `\n`), and BiDi / invisible formatting
/// characters so untrusted terminal output is safe for MCP consumers.
pub fn strip_ansi_and_sanitize(raw: &str) -> String {
    #[derive(Clone, Copy)]
    enum State {
        Normal,
        Esc,
        EscInterm,
        Csi,
        Osc,
        OscEsc,
        StringSeq,
        StringSeqEsc,
    }

    let mut out = String::with_capacity(raw.len());
    let mut state = State::Normal;
    let mut chars = raw.chars().peekable();

    while let Some(c) = chars.next() {
        match state {
            State::Normal => match c {
                '\x1b' => state = State::Esc,
                '\u{009b}' => state = State::Csi,
                '\u{009d}' => state = State::Osc,
                '\u{0090}' | '\u{0098}' | '\u{009e}' | '\u{009f}' => state = State::StringSeq,
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        let _ = chars.next();
                        out.push('\n');
                    }
                }
                '\n' | '\t' => out.push(c),
                _ if c.is_control() || crate::stream::text::is_hidden_char(c) => {}
                _ => out.push(c),
            },
            State::Esc => match c {
                '[' => state = State::Csi,
                ']' => state = State::Osc,
                'P' | 'X' | '^' | '_' => state = State::StringSeq,
                '\x20'..='\x2f' => state = State::EscInterm,
                '\x30'..='\x7e' => state = State::Normal,
                '\x1b' => state = State::Esc,
                _ => state = State::Normal,
            },
            State::EscInterm => match c {
                '\x20'..='\x2f' => {}
                '\x30'..='\x7e' => state = State::Normal,
                '\x1b' => state = State::Esc,
                _ => state = State::Normal,
            },
            State::Csi => match c {
                '\x40'..='\x7e' => state = State::Normal,
                '\x1b' => state = State::Esc,
                _ => {}
            },
            State::Osc => match c {
                '\x07' | '\u{009c}' => state = State::Normal,
                '\x1b' => state = State::OscEsc,
                _ => {}
            },
            State::OscEsc => match c {
                '\\' => state = State::Normal,
                '\x1b' => state = State::OscEsc,
                _ => state = State::Osc,
            },
            State::StringSeq => match c {
                '\u{009c}' | '\x07' => state = State::Normal,
                '\x1b' => state = State::StringSeqEsc,
                _ => {}
            },
            State::StringSeqEsc => match c {
                '\\' => state = State::Normal,
                '\x1b' => state = State::StringSeqEsc,
                _ => state = State::StringSeq,
            },
        }
    }

    out
}

/// Cap `raw` to at most `max_bytes.min(MAX_MCP_TOOL_OUTPUT_BYTES)` bytes, keeping the trailing
/// (most recent) text on a valid UTF-8 character boundary. Returns `(slice, truncated)`.
pub fn cap_utf8_tail(raw: &str, max_bytes: usize) -> (&str, bool) {
    let cap = max_bytes.min(MAX_MCP_TOOL_OUTPUT_BYTES);
    if raw.len() <= cap {
        return (raw, false);
    }
    if cap == 0 {
        return ("", true);
    }
    let mut start = raw.len() - cap;
    while start < raw.len() && !raw.is_char_boundary(start) {
        start += 1;
    }
    (&raw[start..], true)
}

/// Cap `raw` to at most `max_bytes.min(MAX_MCP_TOOL_OUTPUT_BYTES)` bytes, keeping the leading text
/// on a valid UTF-8 character boundary. Returns `(slice, truncated)`.
pub fn cap_utf8_head(raw: &str, max_bytes: usize) -> (&str, bool) {
    let cap = max_bytes.min(MAX_MCP_TOOL_OUTPUT_BYTES);
    if raw.len() <= cap {
        return (raw, false);
    }
    let mut end = cap;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    (&raw[..end], true)
}

/// Format the JSON-RPC 2.0 `notifications/tools/list_changed` notification line.
pub fn tools_list_changed_notification() -> String {
    json!({
        "jsonrpc": "2.0",
        "method": "notifications/tools/list_changed"
    })
    .to_string()
}

/// Format the JSON-RPC 2.0 `notifications/resources/list_changed` notification line.
pub fn resources_list_changed_notification() -> String {
    json!({
        "jsonrpc": "2.0",
        "method": "notifications/resources/list_changed"
    })
    .to_string()
}

/// Write and flush a single JSON-RPC line using a shared mutex-protected writer so asynchronous
/// notifications never interleave with request responses on stdout.
pub fn write_notification<W: Write>(writer: &Mutex<W>, line: &str) -> std::io::Result<()> {
    let mut w = writer
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    writeln!(w, "{line}")?;
    w.flush()
}

/// Write a notification line only once `initialized` has been set by `McpServer` after handling
/// `initialize`, ensuring no unsolicited JSON-RPC notifications are emitted pre-handshake.
pub fn write_notification_if_initialized<W: Write>(
    writer: &Mutex<W>,
    initialized: &AtomicBool,
    line: &str,
) -> std::io::Result<bool> {
    if !initialized.load(Ordering::SeqCst) {
        return Ok(false);
    }
    write_notification(writer, line)?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// Local NekoTerm MCP Server
// ---------------------------------------------------------------------------

fn jsonrpc_ok(id: Value, result: Value) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
    .to_string()
}

fn jsonrpc_err(id: Value, code: i64, message: &str) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
    .to_string()
}

fn jsonrpc_err_with_data(id: Value, code: i64, message: &str, data: Value) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
            "data": data,
        }
    })
    .to_string()
}

fn tool_ok(id: Value, text: String) -> String {
    jsonrpc_ok(
        id,
        json!({
            "content": [{
                "type": "text",
                "text": text,
            }],
            "isError": false,
        }),
    )
}

fn tool_err(id: Value, err: &McpToolError) -> String {
    let text = serde_json::to_string_pretty(err)
        .unwrap_or_else(|_| json!({"code": err.code, "message": err.message}).to_string());
    jsonrpc_ok(
        id,
        json!({
            "content": [{
                "type": "text",
                "text": text,
            }],
            "isError": true,
        }),
    )
}

fn parse_optional_positive_usize(args: &Value, key: &str) -> Result<Option<usize>, String> {
    let Some(v) = args.get(key) else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let Some(n) = v.as_u64() else {
        return Err(format!("'{key}' must be a positive integer"));
    };
    let n = usize::try_from(n).map_err(|_| format!("'{key}' is out of range"))?;
    if n == 0 {
        return Err(format!("'{key}' must be greater than zero"));
    }
    Ok(Some(n))
}

fn parse_optional_bool(args: &Value, key: &str) -> Result<bool, String> {
    Ok(parse_optional_bool_opt(args, key)?.unwrap_or(false))
}

fn parse_optional_bool_opt(args: &Value, key: &str) -> Result<Option<bool>, String> {
    let Some(v) = args.get(key) else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    v.as_bool()
        .map(Some)
        .ok_or_else(|| format!("'{key}' must be a boolean"))
}

fn parse_optional_u64(args: &Value, key: &str) -> Result<Option<u64>, String> {
    let Some(v) = args.get(key) else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let Some(n) = v.as_u64() else {
        return Err(format!("'{key}' must be a positive integer"));
    };
    if n == 0 {
        return Err(format!("'{key}' must be greater than zero"));
    }
    Ok(Some(n))
}

fn parse_optional_str<'a>(
    args: &'a Value,
    key: &str,
    max_len: usize,
) -> Result<Option<&'a str>, String> {
    let Some(v) = args.get(key) else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let Some(s) = v.as_str() else {
        return Err(format!("'{key}' must be a string"));
    };
    if s.len() > max_len {
        return Err(format!("'{key}' exceeds {max_len} byte limit"));
    }
    if s.chars().any(char::is_control) {
        return Err(format!("'{key}' contains control characters"));
    }
    Ok(Some(s))
}

fn parse_sftp_target(args: &Value) -> Result<(Option<u64>, Option<&str>, &str), String> {
    let pane_id = parse_optional_u64(args, "pane_id")?;
    let bookmark_id = parse_optional_str(args, "bookmark_id", 128)?
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if pane_id.is_none() && bookmark_id.is_none() {
        return Err("Either 'pane_id' or 'bookmark_id' is required".into());
    }
    let Some(path) = args.get("path").and_then(Value::as_str) else {
        return Err("Missing required string 'path' argument".into());
    };
    if path.is_empty() || path.len() > 4096 || path.contains('\0') {
        return Err(
            "'path' must be non-empty, at most 4096 bytes, and contain no NUL bytes".into(),
        );
    }
    Ok((pane_id, bookmark_id, path))
}

fn parse_sftp_file_mutation_target(
    args: &Value,
) -> Result<(Option<u64>, Option<&str>, &str), String> {
    let (pane_id, bookmark_id, path) = parse_sftp_target(args)?;
    if path.chars().any(char::is_control) {
        return Err("'path' must not contain control characters".into());
    }
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "/" || path.ends_with('/') {
        return Err("'path' must name a regular file, not '/' or an empty path".into());
    }
    let last = trimmed.rsplit('/').next().unwrap_or("");
    if last.is_empty() || last == "." || last == ".." {
        return Err("'path' must name a regular file (not '.' or '..')".into());
    }
    Ok((pane_id, bookmark_id, path))
}

/// Headless, read-only JSON-RPC 2.0 MCP server for NekoTerm metadata and optional live workspace
/// inspection.
pub struct McpServer<D> {
    data: D,
    live: Option<Arc<dyn McpLiveProvider>>,
    initialized: Arc<AtomicBool>,
}

impl<D: McpDataSource> McpServer<D> {
    pub fn new(data: D) -> Self {
        Self {
            data,
            live: None,
            initialized: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn with_live(data: D, live: Arc<dyn McpLiveProvider>) -> Self {
        Self {
            data,
            live: Some(live),
            initialized: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn with_initialized_flag(mut self, initialized: Arc<AtomicBool>) -> Self {
        self.initialized = initialized;
        self
    }

    pub fn initialized_flag(&self) -> Arc<AtomicBool> {
        self.initialized.clone()
    }

    fn current_bridge_status(&self) -> McpBridgeStatus {
        self.live
            .as_ref()
            .map(|l| l.bridge_status())
            .unwrap_or_else(McpBridgeStatus::offline)
    }

    /// Process a single JSON-RPC 2.0 message line.
    ///
    /// Returns `None` for blank lines and JSON-RPC notifications (messages without an `"id"`).
    pub fn handle_message(&self, line: &str) -> Option<String> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let val: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => return Some(jsonrpc_err(Value::Null, ERR_PARSE, "Parse error")),
        };
        let Some(obj) = val.as_object() else {
            return Some(jsonrpc_err(
                Value::Null,
                ERR_INVALID_REQUEST,
                "Invalid Request: expected JSON object",
            ));
        };
        let id = obj.get("id").cloned();
        let version_ok = obj.get("jsonrpc").and_then(Value::as_str) == Some("2.0");
        let method = obj.get("method").and_then(Value::as_str);
        if !version_ok || method.is_none() {
            return Some(jsonrpc_err(
                id.unwrap_or(Value::Null),
                ERR_INVALID_REQUEST,
                "Invalid Request",
            ));
        }
        let method = method.unwrap_or_default();
        let params = obj.get("params").cloned().unwrap_or(Value::Null);

        // Notifications (no `id` field) receive no response in JSON-RPC 2.0.
        let id = id?;

        let resp = match method {
            "initialize" => {
                self.initialized.store(true, Ordering::SeqCst);
                jsonrpc_ok(
                    id,
                    json!({
                        "protocolVersion": MCP_PROTOCOL_VERSION,
                        "capabilities": {
                            "tools": { "listChanged": true },
                            "resources": { "subscribe": false, "listChanged": true }
                        },
                        "serverInfo": {
                            "name": "nekoterm",
                            "version": env!("CARGO_PKG_VERSION"),
                        }
                    }),
                )
            }
            "ping" => jsonrpc_ok(id, json!({})),
            "tools/list" => {
                let status = self.current_bridge_status();
                jsonrpc_ok(id, json!({ "tools": server_tools_schema(&status) }))
            }
            "tools/call" => self.handle_tool_call(id, &params),
            "resources/list" => self.handle_resources_list(id),
            "resources/read" => self.handle_resource_read(id, &params),
            _ => jsonrpc_err(id, ERR_METHOD_NOT_FOUND, "Method not found"),
        };
        Some(resp)
    }

    fn handle_resources_list(&self, id: Value) -> String {
        let Some(live) = self.live.as_ref() else {
            return jsonrpc_ok(id, json!({ "resources": [] }));
        };
        let status = live.bridge_status();
        if !status.live_connected || status.mode == McpBridgeMode::Off || !status.resources {
            return jsonrpc_ok(id, json!({ "resources": [] }));
        }
        match live.list_resources() {
            Ok(resources) => jsonrpc_ok(id, json!({ "resources": resources })),
            Err(err)
                if matches!(
                    err.code.as_str(),
                    "capability_disabled" | "bridge_disabled" | "not_connected"
                ) =>
            {
                jsonrpc_ok(id, json!({ "resources": [] }))
            }
            Err(err) => jsonrpc_err_with_data(
                id,
                ERR_INTERNAL,
                &format!("{}: {}", err.code, err.message),
                json!(err),
            ),
        }
    }

    fn handle_resource_read(&self, id: Value, params: &Value) -> String {
        let Some(uri) = params.get("uri").and_then(Value::as_str) else {
            return jsonrpc_err(
                id,
                ERR_INVALID_PARAMS,
                "resources/read requires a string 'uri' argument",
            );
        };
        if uri.is_empty() || uri.len() > 512 || uri.chars().any(char::is_control) {
            return jsonrpc_err(id, ERR_INVALID_PARAMS, "Invalid resource URI");
        }
        let Some(live) = self.live.as_ref() else {
            let err = McpToolError::new(
                "capability_disabled",
                "MCP Resources are disabled or live bridge is not connected.",
            );
            return jsonrpc_err_with_data(
                id,
                ERR_CAPABILITY_DISABLED,
                &format!("{}: {}", err.code, err.message),
                json!(err),
            );
        };
        let status = live.bridge_status();
        if !status.live_connected || status.mode == McpBridgeMode::Off || !status.resources {
            let err = McpToolError::new(
                "capability_disabled",
                "MCP Resources are disabled in Settings.",
            );
            return jsonrpc_err_with_data(
                id,
                ERR_CAPABILITY_DISABLED,
                &format!("{}: {}", err.code, err.message),
                json!(err),
            );
        }
        match live.read_resource(uri) {
            Ok(content) => jsonrpc_ok(id, json!({ "contents": [content] })),
            Err(err) => {
                let code = match err.code.as_str() {
                    "capability_disabled" | "bridge_disabled" | "hidden_input" => {
                        ERR_CAPABILITY_DISABLED
                    }
                    "pane_not_found" | "not_connected" => ERR_RESOURCE_NOT_FOUND,
                    "invalid_params" => ERR_INVALID_PARAMS,
                    _ => ERR_INTERNAL,
                };
                jsonrpc_err_with_data(
                    id,
                    code,
                    &format!("{}: {}", err.code, err.message),
                    json!(err),
                )
            }
        }
    }

    fn handle_tool_call(&self, id: Value, params: &Value) -> String {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return jsonrpc_err(id, ERR_INVALID_PARAMS, "Missing tool name");
        };
        let args = params.get("arguments").unwrap_or(&Value::Null);
        match name {
            "list_bookmarks" => match self
                .data
                .list_bookmarks()
                .and_then(|v| serde_json::to_string_pretty(&v).map_err(|e| e.to_string()))
            {
                Ok(text) => tool_ok(id, text),
                Err(why) => jsonrpc_err(id, ERR_INTERNAL, &why),
            },
            "search_bookmarks" => {
                let Some(q) = args.get("query").and_then(Value::as_str) else {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        "search_bookmarks requires a string 'query' argument",
                    );
                };
                if q.len() > 512 {
                    return jsonrpc_err(id, ERR_INVALID_PARAMS, "query exceeds 512 byte limit");
                }
                match self
                    .data
                    .search_bookmarks(q)
                    .and_then(|v| serde_json::to_string_pretty(&v).map_err(|e| e.to_string()))
                {
                    Ok(text) => tool_ok(id, text),
                    Err(why) => jsonrpc_err(id, ERR_INTERNAL, &why),
                }
            }
            "list_profiles" => match self
                .data
                .list_profiles()
                .and_then(|v| serde_json::to_string_pretty(&v).map_err(|e| e.to_string()))
            {
                Ok(text) => tool_ok(id, text),
                Err(why) => jsonrpc_err(id, ERR_INTERNAL, &why),
            },
            "list_quick_commands" => match self
                .data
                .list_quick_commands()
                .and_then(|v| serde_json::to_string_pretty(&v).map_err(|e| e.to_string()))
            {
                Ok(text) => tool_ok(id, text),
                Err(why) => jsonrpc_err(id, ERR_INTERNAL, &why),
            },
            "get_bridge_status" => {
                let status = self.current_bridge_status();
                match serde_json::to_string_pretty(&status) {
                    Ok(text) => tool_ok(id, text),
                    Err(e) => jsonrpc_err(id, ERR_INTERNAL, &e.to_string()),
                }
            }
            "list_panes" => {
                let Some(live) = self.live.as_ref() else {
                    return tool_err(
                        id,
                        &McpToolError::new(
                            "not_connected",
                            "Live MCP bridge is not connected to a running NekoTerm window.",
                        ),
                    );
                };
                match live.list_panes() {
                    Ok(panes) => match serde_json::to_string_pretty(&json!({ "panes": panes })) {
                        Ok(text) => tool_ok(id, text),
                        Err(e) => jsonrpc_err(id, ERR_INTERNAL, &e.to_string()),
                    },
                    Err(err) => tool_err(id, &err),
                }
            }
            "read_pane_output" => {
                let Some(pane_id) = args.get("pane_id").and_then(Value::as_u64) else {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        "read_pane_output requires an integer 'pane_id' argument",
                    );
                };
                let max_lines = match parse_optional_positive_usize(args, "max_lines") {
                    Ok(v) => v,
                    Err(why) => return jsonrpc_err(id, ERR_INVALID_PARAMS, &why),
                };
                let max_bytes = match parse_optional_positive_usize(args, "max_bytes") {
                    Ok(v) => v,
                    Err(why) => return jsonrpc_err(id, ERR_INVALID_PARAMS, &why),
                };
                let raw_ansi = match parse_optional_bool(args, "raw_ansi") {
                    Ok(v) => v,
                    Err(why) => return jsonrpc_err(id, ERR_INVALID_PARAMS, &why),
                };
                let Some(live) = self.live.as_ref() else {
                    return tool_err(
                        id,
                        &McpToolError::new(
                            "not_connected",
                            "Live MCP bridge is not connected to a running NekoTerm window.",
                        ),
                    );
                };
                match live.read_pane_output(pane_id, max_lines, max_bytes, raw_ansi) {
                    Ok(out) => match serde_json::to_string_pretty(&out) {
                        Ok(text) => tool_ok(id, text),
                        Err(e) => jsonrpc_err(id, ERR_INTERNAL, &e.to_string()),
                    },
                    Err(err) => tool_err(id, &err),
                }
            }
            "read_last_command" => {
                let Some(pane_id) = args.get("pane_id").and_then(Value::as_u64) else {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        "read_last_command requires an integer 'pane_id' argument",
                    );
                };
                let max_bytes = match parse_optional_positive_usize(args, "max_bytes") {
                    Ok(v) => v,
                    Err(why) => return jsonrpc_err(id, ERR_INVALID_PARAMS, &why),
                };
                let raw_ansi = match parse_optional_bool(args, "raw_ansi") {
                    Ok(v) => v,
                    Err(why) => return jsonrpc_err(id, ERR_INVALID_PARAMS, &why),
                };
                let Some(live) = self.live.as_ref() else {
                    return tool_err(
                        id,
                        &McpToolError::new(
                            "not_connected",
                            "Live MCP bridge is not connected to a running NekoTerm window.",
                        ),
                    );
                };
                match live.read_last_command(pane_id, max_bytes, raw_ansi) {
                    Ok(out) => match serde_json::to_string_pretty(&out) {
                        Ok(text) => tool_ok(id, text),
                        Err(e) => jsonrpc_err(id, ERR_INTERNAL, &e.to_string()),
                    },
                    Err(err) => tool_err(id, &err),
                }
            }
            "sftp_list" => {
                let (pane_id, bookmark_id, path) = match parse_sftp_target(args) {
                    Ok(v) => v,
                    Err(why) => return jsonrpc_err(id, ERR_INVALID_PARAMS, &why),
                };
                let max_entries = match parse_optional_positive_usize(args, "max_entries") {
                    Ok(v) => v,
                    Err(why) => return jsonrpc_err(id, ERR_INVALID_PARAMS, &why),
                };
                let Some(live) = self.live.as_ref() else {
                    return tool_err(
                        id,
                        &McpToolError::new(
                            "capability_disabled",
                            "SFTP read-only access is disabled in Settings.",
                        ),
                    );
                };
                let status = live.bridge_status();
                if !status.live_connected || status.mode == McpBridgeMode::Off || !status.sftp_read
                {
                    return tool_err(
                        id,
                        &McpToolError::new(
                            "capability_disabled",
                            "SFTP read-only access is disabled in Settings.",
                        ),
                    );
                }
                match live.sftp_list(pane_id, bookmark_id, path, max_entries) {
                    Ok(out) => match serde_json::to_string_pretty(&out) {
                        Ok(text) => tool_ok(id, text),
                        Err(e) => jsonrpc_err(id, ERR_INTERNAL, &e.to_string()),
                    },
                    Err(err) => tool_err(id, &err),
                }
            }
            "sftp_read_file" => {
                let (pane_id, bookmark_id, path) = match parse_sftp_target(args) {
                    Ok(v) => v,
                    Err(why) => return jsonrpc_err(id, ERR_INVALID_PARAMS, &why),
                };
                let max_bytes = match parse_optional_positive_usize(args, "max_bytes") {
                    Ok(v) => v,
                    Err(why) => return jsonrpc_err(id, ERR_INVALID_PARAMS, &why),
                };
                let Some(live) = self.live.as_ref() else {
                    return tool_err(
                        id,
                        &McpToolError::new(
                            "capability_disabled",
                            "SFTP read-only access is disabled in Settings.",
                        ),
                    );
                };
                let status = live.bridge_status();
                if !status.live_connected || status.mode == McpBridgeMode::Off || !status.sftp_read
                {
                    return tool_err(
                        id,
                        &McpToolError::new(
                            "capability_disabled",
                            "SFTP read-only access is disabled in Settings.",
                        ),
                    );
                }
                match live.sftp_read_file(pane_id, bookmark_id, path, max_bytes) {
                    Ok(out) => match serde_json::to_string_pretty(&out) {
                        Ok(text) => tool_ok(id, text),
                        Err(e) => jsonrpc_err(id, ERR_INTERNAL, &e.to_string()),
                    },
                    Err(err) => tool_err(id, &err),
                }
            }
            "list_discovered_hosts" => {
                let source = match parse_optional_str(args, "source", 64) {
                    Ok(v) => v.map(str::trim).filter(|s| !s.is_empty()),
                    Err(why) => return jsonrpc_err(id, ERR_INVALID_PARAMS, &why),
                };
                let Some(live) = self.live.as_ref() else {
                    return tool_err(
                        id,
                        &McpToolError::new(
                            "capability_disabled",
                            "Live ops metadata is disabled in Settings.",
                        ),
                    );
                };
                let status = live.bridge_status();
                if !status.live_connected || status.mode == McpBridgeMode::Off || !status.ops_meta {
                    return tool_err(
                        id,
                        &McpToolError::new(
                            "capability_disabled",
                            "Live ops metadata is disabled in Settings.",
                        ),
                    );
                }
                match live.list_discovered_hosts(source) {
                    Ok(out) => match serde_json::to_string_pretty(&out) {
                        Ok(text) => tool_ok(id, text),
                        Err(e) => jsonrpc_err(id, ERR_INTERNAL, &e.to_string()),
                    },
                    Err(err) => tool_err(id, &err),
                }
            }
            "list_tunnels" => {
                let Some(live) = self.live.as_ref() else {
                    return tool_err(
                        id,
                        &McpToolError::new(
                            "capability_disabled",
                            "Live ops metadata is disabled in Settings.",
                        ),
                    );
                };
                let status = live.bridge_status();
                if !status.live_connected || status.mode == McpBridgeMode::Off || !status.ops_meta {
                    return tool_err(
                        id,
                        &McpToolError::new(
                            "capability_disabled",
                            "Live ops metadata is disabled in Settings.",
                        ),
                    );
                }
                match live.list_tunnels() {
                    Ok(tunnels) => {
                        match serde_json::to_string_pretty(&json!({ "tunnels": tunnels })) {
                            Ok(text) => tool_ok(id, text),
                            Err(e) => jsonrpc_err(id, ERR_INTERNAL, &e.to_string()),
                        }
                    }
                    Err(err) => tool_err(id, &err),
                }
            }
            "get_fleet_diff" => {
                let Some(live) = self.live.as_ref() else {
                    return tool_err(
                        id,
                        &McpToolError::new(
                            "capability_disabled",
                            "Live ops metadata is disabled in Settings.",
                        ),
                    );
                };
                let status = live.bridge_status();
                if !status.live_connected || status.mode == McpBridgeMode::Off || !status.ops_meta {
                    return tool_err(
                        id,
                        &McpToolError::new(
                            "capability_disabled",
                            "Live ops metadata is disabled in Settings.",
                        ),
                    );
                }
                match live.get_fleet_diff() {
                    Ok(out) => match serde_json::to_string_pretty(&out) {
                        Ok(text) => tool_ok(id, text),
                        Err(e) => jsonrpc_err(id, ERR_INTERNAL, &e.to_string()),
                    },
                    Err(err) => tool_err(id, &err),
                }
            }
            "open_session" => {
                let bookmark_id = match parse_optional_str(args, "bookmark_id", 128) {
                    Ok(Some(s)) if !s.trim().is_empty() => s.trim(),
                    Ok(_) => {
                        return jsonrpc_err(
                            id,
                            ERR_INVALID_PARAMS,
                            "open_session requires a non-empty string 'bookmark_id' argument",
                        );
                    }
                    Err(why) => return jsonrpc_err(id, ERR_INVALID_PARAMS, &why),
                };
                let focus = match parse_optional_bool_opt(args, "focus") {
                    Ok(v) => v,
                    Err(why) => return jsonrpc_err(id, ERR_INVALID_PARAMS, &why),
                };
                let Some(live) = self.live.as_ref() else {
                    return tool_err(
                        id,
                        &McpToolError::new(
                            "capability_disabled",
                            "Read + Act mode is disabled in Settings.",
                        ),
                    );
                };
                let status = live.bridge_status();
                if !status.live_connected || status.mode != McpBridgeMode::Act {
                    return tool_err(
                        id,
                        &McpToolError::new(
                            "capability_disabled",
                            "Read + Act mode is disabled in Settings.",
                        ),
                    );
                }
                match live.open_session(bookmark_id, focus) {
                    Ok(out) => match serde_json::to_string_pretty(&out) {
                        Ok(text) => tool_ok(id, text),
                        Err(e) => jsonrpc_err(id, ERR_INTERNAL, &e.to_string()),
                    },
                    Err(err) => tool_err(id, &err),
                }
            }
            "ssh_exec" => {
                let pane_id = match parse_optional_u64(args, "pane_id") {
                    Ok(v) => v,
                    Err(why) => return jsonrpc_err(id, ERR_INVALID_PARAMS, &why),
                };
                let bookmark_id = match parse_optional_str(args, "bookmark_id", 128) {
                    Ok(v) => v.map(str::trim).filter(|s| !s.is_empty()),
                    Err(why) => return jsonrpc_err(id, ERR_INVALID_PARAMS, &why),
                };
                if pane_id.is_none() && bookmark_id.is_none() {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        "Either 'pane_id' or 'bookmark_id' is required",
                    );
                }
                let Some(command) = args.get("command").and_then(Value::as_str) else {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        "ssh_exec requires a string 'command' argument",
                    );
                };
                if command.trim().is_empty()
                    || command.len() > MAX_SSH_EXEC_COMMAND_BYTES
                    || command.contains('\0')
                {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        "'command' must be non-empty, at most 16384 bytes, and contain no NUL bytes",
                    );
                }
                let timeout_secs = match parse_optional_u64(args, "timeout_secs") {
                    Ok(v) => v
                        .unwrap_or(DEFAULT_SSH_EXEC_TIMEOUT_SECS)
                        .clamp(1, MAX_SSH_EXEC_TIMEOUT_SECS),
                    Err(why) => return jsonrpc_err(id, ERR_INVALID_PARAMS, &why),
                };
                let max_bytes = match parse_optional_positive_usize(args, "max_bytes") {
                    Ok(v) => v
                        .unwrap_or(DEFAULT_SSH_EXEC_MAX_BYTES)
                        .clamp(1, MAX_SSH_EXEC_MAX_BYTES),
                    Err(why) => return jsonrpc_err(id, ERR_INVALID_PARAMS, &why),
                };
                let Some(live) = self.live.as_ref() else {
                    return tool_err(
                        id,
                        &McpToolError::new(
                            "capability_disabled",
                            "Read + Act mode is disabled in Settings.",
                        ),
                    );
                };
                let status = live.bridge_status();
                if !status.live_connected || status.mode != McpBridgeMode::Act {
                    return tool_err(
                        id,
                        &McpToolError::new(
                            "capability_disabled",
                            "Read + Act mode is disabled in Settings.",
                        ),
                    );
                }
                match live.ssh_exec(
                    pane_id,
                    bookmark_id,
                    command,
                    Some(timeout_secs),
                    Some(max_bytes),
                ) {
                    Ok(mut out) => {
                        out.stdout = strip_ansi_and_sanitize(&out.stdout);
                        out.stderr = strip_ansi_and_sanitize(&out.stderr);
                        match serde_json::to_string_pretty(&out) {
                            Ok(text) => tool_ok(id, text),
                            Err(e) => jsonrpc_err(id, ERR_INTERNAL, &e.to_string()),
                        }
                    }
                    Err(err) => tool_err(id, &err),
                }
            }
            "send_to_pane" => {
                let Some(pane_id) = args
                    .get("pane_id")
                    .and_then(Value::as_u64)
                    .filter(|&n| n > 0)
                else {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        "send_to_pane requires a positive integer 'pane_id' argument",
                    );
                };
                let Some(text) = args.get("text").and_then(Value::as_str) else {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        "send_to_pane requires a string 'text' argument",
                    );
                };
                let press_enter = match parse_optional_bool(args, "press_enter") {
                    Ok(v) => v,
                    Err(why) => return jsonrpc_err(id, ERR_INVALID_PARAMS, &why),
                };
                let normalized_text = match normalize_mcp_pane_input(text, press_enter) {
                    Ok(t) => t,
                    Err(why) => return jsonrpc_err(id, ERR_INVALID_PARAMS, why),
                };
                let Some(live) = self.live.as_ref() else {
                    return tool_err(
                        id,
                        &McpToolError::new(
                            "capability_disabled",
                            "MCP input into live terminal panes (send_to_pane) is disabled in Settings.",
                        ),
                    );
                };
                let status = live.bridge_status();
                if !status.live_connected
                    || status.mode != McpBridgeMode::Act
                    || !status.send_to_pane
                {
                    return tool_err(
                        id,
                        &McpToolError::new(
                            "capability_disabled",
                            "MCP input into live terminal panes (send_to_pane) is disabled in Settings.",
                        ),
                    );
                }
                match live.send_to_pane(pane_id, &normalized_text, press_enter) {
                    Ok(out) => match serde_json::to_string_pretty(&out) {
                        Ok(text) => tool_ok(id, text),
                        Err(e) => jsonrpc_err(id, ERR_INTERNAL, &e.to_string()),
                    },
                    Err(err) => tool_err(id, &err),
                }
            }
            "sftp_write_file" => {
                let (pane_id, bookmark_id, path) = match parse_sftp_file_mutation_target(args) {
                    Ok(v) => v,
                    Err(why) => return jsonrpc_err(id, ERR_INVALID_PARAMS, &why),
                };
                let Some(content) = args.get("content").and_then(Value::as_str) else {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        "sftp_write_file requires a string 'content' argument",
                    );
                };
                if content.len() > MAX_SFTP_WRITE_BYTES {
                    return jsonrpc_err(
                        id,
                        ERR_INVALID_PARAMS,
                        "'content' exceeds maximum 262144 byte limit",
                    );
                }
                let overwrite = match parse_optional_bool(args, "overwrite") {
                    Ok(v) => v,
                    Err(why) => return jsonrpc_err(id, ERR_INVALID_PARAMS, &why),
                };
                let Some(live) = self.live.as_ref() else {
                    return tool_err(
                        id,
                        &McpToolError::new(
                            "capability_disabled",
                            "MCP SFTP file writes and deletes are disabled in Settings.",
                        ),
                    );
                };
                let status = live.bridge_status();
                if !status.live_connected || status.mode != McpBridgeMode::Act || !status.sftp_write
                {
                    return tool_err(
                        id,
                        &McpToolError::new(
                            "capability_disabled",
                            "MCP SFTP file writes and deletes are disabled in Settings.",
                        ),
                    );
                }
                match live.sftp_write_file(pane_id, bookmark_id, path, content, overwrite) {
                    Ok(out) => match serde_json::to_string_pretty(&out) {
                        Ok(text) => tool_ok(id, text),
                        Err(e) => jsonrpc_err(id, ERR_INTERNAL, &e.to_string()),
                    },
                    Err(err) => tool_err(id, &err),
                }
            }
            "sftp_delete" => {
                let (pane_id, bookmark_id, path) = match parse_sftp_file_mutation_target(args) {
                    Ok(v) => v,
                    Err(why) => return jsonrpc_err(id, ERR_INVALID_PARAMS, &why),
                };
                let Some(live) = self.live.as_ref() else {
                    return tool_err(
                        id,
                        &McpToolError::new(
                            "capability_disabled",
                            "MCP SFTP file writes and deletes are disabled in Settings.",
                        ),
                    );
                };
                let status = live.bridge_status();
                if !status.live_connected || status.mode != McpBridgeMode::Act || !status.sftp_write
                {
                    return tool_err(
                        id,
                        &McpToolError::new(
                            "capability_disabled",
                            "MCP SFTP file writes and deletes are disabled in Settings.",
                        ),
                    );
                }
                match live.sftp_delete(pane_id, bookmark_id, path) {
                    Ok(out) => match serde_json::to_string_pretty(&out) {
                        Ok(text) => tool_ok(id, text),
                        Err(e) => jsonrpc_err(id, ERR_INTERNAL, &e.to_string()),
                    },
                    Err(err) => tool_err(id, &err),
                }
            }
            _ => jsonrpc_err(id, ERR_INVALID_PARAMS, "Unknown tool"),
        }
    }

    /// Run the blocking line-delimited JSON-RPC 2.0 server loop over `reader` and `writer`.
    pub fn serve_stdio<R: BufRead, W: Write>(&self, reader: R, writer: W) -> std::io::Result<()> {
        let locked = Mutex::new(writer);
        self.serve_stdio_with_writer(reader, &locked)
    }

    /// Run the blocking line-delimited JSON-RPC 2.0 server loop using a shared mutex-protected
    /// writer so live push notifications (`notifications/tools/list_changed`) can be emitted
    /// concurrently without interleaving stdout lines.
    pub fn serve_stdio_with_writer<R: BufRead, W: Write>(
        &self,
        mut reader: R,
        writer: &Mutex<W>,
    ) -> std::io::Result<()> {
        loop {
            match read_bounded_line_inner(&mut reader, MAX_MCP_LINE_BYTES) {
                Ok(None) => break,
                Ok(Some(line)) => {
                    if let Some(resp) = self.handle_message(&line) {
                        write_notification(writer, &resp)?;
                    }
                }
                Err((McpFrameError::LineTooLong, terminated)) => {
                    let err = jsonrpc_err(
                        Value::Null,
                        ERR_INVALID_REQUEST,
                        "Message exceeded 1 MiB line limit",
                    );
                    write_notification(writer, &err)?;
                    if !terminated {
                        break;
                    }
                }
                Err((McpFrameError::Utf8, _)) => {
                    let err = jsonrpc_err(Value::Null, ERR_PARSE, "Invalid UTF-8");
                    write_notification(writer, &err)?;
                }
                Err((McpFrameError::Io(e), _)) => return Err(e),
            }
        }
        Ok(())
    }
}

fn server_tools_schema(status: &McpBridgeStatus) -> Value {
    let include_live_read = status.live_connected && status.mode != McpBridgeMode::Off;
    let include_sftp_read = include_live_read && status.sftp_read;
    let include_ops_meta = include_live_read && status.ops_meta;
    let include_act = status.live_connected && status.mode == McpBridgeMode::Act;
    let include_send_to_pane = include_act && status.send_to_pane;
    let include_sftp_write = include_act && status.sftp_write;
    let mut tools = vec![
        json!({
            "name": "list_bookmarks",
            "description": "List saved connection bookmarks (read-only metadata; secrets and keys are omitted).",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "search_bookmarks",
            "description": "Search saved bookmarks by title, host, user, or tag (read-only metadata; zero secrets).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Search query text"
                    }
                },
                "required": ["query"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "list_profiles",
            "description": "List named terminal profiles (non-secret metadata only).",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "list_quick_commands",
            "description": "List saved quick commands: name, description and whether Enter is pressed (read-only; the command text is not included).",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "get_bridge_status",
            "description": "Report whether the live NekoTerm GUI bridge is connected, its current mode, and active capabilities.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
    ];

    if include_live_read {
        tools.push(json!({
            "name": "list_panes",
            "description": "List open non-Private terminal panes across running NekoTerm windows.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }));
        tools.push(json!({
            "name": "read_pane_output",
            "description": "Read bounded recent scrollback and visible screen output from a non-Private terminal pane (refused when input is hidden).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pane_id": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Pane identifier returned by list_panes"
                    },
                    "max_lines": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 5000,
                        "description": "Maximum number of lines to return (default 200)"
                    },
                    "max_bytes": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 262144,
                        "description": "Maximum UTF-8 bytes to return (default 65536, hard cap 262144)"
                    },
                    "raw_ansi": {
                        "type": "boolean",
                        "description": "Reserved compatibility flag; output is read from decoded terminal cells and always strips control and BiDi formatting characters."
                    }
                },
                "required": ["pane_id"],
                "additionalProperties": false
            }
        }));
        tools.push(json!({
            "name": "read_last_command",
            "description": "Read the last finished command's output and exit code captured by OSC 133 shell integration from a non-Private pane.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pane_id": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Pane identifier returned by list_panes"
                    },
                    "max_bytes": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 262144,
                        "description": "Maximum UTF-8 bytes to return (default 65536, hard cap 262144)"
                    },
                    "raw_ansi": {
                        "type": "boolean",
                        "description": "Reserved compatibility flag; output is read from decoded terminal cells and always strips control and BiDi formatting characters."
                    }
                },
                "required": ["pane_id"],
                "additionalProperties": false
            }
        }));
    }

    if include_sftp_read {
        tools.push(json!({
            "name": "sftp_list",
            "description": "List a remote directory over an active non-Private SSH session's SFTP channel (read-only; never opens a new SSH connection).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pane_id": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Active non-Private SSH pane identifier"
                    },
                    "bookmark_id": {
                        "type": "string",
                        "description": "Bookmark identifier with an active non-Private SSH session"
                    },
                    "path": {
                        "type": "string",
                        "description": "Remote directory path to list"
                    },
                    "max_entries": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 2000,
                        "description": "Maximum directory entries to return (default 500, max 2000)"
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            }
        }));
        tools.push(json!({
            "name": "sftp_read_file",
            "description": "Read a bounded in-memory text preview of a remote regular file over an active non-Private SSH session (max 256 KiB; refuses binary/non-regular files; never dials on demand).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pane_id": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Active non-Private SSH pane identifier"
                    },
                    "bookmark_id": {
                        "type": "string",
                        "description": "Bookmark identifier with an active non-Private SSH session"
                    },
                    "path": {
                        "type": "string",
                        "description": "Remote regular file path to read"
                    },
                    "max_bytes": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 262144,
                        "description": "Maximum UTF-8 bytes to return (default 65536, hard cap 262144)"
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            }
        }));
    }

    if include_ops_meta {
        tools.push(json!({
            "name": "list_discovered_hosts",
            "description": "List hosts discovered from configured discovery sources (Tailscale, local VMs, and opt-in AWS EC2/SSM; non-secret metadata only).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source": {
                        "type": "string",
                        "description": "Optional source filter: tailscale, local_vm, aws_ec2, aws_ssm, or aws"
                    }
                },
                "additionalProperties": false
            }
        }));
        tools.push(json!({
            "name": "list_tunnels",
            "description": "List active SSH port forwards (local, remote, dynamic) across open non-Private SSH sessions.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }));
        tools.push(json!({
            "name": "get_fleet_diff",
            "description": "Return sanitized Live Broadcast Fleet Diff status, clustering summary, and bounded diff snippets for non-Private panes.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }));
    }

    if include_act {
        tools.push(json!({
            "name": "open_session",
            "description": "Open a saved bookmark session tab in NekoTerm after user approval (Read + Act mode; respects Observe mode and Prod Shield).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "bookmark_id": {
                        "type": "string",
                        "description": "Saved bookmark identifier to open"
                    },
                    "focus": {
                        "type": "boolean",
                        "description": "Whether to switch to the opened tab (default true)"
                    }
                },
                "required": ["bookmark_id"],
                "additionalProperties": false
            }
        }));
        tools.push(json!({
            "name": "ssh_exec",
            "description": "Run a single bounded non-interactive command over an existing non-Private SSH connection after user approval (Read + Act mode; respects Observe mode and Prod Shield).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pane_id": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Active non-Private SSH pane identifier"
                    },
                    "bookmark_id": {
                        "type": "string",
                        "description": "Bookmark identifier with an active non-Private SSH session"
                    },
                    "command": {
                        "type": "string",
                        "maxLength": 16384,
                        "description": "Non-interactive remote command to execute (max 16 KiB)"
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 300,
                        "description": "Wall-clock timeout in seconds (default 30, max 300)"
                    },
                    "max_bytes": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 262144,
                        "description": "Maximum combined stdout+stderr bytes to capture (default 65536, hard cap 262144)"
                    }
                },
                "required": ["command"],
                "additionalProperties": false
            }
        }));
    }

    if include_send_to_pane {
        tools.push(json!({
            "name": "send_to_pane",
            "description": "Send text input (and optional Enter) into a live non-Private, non-Observe, non-hidden-input terminal pane after user approval (Read + Act opt-in; respects Prod Shield).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pane_id": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Live non-Private terminal pane identifier returned by list_panes"
                    },
                    "text": {
                        "type": "string",
                        "maxLength": 16384,
                        "description": "Text to send to the terminal pane (max 16 KiB; no NUL bytes; may be empty only if press_enter is true)"
                    },
                    "press_enter": {
                        "type": "boolean",
                        "description": "Whether to press Enter after sending text (default false)"
                    }
                },
                "required": ["pane_id", "text"],
                "additionalProperties": false
            }
        }));
    }

    if include_sftp_write {
        tools.push(json!({
            "name": "sftp_write_file",
            "description": "Atomically write a UTF-8 file (max 256 KiB) over an active non-Private SSH session after user approval (creates a sibling temp file with CREAT|EXCL and renames safely; refuses symlinks; never dials on demand).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pane_id": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Active non-Private SSH pane identifier"
                    },
                    "bookmark_id": {
                        "type": "string",
                        "description": "Bookmark identifier with an active non-Private SSH session"
                    },
                    "path": {
                        "type": "string",
                        "description": "Remote regular file path to create or replace (max 4096 bytes; no NUL or control characters)"
                    },
                    "content": {
                        "type": "string",
                        "maxLength": 262144,
                        "description": "UTF-8 file content to write (max 256 KiB)"
                    },
                    "overwrite": {
                        "type": "boolean",
                        "description": "Whether to atomically replace an existing regular file via posix-rename (default false; always refuses symlinks)"
                    }
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }
        }));
        tools.push(json!({
            "name": "sftp_delete",
            "description": "Delete a single remote regular file over an active non-Private SSH session after user approval (regular files only; refuses directories, symlinks, and '/'; requires typing DELETE on Production hosts; never dials on demand).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pane_id": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Active non-Private SSH pane identifier"
                    },
                    "bookmark_id": {
                        "type": "string",
                        "description": "Bookmark identifier with an active non-Private SSH session"
                    },
                    "path": {
                        "type": "string",
                        "description": "Remote regular file path to delete (max 4096 bytes; no NUL or control characters; refuses '/')"
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            }
        }));
    }

    Value::Array(tools)
}

// ---------------------------------------------------------------------------
// Opt-in External MCP Client
// ---------------------------------------------------------------------------

/// Configuration of one user-configured external stdio MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub id: String,
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// Disabled by default. Must be `true` AND `confirmed` before NekoTerm will spawn it.
    #[serde(default)]
    pub enabled: bool,
    /// Explicitly confirmed by the user on this machine; never auto-enabled.
    #[serde(default)]
    pub confirmed: bool,
}

impl McpServerConfig {
    pub fn validate(&self) -> Result<(), String> {
        let name = self.name.trim();
        let cmd = self.command.trim();
        if self.id.trim().is_empty() || self.id.len() > 128 || self.id.chars().any(char::is_control)
        {
            return Err("MCP server id is empty or invalid".into());
        }
        if name.is_empty() || name.chars().count() > 100 || name.chars().any(char::is_control) {
            return Err("MCP server name must be 1 to 100 printable characters".into());
        }
        if cmd.is_empty() || cmd.len() > 1024 || cmd.chars().any(char::is_control) {
            return Err("MCP server command is empty or invalid".into());
        }
        if self.args.len() > 64
            || self
                .args
                .iter()
                .any(|a| a.len() > 1024 || a.chars().any(char::is_control))
        {
            return Err("MCP server arguments exceed limits or contain control characters".into());
        }
        Ok(())
    }

    pub fn may_spawn(&self) -> bool {
        self.enabled && self.confirmed && self.validate().is_ok()
    }
}

/// Parse and validate the machine-local `ui.mcp_servers` JSON array.
pub fn parse_mcp_servers_json(raw: &str) -> Result<Vec<McpServerConfig>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let list: Vec<McpServerConfig> = serde_json::from_str(trimmed)
        .map_err(|_| "MCP server list is not valid JSON".to_string())?;
    if list.len() > MAX_MCP_SERVERS {
        return Err(format!(
            "at most {MAX_MCP_SERVERS} MCP servers may be configured"
        ));
    }
    for s in &list {
        s.validate()?;
    }
    Ok(list)
}

/// The stored server list read entry by entry: the entries that are usable, and the ones that
/// are not (kept as they were written, with the reason), so a bad entry neither hides the good
/// ones nor is lost when the list is saved again.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedMcpServers {
    pub servers: Vec<McpServerConfig>,
    pub invalid: Vec<(Value, String)>,
}

/// Like [`parse_mcp_servers_json`], but one invalid entry does not fail the whole list. `Err`
/// only when the text is not a JSON list at all; the caller must then leave the stored text alone.
/// Only the first [`MAX_MCP_SERVERS`] usable entries are kept as servers; any more are returned as
/// unusable (so a list that grew past the limit still shows what it can, and can be trimmed).
pub fn parse_mcp_servers_lenient(raw: &str) -> Result<ParsedMcpServers, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(ParsedMcpServers {
            servers: Vec::new(),
            invalid: Vec::new(),
        });
    }
    let list: Vec<Value> = serde_json::from_str(trimmed)
        .map_err(|_| "MCP server list is not valid JSON".to_string())?;
    let mut servers = Vec::new();
    let mut invalid = Vec::new();
    for v in list {
        let id = v
            .get("id")
            .and_then(Value::as_str)
            .map(|s| s.chars().take(40).collect::<String>())
            .unwrap_or_default();
        let checked = serde_json::from_value::<McpServerConfig>(v.clone())
            .map_err(|_| "it is not a valid entry".to_string())
            .and_then(|s| s.validate().map(|()| s));
        match checked {
            Ok(s) if servers.len() < MAX_MCP_SERVERS => servers.push(s),
            Ok(_) => invalid.push((
                v,
                format!("entry {id:?}: more than {MAX_MCP_SERVERS} servers; not used"),
            )),
            Err(why) => invalid.push((v, format!("entry {id:?}: {why}"))),
        }
    }
    Ok(ParsedMcpServers { servers, invalid })
}

/// Tool advertised by an external MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpToolInfo {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, rename = "inputSchema")]
    pub input_schema: Value,
}

/// Bounded result returned by `tools/call`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpToolResult {
    pub text: String,
    pub is_error: bool,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpClientError {
    NotEnabledOrConfirmed,
    InvalidConfig(String),
    Timeout,
    Spawn(String),
    Io(String),
    Protocol(String),
    Rpc { code: i64, message: String },
}

impl fmt::Display for McpClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            McpClientError::NotEnabledOrConfirmed => {
                write!(f, "MCP server is not both enabled and user-confirmed.")
            }
            McpClientError::InvalidConfig(why) => write!(f, "Invalid MCP server config: {why}"),
            McpClientError::Timeout => write!(f, "MCP server request timed out."),
            McpClientError::Spawn(why) => write!(f, "Could not start MCP server: {why}"),
            McpClientError::Io(why) => write!(f, "MCP I/O error: {why}"),
            McpClientError::Protocol(why) => write!(f, "MCP protocol error: {why}"),
            McpClientError::Rpc { code, message } => write!(f, "MCP error ({code}): {message}"),
        }
    }
}

impl std::error::Error for McpClientError {}

/// Synchronous JSON-RPC 2.0 client session over any line-oriented reader/writer pair.
///
/// Used both in unit tests (in-memory streams) and by [`McpClient`] (child stdio).
pub struct McpTransport<R, W> {
    next_id: u64,
    read_line: R,
    write_line: W,
}

impl<R, W> McpTransport<R, W>
where
    R: FnMut(Duration) -> Result<Option<String>, McpClientError>,
    W: FnMut(&str) -> Result<(), McpClientError>,
{
    pub fn new(read_line: R, write_line: W) -> Self {
        Self {
            next_id: 1,
            read_line,
            write_line,
        }
    }

    fn request(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, McpClientError> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        })
        .to_string();
        (self.write_line)(&msg)?;

        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(McpClientError::Timeout);
            }
            let Some(line) = (self.read_line)(left)? else {
                return Err(McpClientError::Io("MCP server closed stdout".into()));
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let val: Value = serde_json::from_str(trimmed)
                .map_err(|_| McpClientError::Protocol("invalid JSON from MCP server".into()))?;
            let Some(obj) = val.as_object() else {
                return Err(McpClientError::Protocol("expected JSON object".into()));
            };
            // Skip asynchronous server notifications that carry no `id`.
            let Some(resp_id) = obj.get("id") else {
                continue;
            };
            if resp_id.as_u64() != Some(id) {
                continue;
            }
            if let Some(err) = obj.get("error") {
                let code = err
                    .get("code")
                    .and_then(Value::as_i64)
                    .unwrap_or(ERR_INTERNAL);
                let raw_message = err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown MCP error");
                let cleaned = crate::stream::text::clean_line(raw_message, 240);
                let message = if cleaned.is_empty() {
                    "unknown MCP error".to_string()
                } else {
                    cleaned
                };
                return Err(McpClientError::Rpc { code, message });
            }
            return obj
                .get("result")
                .cloned()
                .ok_or_else(|| McpClientError::Protocol("missing result field".into()));
        }
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<(), McpClientError> {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        })
        .to_string();
        (self.write_line)(&msg)
    }

    /// Perform MCP `initialize` + `notifications/initialized` handshake.
    pub fn initialize(&mut self, timeout: Duration) -> Result<(), McpClientError> {
        let _ = self.request(
            "initialize",
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {
                    "name": "nekoterm",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
            timeout,
        )?;
        self.notify("notifications/initialized", json!({}))
    }

    /// Query `tools/list` from the MCP server.
    pub fn list_tools(&mut self, timeout: Duration) -> Result<Vec<McpToolInfo>, McpClientError> {
        let res = self.request("tools/list", json!({}), timeout)?;
        let Some(arr) = res.get("tools").and_then(Value::as_array) else {
            return Err(McpClientError::Protocol(
                "tools/list response missing 'tools' array".into(),
            ));
        };
        let mut out = Vec::with_capacity(arr.len().min(256));
        for item in arr.iter().take(256) {
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if name.is_empty() {
                continue;
            }
            let description = item
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(500)
                .collect();
            let input_schema = item.get("inputSchema").cloned().unwrap_or(json!({}));
            out.push(McpToolInfo {
                name: name.to_string(),
                description,
                input_schema,
            });
        }
        Ok(out)
    }

    /// Invoke a tool via `tools/call`, bounding the returned text to [`MAX_MCP_TOOL_OUTPUT_BYTES`].
    pub fn call_tool(
        &mut self,
        name: &str,
        arguments: Value,
        timeout: Duration,
    ) -> Result<McpToolResult, McpClientError> {
        let res = self.request(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments,
            }),
            timeout,
        )?;
        let is_error = res.get("isError").and_then(Value::as_bool).unwrap_or(false);
        let mut text = String::new();
        let mut truncated = false;
        if let Some(content) = res.get("content").and_then(Value::as_array) {
            for part in content {
                let piece = if let Some(t) = part.get("text").and_then(Value::as_str) {
                    t.to_string()
                } else {
                    part.to_string()
                };
                if !text.is_empty() && !piece.is_empty() {
                    if text.len() < MAX_MCP_TOOL_OUTPUT_BYTES {
                        text.push('\n');
                    } else {
                        truncated = true;
                        break;
                    }
                }
                let remaining = MAX_MCP_TOOL_OUTPUT_BYTES.saturating_sub(text.len());
                if piece.len() > remaining {
                    let mut end = remaining;
                    while !piece.is_char_boundary(end) {
                        end = end.saturating_sub(1);
                    }
                    text.push_str(&piece[..end]);
                    truncated = true;
                    break;
                } else {
                    text.push_str(&piece);
                }
            }
        } else {
            let fallback = res.to_string();
            if fallback.len() > MAX_MCP_TOOL_OUTPUT_BYTES {
                let mut end = MAX_MCP_TOOL_OUTPUT_BYTES;
                while !fallback.is_char_boundary(end) {
                    end = end.saturating_sub(1);
                }
                text = fallback[..end].to_string();
                truncated = true;
            } else {
                text = fallback;
            }
        }
        Ok(McpToolResult {
            text,
            is_error,
            truncated,
        })
    }
}

fn build_stdio_command(config: &McpServerConfig) -> Command {
    let mut cmd = crate::platform::child_command(config.command.trim());
    cmd.args(&config.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Dedicated process group so teardown kills wrapper grandchildren (npx/uvx) too.
        cmd.process_group(0);
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    cmd
}

fn kill_child_process_group(child: &mut Child) {
    #[cfg(unix)]
    {
        let pid = child.id() as libc::pid_t;
        if pid > 0 {
            unsafe {
                libc::killpg(pid, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Writes lines to a child's stdin on a thread of its own, so a child that does not read cannot
/// block the caller.
pub(crate) struct LineWriter {
    tx: mpsc::Sender<(String, mpsc::SyncSender<Result<(), String>>)>,
}

impl LineWriter {
    pub(crate) fn spawn<W: Write + Send + 'static>(mut w: W) -> Result<LineWriter, McpClientError> {
        let (tx, rx) = mpsc::channel::<(String, mpsc::SyncSender<Result<(), String>>)>();
        std::thread::Builder::new()
            .name("mcp-stdin".into())
            .stack_size(crate::IO_THREAD_STACK)
            .spawn(move || {
                while let Ok((line, ack)) = rx.recv() {
                    let res = writeln!(w, "{line}")
                        .and_then(|()| w.flush())
                        .map_err(|e| e.to_string());
                    let failed = res.is_err();
                    let _ = ack.send(res);
                    if failed {
                        break;
                    }
                }
            })
            .map_err(|e| {
                McpClientError::Spawn(format!("failed to start MCP writer thread: {e}"))
            })?;
        Ok(LineWriter { tx })
    }

    pub(crate) fn write_line(&self, line: &str, timeout: Duration) -> Result<(), McpClientError> {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        self.tx
            .send((line.to_string(), ack_tx))
            .map_err(|_| McpClientError::Io("MCP stdin closed".into()))?;
        match ack_rx.recv_timeout(timeout) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(McpClientError::Io(e)),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(McpClientError::Timeout),
            Err(_) => Err(McpClientError::Io("MCP stdin closed".into())),
        }
    }
}

/// Active stdio MCP child process client. Kills and reaps the child process on drop or timeout.
pub struct McpClient {
    child: Child,
    reaped: bool,
    stdin: Option<LineWriter>,
    rx: mpsc::Receiver<Result<Option<String>, McpFrameError>>,
    next_id: u64,
}

impl McpClient {
    /// Spawn and initialize an opt-in stdio MCP server.
    ///
    /// Refuses unless `config.enabled && config.confirmed`.
    pub fn connect_stdio(
        config: &McpServerConfig,
        timeout: Duration,
    ) -> Result<McpClient, McpClientError> {
        config.validate().map_err(McpClientError::InvalidConfig)?;
        if !config.may_spawn() {
            return Err(McpClientError::NotEnabledOrConfirmed);
        }

        let mut cmd = build_stdio_command(config);
        let mut child = cmd
            .spawn()
            .map_err(|e| McpClientError::Spawn(e.to_string()))?;

        let Some(stdin) = child.stdin.take() else {
            kill_child_process_group(&mut child);
            return Err(McpClientError::Spawn("missing child stdin".into()));
        };
        let Some(stdout) = child.stdout.take() else {
            kill_child_process_group(&mut child);
            return Err(McpClientError::Spawn("missing child stdout".into()));
        };

        let (tx, rx) = mpsc::sync_channel(64);
        let _reader_thread = std::thread::Builder::new()
            .name("mcp-stdout".into())
            .stack_size(crate::IO_THREAD_STACK)
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                loop {
                    let res = read_bounded_line_inner(&mut reader, MAX_MCP_LINE_BYTES);
                    let done = match &res {
                        Ok(None) => true,
                        Ok(Some(_)) => false,
                        Err((McpFrameError::Io(_), _)) => true,
                        Err((_, terminated)) => !*terminated,
                    };
                    let item = res.map_err(|(e, _)| e);
                    if tx.send(item).is_err() || done {
                        break;
                    }
                }
            })
            .map_err(|e| {
                kill_child_process_group(&mut child);
                McpClientError::Spawn(format!("failed to start MCP reader thread: {e}"))
            })?;

        let writer = match LineWriter::spawn(BufWriter::new(stdin)) {
            Ok(w) => w,
            Err(e) => {
                kill_child_process_group(&mut child);
                return Err(e);
            }
        };
        let mut client = McpClient {
            child,
            reaped: false,
            stdin: Some(writer),
            rx,
            next_id: 1,
        };
        if let Err(e) = client.initialize(timeout) {
            client.kill_and_reap();
            return Err(e);
        }
        Ok(client)
    }

    fn kill_and_reap(&mut self) {
        if self.reaped {
            return;
        }
        self.stdin.take();
        kill_child_process_group(&mut self.child);
        self.reaped = true;
    }

    fn with_transport<T>(
        &mut self,
        f: impl FnOnce(
            &mut McpTransport<
                &mut dyn FnMut(Duration) -> Result<Option<String>, McpClientError>,
                &mut dyn FnMut(&str) -> Result<(), McpClientError>,
            >,
        ) -> Result<T, McpClientError>,
    ) -> Result<T, McpClientError> {
        let rx = &self.rx;
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| McpClientError::Io("MCP stdin closed".into()))?;
        let mut read_fn = |wait: Duration| -> Result<Option<String>, McpClientError> {
            match rx.recv_timeout(wait) {
                Ok(Ok(line)) => Ok(line),
                Ok(Err(e)) => Err(McpClientError::Io(e.to_string())),
                Err(mpsc::RecvTimeoutError::Timeout) => Err(McpClientError::Timeout),
                Err(mpsc::RecvTimeoutError::Disconnected) => Ok(None),
            }
        };
        let mut write_fn = |line: &str| -> Result<(), McpClientError> {
            stdin.write_line(line, MCP_WRITE_TIMEOUT)
        };
        let mut transport = McpTransport {
            next_id: self.next_id,
            read_line: &mut read_fn
                as &mut dyn FnMut(Duration) -> Result<Option<String>, McpClientError>,
            write_line: &mut write_fn as &mut dyn FnMut(&str) -> Result<(), McpClientError>,
        };
        let res = f(&mut transport);
        self.next_id = transport.next_id;
        if matches!(res, Err(McpClientError::Timeout)) {
            self.kill_and_reap();
        }
        res
    }

    fn initialize(&mut self, timeout: Duration) -> Result<(), McpClientError> {
        self.with_transport(|t| t.initialize(timeout))
    }

    pub fn list_tools(&mut self) -> Result<Vec<McpToolInfo>, McpClientError> {
        self.with_transport(|t| t.list_tools(MCP_LIST_TOOLS_TIMEOUT))
    }

    pub fn call_tool(
        &mut self,
        name: &str,
        arguments: Value,
    ) -> Result<McpToolResult, McpClientError> {
        self.with_transport(|t| t.call_tool(name, arguments, MCP_CALL_TOOL_TIMEOUT))
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn the_lenient_parse_keeps_the_first_sixteen_and_reports_the_rest() {
        let one = |i: usize| json!({"id": format!("s{i}"), "name": "n", "command": "c", "args": [], "enabled": false, "confirmed": false});
        let raw = Value::Array((0..MAX_MCP_SERVERS + 4).map(one).collect()).to_string();
        let p = parse_mcp_servers_lenient(&raw).expect("a long list is not a failed parse");
        assert_eq!(p.servers.len(), MAX_MCP_SERVERS);
        assert_eq!(p.invalid.len(), 4);
    }

    #[test]
    fn the_initialize_handshake_gets_time_for_a_first_package_download() {
        // `npx -y` / `uvx` fetch the server on first use; 5 s (the tools/list limit) is not enough.
        assert!(MCP_INITIALIZE_TIMEOUT >= Duration::from_secs(30));
        assert!(MCP_INITIALIZE_TIMEOUT > MCP_LIST_TOOLS_TIMEOUT);
    }

    #[test]
    fn a_child_that_does_not_read_stdin_times_out_the_write() {
        struct Stuck;
        impl Write for Stuck {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                // A full pipe: the write waits (here for 3 s, then gives up).
                std::thread::sleep(Duration::from_secs(3));
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let w = LineWriter::spawn(Stuck).unwrap();
        let t0 = Instant::now();
        let r = w.write_line("{}", Duration::from_millis(200));
        assert_eq!(r, Err(McpClientError::Timeout));
        assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
    }

    struct FakeData;
    impl McpDataSource for FakeData {
        fn list_bookmarks(&self) -> Result<Vec<McpBookmark>, String> {
            Ok(vec![
                McpBookmark {
                    id: "bm-1".into(),
                    title: "Prod API".into(),
                    protocol: "ssh".into(),
                    host: "prod.example.invalid".into(),
                    port: Some(22),
                    user: "deploy".into(),
                    group: Some("Production".into()),
                    tags: vec!["linux".into()],
                },
                McpBookmark {
                    id: "bm-2".into(),
                    title: "Router Console".into(),
                    protocol: "serial".into(),
                    host: "/dev/ttyUSB0".into(),
                    port: None,
                    user: String::new(),
                    group: None,
                    tags: vec![],
                },
            ])
        }

        fn search_bookmarks(&self, query: &str) -> Result<Vec<McpBookmark>, String> {
            let q = query.to_lowercase();
            Ok(self
                .list_bookmarks()?
                .into_iter()
                .filter(|b| {
                    b.title.to_lowercase().contains(&q)
                        || b.host.to_lowercase().contains(&q)
                        || b.tags.iter().any(|t| t.to_lowercase().contains(&q))
                })
                .collect())
        }

        fn list_profiles(&self) -> Result<Vec<McpProfile>, String> {
            Ok(vec![McpProfile {
                id: "pf-1".into(),
                name: "Default".into(),
                theme_id: Some("tokyo-night".into()),
                font_family: Some("JetBrains Mono".into()),
                font_size: Some(14.0),
            }])
        }

        fn list_quick_commands(&self) -> Result<Vec<McpQuickCommand>, String> {
            Ok(vec![McpQuickCommand {
                id: "qc-1".into(),
                name: "Disk usage".into(),
                description: "Check mounted filesystems".into(),
                press_enter: true,
            }])
        }
    }

    #[test]
    fn bounded_line_reader_enforces_max_bytes() {
        let ok_data = b"{\"jsonrpc\":\"2.0\"}\nsecond\n";
        let mut r = Cursor::new(&ok_data[..]);
        assert_eq!(
            read_bounded_line(&mut r, 64).unwrap().as_deref(),
            Some("{\"jsonrpc\":\"2.0\"}")
        );
        assert_eq!(
            read_bounded_line(&mut r, 64).unwrap().as_deref(),
            Some("second")
        );
        assert_eq!(read_bounded_line(&mut r, 64).unwrap(), None);

        let too_big = format!("{}\nafter\n", "x".repeat(200));
        let mut r2 = Cursor::new(too_big.as_bytes());
        assert!(matches!(
            read_bounded_line(&mut r2, 100),
            Err(McpFrameError::LineTooLong)
        ));
        // Stream stays aligned for the next line after draining the oversized one.
        assert_eq!(
            read_bounded_line(&mut r2, 100).unwrap().as_deref(),
            Some("after")
        );
    }

    #[test]
    fn server_handles_initialize_tools_and_malformed_json() {
        let srv = McpServer::new(FakeData);

        // Malformed JSON -> -32700
        let bad: Value = serde_json::from_str(&srv.handle_message("{broken").unwrap()).unwrap();
        assert_eq!(bad["error"]["code"], ERR_PARSE);

        // Missing method -> -32600
        let invalid: Value =
            serde_json::from_str(&srv.handle_message(r#"{"jsonrpc":"2.0","id":1}"#).unwrap())
                .unwrap();
        assert_eq!(invalid["error"]["code"], ERR_INVALID_REQUEST);

        // Unknown method -> -32601
        let unknown: Value = serde_json::from_str(
            &srv.handle_message(r#"{"jsonrpc":"2.0","id":2,"method":"tools/nope"}"#)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(unknown["error"]["code"], ERR_METHOD_NOT_FOUND);

        // Notification -> no response
        assert!(
            srv.handle_message(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
                .is_none()
        );

        // Initialize
        let init: Value = serde_json::from_str(
            &srv.handle_message(r#"{"jsonrpc":"2.0","id":3,"method":"initialize","params":{}}"#)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(init["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);
        assert_eq!(init["result"]["serverInfo"]["name"], "nekoterm");

        // tools/list
        let list: Value = serde_json::from_str(
            &srv.handle_message(r#"{"jsonrpc":"2.0","id":4,"method":"tools/list"}"#)
                .unwrap(),
        )
        .unwrap();
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec![
                "list_bookmarks",
                "search_bookmarks",
                "list_profiles",
                "list_quick_commands",
                "get_bridge_status",
            ]
        );
        assert_eq!(init["result"]["capabilities"]["tools"]["listChanged"], true);

        // tools/call list_bookmarks -> verify zero secrets fields
        let call_str = srv
            .handle_message(
                r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"list_bookmarks","arguments":{}}}"#,
            )
            .unwrap();
        assert!(!call_str.contains("password"));
        assert!(!call_str.contains("secret"));
        assert!(!call_str.contains("key_path"));
        let call: Value = serde_json::from_str(&call_str).unwrap();
        let text = call["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("Prod API"));
        assert!(text.contains("prod.example.invalid"));

        // tools/call search_bookmarks
        let search_str = srv
            .handle_message(
                r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"search_bookmarks","arguments":{"query":"serial"}}}"#,
            )
            .unwrap();
        let search: Value = serde_json::from_str(&search_str).unwrap();
        let text = search["result"]["content"][0]["text"].as_str().unwrap();
        assert!(!text.contains("Prod API"));
        assert!(!text.contains("Router Console"));
        let search_linux = srv
            .handle_message(
                r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"search_bookmarks","arguments":{"query":"linux"}}}"#,
            )
            .unwrap();
        assert!(search_linux.contains("Prod API"));
    }

    #[test]
    fn client_transport_roundtrip_with_in_memory_server() {
        let srv = McpServer::new(FakeData);
        let replies = std::rc::Rc::new(std::cell::RefCell::new(
            std::collections::VecDeque::<String>::new(),
        ));
        let replies_r = replies.clone();
        let replies_w = replies;

        // Drive an in-memory request/response loop against McpServer.
        let mut transport = McpTransport::new(
            move |_timeout| Ok(replies_r.borrow_mut().pop_front()),
            move |line| {
                if let Some(resp) = srv.handle_message(line) {
                    replies_w.borrow_mut().push_back(resp);
                }
                Ok(())
            },
        );

        transport.initialize(MCP_LIST_TOOLS_TIMEOUT).unwrap();
        let tools = transport.list_tools(MCP_LIST_TOOLS_TIMEOUT).unwrap();
        assert_eq!(tools.len(), 5);
        assert_eq!(tools[0].name, "list_bookmarks");
        assert_eq!(tools[4].name, "get_bridge_status");

        let res = transport
            .call_tool("list_profiles", json!({}), MCP_CALL_TOOL_TIMEOUT)
            .unwrap();
        assert!(!res.is_error);
        assert!(!res.truncated);
        assert!(res.text.contains("Tokyo") || res.text.contains("tokyo-night"));
    }

    #[test]
    fn client_refuses_unconfirmed_or_disabled_servers() {
        let unconfirmed = McpServerConfig {
            id: "s1".into(),
            name: "Local".into(),
            command: "echo".into(),
            args: vec![],
            enabled: true,
            confirmed: false,
        };
        assert!(matches!(
            McpClient::connect_stdio(&unconfirmed, MCP_LIST_TOOLS_TIMEOUT),
            Err(McpClientError::NotEnabledOrConfirmed)
        ));

        let disabled = McpServerConfig {
            enabled: false,
            confirmed: true,
            ..unconfirmed
        };
        assert!(matches!(
            McpClient::connect_stdio(&disabled, MCP_LIST_TOOLS_TIMEOUT),
            Err(McpClientError::NotEnabledOrConfirmed)
        ));
    }

    #[test]
    fn unterminated_ten_mib_stream_returns_line_too_long_without_draining_all() {
        use std::io::Read;

        struct TenMibZero {
            remaining: usize,
            read_bytes: usize,
        }
        impl Read for TenMibZero {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.remaining == 0 {
                    return Ok(0);
                }
                let n = buf.len().min(self.remaining);
                buf[..n].fill(b'a');
                self.remaining -= n;
                self.read_bytes += n;
                Ok(n)
            }
        }

        let inner = TenMibZero {
            remaining: 10 * 1024 * 1024,
            read_bytes: 0,
        };
        let mut reader = BufReader::with_capacity(4096, inner);
        let res = read_bounded_line(&mut reader, 1024);
        assert!(matches!(res, Err(McpFrameError::LineTooLong)));
        assert!(
            reader.get_ref().read_bytes < 100 * 1024,
            "drained too much of unterminated stream: {} bytes",
            reader.get_ref().read_bytes
        );

        // serve_stdio also closes cleanly after an unterminated overflow.
        let srv = McpServer::new(FakeData);
        let inner2 = TenMibZero {
            remaining: 10 * 1024 * 1024,
            read_bytes: 0,
        };
        let mut out = Vec::new();
        srv.serve_stdio(BufReader::with_capacity(8192, inner2), &mut out)
            .unwrap();
        let out_str = String::from_utf8(out).unwrap();
        assert_eq!(out_str.lines().count(), 1);
        assert!(out_str.contains("line limit"));
    }

    #[test]
    fn bounded_line_reader_retries_eintr() {
        use std::io::Read;

        struct EintrReader {
            data: &'static [u8],
            pos: usize,
            eintr_every: usize,
            calls: usize,
        }
        impl Read for EintrReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.calls += 1;
                if self.calls.is_multiple_of(self.eintr_every) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "simulated EINTR",
                    ));
                }
                if self.pos >= self.data.len() {
                    return Ok(0);
                }
                let n = buf.len().min(2).min(self.data.len() - self.pos);
                buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                self.pos += n;
                Ok(n)
            }
        }

        let mut reader = BufReader::new(EintrReader {
            data: b"{\"jsonrpc\":\"2.0\"}\n",
            pos: 0,
            eintr_every: 2,
            calls: 0,
        });
        assert_eq!(
            read_bounded_line(&mut reader, 128).unwrap().as_deref(),
            Some("{\"jsonrpc\":\"2.0\"}")
        );
        assert_eq!(read_bounded_line(&mut reader, 128).unwrap(), None);
    }

    #[test]
    fn rpc_error_message_strips_bidi_and_control_chars() {
        let mut sent = false;
        let mut t = McpTransport::new(
            move |_| {
                if !sent {
                    sent = true;
                    Ok(Some(
                        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"bad\u202Etxt\u200B\u001b[31merr"}}"#
                            .into(),
                    ))
                } else {
                    Ok(None)
                }
            },
            |_| Ok(()),
        );
        let err = t.initialize(MCP_LIST_TOOLS_TIMEOUT).unwrap_err();
        match err {
            McpClientError::Rpc { code, message } => {
                assert_eq!(code, -32000);
                assert!(!message.contains('\u{202E}'));
                assert!(!message.contains('\u{200B}'));
                assert!(!message.chars().any(char::is_control));
                assert!(message.contains("badtxt"));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn connect_stdio_command_strips_ai_api_key_env() {
        use crate::spec::AI_API_KEY_ENV;
        let cfg = McpServerConfig {
            id: "s1".into(),
            name: "Local".into(),
            command: "echo".into(),
            args: vec!["ok".into()],
            enabled: true,
            confirmed: true,
        };
        let cmd = build_stdio_command(&cfg);
        assert!(
            cmd.get_envs()
                .any(|(k, v)| k == AI_API_KEY_ENV && v.is_none()),
            "expected {AI_API_KEY_ENV} to be explicitly removed from child Command env"
        );
    }

    struct FakeLive {
        connected: std::sync::atomic::AtomicBool,
        mode: Mutex<McpBridgeMode>,
        sftp_read: std::sync::atomic::AtomicBool,
        ops_meta: std::sync::atomic::AtomicBool,
        resources: std::sync::atomic::AtomicBool,
    }

    impl FakeLive {
        fn new(connected: bool, mode: McpBridgeMode) -> Self {
            Self {
                connected: std::sync::atomic::AtomicBool::new(connected),
                mode: Mutex::new(mode),
                sftp_read: std::sync::atomic::AtomicBool::new(false),
                ops_meta: std::sync::atomic::AtomicBool::new(false),
                resources: std::sync::atomic::AtomicBool::new(false),
            }
        }
    }

    impl McpLiveProvider for FakeLive {
        fn bridge_status(&self) -> McpBridgeStatus {
            let live_connected = self.connected.load(std::sync::atomic::Ordering::SeqCst);
            let mode = *self.mode.lock().unwrap();
            let sftp_read = live_connected
                && mode != McpBridgeMode::Off
                && self.sftp_read.load(std::sync::atomic::Ordering::SeqCst);
            let ops_meta = live_connected
                && mode != McpBridgeMode::Off
                && self.ops_meta.load(std::sync::atomic::Ordering::SeqCst);
            let resources = live_connected
                && mode != McpBridgeMode::Off
                && self.resources.load(std::sync::atomic::Ordering::SeqCst);
            let mut capabilities = vec!["offline_metadata".into()];
            if live_connected && mode != McpBridgeMode::Off {
                capabilities.push("live_read".into());
                if sftp_read {
                    capabilities.push("sftp_read".into());
                }
                if ops_meta {
                    capabilities.push("ops_meta".into());
                }
                if resources {
                    capabilities.push("resources".into());
                }
            }
            McpBridgeStatus {
                live_connected,
                mode,
                capabilities,
                sftp_read,
                ops_meta,
                resources,
                block_prod_act: false,
                send_to_pane: false,
                sftp_write: false,
            }
        }

        fn list_panes(&self) -> Result<Vec<McpPaneSummary>, McpToolError> {
            Ok(vec![McpPaneSummary {
                pane_id: 7,
                window_number: 1,
                tab_title: "app-01".into(),
                protocol: "ssh".into(),
                bookmark_id: None,
                host: Some("app-01.example.invalid".into()),
                user: Some("ops".into()),
                env_label: Some("Staging".into()),
                observe_mode: false,
                cwd: Some("/var/log".into()),
                last_exit_code: Some(0),
                connected: true,
            }])
        }

        fn read_pane_output(
            &self,
            pane_id: u64,
            _max_lines: Option<usize>,
            _max_bytes: Option<usize>,
            _raw_ansi: bool,
        ) -> Result<McpPaneOutput, McpToolError> {
            match pane_id {
                7 => Ok(McpPaneOutput {
                    pane_id: 7,
                    text: "line1\nline2".into(),
                    truncated: false,
                    lines_returned: 2,
                }),
                99 => Err(McpToolError::new("hidden_input", "Password prompt active")),
                _ => Err(McpToolError::new("pane_not_found", "Pane not found")),
            }
        }

        fn read_last_command(
            &self,
            pane_id: u64,
            _max_bytes: Option<usize>,
            _raw_ansi: bool,
        ) -> Result<McpLastCommand, McpToolError> {
            if pane_id == 7 {
                Ok(McpLastCommand {
                    pane_id: 7,
                    has_mark: true,
                    exit_code: Some(0),
                    text: "ok".into(),
                    truncated: false,
                })
            } else {
                Err(McpToolError::new("pane_not_found", "Pane not found"))
            }
        }

        fn sftp_list(
            &self,
            _pane_id: Option<u64>,
            _bookmark_id: Option<&str>,
            path: &str,
            _max_entries: Option<usize>,
        ) -> Result<McpSftpList, McpToolError> {
            Ok(McpSftpList {
                path: path.into(),
                entries: vec![McpSftpEntry {
                    name: "etc".into(),
                    file_type: "dir".into(),
                    size: None,
                    mtime: None,
                    permissions: Some("0755".into()),
                }],
                truncated: false,
            })
        }

        fn sftp_read_file(
            &self,
            _pane_id: Option<u64>,
            _bookmark_id: Option<&str>,
            path: &str,
            _max_bytes: Option<usize>,
        ) -> Result<McpSftpRead, McpToolError> {
            Ok(McpSftpRead {
                path: path.into(),
                text: "hello\n".into(),
                is_binary: false,
                truncated: false,
                total_size: Some(6),
            })
        }

        fn list_discovered_hosts(
            &self,
            _source: Option<&str>,
        ) -> Result<McpDiscoveredHosts, McpToolError> {
            Ok(McpDiscoveredHosts {
                hosts: vec![McpDiscoveredHost {
                    source: "tailscale".into(),
                    name: "node-1".into(),
                    address: "100.64.0.1".into(),
                    port: Some(22),
                    user: Some("ops".into()),
                    online: true,
                    tags: vec!["tag:prod".into()],
                    kind: "ssh".into(),
                }],
                warnings: vec![],
            })
        }

        fn list_tunnels(&self) -> Result<Vec<McpTunnel>, McpToolError> {
            Ok(vec![McpTunnel {
                pane_id: 7,
                bookmark_id: None,
                host: "app-01.example.invalid".into(),
                kind: "local".into(),
                bind_host: "127.0.0.1".into(),
                bind_port: 8080,
                dest_host: Some("127.0.0.1".into()),
                dest_port: Some(80),
                active_connections: 1,
                state: "active".into(),
            }])
        }

        fn get_fleet_diff(&self) -> Result<McpFleetDiff, McpToolError> {
            Ok(McpFleetDiff {
                active: false,
                summary: json!({"rounds_recorded": 0}),
            })
        }

        fn list_resources(&self) -> Result<Vec<McpResource>, McpToolError> {
            Ok(vec![
                McpResource {
                    uri: "nekoterm://bookmarks".into(),
                    name: "Saved Bookmarks".into(),
                    description: None,
                    mime_type: Some("application/json".into()),
                },
                McpResource {
                    uri: "nekoterm://panes".into(),
                    name: "Open Panes".into(),
                    description: None,
                    mime_type: Some("application/json".into()),
                },
            ])
        }

        fn read_resource(&self, uri: &str) -> Result<McpResourceContent, McpToolError> {
            match uri {
                "nekoterm://bookmarks" => Ok(McpResourceContent {
                    uri: uri.into(),
                    mime_type: "application/json".into(),
                    text: "[]".into(),
                }),
                "nekoterm://panes/99/output" => {
                    Err(McpToolError::new("hidden_input", "Password prompt active."))
                }
                "nekoterm://panes/404/output" => {
                    Err(McpToolError::new("pane_not_found", "Pane not found."))
                }
                _ => Err(McpToolError::new("invalid_params", "Unknown resource URI.")),
            }
        }
    }

    #[test]
    fn dynamic_tools_list_and_structured_live_tool_errors() {
        let live = Arc::new(FakeLive::new(false, McpBridgeMode::Off));
        let srv = McpServer::with_live(FakeData, live.clone());

        let tool_names = |s: &McpServer<FakeData>| -> Vec<String> {
            let reply: Value = serde_json::from_str(
                &s.handle_message(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
                    .unwrap(),
            )
            .unwrap();
            reply["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["name"].as_str().unwrap().to_string())
                .collect()
        };

        // Offline: only 5 tools.
        assert_eq!(tool_names(&srv).len(), 5);

        // Connected in Read mode: live tools appear dynamically.
        live.connected
            .store(true, std::sync::atomic::Ordering::SeqCst);
        *live.mode.lock().unwrap() = McpBridgeMode::Read;
        assert_eq!(
            tool_names(&srv),
            vec![
                "list_bookmarks",
                "search_bookmarks",
                "list_profiles",
                "list_quick_commands",
                "get_bridge_status",
                "list_panes",
                "read_pane_output",
                "read_last_command",
            ]
        );

        // get_bridge_status reflects live state.
        let status_resp: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"get_bridge_status","arguments":{}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(status_resp["result"]["isError"], false);
        let status_body: McpBridgeStatus = serde_json::from_str(
            status_resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert!(status_body.live_connected);
        assert_eq!(status_body.mode, McpBridgeMode::Read);

        // Live tool error returns structured MCP isError payload (not a JSON-RPC crash).
        let hidden_resp: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"read_pane_output","arguments":{"pane_id":99}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(hidden_resp["result"]["isError"], true);
        let err_body: McpToolError = serde_json::from_str(
            hidden_resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(err_body.code, "hidden_input");

        // Live tool success.
        let last_cmd_resp: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"read_last_command","arguments":{"pane_id":7}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(last_cmd_resp["result"]["isError"], false);
        let cmd_body: McpLastCommand = serde_json::from_str(
            last_cmd_resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert!(cmd_body.has_mark);
        assert_eq!(cmd_body.exit_code, Some(0));
        assert_eq!(cmd_body.text, "ok");

        // Offline server without live provider returns not_connected tool error.
        let offline_srv = McpServer::new(FakeData);
        let no_live: Value = serde_json::from_str(
            &offline_srv
                .handle_message(
                    r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"list_panes","arguments":{}}}"#,
                )
                .unwrap(),
        )
        .unwrap();
        assert_eq!(no_live["result"]["isError"], true);
        let err_body: McpToolError =
            serde_json::from_str(no_live["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(err_body.code, "not_connected");
    }

    #[test]
    fn tools_list_changed_notification_is_valid_jsonrpc() {
        let line = tools_list_changed_notification();
        let val: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(val["jsonrpc"], "2.0");
        assert_eq!(val["method"], "notifications/tools/list_changed");
        assert!(val.get("id").is_none());
    }

    #[test]
    fn strip_ansi_removes_csi_osc_dcs_controls_and_bidi_while_keeping_tabs_and_newlines() {
        let dirty = concat!(
            "\x1b[31;1mred\x1b[0m\tcol2\r\n",
            "\x1b]0;evil title\x07ok1\n",
            "\x1b]133;A\x1b\\ok2\n",
            "\x1bP1+q544e\x1b\\ok3\n",
            "\x1b(B\x1b=plain\x00\x07\x7f\u{202E}bidi\u{200B}end",
        );
        let clean = strip_ansi_and_sanitize(dirty);
        assert_eq!(clean, "red\tcol2\nok1\nok2\nok3\nplainbidiend");
    }

    #[test]
    fn utf8_byte_capping_enforces_256kib_hard_limit_on_char_boundaries() {
        let emojis = "🐱".repeat(10); // 40 bytes
        let (tail, cut) = cap_utf8_tail(&emojis, 10);
        assert!(cut);
        assert!(tail.len() <= 10);
        assert_eq!(tail, "🐱🐱");

        let (head, cut_h) = cap_utf8_head(&emojis, 10);
        assert!(cut_h);
        assert!(head.len() <= 10);
        assert_eq!(head, "🐱🐱");

        let huge = "x".repeat(MAX_MCP_TOOL_OUTPUT_BYTES + 1024);
        let (capped, truncated) = cap_utf8_tail(&huge, MAX_MCP_TOOL_OUTPUT_BYTES * 2);
        assert!(truncated);
        assert_eq!(capped.len(), MAX_MCP_TOOL_OUTPUT_BYTES);
    }

    #[test]
    fn serve_stdio_with_writer_serializes_responses_and_notifications() {
        let srv = McpServer::new(FakeData);
        let writer = Mutex::new(Vec::<u8>::new());
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            "\n",
        );
        write_notification(&writer, &tools_list_changed_notification()).unwrap();
        srv.serve_stdio_with_writer(Cursor::new(input.as_bytes()), &writer)
            .unwrap();
        let bytes = writer.into_inner().unwrap();
        let text = String::from_utf8(bytes).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["method"], "notifications/tools/list_changed");
        assert_eq!(lines[1]["id"], 1);
        assert_eq!(lines[2]["id"], 2);
    }

    #[test]
    fn notifications_are_suppressed_until_initialize_succeeds() {
        let srv = McpServer::new(FakeData);
        let init_flag = srv.initialized_flag();
        let writer = Mutex::new(Vec::<u8>::new());

        // Pre-initialize: must NOT emit notifications.
        assert!(
            !write_notification_if_initialized(
                &writer,
                &init_flag,
                &tools_list_changed_notification()
            )
            .unwrap()
        );
        assert!(writer.lock().unwrap().is_empty());

        // Non-initialize request does not mark initialized.
        let _ = srv.handle_message(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#);
        assert!(
            !write_notification_if_initialized(
                &writer,
                &init_flag,
                &tools_list_changed_notification()
            )
            .unwrap()
        );
        assert!(writer.lock().unwrap().is_empty());

        // After initialize succeeds: notification is emitted cleanly.
        let _ = srv.handle_message(r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{}}"#);
        assert!(
            write_notification_if_initialized(
                &writer,
                &init_flag,
                &tools_list_changed_notification()
            )
            .unwrap()
        );
        let text = String::from_utf8(writer.into_inner().unwrap()).unwrap();
        assert_eq!(text.lines().count(), 1);
        assert!(text.contains("notifications/tools/list_changed"));
    }

    #[test]
    fn optional_modules_are_hidden_and_refused_when_disabled_and_enabled_dynamically() {
        let live = Arc::new(FakeLive::new(true, McpBridgeMode::Read));
        let srv = McpServer::with_live(FakeData, live.clone());

        // initialize advertises resources capability.
        let init: Value = serde_json::from_str(
            &srv.handle_message(r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{}}"#)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            init["result"]["capabilities"]["resources"]["subscribe"],
            false
        );
        assert_eq!(
            init["result"]["capabilities"]["resources"]["listChanged"],
            true
        );

        let tool_names = |s: &McpServer<FakeData>| -> Vec<String> {
            let reply: Value = serde_json::from_str(
                &s.handle_message(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
                    .unwrap(),
            )
            .unwrap();
            reply["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["name"].as_str().unwrap().to_string())
                .collect()
        };

        // All 3 optional modules disabled: none of their tools or resources appear.
        let base = tool_names(&srv);
        for name in [
            "sftp_list",
            "sftp_read_file",
            "list_discovered_hosts",
            "list_tunnels",
            "get_fleet_diff",
        ] {
            assert!(!base.contains(&name.to_string()), "{name} must be hidden");
        }
        let empty_res: Value = serde_json::from_str(
            &srv.handle_message(r#"{"jsonrpc":"2.0","id":2,"method":"resources/list"}"#)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            empty_res["result"]["resources"].as_array().unwrap().len(),
            0
        );

        // Direct tool calls to disabled modules return structured `capability_disabled`.
        for (req_name, args) in [
            ("sftp_list", json!({"pane_id": 7, "path": "/"})),
            (
                "sftp_read_file",
                json!({"pane_id": 7, "path": "/etc/hosts"}),
            ),
            ("list_discovered_hosts", json!({})),
            ("list_tunnels", json!({})),
            ("get_fleet_diff", json!({})),
        ] {
            let msg = json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": req_name, "arguments": args }
            })
            .to_string();
            let resp: Value = serde_json::from_str(&srv.handle_message(&msg).unwrap()).unwrap();
            assert_eq!(resp["result"]["isError"], true, "{req_name}");
            let err: McpToolError =
                serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            assert_eq!(err.code, "capability_disabled", "{req_name}");
        }

        // Direct resources/read while disabled returns capability_disabled JSON-RPC error.
        let disabled_read: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":4,"method":"resources/read","params":{"uri":"nekoterm://bookmarks"}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(disabled_read["error"]["code"], ERR_CAPABILITY_DISABLED);
        assert_eq!(
            disabled_read["error"]["data"]["code"],
            "capability_disabled"
        );

        // Enable sftp_read only -> only SFTP tools appear and succeed; ops_meta still refused.
        live.sftp_read
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let with_sftp = tool_names(&srv);
        assert!(with_sftp.contains(&"sftp_list".to_string()));
        assert!(with_sftp.contains(&"sftp_read_file".to_string()));
        assert!(!with_sftp.contains(&"list_tunnels".to_string()));

        let sftp_ok: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"sftp_read_file","arguments":{"pane_id":7,"path":"/etc/hosts"}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(sftp_ok["result"]["isError"], false);

        // Enable ops_meta -> ops tools appear and succeed.
        live.ops_meta
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let with_ops = tool_names(&srv);
        assert!(with_ops.contains(&"list_discovered_hosts".to_string()));
        assert!(with_ops.contains(&"list_tunnels".to_string()));
        assert!(with_ops.contains(&"get_fleet_diff".to_string()));

        let tunnels_ok: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"list_tunnels","arguments":{}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(tunnels_ok["result"]["isError"], false);

        // Enable resources -> resources/list and resources/read work, preserving pane_not_found & hidden_input.
        live.resources
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let res_list: Value = serde_json::from_str(
            &srv.handle_message(r#"{"jsonrpc":"2.0","id":7,"method":"resources/list"}"#)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(res_list["result"]["resources"].as_array().unwrap().len(), 2);

        let res_ok: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":8,"method":"resources/read","params":{"uri":"nekoterm://bookmarks"}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            res_ok["result"]["contents"][0]["uri"],
            "nekoterm://bookmarks"
        );
        assert_eq!(
            res_ok["result"]["contents"][0]["mimeType"],
            "application/json"
        );

        let res_hidden: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":9,"method":"resources/read","params":{"uri":"nekoterm://panes/99/output"}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(res_hidden["error"]["data"]["code"], "hidden_input");

        let res_missing: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":10,"method":"resources/read","params":{"uri":"nekoterm://panes/404/output"}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(res_missing["error"]["code"], ERR_RESOURCE_NOT_FOUND);
        assert_eq!(res_missing["error"]["data"]["code"], "pane_not_found");

        let res_bad_uri: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":11,"method":"resources/read","params":{"uri":"file:///etc/passwd"}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(res_bad_uri["error"]["code"], ERR_INVALID_PARAMS);

        // resources_list_changed_notification format & pre-init gating.
        let notif: Value = serde_json::from_str(&resources_list_changed_notification()).unwrap();
        assert_eq!(notif["jsonrpc"], "2.0");
        assert_eq!(notif["method"], "notifications/resources/list_changed");
        assert!(notif.get("id").is_none());
    }

    #[test]
    fn act_mode_tools_gate_validate_clamp_and_sanitize_output() {
        #[derive(Clone)]
        struct RecordedExec {
            timeout_secs: Option<u64>,
            max_bytes: Option<usize>,
        }

        struct ActFakeLive {
            mode: Mutex<McpBridgeMode>,
            last_exec: Mutex<Option<RecordedExec>>,
        }

        impl McpLiveProvider for ActFakeLive {
            fn bridge_status(&self) -> McpBridgeStatus {
                let mode = *self.mode.lock().unwrap();
                let live_connected = mode != McpBridgeMode::Off;
                let mut capabilities = vec!["offline_metadata".into()];
                if live_connected {
                    capabilities.push("live_read".into());
                }
                if mode == McpBridgeMode::Act {
                    capabilities.push("live_act".into());
                }
                McpBridgeStatus {
                    live_connected,
                    mode,
                    capabilities,
                    sftp_read: false,
                    ops_meta: false,
                    resources: false,
                    block_prod_act: false,
                    send_to_pane: false,
                    sftp_write: false,
                }
            }

            fn list_panes(&self) -> Result<Vec<McpPaneSummary>, McpToolError> {
                Ok(vec![])
            }

            fn read_pane_output(
                &self,
                _pane_id: u64,
                _max_lines: Option<usize>,
                _max_bytes: Option<usize>,
                _raw_ansi: bool,
            ) -> Result<McpPaneOutput, McpToolError> {
                Err(McpToolError::new("pane_not_found", "missing"))
            }

            fn read_last_command(
                &self,
                _pane_id: u64,
                _max_bytes: Option<usize>,
                _raw_ansi: bool,
            ) -> Result<McpLastCommand, McpToolError> {
                Err(McpToolError::new("pane_not_found", "missing"))
            }

            fn open_session(
                &self,
                bookmark_id: &str,
                _focus: Option<bool>,
            ) -> Result<McpOpenSessionResult, McpToolError> {
                Ok(McpOpenSessionResult {
                    pane_id: Some(12),
                    bookmark_id: bookmark_id.into(),
                    title: "Staging".into(),
                    protocol: "ssh".into(),
                    status: "opening".into(),
                })
            }

            fn ssh_exec(
                &self,
                _pane_id: Option<u64>,
                _bookmark_id: Option<&str>,
                _command: &str,
                timeout_secs: Option<u64>,
                max_bytes: Option<usize>,
            ) -> Result<McpSshExecResult, McpToolError> {
                *self.last_exec.lock().unwrap() = Some(RecordedExec {
                    timeout_secs,
                    max_bytes,
                });
                Ok(McpSshExecResult {
                    exit_code: Some(0),
                    signal: None,
                    stdout: "\x1b[32mok\x1b[0m\u{202E}\n".into(),
                    stderr: "\x1b]0;evil\x07warn".into(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                    timed_out: false,
                    duration_ms: 9,
                })
            }
        }

        let live = Arc::new(ActFakeLive {
            mode: Mutex::new(McpBridgeMode::Read),
            last_exec: Mutex::new(None),
        });
        let srv = McpServer::with_live(FakeData, live.clone());

        let tool_names = |s: &McpServer<FakeData>| -> Vec<String> {
            let reply: Value = serde_json::from_str(
                &s.handle_message(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
                    .unwrap(),
            )
            .unwrap();
            reply["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["name"].as_str().unwrap().to_string())
                .collect()
        };

        // In Read mode: open_session and ssh_exec are hidden and refused with capability_disabled.
        let read_tools = tool_names(&srv);
        assert!(!read_tools.contains(&"open_session".to_string()));
        assert!(!read_tools.contains(&"ssh_exec".to_string()));
        for (name, args) in [
            ("open_session", json!({"bookmark_id": "bm-1"})),
            ("ssh_exec", json!({"pane_id": 1, "command": "uptime"})),
        ] {
            let msg = json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": name, "arguments": args}
            })
            .to_string();
            let resp: Value = serde_json::from_str(&srv.handle_message(&msg).unwrap()).unwrap();
            assert_eq!(resp["result"]["isError"], true, "{name}");
            let err: McpToolError =
                serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            assert_eq!(err.code, "capability_disabled", "{name}");
        }

        // Switch to Act mode: tools appear.
        *live.mode.lock().unwrap() = McpBridgeMode::Act;
        let act_tools = tool_names(&srv);
        assert!(act_tools.contains(&"open_session".to_string()));
        assert!(act_tools.contains(&"ssh_exec".to_string()));

        // Validation errors on bad command / target.
        for bad_args in [
            json!({"command": "uptime"}),
            json!({"pane_id": 1, "command": "   "}),
            json!({"pane_id": 1, "command": "a\0b"}),
            json!({"pane_id": 1, "command": "x".repeat(MAX_SSH_EXEC_COMMAND_BYTES + 1)}),
        ] {
            let msg = json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": "ssh_exec", "arguments": bad_args}
            })
            .to_string();
            let resp: Value = serde_json::from_str(&srv.handle_message(&msg).unwrap()).unwrap();
            assert_eq!(resp["error"]["code"], ERR_INVALID_PARAMS);
        }

        // Clamping of timeout_secs (> 300 -> 300) and max_bytes (> 262144 -> 262144),
        // plus ANSI/BiDi sanitization of stdout/stderr.
        let exec_msg = json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "ssh_exec",
                "arguments": {
                    "pane_id": 7,
                    "command": "uname -a",
                    "timeout_secs": 9999,
                    "max_bytes": 9999999
                }
            }
        })
        .to_string();
        let exec_resp: Value =
            serde_json::from_str(&srv.handle_message(&exec_msg).unwrap()).unwrap();
        assert_eq!(exec_resp["result"]["isError"], false);
        let parsed: McpSshExecResult =
            serde_json::from_str(exec_resp["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(parsed.stdout, "ok\n");
        assert_eq!(parsed.stderr, "warn");
        let recorded = live.last_exec.lock().unwrap().clone().unwrap();
        assert_eq!(recorded.timeout_secs, Some(MAX_SSH_EXEC_TIMEOUT_SECS));
        assert_eq!(recorded.max_bytes, Some(MAX_SSH_EXEC_MAX_BYTES));

        // Defaults when timeout_secs / max_bytes omitted.
        let def_msg = json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "ssh_exec",
                "arguments": { "bookmark_id": "bm-1", "command": "id" }
            }
        })
        .to_string();
        let _ = srv.handle_message(&def_msg).unwrap();
        let recorded_def = live.last_exec.lock().unwrap().clone().unwrap();
        assert_eq!(
            recorded_def.timeout_secs,
            Some(DEFAULT_SSH_EXEC_TIMEOUT_SECS)
        );
        assert_eq!(recorded_def.max_bytes, Some(DEFAULT_SSH_EXEC_MAX_BYTES));

        // open_session succeeds in Act mode.
        let open_msg = json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "open_session",
                "arguments": { "bookmark_id": "bm-1", "focus": false }
            }
        })
        .to_string();
        let open_resp: Value =
            serde_json::from_str(&srv.handle_message(&open_msg).unwrap()).unwrap();
        assert_eq!(open_resp["result"]["isError"], false);
    }

    #[test]
    fn extended_act_tools_gate_dynamically_and_enforce_strict_bounds() {
        struct ExtActLive {
            mode: Mutex<McpBridgeMode>,
            send_to_pane: AtomicBool,
            sftp_write: AtomicBool,
        }

        impl McpLiveProvider for ExtActLive {
            fn bridge_status(&self) -> McpBridgeStatus {
                let mode = *self.mode.lock().unwrap();
                let live_connected = mode != McpBridgeMode::Off;
                let send_to_pane =
                    mode == McpBridgeMode::Act && self.send_to_pane.load(Ordering::SeqCst);
                let sftp_write =
                    mode == McpBridgeMode::Act && self.sftp_write.load(Ordering::SeqCst);
                McpBridgeStatus {
                    live_connected,
                    mode,
                    capabilities: vec!["offline_metadata".into()],
                    sftp_read: false,
                    ops_meta: false,
                    resources: false,
                    block_prod_act: false,
                    send_to_pane,
                    sftp_write,
                }
            }
            fn list_panes(&self) -> Result<Vec<McpPaneSummary>, McpToolError> {
                Ok(vec![])
            }
            fn read_pane_output(
                &self,
                _pane_id: u64,
                _max_lines: Option<usize>,
                _max_bytes: Option<usize>,
                _raw_ansi: bool,
            ) -> Result<McpPaneOutput, McpToolError> {
                Err(McpToolError::new("pane_not_found", "missing"))
            }
            fn read_last_command(
                &self,
                _pane_id: u64,
                _max_bytes: Option<usize>,
                _raw_ansi: bool,
            ) -> Result<McpLastCommand, McpToolError> {
                Err(McpToolError::new("pane_not_found", "missing"))
            }
            fn send_to_pane(
                &self,
                pane_id: u64,
                text: &str,
                press_enter: bool,
            ) -> Result<McpSendToPaneResult, McpToolError> {
                Ok(McpSendToPaneResult {
                    pane_id,
                    bytes_sent: text.len() + usize::from(press_enter),
                    pressed_enter: press_enter,
                })
            }
            fn sftp_write_file(
                &self,
                _pane_id: Option<u64>,
                _bookmark_id: Option<&str>,
                path: &str,
                content: &str,
                overwrite: bool,
            ) -> Result<McpSftpWriteResult, McpToolError> {
                Ok(McpSftpWriteResult {
                    path: path.into(),
                    bytes_written: content.len(),
                    overwritten: overwrite,
                })
            }
            fn sftp_delete(
                &self,
                _pane_id: Option<u64>,
                _bookmark_id: Option<&str>,
                path: &str,
            ) -> Result<McpSftpDeleteResult, McpToolError> {
                Ok(McpSftpDeleteResult {
                    path: path.into(),
                    deleted: true,
                })
            }
        }

        let live = Arc::new(ExtActLive {
            mode: Mutex::new(McpBridgeMode::Act),
            send_to_pane: AtomicBool::new(false),
            sftp_write: AtomicBool::new(false),
        });
        let srv = McpServer::with_live(FakeData, live.clone());

        let tool_names = || -> Vec<String> {
            let reply: Value = serde_json::from_str(
                &srv.handle_message(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
                    .unwrap(),
            )
            .unwrap();
            reply["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["name"].as_str().unwrap().to_string())
                .collect()
        };

        // Act mode with both checkboxes off: all 3 hidden and return capability_disabled.
        let names = tool_names();
        assert!(!names.contains(&"send_to_pane".to_string()));
        assert!(!names.contains(&"sftp_write_file".to_string()));
        assert!(!names.contains(&"sftp_delete".to_string()));
        for (name, args) in [
            (
                "send_to_pane",
                json!({"pane_id": 1, "text": "echo hi", "press_enter": true}),
            ),
            (
                "sftp_write_file",
                json!({"pane_id": 1, "path": "/tmp/a.txt", "content": "hi"}),
            ),
            ("sftp_delete", json!({"pane_id": 1, "path": "/tmp/a.txt"})),
        ] {
            let msg = json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": name, "arguments": args}
            })
            .to_string();
            let resp: Value = serde_json::from_str(&srv.handle_message(&msg).unwrap()).unwrap();
            assert_eq!(resp["result"]["isError"], true, "{name}");
            let err: McpToolError =
                serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            assert_eq!(err.code, "capability_disabled", "{name}");
        }

        // Enable send_to_pane only: only send_to_pane appears.
        live.send_to_pane.store(true, Ordering::SeqCst);
        let names = tool_names();
        assert!(names.contains(&"send_to_pane".to_string()));
        assert!(!names.contains(&"sftp_write_file".to_string()));
        assert!(!names.contains(&"sftp_delete".to_string()));

        // Bounds & control-character checks on send_to_pane.
        for bad in [
            json!({"pane_id": 0, "text": "hi"}),
            json!({"pane_id": 1, "text": ""}),
            json!({"pane_id": 1, "text": "", "press_enter": false}),
            json!({"pane_id": 1, "text": "a\0b"}),
            json!({"pane_id": 1, "text": "r\x01m -rf /"}),
            json!({"pane_id": 1, "text": "DROP\x07 TABLE users;"}),
            json!({"pane_id": 1, "text": "\x1b[31mecho hi"}),
            json!({"pane_id": 1, "text": "\x01\x02", "press_enter": false}),
            json!({"pane_id": 1, "text": "x".repeat(MAX_SEND_TO_PANE_BYTES + 1)}),
        ] {
            let msg = json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": "send_to_pane", "arguments": bad}
            })
            .to_string();
            let resp: Value = serde_json::from_str(&srv.handle_message(&msg).unwrap()).unwrap();
            assert_eq!(resp["error"]["code"], ERR_INVALID_PARAMS, "{bad}");
        }

        // CR / CRLF normalization produces identical multi-line LF text.
        assert_eq!(
            normalize_mcp_pane_input("echo ok\rrm -rf /", false).unwrap(),
            "echo ok\nrm -rf /"
        );
        assert_eq!(
            normalize_mcp_pane_input("a\r\nb\tc", false).unwrap(),
            "a\nb\tc"
        );
        assert!(normalize_mcp_pane_input("r\x01m -rf /", true).is_err());
        assert!(normalize_mcp_pane_input("DROP\x07 TABLE users;", true).is_err());
        assert!(normalize_mcp_pane_input("\x08", false).is_err());

        // Empty text WITH press_enter: true is allowed.
        let enter_only = json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {"name": "send_to_pane", "arguments": {"pane_id": 5, "text": "", "press_enter": true}}
        })
        .to_string();
        let resp: Value = serde_json::from_str(&srv.handle_message(&enter_only).unwrap()).unwrap();
        assert_eq!(resp["result"]["isError"], false);

        // Enable sftp_write: both SFTP mutation tools appear.
        live.sftp_write.store(true, Ordering::SeqCst);
        let names = tool_names();
        assert!(names.contains(&"sftp_write_file".to_string()));
        assert!(names.contains(&"sftp_delete".to_string()));

        // Bounds checks on sftp_write_file & sftp_delete.
        for bad in [
            json!({"path": "/tmp/a", "content": "hi"}),
            json!({"pane_id": 1, "path": "/", "content": "hi"}),
            json!({"pane_id": 1, "path": "/tmp/", "content": "hi"}),
            json!({"pane_id": 1, "path": "/tmp/..", "content": "hi"}),
            json!({"pane_id": 1, "path": "/tmp/a\nb", "content": "hi"}),
            json!({"pane_id": 1, "path": "/tmp/a", "content": "x".repeat(MAX_SFTP_WRITE_BYTES + 1)}),
        ] {
            let msg = json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {"name": "sftp_write_file", "arguments": bad}
            })
            .to_string();
            let resp: Value = serde_json::from_str(&srv.handle_message(&msg).unwrap()).unwrap();
            assert_eq!(resp["error"]["code"], ERR_INVALID_PARAMS, "{bad}");
        }
        for bad in [
            json!({"path": "/tmp/a"}),
            json!({"pane_id": 1, "path": "/"}),
            json!({"pane_id": 1, "path": "   "}),
            json!({"pane_id": 1, "path": "/tmp/"}),
            json!({"pane_id": 1, "path": "."}),
            json!({"pane_id": 1, "path": "/tmp/a\x1bb"}),
        ] {
            let msg = json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {"name": "sftp_delete", "arguments": bad}
            })
            .to_string();
            let resp: Value = serde_json::from_str(&srv.handle_message(&msg).unwrap()).unwrap();
            assert_eq!(resp["error"]["code"], ERR_INVALID_PARAMS, "{bad}");
        }

        // Happy paths succeed.
        let write_ok: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"sftp_write_file","arguments":{"pane_id":1,"path":"/tmp/ok.txt","content":"abc","overwrite":true}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(write_ok["result"]["isError"], false);

        let del_ok: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"sftp_delete","arguments":{"bookmark_id":"bm-1","path":"/tmp/ok.txt"}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(del_ok["result"]["isError"], false);

        // Dropping back to Read mode hides and blocks all 3 even if flags remain set!
        *live.mode.lock().unwrap() = McpBridgeMode::Read;
        let read_names = tool_names();
        assert!(!read_names.contains(&"send_to_pane".to_string()));
        assert!(!read_names.contains(&"sftp_write_file".to_string()));
        assert!(!read_names.contains(&"sftp_delete".to_string()));
    }
}
