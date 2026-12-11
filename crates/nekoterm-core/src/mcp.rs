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
use std::sync::mpsc;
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

/// Headless, read-only JSON-RPC 2.0 MCP server for NekoTerm metadata.
pub struct McpServer<D> {
    data: D,
}

impl<D: McpDataSource> McpServer<D> {
    pub fn new(data: D) -> Self {
        Self { data }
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
            "initialize" => jsonrpc_ok(
                id,
                json!({
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": {
                        "tools": { "listChanged": false }
                    },
                    "serverInfo": {
                        "name": "nekoterm",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }),
            ),
            "ping" => jsonrpc_ok(id, json!({})),
            "tools/list" => jsonrpc_ok(id, json!({ "tools": server_tools_schema() })),
            "tools/call" => self.handle_tool_call(id, &params),
            _ => jsonrpc_err(id, ERR_METHOD_NOT_FOUND, "Method not found"),
        };
        Some(resp)
    }

    fn handle_tool_call(&self, id: Value, params: &Value) -> String {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return jsonrpc_err(id, ERR_INVALID_PARAMS, "Missing tool name");
        };
        let args = params.get("arguments").unwrap_or(&Value::Null);
        let payload = match name {
            "list_bookmarks" => self
                .data
                .list_bookmarks()
                .and_then(|v| serde_json::to_string_pretty(&v).map_err(|e| e.to_string())),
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
                self.data
                    .search_bookmarks(q)
                    .and_then(|v| serde_json::to_string_pretty(&v).map_err(|e| e.to_string()))
            }
            "list_profiles" => self
                .data
                .list_profiles()
                .and_then(|v| serde_json::to_string_pretty(&v).map_err(|e| e.to_string())),
            "list_quick_commands" => self
                .data
                .list_quick_commands()
                .and_then(|v| serde_json::to_string_pretty(&v).map_err(|e| e.to_string())),
            _ => return jsonrpc_err(id, ERR_INVALID_PARAMS, "Unknown tool"),
        };

        match payload {
            Ok(text) => jsonrpc_ok(
                id,
                json!({
                    "content": [{
                        "type": "text",
                        "text": text,
                    }],
                    "isError": false,
                }),
            ),
            Err(why) => jsonrpc_err(id, ERR_INTERNAL, &why),
        }
    }

    /// Run the blocking line-delimited JSON-RPC 2.0 server loop over `reader` and `writer`.
    pub fn serve_stdio<R: BufRead, W: Write>(
        &self,
        mut reader: R,
        mut writer: W,
    ) -> std::io::Result<()> {
        loop {
            match read_bounded_line_inner(&mut reader, MAX_MCP_LINE_BYTES) {
                Ok(None) => break,
                Ok(Some(line)) => {
                    if let Some(resp) = self.handle_message(&line) {
                        writeln!(writer, "{resp}")?;
                        writer.flush()?;
                    }
                }
                Err((McpFrameError::LineTooLong, terminated)) => {
                    let err = jsonrpc_err(
                        Value::Null,
                        ERR_INVALID_REQUEST,
                        "Message exceeded 1 MiB line limit",
                    );
                    writeln!(writer, "{err}")?;
                    writer.flush()?;
                    if !terminated {
                        break;
                    }
                }
                Err((McpFrameError::Utf8, _)) => {
                    let err = jsonrpc_err(Value::Null, ERR_PARSE, "Invalid UTF-8");
                    writeln!(writer, "{err}")?;
                    writer.flush()?;
                }
                Err((McpFrameError::Io(e), _)) => return Err(e),
            }
        }
        Ok(())
    }
}

fn server_tools_schema() -> Value {
    json!([
        {
            "name": "list_bookmarks",
            "description": "List saved connection bookmarks (read-only metadata; secrets and keys are omitted).",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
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
        },
        {
            "name": "list_profiles",
            "description": "List named terminal profiles (non-secret metadata only).",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "list_quick_commands",
            "description": "List saved quick commands: name, description and whether Enter is pressed (read-only; the command text is not included).",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }
    ])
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
                "list_quick_commands"
            ]
        );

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
        assert_eq!(tools.len(), 4);
        assert_eq!(tools[0].name, "list_bookmarks");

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
}
