//! Streamable HTTP JSON-RPC 2.0 MCP client transport (UI-free, zero-trust).
//!
//! Security invariants:
//! * Remote endpoints MUST use `https://`; `http://` is accepted ONLY for loopback
//!   (`localhost`, loopback IPv4, `[::1]`). Embedded credentials, query strings, fragments,
//!   backslashes, and control characters are refused.
//! * Redirects are strictly disabled (`max_redirects(0)`, `max_redirects_will_error(false)`) and
//!   any HTTP 3xx status fails closed so Bearer tokens can never be bounced to another host.
//! * Auth tokens are never stored long-lived on the client: an [`McpHttpAuthResolver`] callback
//!   leases the token fresh before each HTTP request (so locking the vault immediately blocks
//!   subsequent requests). Header values are wrapped in `Zeroizing<String>`, never appear in
//!   `Debug` / `Display`, and are scrubbed from every error string returned by this module.
//! * Both direct `application/json` and `text/event-stream` (SSE) responses enforce a hard
//!   `MAX_MCP_LINE_BYTES` (1 MiB) byte cap (plus upfront `Content-Length` check) and a
//!   `MAX_MCP_SSE_EVENTS` (1024) event cap.

use std::fmt;
use std::io::{BufRead, BufReader};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use ureq::Agent;
use ureq::http::Uri;
use ureq::tls::{RootCerts, TlsConfig};
use zeroize::Zeroizing;

use crate::mcp::{
    MAX_MCP_LINE_BYTES, MAX_MCP_SESSION_ID_BYTES, MAX_MCP_SSE_EVENTS, MCP_CALL_TOOL_TIMEOUT,
    MCP_HTTP_CONNECT_TIMEOUT, MCP_HTTP_DELETE_TIMEOUT, MCP_LIST_TOOLS_TIMEOUT, McpAuthSource,
    McpClientError, McpPromptInfo, McpResourceInfo, McpServerConfig, McpToolInfo, McpToolResult,
    McpTransportKind, ValidatedMcpUrl, decode_call_tool_result, decode_get_prompt_result,
    decode_list_prompts_result, decode_list_resources_result, decode_list_tools_result,
    decode_read_resource_result, extract_jsonrpc_result, initialize_params, validate_mcp_http_url,
};

/// Callback that resolves a fresh Bearer token immediately before each Streamable HTTP request.
///
/// Returning `Ok(None)` sends no `Authorization` header (for `McpAuthSource::None`).
/// Returning `Ok(Some(token))` sends `Authorization: Bearer <token>` and zeroes the header
/// immediately after sending.
pub type McpHttpAuthResolver = Arc<
    dyn Fn(&McpServerConfig) -> Result<Option<Zeroizing<String>>, McpClientError> + Send + Sync,
>;

/// Maximum bytes read from an HTTP error body for diagnostics.
const MAX_HTTP_ERROR_BODY_BYTES: u64 = 4096;

/// Scrub any occurrence of `secret`, control characters, and hidden/BiDi formatting characters
/// from a diagnostic string.
pub fn redact_http_secret(text: &str, secret: Option<&str>) -> String {
    let mut out = text.to_string();
    if let Some(s) = secret.filter(|s| !s.is_empty()) {
        out = out.replace(s, "[REDACTED]");
    }
    crate::stream::text::clean_line(&out, 240)
}

fn validate_session_id(raw: &str) -> Result<String, McpClientError> {
    if raw.is_empty() || raw.len() > MAX_MCP_SESSION_ID_BYTES {
        return Err(McpClientError::Protocol(
            "MCP server returned an empty or overly long Mcp-Session-Id header".into(),
        ));
    }
    if !raw.bytes().all(|b| (0x21..=0x7E).contains(&b)) {
        return Err(McpClientError::Protocol(
            "MCP server returned an invalid Mcp-Session-Id header".into(),
        ));
    }
    Ok(raw.to_string())
}

fn build_agent(is_loopback: bool, timeout: Duration) -> Agent {
    let connect_timeout = MCP_HTTP_CONNECT_TIMEOUT.min(timeout);
    let mut builder = Agent::config_builder()
        .user_agent(concat!("NekoTerm/", env!("CARGO_PKG_VERSION")))
        .https_only(!is_loopback)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .http_status_as_error(false)
        .timeout_global(Some(timeout))
        .timeout_connect(Some(connect_timeout))
        .timeout_per_read(Some(timeout))
        .tls_config(
            TlsConfig::builder()
                .root_certs(RootCerts::PlatformVerifier)
                .unversioned_rustls_crypto_provider(Arc::new(crate::tls_crypto_provider()))
                .build(),
        );
    if is_loopback {
        builder = builder.proxy(None);
    }
    builder.build().new_agent()
}

/// Active Streamable HTTP MCP client session.
///
/// Does not retain Bearer tokens in memory across requests: each HTTP call invokes the optional
/// [`McpHttpAuthResolver`] fresh and scrubs any token from errors. Sends a best-effort bounded
/// `DELETE` on [`Drop`] when the server assigned an `Mcp-Session-Id`.
pub struct McpHttpClient {
    config: McpServerConfig,
    endpoint: ValidatedMcpUrl,
    auth_resolver: Option<McpHttpAuthResolver>,
    session_id: Option<String>,
    alive: bool,
    skip_delete_on_drop: bool,
    next_id: u64,
}

impl fmt::Debug for McpHttpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpHttpClient")
            .field("server_id", &self.config.id)
            .field("url", &self.endpoint.url)
            .field("is_loopback", &self.endpoint.is_loopback)
            .field("has_session_id", &self.session_id.is_some())
            .field("alive", &self.alive)
            .finish()
    }
}

impl McpHttpClient {
    /// Connect to a Streamable HTTP MCP server and perform the `initialize` +
    /// `notifications/initialized` handshake.
    ///
    /// Refuses unless `config.enabled && config.confirmed && config.validate().is_ok()`.
    pub fn connect(
        config: &McpServerConfig,
        auth_resolver: Option<McpHttpAuthResolver>,
        timeout: Duration,
    ) -> Result<Self, McpClientError> {
        config.validate().map_err(McpClientError::InvalidConfig)?;
        if !config.may_connect() {
            return Err(McpClientError::NotEnabledOrConfirmed);
        }
        let McpTransportKind::StreamableHttp { url, .. } = &config.transport else {
            return Err(McpClientError::InvalidConfig(
                "MCP server does not use Streamable HTTP transport".into(),
            ));
        };
        let endpoint = validate_mcp_http_url(url).map_err(McpClientError::InvalidConfig)?;
        // Defense-in-depth: ensure ureq's URI parser also accepts the normalized URL without credentials.
        let uri: Uri = endpoint
            .url
            .parse()
            .map_err(|_| McpClientError::InvalidConfig("malformed MCP endpoint URL".into()))?;
        if uri
            .authority()
            .is_none_or(|a| a.as_str().contains('@') || a.host().is_empty())
        {
            return Err(McpClientError::InvalidConfig(
                "MCP endpoint URL has an invalid authority".into(),
            ));
        }

        let mut client = Self {
            config: config.clone(),
            endpoint,
            auth_resolver,
            session_id: None,
            alive: true,
            skip_delete_on_drop: false,
            next_id: 1,
        };
        client.initialize(timeout)?;
        Ok(client)
    }

    /// Suppress the best-effort `DELETE` teardown request when this client is dropped (used by
    /// vault-lock eviction and app shutdown so teardown never triggers keychain prompts or blocks
    /// sequentially on unreachable HTTP servers).
    pub fn suppress_delete_on_drop(&mut self) {
        self.skip_delete_on_drop = true;
    }

    /// Whether this HTTP session is still considered live (not expired via HTTP 404 or dropped).
    pub fn is_alive(&self) -> bool {
        self.alive
    }

    /// Return the server-assigned `Mcp-Session-Id`, if any.
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    fn resolve_bearer_token(&self) -> Result<Option<Zeroizing<String>>, McpClientError> {
        let McpTransportKind::StreamableHttp { auth_source, .. } = &self.config.transport else {
            return Ok(None);
        };
        match auth_source {
            McpAuthSource::None => Ok(None),
            McpAuthSource::Vault | McpAuthSource::Env { .. } => {
                let Some(resolver) = self.auth_resolver.as_ref() else {
                    return Err(McpClientError::InvalidConfig(
                        "MCP HTTP authentication resolver is not configured.".into(),
                    ));
                };
                let token = resolver(&self.config)?;
                match token {
                    Some(t) => {
                        let trimmed = t.trim();
                        if trimmed.is_empty() {
                            return Err(McpClientError::InvalidConfig(
                                "MCP HTTP auth token is missing or empty.".into(),
                            ));
                        }
                        if trimmed.chars().any(char::is_control) {
                            return Err(McpClientError::InvalidConfig(
                                "MCP HTTP auth token contains invalid control characters.".into(),
                            ));
                        }
                        Ok(Some(Zeroizing::new(trimmed.to_string())))
                    }
                    None => Err(McpClientError::InvalidConfig(
                        "MCP HTTP auth token is missing or empty.".into(),
                    )),
                }
            }
        }
    }

    fn initialize(&mut self, timeout: Duration) -> Result<(), McpClientError> {
        let _ = self.request("initialize", initialize_params(), timeout)?;
        self.notify("notifications/initialized", json!({}), timeout)
    }

    fn request(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, McpClientError> {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let body = serde_json::to_vec(&payload)
            .map_err(|_| McpClientError::Protocol("failed to encode JSON-RPC request".into()))?;
        let token = self.resolve_bearer_token()?;
        let secret = token.as_deref().map(String::as_str);

        let agent = build_agent(self.endpoint.is_loopback, timeout);
        let mut req = agent
            .post(&self.endpoint.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream");
        if let Some(sid) = &self.session_id {
            req = req.header("Mcp-Session-Id", sid);
        }
        if let Some(tok) = secret {
            let auth = Zeroizing::new(format!("Bearer {tok}"));
            req = req.header("Authorization", auth.as_str());
        }

        let resp = req.send(&body[..]).map_err(|e| match e {
            ureq::Error::Timeout(_) => McpClientError::Timeout,
            other => McpClientError::Io(redact_http_secret(&other.to_string(), secret)),
        })?;

        let status = resp.status().as_u16();
        if (300..400).contains(&status) {
            return Err(McpClientError::Protocol(format!(
                "MCP server returned HTTP {status} redirect; redirects are refused"
            )));
        }
        if status == 404 {
            if self.session_id.is_some() {
                self.alive = false;
                self.session_id = None;
                return Err(McpClientError::Io(
                    "MCP HTTP session expired (HTTP 404)".into(),
                ));
            }
            return Err(McpClientError::Protocol(
                "MCP server endpoint not found (HTTP 404)".into(),
            ));
        }
        if status == 401 || status == 403 {
            return Err(McpClientError::Protocol(format!(
                "MCP server rejected authentication (HTTP {status})"
            )));
        }
        if !(200..300).contains(&status) {
            let detail = read_error_detail(resp, secret);
            let msg = if detail.is_empty() {
                format!("MCP server returned HTTP {status}")
            } else {
                format!("MCP server returned HTTP {status}: {detail}")
            };
            return if status >= 500 {
                Err(McpClientError::Io(msg))
            } else {
                Err(McpClientError::Protocol(msg))
            };
        }

        if let Some(raw_sid) = resp.headers().get("mcp-session-id") {
            let sid_str = raw_sid.to_str().map_err(|_| {
                McpClientError::Protocol("MCP server returned non-ASCII Mcp-Session-Id".into())
            })?;
            let validated = validate_session_id(sid_str)?;
            self.session_id = Some(validated);
        }

        if let Some(declared) = resp
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            && declared > MAX_MCP_LINE_BYTES as u64
        {
            return Err(McpClientError::Protocol(format!(
                "MCP HTTP response exceeded {MAX_MCP_LINE_BYTES} byte limit"
            )));
        }

        let media_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(|ct| {
                ct.split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase()
            });

        match media_type.as_deref() {
            Some("text/event-stream") => {
                let deadline = Instant::now() + timeout;
                parse_sse_response(
                    BufReader::new(resp.into_body().into_reader()),
                    id,
                    deadline,
                    secret,
                )
            }
            Some("application/json") | None => {
                let raw = resp
                    .into_body()
                    .with_config()
                    .limit(MAX_MCP_LINE_BYTES as u64)
                    .read_to_vec()
                    .map_err(|e| match e {
                        ureq::Error::Timeout(_) => McpClientError::Timeout,
                        ureq::Error::BodyExceedsLimit(_) => McpClientError::Protocol(format!(
                            "MCP HTTP response exceeded {MAX_MCP_LINE_BYTES} byte limit"
                        )),
                        other => McpClientError::Io(redact_http_secret(&other.to_string(), secret)),
                    })?;
                parse_json_response_bytes(&raw, id, secret)
            }
            Some(other) => Err(McpClientError::Protocol(format!(
                "MCP server returned unsupported Content-Type '{}'",
                redact_http_secret(other, secret)
            ))),
        }
    }

    fn notify(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<(), McpClientError> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let body = serde_json::to_vec(&payload).map_err(|_| {
            McpClientError::Protocol("failed to encode JSON-RPC notification".into())
        })?;
        let token = self.resolve_bearer_token()?;
        let secret = token.as_deref().map(String::as_str);

        let agent = build_agent(self.endpoint.is_loopback, timeout);
        let mut req = agent
            .post(&self.endpoint.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream");
        if let Some(sid) = &self.session_id {
            req = req.header("Mcp-Session-Id", sid);
        }
        if let Some(tok) = secret {
            let auth = Zeroizing::new(format!("Bearer {tok}"));
            req = req.header("Authorization", auth.as_str());
        }

        let resp = req.send(&body[..]).map_err(|e| match e {
            ureq::Error::Timeout(_) => McpClientError::Timeout,
            other => McpClientError::Io(redact_http_secret(&other.to_string(), secret)),
        })?;

        let status = resp.status().as_u16();
        if (300..400).contains(&status) {
            return Err(McpClientError::Protocol(format!(
                "MCP server returned HTTP {status} redirect; redirects are refused"
            )));
        }
        if status == 404 {
            if self.session_id.is_some() {
                self.alive = false;
                self.session_id = None;
                return Err(McpClientError::Io(
                    "MCP HTTP session expired (HTTP 404)".into(),
                ));
            }
            return Err(McpClientError::Protocol(
                "MCP server endpoint not found (HTTP 404)".into(),
            ));
        }
        if matches!(status, 200 | 202 | 204) {
            return Ok(());
        }
        let detail = read_error_detail(resp, secret);
        let msg = if detail.is_empty() {
            format!("MCP server rejected notification (HTTP {status})")
        } else {
            format!("MCP server rejected notification (HTTP {status}): {detail}")
        };
        if status >= 500 {
            Err(McpClientError::Io(msg))
        } else {
            Err(McpClientError::Protocol(msg))
        }
    }

    pub fn list_tools(&mut self) -> Result<Vec<McpToolInfo>, McpClientError> {
        let res = self.request("tools/list", json!({}), MCP_LIST_TOOLS_TIMEOUT)?;
        decode_list_tools_result(&res)
    }

    pub fn call_tool(
        &mut self,
        name: &str,
        arguments: Value,
    ) -> Result<McpToolResult, McpClientError> {
        let res = self.request(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments,
            }),
            MCP_CALL_TOOL_TIMEOUT,
        )?;
        Ok(decode_call_tool_result(&res))
    }

    pub fn list_resources(&mut self) -> Result<Vec<McpResourceInfo>, McpClientError> {
        let res = self.request("resources/list", json!({}), MCP_LIST_TOOLS_TIMEOUT)?;
        decode_list_resources_result(&res)
    }

    pub fn read_resource(&mut self, uri: &str) -> Result<McpToolResult, McpClientError> {
        let res = self.request(
            "resources/read",
            json!({ "uri": uri }),
            MCP_CALL_TOOL_TIMEOUT,
        )?;
        Ok(decode_read_resource_result(&res))
    }

    pub fn list_prompts(&mut self) -> Result<Vec<McpPromptInfo>, McpClientError> {
        let res = self.request("prompts/list", json!({}), MCP_LIST_TOOLS_TIMEOUT)?;
        decode_list_prompts_result(&res)
    }

    pub fn get_prompt(
        &mut self,
        name: &str,
        arguments: Value,
    ) -> Result<McpToolResult, McpClientError> {
        let res = self.request(
            "prompts/get",
            json!({
                "name": name,
                "arguments": arguments,
            }),
            MCP_CALL_TOOL_TIMEOUT,
        )?;
        Ok(decode_get_prompt_result(&res))
    }

    fn send_best_effort_delete(&mut self) {
        if self.skip_delete_on_drop || !self.alive {
            self.session_id = None;
            self.alive = false;
            return;
        }
        let Some(sid) = self.session_id.take() else {
            return;
        };
        self.alive = false;
        let requires_auth = !matches!(
            self.config.transport,
            McpTransportKind::StreamableHttp {
                auth_source: McpAuthSource::None,
                ..
            }
        );
        let token = if requires_auth {
            match self.resolve_bearer_token() {
                Ok(Some(tok)) => Some(tok),
                // Do not send an unauthenticated DELETE to a server configured with auth.
                _ => return,
            }
        } else {
            None
        };
        let agent = build_agent(self.endpoint.is_loopback, MCP_HTTP_DELETE_TIMEOUT);
        let mut req = agent
            .delete(&self.endpoint.url)
            .header("Mcp-Session-Id", &sid);
        if let Some(tok) = token.as_deref() {
            let auth = Zeroizing::new(format!("Bearer {tok}"));
            req = req.header("Authorization", auth.as_str());
        }
        let _ = req.call();
    }
}

impl Drop for McpHttpClient {
    fn drop(&mut self) {
        self.send_best_effort_delete();
    }
}

fn read_error_detail(resp: ureq::http::Response<ureq::Body>, secret: Option<&str>) -> String {
    let Ok(bytes) = resp
        .into_body()
        .with_config()
        .limit(MAX_HTTP_ERROR_BODY_BYTES)
        .read_to_vec()
    else {
        return String::new();
    };
    if let Ok(v) = serde_json::from_slice::<Value>(&bytes)
        && let Some(msg) = v
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .or_else(|| v.get("message").and_then(Value::as_str))
    {
        return redact_http_secret(msg, secret);
    }
    let lossy = String::from_utf8_lossy(&bytes);
    redact_http_secret(lossy.trim(), secret)
}

fn parse_json_response_bytes(
    raw: &[u8],
    expected_id: u64,
    secret: Option<&str>,
) -> Result<Value, McpClientError> {
    let val: Value = serde_json::from_slice(raw)
        .map_err(|_| McpClientError::Protocol("invalid JSON from MCP server".into()))?;
    parse_jsonrpc_value(&val, expected_id, secret).ok_or_else(|| {
        McpClientError::Protocol("MCP server JSON response did not match request id".into())
    })?
}

fn parse_jsonrpc_value(
    val: &Value,
    expected_id: u64,
    secret: Option<&str>,
) -> Option<Result<Value, McpClientError>> {
    let Some(obj) = val.as_object() else {
        return Some(Err(McpClientError::Protocol(
            "expected JSON object from MCP server".into(),
        )));
    };
    extract_jsonrpc_result(obj, expected_id).map(|res| {
        res.map_err(|e| match e {
            McpClientError::Rpc { code, message } => McpClientError::Rpc {
                code,
                message: redact_http_secret(&message, secret),
            },
            McpClientError::Protocol(m) => McpClientError::Protocol(redact_http_secret(&m, secret)),
            other => other,
        })
    })
}

/// Incrementally read and parse an SSE (`text/event-stream`) response stream, capping total bytes
/// at [`MAX_MCP_LINE_BYTES`] and dispatched events at [`MAX_MCP_SSE_EVENTS`].
fn parse_sse_response<R: BufRead>(
    mut reader: R,
    expected_id: u64,
    deadline: Instant,
    secret: Option<&str>,
) -> Result<Value, McpClientError> {
    let mut total_bytes: usize = 0;
    let mut event_count: usize = 0;
    let mut event_name = String::new();
    let mut data_lines: Vec<String> = Vec::new();
    let mut line_buf: Vec<u8> = Vec::new();

    let dispatch = |event_name: &mut String,
                    data_lines: &mut Vec<String>,
                    event_count: &mut usize|
     -> Result<Option<Value>, McpClientError> {
        let current_event = std::mem::take(event_name);
        if data_lines.is_empty() {
            return Ok(None);
        }
        *event_count += 1;
        if *event_count > MAX_MCP_SSE_EVENTS {
            return Err(McpClientError::Protocol(format!(
                "MCP SSE response exceeded {MAX_MCP_SSE_EVENTS} event limit"
            )));
        }
        let payload = data_lines.join("\n");
        data_lines.clear();
        // Per SSE + MCP Streamable HTTP spec, ignore custom non-`message` events (such as
        // `event: ping` or `event: endpoint`) while still counting them against event/byte caps.
        if !current_event.is_empty() && current_event != "message" {
            return Ok(None);
        }
        let trimmed = payload.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let val: Value = serde_json::from_str(trimmed)
            .map_err(|_| McpClientError::Protocol("invalid JSON in MCP SSE event".into()))?;
        match parse_jsonrpc_value(&val, expected_id, secret) {
            Some(Ok(v)) => Ok(Some(v)),
            Some(Err(e)) => Err(e),
            None => Ok(None),
        }
    };

    loop {
        if Instant::now() >= deadline {
            return Err(McpClientError::Timeout);
        }
        line_buf.clear();
        let mut eof = false;
        loop {
            let avail = match reader.fill_buf() {
                Ok(b) => b,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                    return Err(McpClientError::Timeout);
                }
                Err(e) => {
                    return Err(McpClientError::Io(redact_http_secret(
                        &e.to_string(),
                        secret,
                    )));
                }
            };
            if avail.is_empty() {
                eof = true;
                break;
            }
            if let Some(nl) = avail.iter().position(|&b| b == b'\n') {
                let take = nl + 1;
                total_bytes = total_bytes.saturating_add(take);
                if total_bytes > MAX_MCP_LINE_BYTES {
                    return Err(McpClientError::Protocol(format!(
                        "MCP SSE response exceeded {MAX_MCP_LINE_BYTES} byte limit"
                    )));
                }
                line_buf.extend_from_slice(&avail[..nl]);
                reader.consume(take);
                break;
            }
            let len = avail.len();
            total_bytes = total_bytes.saturating_add(len);
            if total_bytes > MAX_MCP_LINE_BYTES {
                return Err(McpClientError::Protocol(format!(
                    "MCP SSE response exceeded {MAX_MCP_LINE_BYTES} byte limit"
                )));
            }
            line_buf.extend_from_slice(avail);
            reader.consume(len);
        }

        if line_buf.last() == Some(&b'\r') {
            line_buf.pop();
        }

        if line_buf.is_empty() {
            if let Some(result) = dispatch(&mut event_name, &mut data_lines, &mut event_count)? {
                return Ok(result);
            }
            if eof {
                break;
            }
            continue;
        }

        let line = std::str::from_utf8(&line_buf)
            .map_err(|_| McpClientError::Protocol("MCP SSE stream is not valid UTF-8".into()))?;
        if line.starts_with(':') {
            // SSE comment: ignore.
        } else if let Some(rest) = line.strip_prefix("event:") {
            event_name = rest.strip_prefix(' ').unwrap_or(rest).to_string();
        } else if line == "event" {
            event_name.clear();
        } else if let Some(rest) = line.strip_prefix("data:") {
            let value = rest.strip_prefix(' ').unwrap_or(rest);
            data_lines.push(value.to_string());
        } else if line == "data" {
            data_lines.push(String::new());
        }
        // Other SSE fields (`id:`, `retry:`) are ignored cleanly.

        if eof {
            if let Some(result) = dispatch(&mut event_name, &mut data_lines, &mut event_count)? {
                return Ok(result);
            }
            break;
        }
    }

    Err(McpClientError::Protocol(
        "MCP SSE stream ended without a matching JSON-RPC response".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::McpClientManager;
    use std::collections::BTreeMap;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct RecordedRequest {
        method: String,
        path: String,
        headers: BTreeMap<String, String>,
        body: String,
    }

    fn read_http_request(stream: &mut TcpStream) -> Option<RecordedRequest> {
        stream.set_read_timeout(Some(Duration::from_secs(3))).ok()?;
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        let header_end = loop {
            let n = stream.read(&mut buf).ok()?;
            if n == 0 {
                return None;
            }
            raw.extend_from_slice(&buf[..n]);
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let header_str = std::str::from_utf8(&raw[..header_end]).ok()?;
        let mut lines = header_str.split("\r\n");
        let first = lines.next()?;
        let mut parts = first.split_whitespace();
        let method = parts.next()?.to_string();
        let path = parts.next()?.to_string();
        let mut headers = BTreeMap::new();
        let mut content_len = 0usize;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let k_low = k.trim().to_ascii_lowercase();
                let v_trim = v.trim().to_string();
                if k_low == "content-length" {
                    content_len = v_trim.parse().unwrap_or(0);
                }
                headers.insert(k_low, v_trim);
            }
        }
        while raw.len() < header_end + content_len {
            let n = stream.read(&mut buf).ok()?;
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
        }
        let body = String::from_utf8_lossy(&raw[header_end..header_end + content_len]).to_string();
        Some(RecordedRequest {
            method,
            path,
            headers,
            body,
        })
    }

    fn spawn_mock_server(
        handler: impl Fn(RecordedRequest) -> String + Send + Sync + 'static,
    ) -> (String, Arc<AtomicBool>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("addr");
        listener.set_nonblocking(true).expect("nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let handler = Arc::new(handler);
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !stop_bg.load(Ordering::SeqCst) && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let h = handler.clone();
                        std::thread::spawn(move || {
                            if let Some(req) = read_http_request(&mut stream) {
                                let resp = h(req);
                                let _ = stream.write_all(resp.as_bytes());
                                let _ = stream.flush();
                                let _ = stream.shutdown(std::net::Shutdown::Write);
                            }
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        (format!("http://127.0.0.1:{}/mcp", addr.port()), stop)
    }

    fn http_cfg(id: &str, url: &str, auth_source: McpAuthSource) -> McpServerConfig {
        McpServerConfig {
            id: id.into(),
            name: "Remote MCP".into(),
            transport: McpTransportKind::StreamableHttp {
                url: url.into(),
                auth_source,
            },
            command: String::new(),
            args: Vec::new(),
            cwd: None,
            env: BTreeMap::new(),
            enabled: true,
            confirmed: true,
            disabled_tools: std::collections::BTreeSet::new(),
        }
    }

    fn http_response(status: &str, content_type: &str, extra_headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n{extra_headers}\r\n{body}",
            body.len()
        )
    }

    #[test]
    fn direct_json_roundtrip_session_id_propagation_and_delete_teardown() {
        let seen_sids = Arc::new(Mutex::new(Vec::<(String, Option<String>)>::new()));
        let seen_bg = seen_sids.clone();
        let deleted = Arc::new(AtomicBool::new(false));
        let deleted_bg = deleted.clone();

        let (url, stop) = spawn_mock_server(move |req| {
            assert_eq!(req.path, "/mcp");
            let sid = req.headers.get("mcp-session-id").cloned();
            if req.method == "DELETE" {
                seen_bg.lock().unwrap().push(("DELETE".into(), sid));
                deleted_bg.store(true, Ordering::SeqCst);
                return "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .into();
            }
            let v: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
            let method = v
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let id = v.get("id").cloned().unwrap_or(Value::Null);
            seen_bg.lock().unwrap().push((method.clone(), sid));
            match method.as_str() {
                "initialize" => http_response(
                    "200 OK",
                    "application/json",
                    "Mcp-Session-Id: sess-xyz-123\r\n",
                    &json!({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": "2024-11-05"}})
                        .to_string(),
                ),
                "notifications/initialized" => {
                    "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
                }
                "tools/list" => http_response(
                    "200 OK",
                    "application/json",
                    "",
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [{
                                "name": "ping_host",
                                "description": "Ping a host",
                                "inputSchema": {"type": "object", "properties": {"host": {"type": "string"}}}
                            }]
                        }
                    })
                    .to_string(),
                ),
                "tools/call" => http_response(
                    "200 OK",
                    "application/json",
                    "",
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{"type": "text", "text": "pong!"}],
                            "isError": false
                        }
                    })
                    .to_string(),
                ),
                _ => http_response("400 Bad Request", "application/json", "", "{}"),
            }
        });

        let cfg = http_cfg("srv-json", &url, McpAuthSource::None);
        {
            let mut client =
                McpHttpClient::connect(&cfg, None, Duration::from_secs(5)).expect("connect");
            assert_eq!(client.session_id(), Some("sess-xyz-123"));
            let tools = client.list_tools().expect("list_tools");
            assert_eq!(tools.len(), 1);
            assert_eq!(tools[0].name, "ping_host");
            let out = client
                .call_tool("ping_host", json!({"host": "example.invalid"}))
                .expect("call_tool");
            assert_eq!(out.text, "pong!");
            assert!(!out.is_error);
        }

        // Wait briefly for DELETE teardown from Drop.
        for _ in 0..40 {
            if deleted.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        stop.store(true, Ordering::SeqCst);
        assert!(deleted.load(Ordering::SeqCst), "expected DELETE on Drop");

        let log = seen_sids.lock().unwrap();
        assert_eq!(log[0], ("initialize".into(), None));
        assert_eq!(
            log[1],
            (
                "notifications/initialized".into(),
                Some("sess-xyz-123".into())
            )
        );
        assert_eq!(log[2], ("tools/list".into(), Some("sess-xyz-123".into())));
        assert_eq!(log[3], ("tools/call".into(), Some("sess-xyz-123".into())));
        assert_eq!(log[4], ("DELETE".into(), Some("sess-xyz-123".into())));
    }

    #[test]
    fn sse_event_stream_skips_comments_and_notifications_and_returns_matching_id() {
        let (url, stop) = spawn_mock_server(move |req| {
            let v: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
            let method = v.get("method").and_then(Value::as_str).unwrap_or("");
            let id = v.get("id").cloned().unwrap_or(Value::Null);
            match method {
                "initialize" => {
                    let sse = format!(
                        ": keepalive comment\n\n\
                         event: message\n\
                         data: {{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{{}}}}\n\n\
                         data: {{\"jsonrpc\":\"2.0\",\"id\":999,\"result\":{{}}}}\n\n\
                         data: {{\"jsonrpc\":\"2.0\",\"id\":{id},\n\
                         data: \"result\":{{\"protocolVersion\":\"2024-11-05\"}}}}\n\n"
                    );
                    http_response("200 OK", "text/event-stream; charset=utf-8", "", &sse)
                }
                "notifications/initialized" => {
                    "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .into()
                }
                "tools/list" => {
                    let sse = format!(
                        "data: {{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"tools\":[{{\"name\":\"sse_tool\",\"description\":\"ok\"}}]}}}}\n\n"
                    );
                    http_response("200 OK", "text/event-stream", "", &sse)
                }
                _ => http_response("400 Bad Request", "application/json", "", "{}"),
            }
        });

        let cfg = http_cfg("srv-sse", &url, McpAuthSource::None);
        let mut client =
            McpHttpClient::connect(&cfg, None, Duration::from_secs(5)).expect("connect SSE");
        let tools = client.list_tools().expect("list tools via SSE");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "sse_tool");
        stop.store(true, Ordering::SeqCst);
    }

    #[test]
    fn redirects_are_refused_without_following() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = hits.clone();
        let (url, stop) = spawn_mock_server(move |_req| {
            hits_bg.fetch_add(1, Ordering::SeqCst);
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/other\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .into()
        });

        let cfg = http_cfg("srv-redir", &url, McpAuthSource::None);
        let err = McpHttpClient::connect(&cfg, None, Duration::from_secs(5)).unwrap_err();
        stop.store(true, Ordering::SeqCst);
        assert!(
            matches!(err, McpClientError::Protocol(ref m) if m.contains("redirect")),
            "expected redirect refusal, got {err:?}"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn responses_over_one_mib_are_rejected_for_json_and_sse() {
        let huge = "a".repeat(MAX_MCP_LINE_BYTES + 64);
        let huge_json = huge.clone();
        let (url_json, stop_json) = spawn_mock_server(move |_req| {
            http_response("200 OK", "application/json", "", &huge_json)
        });
        let cfg_json = http_cfg("srv-huge-json", &url_json, McpAuthSource::None);
        let err_json = McpHttpClient::connect(&cfg_json, None, Duration::from_secs(5)).unwrap_err();
        stop_json.store(true, Ordering::SeqCst);
        assert!(
            matches!(err_json, McpClientError::Protocol(ref m) if m.contains("limit")),
            "got {err_json:?}"
        );

        let sse_body = format!("data: {huge}\n\n");
        let (url_sse, stop_sse) = spawn_mock_server(move |_req| {
            // Omit Content-Length to exercise streaming byte-cap enforcement.
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{sse_body}"
            )
        });
        let cfg_sse = http_cfg("srv-huge-sse", &url_sse, McpAuthSource::None);
        let err_sse = McpHttpClient::connect(&cfg_sse, None, Duration::from_secs(5)).unwrap_err();
        stop_sse.store(true, Ordering::SeqCst);
        assert!(
            matches!(err_sse, McpClientError::Protocol(ref m) if m.contains("limit")),
            "got {err_sse:?}"
        );
    }

    #[test]
    fn bearer_token_is_sent_and_scrubbed_from_errors_and_debug() {
        let secret_token = "super-secret-mcp-token-98765";
        let got_auth: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let got_auth_bg = got_auth.clone();
        let secret_echo = secret_token.to_string();

        let (url, stop) = spawn_mock_server(move |req| {
            *got_auth_bg.lock().unwrap() = req.headers.get("authorization").cloned();
            http_response(
                "500 Internal Server Error",
                "application/json",
                "",
                &json!({"error": {"message": format!("bad token: {secret_echo}")}}).to_string(),
            )
        });

        let resolver: McpHttpAuthResolver =
            Arc::new(move |_| Ok(Some(Zeroizing::new(secret_token.to_string()))));
        let cfg = http_cfg("srv-auth", &url, McpAuthSource::Vault);
        let err = McpHttpClient::connect(&cfg, Some(resolver), Duration::from_secs(5)).unwrap_err();
        stop.store(true, Ordering::SeqCst);

        assert_eq!(
            got_auth.lock().unwrap().as_deref(),
            Some("Bearer super-secret-mcp-token-98765")
        );
        let msg = format!("{err} | {err:?}");
        assert!(
            !msg.contains(secret_token),
            "secret token leaked into error: {msg}"
        );
        assert!(msg.contains("[REDACTED]"), "expected redaction in: {msg}");

        // Verify Debug on McpHttpClient never exposes any token.
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains(secret_token));
    }

    #[test]
    fn manager_persists_http_session_evicts_on_config_change_and_vault_lock() {
        let init_count = Arc::new(AtomicUsize::new(0));
        let init_bg = init_count.clone();
        let (url, stop) = spawn_mock_server(move |req| {
            if req.method == "DELETE" {
                return "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .into();
            }
            let v: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
            let method = v.get("method").and_then(Value::as_str).unwrap_or("");
            let id = v.get("id").cloned().unwrap_or(Value::Null);
            match method {
                "initialize" => {
                    let n = init_bg.fetch_add(1, Ordering::SeqCst) + 1;
                    http_response(
                        "200 OK",
                        "application/json",
                        &format!("Mcp-Session-Id: sess-{n}\r\n"),
                        &json!({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": "2024-11-05"}})
                            .to_string(),
                    )
                }
                "notifications/initialized" => {
                    "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
                }
                "tools/list" => http_response(
                    "200 OK",
                    "application/json",
                    "",
                    &json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [{"name": "ok"}]}})
                        .to_string(),
                ),
                _ => http_response("400 Bad Request", "application/json", "", "{}"),
            }
        });

        let mgr = McpClientManager::new();
        let vault_unlocked = Arc::new(AtomicBool::new(true));
        let unlocked_bg = vault_unlocked.clone();
        mgr.set_http_auth_resolver(Some(Arc::new(move |cfg| {
            if matches!(
                cfg.transport,
                McpTransportKind::StreamableHttp {
                    auth_source: McpAuthSource::Vault,
                    ..
                }
            ) {
                if unlocked_bg.load(Ordering::SeqCst) {
                    Ok(Some(Zeroizing::new("tok-live".into())))
                } else {
                    Err(McpClientError::Io("vault locked".into()))
                }
            } else {
                Ok(None)
            }
        })));

        let cfg_vault = http_cfg("srv-v", &url, McpAuthSource::Vault);
        let cfg_none = http_cfg("srv-n", &url, McpAuthSource::None);

        // Two calls reuse the same HTTP session (only 1 initialize per server).
        assert_eq!(mgr.list_tools(&cfg_vault).unwrap().len(), 1);
        assert_eq!(mgr.list_tools(&cfg_vault).unwrap().len(), 1);
        assert_eq!(mgr.list_tools(&cfg_none).unwrap().len(), 1);
        assert_eq!(init_count.load(Ordering::SeqCst), 2);
        assert!(mgr.is_running("srv-v"));
        assert!(mgr.is_running("srv-n"));

        // Vault lock evicts ONLY the Vault-authenticated session, keeping None session live.
        vault_unlocked.store(false, Ordering::SeqCst);
        mgr.evict_vault_sessions();
        assert!(!mgr.is_running("srv-v"));
        assert!(mgr.is_running("srv-n"));
        assert!(mgr.list_tools(&cfg_vault).is_err());

        // Reconcile with changed auth_source/URL evicts the changed server.
        let mut cfg_none_v2 = cfg_none.clone();
        cfg_none_v2.transport = McpTransportKind::StreamableHttp {
            url: format!("{url}/v2"),
            auth_source: McpAuthSource::None,
        };
        mgr.reconcile(&[cfg_none_v2]);
        assert!(!mgr.is_running("srv-n"));

        mgr.shutdown_all();
        stop.store(true, Ordering::SeqCst);
    }

    #[test]
    fn evict_vault_sessions_before_preserves_post_unlock_session_and_skips_delete_and_auth() {
        let delete_hits = Arc::new(AtomicUsize::new(0));
        let delete_bg = delete_hits.clone();
        let (url, stop) = spawn_mock_server(move |req| {
            if req.method == "DELETE" {
                delete_bg.fetch_add(1, Ordering::SeqCst);
                return "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .into();
            }
            let v: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
            let method = v.get("method").and_then(Value::as_str).unwrap_or("");
            let id = v.get("id").cloned().unwrap_or(Value::Null);
            match method {
                "initialize" => http_response(
                    "200 OK",
                    "application/json",
                    "Mcp-Session-Id: sess-vault-1\r\n",
                    &json!({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": "2024-11-05"}})
                        .to_string(),
                ),
                "notifications/initialized" => {
                    "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
                }
                "tools/list" => http_response(
                    "200 OK",
                    "application/json",
                    "",
                    &json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [{"name": "ok"}]}})
                        .to_string(),
                ),
                _ => http_response("400 Bad Request", "application/json", "", "{}"),
            }
        });

        let auth_calls = Arc::new(AtomicUsize::new(0));
        let auth_bg = auth_calls.clone();
        let mgr = McpClientManager::new();
        mgr.set_http_auth_resolver(Some(Arc::new(move |_| {
            auth_bg.fetch_add(1, Ordering::SeqCst);
            Ok(Some(Zeroizing::new("tok-live".into())))
        })));

        let cfg_before = http_cfg("srv-before", &url, McpAuthSource::Vault);
        let cfg_after = http_cfg("srv-after", &url, McpAuthSource::Vault);

        // Session connected before vault lock (epoch 0).
        assert_eq!(mgr.list_tools(&cfg_before).unwrap().len(), 1);
        assert!(mgr.is_running("srv-before"));

        // Vault locks synchronously (epoch becomes 1), then user unlocks and connects srv-after at epoch 1
        // before the delayed background eviction thread runs `evict_vault_sessions_before(1)`.
        let lock_epoch = mgr.bump_vault_epoch();
        assert_eq!(mgr.list_tools(&cfg_after).unwrap().len(), 1);
        assert!(mgr.is_running("srv-after"));

        let auth_before_evict = auth_calls.load(Ordering::SeqCst);
        mgr.evict_vault_sessions_before(lock_epoch);
        assert!(
            !mgr.is_running("srv-before"),
            "session created before lock_epoch must be evicted"
        );
        assert!(
            mgr.is_running("srv-after"),
            "post-unlock session created at lock_epoch must be preserved"
        );
        assert_eq!(
            auth_calls.load(Ordering::SeqCst),
            auth_before_evict,
            "evict_vault_sessions_before must not invoke auth_resolver"
        );
        assert_eq!(
            delete_hits.load(Ordering::SeqCst),
            0,
            "evict_vault_sessions_before must not send network DELETE"
        );

        // shutdown_all also suppresses DELETE and avoids calling auth_resolver.
        mgr.shutdown_all();
        assert_eq!(
            auth_calls.load(Ordering::SeqCst),
            auth_before_evict,
            "shutdown_all must not invoke auth_resolver"
        );
        assert_eq!(
            delete_hits.load(Ordering::SeqCst),
            0,
            "shutdown_all must not send network DELETE"
        );
        stop.store(true, Ordering::SeqCst);
    }

    #[test]
    fn http_404_distinguishes_expired_session_from_stateless_missing_endpoint() {
        // 1. Stateless/misconfigured endpoint returning 404 without a session id returns Protocol
        //    and does NOT retry.
        let stateless_hits = Arc::new(AtomicUsize::new(0));
        let stateless_bg = stateless_hits.clone();
        let (url_missing, stop_missing) = spawn_mock_server(move |_req| {
            stateless_bg.fetch_add(1, Ordering::SeqCst);
            http_response("404 Not Found", "text/plain", "", "not found")
        });
        let mgr = McpClientManager::new();
        let cfg_missing = http_cfg("srv-404-stateless", &url_missing, McpAuthSource::None);
        let err = mgr.list_tools(&cfg_missing).unwrap_err();
        stop_missing.store(true, Ordering::SeqCst);
        assert!(
            matches!(err, McpClientError::Protocol(ref m) if m.contains("not found")),
            "expected Protocol(not found), got {err:?}"
        );
        assert_eq!(
            stateless_hits.load(Ordering::SeqCst),
            1,
            "stateless 404 must not retry"
        );

        // 2. Stateful endpoint with Mcp-Session-Id returning 404:
        //    - idempotent list_tools reconnects once and succeeds;
        //    - mutating call_tool does NOT retry and clears the dead session.
        let list_count = Arc::new(AtomicUsize::new(0));
        let list_bg = list_count.clone();
        let call_count = Arc::new(AtomicUsize::new(0));
        let call_bg = call_count.clone();
        let init_count = Arc::new(AtomicUsize::new(0));
        let init_bg = init_count.clone();
        let (url_stateful, stop_stateful) = spawn_mock_server(move |req| {
            if req.method == "DELETE" {
                return "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .into();
            }
            let v: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
            let method = v.get("method").and_then(Value::as_str).unwrap_or("");
            let id = v.get("id").cloned().unwrap_or(Value::Null);
            match method {
                "initialize" => {
                    let n = init_bg.fetch_add(1, Ordering::SeqCst) + 1;
                    http_response(
                        "200 OK",
                        "application/json",
                        &format!("Mcp-Session-Id: sess-{n}\r\n"),
                        &json!({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": "2024-11-05"}})
                            .to_string(),
                    )
                }
                "notifications/initialized" => {
                    "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
                }
                "tools/list" => {
                    let n = list_bg.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        http_response("404 Not Found", "text/plain", "", "expired")
                    } else {
                        http_response(
                            "200 OK",
                            "application/json",
                            "",
                            &json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [{"name": "recovered"}]}})
                                .to_string(),
                        )
                    }
                }
                "tools/call" => {
                    call_bg.fetch_add(1, Ordering::SeqCst);
                    http_response("404 Not Found", "text/plain", "", "expired")
                }
                _ => http_response("400 Bad Request", "application/json", "", "{}"),
            }
        });

        let cfg_stateful = http_cfg("srv-404-stateful", &url_stateful, McpAuthSource::None);
        let tools = mgr
            .list_tools(&cfg_stateful)
            .expect("list_tools should reconnect once after stateful 404");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "recovered");
        assert_eq!(init_count.load(Ordering::SeqCst), 2);
        assert!(mgr.is_running("srv-404-stateful"));

        let call_err = mgr
            .call_tool(&cfg_stateful, "recovered", json!({}))
            .unwrap_err();
        assert!(
            matches!(call_err, McpClientError::Io(ref m) if m.contains("expired")),
            "got {call_err:?}"
        );
        assert_eq!(
            call_count.load(Ordering::SeqCst),
            1,
            "mutating call_tool must not retry on 404"
        );
        assert!(!mgr.is_running("srv-404-stateful"));
        mgr.shutdown_all();
        stop_stateful.store(true, Ordering::SeqCst);
    }

    #[test]
    fn bearer_token_with_control_chars_is_rejected_without_leaking_secret() {
        let bad_secret = "tok-secret\r\nX-Injected: yes";
        let resolver: McpHttpAuthResolver =
            Arc::new(move |_| Ok(Some(Zeroizing::new(bad_secret.to_string()))));
        let cfg = http_cfg(
            "srv-ctrl-tok",
            "http://127.0.0.1:9/mcp",
            McpAuthSource::Vault,
        );
        let err = McpHttpClient::connect(&cfg, Some(resolver), Duration::from_secs(2)).unwrap_err();
        let text = format!("{err} | {err:?}");
        assert!(
            matches!(err, McpClientError::InvalidConfig(_)),
            "expected InvalidConfig, got {err:?}"
        );
        assert!(
            !text.contains("tok-secret") && !text.contains("X-Injected"),
            "control-char token leaked in error: {text}"
        );
    }

    #[test]
    fn sse_ignores_custom_event_types_and_enforces_max_sse_events() {
        // Custom `event: ping` with non-JSON `data: ok` must be ignored without failing.
        let sse_custom = concat!(
            "event: ping\n",
            "data: ok\n\n",
            "event: endpoint\n",
            "data: /mcp/v2\n\n",
            "event: message\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"ok\":true}}\n\n",
        );
        let res = parse_sse_response(
            std::io::Cursor::new(sse_custom.as_bytes()),
            7,
            Instant::now() + Duration::from_secs(5),
            None,
        )
        .expect("custom SSE events should be ignored");
        assert_eq!(res, json!({"ok": true}));

        // Exceeding MAX_MCP_SSE_EVENTS fails closed with Protocol limit error.
        let mut flood = String::new();
        for _ in 0..=MAX_MCP_SSE_EVENTS {
            flood.push_str("event: ping\ndata: ok\n\n");
        }
        let err = parse_sse_response(
            std::io::Cursor::new(flood.as_bytes()),
            7,
            Instant::now() + Duration::from_secs(5),
            None,
        )
        .unwrap_err();
        assert!(
            matches!(err, McpClientError::Protocol(ref m) if m.contains("event limit")),
            "expected SSE event limit error, got {err:?}"
        );
    }
}
