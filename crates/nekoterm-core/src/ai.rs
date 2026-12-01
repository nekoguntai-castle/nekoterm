//! Provider-agnostic AI assistant HTTP/JSON client (UI-free, zero-trust).
//!
//! Supports two standard protocols (disabled by default until configured — zero unsolicited
//! network calls):
//! * OpenAI-compatible Chat Completions (`POST {endpoint}/chat/completions`)
//! * Anthropic Messages API (`POST {endpoint}/v1/messages`, `x-api-key`, `anthropic-version: 2023-06-01`)
//!
//! Security invariants:
//! * `http://` is accepted ONLY for loopback (`localhost`, `127.0.0.1`/loopback IPv4, `[::1]`);
//!   remote endpoints MUST use `https://`. Embedded credentials, fragments, queries and non-HTTP
//!   schemes are refused.
//! * Redirects are disabled (`max_redirects(0)`) so an authenticated request can never be bounced
//!   to another host or scheme.
//! * Bounded timeout (`30s`) and bounded response body (`2 MiB`).
//! * API keys live in `Zeroizing<String>`, never appear in `Debug` or `Display`, and are scrubbed
//!   from any error message returned by this module.

use std::fmt;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use ureq::Agent;
use ureq::http::Uri;
use ureq::tls::{RootCerts, TlsConfig};
use zeroize::Zeroizing;

/// Total HTTP timeout for AI completion requests.
pub const AI_TIMEOUT: Duration = Duration::from_secs(30);
/// Connect timeout for AI completion requests.
pub const AI_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum AI response body size (2 MiB).
pub const MAX_AI_RESPONSE_BYTES: u64 = 2 * 1024 * 1024;
/// Maximum endpoint URL length.
pub const MAX_ENDPOINT_LEN: usize = 2048;
/// Maximum model identifier length.
pub const MAX_MODEL_LEN: usize = 256;
/// Maximum suggested shell command blocks extracted from a single markdown message.
pub const MAX_SUGGESTED_COMMANDS: usize = 32;
/// Maximum byte length of a single extracted suggested command (matches `quick_commands::MAX_TEXT_BYTES`).
pub const MAX_SUGGESTED_COMMAND_BYTES: usize = 16 * 1024;
/// Maximum line count of a single extracted suggested command (matches `quick_commands::MAX_TEXT_LINES`).
pub const MAX_SUGGESTED_COMMAND_LINES: usize = 200;
/// Anthropic API version header value.
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Anthropic default max_tokens when not otherwise specified.
const ANTHROPIC_MAX_TOKENS: u32 = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiProvider {
    #[default]
    Disabled,
    OpenAiCompat,
    Anthropic,
}

impl AiProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            AiProvider::Disabled => "disabled",
            AiProvider::OpenAiCompat => "openai_compat",
            AiProvider::Anthropic => "anthropic",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "openai_compat" => AiProvider::OpenAiCompat,
            "anthropic" => AiProvider::Anthropic,
            _ => AiProvider::Disabled,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            AiProvider::Disabled => "Disabled",
            AiProvider::OpenAiCompat => "OpenAI-compatible",
            AiProvider::Anthropic => "Anthropic",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiKeySource {
    #[default]
    None,
    Vault,
    Env,
}

impl AiKeySource {
    pub fn as_str(self) -> &'static str {
        match self {
            AiKeySource::None => "none",
            AiKeySource::Vault => "vault",
            AiKeySource::Env => "env",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "vault" => AiKeySource::Vault,
            "env" => AiKeySource::Env,
            _ => AiKeySource::None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatRole {
    System,
    User,
    Assistant,
}

impl ChatRole {
    fn as_wire(self) -> &'static str {
        match self {
            ChatRole::System => "system",
            ChatRole::User => "user",
            ChatRole::Assistant => "assistant",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub content: String,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::System,
            content: content.into(),
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::User,
            content: content.into(),
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::Assistant,
            content: content.into(),
        }
    }
}

/// Configuration for a single AI completion request.
///
/// `Debug` redacts `api_key` so credentials can never leak to logs or error formatting.
#[derive(Clone)]
pub struct AiConfig {
    pub provider: AiProvider,
    pub endpoint: String,
    pub model: String,
    pub api_key: Option<Zeroizing<String>>,
}

impl fmt::Debug for AiConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AiConfig")
            .field("provider", &self.provider)
            .field("endpoint", &self.endpoint)
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

/// Errors produced by AI validation, HTTP transport, or response parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AiError {
    Disabled,
    InvalidEndpoint(String),
    InvalidModel(String),
    Cancelled,
    Timeout,
    TooLarge,
    HttpStatus { status: u16, detail: String },
    Network(String),
    Parse(String),
}

impl fmt::Display for AiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AiError::Disabled => write!(f, "AI assistant is disabled in Settings."),
            AiError::InvalidEndpoint(why) => write!(f, "Invalid AI endpoint URL: {why}"),
            AiError::InvalidModel(why) => write!(f, "Invalid AI model: {why}"),
            AiError::Cancelled => write!(f, "Request cancelled."),
            AiError::Timeout => write!(
                f,
                "AI request timed out after {} seconds.",
                AI_TIMEOUT.as_secs()
            ),
            AiError::TooLarge => write!(f, "AI response exceeded the 2 MiB size limit."),
            AiError::HttpStatus { status, detail } if detail.is_empty() => {
                write!(f, "AI provider returned HTTP {status}.")
            }
            AiError::HttpStatus { status, detail } => {
                write!(f, "AI provider returned HTTP {status}: {detail}")
            }
            AiError::Network(why) => write!(f, "AI request failed: {why}"),
            AiError::Parse(why) => write!(f, "Could not parse AI response: {why}"),
        }
    }
}

impl std::error::Error for AiError {}

/// Scrub any occurrence of `secret`, control characters, and hidden/BiDi format characters from an error string.
pub fn redact_secret(text: &str, secret: Option<&str>) -> String {
    let mut out = text.to_string();
    if let Some(s) = secret.filter(|s| !s.is_empty()) {
        out = out.replace(s, "[REDACTED]");
    }
    crate::stream::text::clean_line(&out, 240)
}

/// A validated, normalized AI endpoint URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedEndpoint {
    pub base_url: String,
    pub scheme: &'static str,
    pub is_loopback: bool,
}

fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let bare = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    bare.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Strictly validate an AI endpoint URL.
///
/// Rules:
/// * `http://` is permitted ONLY for loopback (`localhost`, `127.0.0.1`/loopback IPv4, `[::1]`).
/// * Remote endpoints MUST use `https://`.
/// * Embedded credentials (`user:pass@host`), fragments, queries, control chars, and non-HTTP
///   schemes are refused.
pub fn validate_endpoint_url(raw: &str) -> Result<ValidatedEndpoint, AiError> {
    if raw.chars().any(char::is_control) {
        return Err(AiError::InvalidEndpoint(
            "endpoint URL must not contain control characters".into(),
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AiError::InvalidEndpoint("endpoint URL is empty".into()));
    }
    if trimmed.len() > MAX_ENDPOINT_LEN {
        return Err(AiError::InvalidEndpoint("endpoint URL is too long".into()));
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err(AiError::InvalidEndpoint(
            "endpoint URL must not contain whitespace".into(),
        ));
    }
    if trimmed.contains('#') || trimmed.contains('?') {
        return Err(AiError::InvalidEndpoint(
            "endpoint URL must not contain query strings or fragments".into(),
        ));
    }
    let Some((raw_scheme, rest)) = trimmed.split_once("://") else {
        return Err(AiError::InvalidEndpoint(
            "endpoint URL must start with https:// or http://".into(),
        ));
    };
    let scheme = if raw_scheme.eq_ignore_ascii_case("https") {
        "https"
    } else if raw_scheme.eq_ignore_ascii_case("http") {
        "http"
    } else {
        return Err(AiError::InvalidEndpoint(
            "only https:// (or http:// for loopback) is allowed".into(),
        ));
    };
    if rest.is_empty() || rest.starts_with('/') {
        return Err(AiError::InvalidEndpoint("missing host".into()));
    }
    let authority_part = rest.split('/').next().unwrap_or("");
    if authority_part.contains('@') {
        return Err(AiError::InvalidEndpoint(
            "embedded credentials in URL are not allowed".into(),
        ));
    }

    let normalized = format!("{scheme}://{}", rest.trim_end_matches('/'));
    let uri: Uri = normalized
        .parse()
        .map_err(|_| AiError::InvalidEndpoint("malformed URL".into()))?;
    let auth = uri
        .authority()
        .ok_or_else(|| AiError::InvalidEndpoint("missing host".into()))?;
    if auth.as_str().contains('@') {
        return Err(AiError::InvalidEndpoint(
            "embedded credentials in URL are not allowed".into(),
        ));
    }
    let host = uri
        .host()
        .ok_or_else(|| AiError::InvalidEndpoint("missing host".into()))?;
    if host.is_empty() {
        return Err(AiError::InvalidEndpoint("missing host".into()));
    }
    // Verify optional port is non-zero if present.
    if let Some(p) = uri.port_u16()
        && p == 0
    {
        return Err(AiError::InvalidEndpoint("port 0 is not valid".into()));
    }
    let loopback = is_loopback_host(host);
    if scheme == "http" && !loopback {
        return Err(AiError::InvalidEndpoint(
            "http:// is allowed only for loopback (localhost, 127.0.0.1, [::1]); remote endpoints must use https://".into(),
        ));
    }

    Ok(ValidatedEndpoint {
        base_url: normalized,
        scheme,
        is_loopback: loopback,
    })
}

/// Build the full POST URL for the selected provider.
pub fn build_request_url(
    validated: &ValidatedEndpoint,
    provider: AiProvider,
) -> Result<String, AiError> {
    match provider {
        AiProvider::Disabled => Err(AiError::Disabled),
        AiProvider::OpenAiCompat => Ok(format!("{}/chat/completions", validated.base_url)),
        AiProvider::Anthropic => {
            if validated.base_url.ends_with("/v1") {
                Ok(format!("{}/messages", validated.base_url))
            } else {
                Ok(format!("{}/v1/messages", validated.base_url))
            }
        }
    }
}

fn validate_model(model: &str) -> Result<&str, AiError> {
    let m = model.trim();
    if m.is_empty() {
        return Err(AiError::InvalidModel("model name is empty".into()));
    }
    if m.len() > MAX_MODEL_LEN || m.chars().any(char::is_control) {
        return Err(AiError::InvalidModel(
            "model name is too long or contains control characters".into(),
        ));
    }
    Ok(m)
}

/// Build an OpenAI-compatible Chat Completions JSON request payload.
pub fn build_openai_request(model: &str, messages: &[ChatMessage]) -> Value {
    let wire_msgs: Vec<Value> = messages
        .iter()
        .map(|m| {
            json!({
                "role": m.role.as_wire(),
                "content": m.content,
            })
        })
        .collect();
    json!({
        "model": model,
        "messages": wire_msgs,
        "stream": false,
    })
}

/// Build an Anthropic Messages API JSON request payload.
pub fn build_anthropic_request(model: &str, messages: &[ChatMessage]) -> Value {
    let system_parts: Vec<&str> = messages
        .iter()
        .filter(|m| m.role == ChatRole::System && !m.content.trim().is_empty())
        .map(|m| m.content.as_str())
        .collect();
    let wire_msgs: Vec<Value> = messages
        .iter()
        .filter(|m| m.role != ChatRole::System)
        // Anthropic Messages API requires the conversation to begin with a user turn.
        .skip_while(|m| m.role != ChatRole::User)
        .map(|m| {
            json!({
                "role": m.role.as_wire(),
                "content": m.content,
            })
        })
        .collect();
    let mut obj = serde_json::Map::new();
    obj.insert("model".into(), json!(model));
    obj.insert("max_tokens".into(), json!(ANTHROPIC_MAX_TOKENS));
    if !system_parts.is_empty() {
        obj.insert("system".into(), json!(system_parts.join("\n\n")));
    }
    obj.insert("messages".into(), Value::Array(wire_msgs));
    Value::Object(obj)
}

/// Parse an OpenAI-compatible Chat Completions JSON response body.
pub fn parse_openai_response(body: &[u8]) -> Result<String, AiError> {
    let v: Value =
        serde_json::from_slice(body).map_err(|_| AiError::Parse("invalid JSON response".into()))?;
    let content = v
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str);
    match content {
        Some(s) => Ok(s.to_string()),
        None => Err(AiError::Parse(
            "response did not contain choices[0].message.content".into(),
        )),
    }
}

/// Parse an Anthropic Messages API JSON response body.
pub fn parse_anthropic_response(body: &[u8]) -> Result<String, AiError> {
    let v: Value =
        serde_json::from_slice(body).map_err(|_| AiError::Parse("invalid JSON response".into()))?;
    let Some(blocks) = v.get("content").and_then(Value::as_array) else {
        return Err(AiError::Parse(
            "response did not contain content array".into(),
        ));
    };
    let mut out = String::new();
    for b in blocks {
        if b.get("type").and_then(Value::as_str) == Some("text")
            && let Some(txt) = b.get("text").and_then(Value::as_str)
        {
            out.push_str(txt);
        }
    }
    if out.is_empty() {
        return Err(AiError::Parse(
            "response did not contain any text content blocks".into(),
        ));
    }
    Ok(out)
}

fn parse_error_detail(body: &[u8], secret: Option<&str>) -> String {
    if let Ok(v) = serde_json::from_slice::<Value>(body)
        && let Some(msg) = v
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .or_else(|| v.get("message").and_then(Value::as_str))
    {
        return redact_secret(msg, secret);
    }
    String::new()
}

fn build_agent(allow_loopback_http: bool) -> Agent {
    let mut builder = Agent::config_builder()
        .user_agent(concat!("NekoTerm/", env!("CARGO_PKG_VERSION")))
        .https_only(!allow_loopback_http)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .http_status_as_error(false)
        .timeout_global(Some(AI_TIMEOUT))
        .timeout_connect(Some(AI_CONNECT_TIMEOUT))
        .timeout_per_read(Some(AI_TIMEOUT))
        .tls_config(
            TlsConfig::builder()
                .root_certs(RootCerts::PlatformVerifier)
                .unversioned_rustls_crypto_provider(Arc::new(
                    rustls::crypto::ring::default_provider(),
                ))
                .build(),
        );
    if allow_loopback_http {
        builder = builder.proxy(None);
    }
    builder.build().new_agent()
}

/// Send a synchronous chat completion request with bounded timeout and body size.
///
/// Blocking I/O: call off the UI thread.
pub fn send_chat(
    config: &AiConfig,
    messages: &[ChatMessage],
    cancel: Option<&AtomicBool>,
) -> Result<String, AiError> {
    if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
        return Err(AiError::Cancelled);
    }
    if config.provider == AiProvider::Disabled {
        return Err(AiError::Disabled);
    }
    let validated = validate_endpoint_url(&config.endpoint)?;
    let model = validate_model(&config.model)?;
    let url = build_request_url(&validated, config.provider)?;

    let payload = match config.provider {
        AiProvider::Disabled => return Err(AiError::Disabled),
        AiProvider::OpenAiCompat => build_openai_request(model, messages),
        AiProvider::Anthropic => build_anthropic_request(model, messages),
    };
    let body_bytes =
        serde_json::to_vec(&payload).map_err(|_| AiError::Parse("failed to encode JSON".into()))?;

    let secret = config
        .api_key
        .as_ref()
        .map(|k| k.as_str())
        .filter(|k| !k.is_empty());

    let agent = build_agent(validated.is_loopback);
    let mut req = agent
        .post(&url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json");

    match config.provider {
        AiProvider::Disabled => return Err(AiError::Disabled),
        AiProvider::OpenAiCompat => {
            if let Some(k) = secret {
                let auth = Zeroizing::new(format!("Bearer {k}"));
                req = req.header("Authorization", auth.as_str());
            }
        }
        AiProvider::Anthropic => {
            req = req.header("anthropic-version", ANTHROPIC_VERSION);
            if let Some(k) = secret {
                req = req.header("x-api-key", k);
            }
        }
    }

    let resp = req.send(&body_bytes[..]).map_err(|e| match e {
        ureq::Error::Timeout(_) => AiError::Timeout,
        ureq::Error::BodyExceedsLimit(_) => AiError::TooLarge,
        other => AiError::Network(redact_secret(&other.to_string(), secret)),
    })?;

    if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
        return Err(AiError::Cancelled);
    }

    let status = resp.status().as_u16();
    if let Some(declared) = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        && declared > MAX_AI_RESPONSE_BYTES
    {
        return Err(AiError::TooLarge);
    }

    let raw_body = resp
        .into_body()
        .with_config()
        .limit(MAX_AI_RESPONSE_BYTES)
        .read_to_vec()
        .map_err(|e| match e {
            ureq::Error::Timeout(_) => AiError::Timeout,
            ureq::Error::BodyExceedsLimit(_) => AiError::TooLarge,
            other => AiError::Network(redact_secret(&other.to_string(), secret)),
        })?;

    if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
        return Err(AiError::Cancelled);
    }

    if !(200..300).contains(&status) {
        return Err(AiError::HttpStatus {
            status,
            detail: parse_error_detail(&raw_body, secret),
        });
    }

    match config.provider {
        AiProvider::Disabled => Err(AiError::Disabled),
        AiProvider::OpenAiCompat => parse_openai_response(&raw_body),
        AiProvider::Anthropic => parse_anthropic_response(&raw_body),
    }
}

/// A shell command block extracted from an assistant markdown reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuggestedCommand {
    pub language: String,
    pub command: String,
}

fn is_shell_fence_lang(lang: &str) -> Option<&'static str> {
    let tag = lang.split_whitespace().next().unwrap_or("");
    match tag.to_ascii_lowercase().as_str() {
        "sh" => Some("sh"),
        "bash" => Some("bash"),
        "zsh" => Some("zsh"),
        "powershell" => Some("powershell"),
        "cmd" => Some("cmd"),
        _ => None,
    }
}

fn count_leading_backticks(line: &str) -> usize {
    line.bytes().take_while(|&b| b == b'`').count()
}

/// Extract fenced shell code blocks (`sh`, `bash`, `zsh`, `powershell`, `cmd`) from markdown.
pub fn extract_suggested_commands(markdown: &str) -> Vec<SuggestedCommand> {
    let normalized = markdown.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = Vec::new();
    let mut in_fence: Option<(usize, Option<&'static str>)> = None;
    let mut buf: Vec<&str> = Vec::new();
    let mut buf_bytes: usize = 0;
    let mut oversized = false;

    for line in normalized.split('\n') {
        let trimmed_start = line.trim_start_matches(' ');
        let leading_spaces = line.len() - trimmed_start.len();
        let ticks = if leading_spaces <= 3 {
            count_leading_backticks(trimmed_start)
        } else {
            0
        };

        match in_fence {
            None => {
                if ticks >= 3 {
                    let info = trimmed_start[ticks..].trim();
                    let lang = is_shell_fence_lang(info);
                    in_fence = Some((ticks, lang));
                    buf.clear();
                    buf_bytes = 0;
                    oversized = false;
                }
            }
            Some((open_ticks, lang)) => {
                if ticks >= open_ticks && trimmed_start[ticks..].trim().is_empty() {
                    if let Some(l) = lang
                        && !oversized
                    {
                        let cmd = buf.join("\n");
                        let cmd = cmd.trim_end_matches('\n').trim();
                        if !cmd.is_empty()
                            && cmd.len() <= MAX_SUGGESTED_COMMAND_BYTES
                            && cmd.split('\n').count() <= MAX_SUGGESTED_COMMAND_LINES
                        {
                            out.push(SuggestedCommand {
                                language: l.to_string(),
                                command: cmd.to_string(),
                            });
                            if out.len() >= MAX_SUGGESTED_COMMANDS {
                                break;
                            }
                        }
                    }
                    in_fence = None;
                    buf.clear();
                    buf_bytes = 0;
                    oversized = false;
                } else if lang.is_some() && !oversized {
                    let sep = usize::from(!buf.is_empty());
                    buf_bytes = buf_bytes.saturating_add(sep + line.len());
                    buf.push(line);
                    if buf_bytes > MAX_SUGGESTED_COMMAND_BYTES
                        || buf.len() > MAX_SUGGESTED_COMMAND_LINES
                    {
                        oversized = true;
                        buf.clear();
                    }
                }
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_loopback_http_and_remote_https_strictly() {
        for ok in [
            "http://localhost:11434/v1",
            "http://LOCALHOST:11434/v1/",
            "http://127.0.0.1:11434/v1",
            "http://[::1]:11434/v1",
            "https://api.openai.com/v1",
            "https://api.anthropic.com",
            "https://openrouter.ai/api/v1/",
            "https://localhost:8443/v1",
        ] {
            let v = validate_endpoint_url(ok).unwrap_or_else(|e| panic!("{ok}: {e}"));
            assert!(!v.base_url.ends_with('/'));
        }

        for bad in [
            "",
            "   ",
            "https://user:pass@api.openai.com/v1",
            "http://user:pass@localhost:11434/v1",
            "http://api.openai.com/v1",
            "http://192.168.1.50:11434/v1",
            "http://10.0.0.1:11434/v1",
            "http://169.254.169.254/latest",
            "http://0.0.0.0:11434/v1",
            "file:///etc/passwd",
            "ftp://example.com/v1",
            "ws://localhost:8080",
            "javascript:alert(1)",
            "https://api.openai.com/v1?foo=bar",
            "https://api.openai.com/v1#frag",
            "https://api.openai.com/v1\n",
            "https://api.openai.com:0/v1",
            "http://localhost.attacker.com",
            "http://localhost@attacker.com",
            "http://127.0.0.1.nip.io",
            "HTTP://api.openai.com/v1",
        ] {
            assert!(
                validate_endpoint_url(bad).is_err(),
                "{bad:?} should have been refused"
            );
        }
    }

    #[test]
    fn builds_provider_urls_without_duplicate_v1_or_slashes() {
        let oa = validate_endpoint_url("http://localhost:11434/v1/").unwrap();
        assert_eq!(
            build_request_url(&oa, AiProvider::OpenAiCompat).unwrap(),
            "http://localhost:11434/v1/chat/completions"
        );

        let ant_root = validate_endpoint_url("https://api.anthropic.com/").unwrap();
        assert_eq!(
            build_request_url(&ant_root, AiProvider::Anthropic).unwrap(),
            "https://api.anthropic.com/v1/messages"
        );

        let ant_v1 = validate_endpoint_url("https://api.anthropic.com/v1").unwrap();
        assert_eq!(
            build_request_url(&ant_v1, AiProvider::Anthropic).unwrap(),
            "https://api.anthropic.com/v1/messages"
        );
    }

    #[test]
    fn openai_request_and_response_roundtrip() {
        let msgs = vec![
            ChatMessage::system("Be concise."),
            ChatMessage::user("List files"),
            ChatMessage::assistant("Use `ls`."),
        ];
        let req = build_openai_request("llama3.2", &msgs);
        assert_eq!(req["model"], "llama3.2");
        assert_eq!(req["stream"], false);
        assert_eq!(req["messages"][0]["role"], "system");
        assert_eq!(req["messages"][1]["role"], "user");
        assert_eq!(req["messages"][2]["role"], "assistant");

        let resp = br#"{"id":"1","choices":[{"message":{"role":"assistant","content":"```bash\nls -la\n```"}}]}"#;
        assert_eq!(parse_openai_response(resp).unwrap(), "```bash\nls -la\n```");
        assert!(parse_openai_response(br#"{"choices":[]}"#).is_err());
    }

    #[test]
    fn anthropic_request_and_response_roundtrip() {
        let msgs = vec![
            ChatMessage::system("System rule"),
            ChatMessage::user("Check disk"),
        ];
        let req = build_anthropic_request("claude-sonnet-4-5", &msgs);
        assert_eq!(req["model"], "claude-sonnet-4-5");
        assert_eq!(req["system"], "System rule");
        assert_eq!(req["messages"].as_array().unwrap().len(), 1);
        assert_eq!(req["messages"][0]["role"], "user");

        let resp = br#"{"id":"msg_1","content":[{"type":"text","text":"Run "},{"type":"text","text":"df -h"}]}"#;
        assert_eq!(parse_anthropic_response(resp).unwrap(), "Run df -h");
        assert!(parse_anthropic_response(br#"{"content":[]}"#).is_err());
    }

    #[test]
    fn api_key_is_never_exposed_in_debug_or_redacted_errors() {
        let secret = "sk-ant-super-secret-value-9999";
        let cfg = AiConfig {
            provider: AiProvider::Anthropic,
            endpoint: "https://api.anthropic.com".into(),
            model: "claude-sonnet-4-5".into(),
            api_key: Some(Zeroizing::new(secret.into())),
        };
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains(secret), "{dbg}");
        assert!(dbg.contains("[REDACTED]"), "{dbg}");

        let raw_err = format!("upstream rejected key {secret}\nplease check");
        let cleaned = redact_secret(&raw_err, Some(secret));
        assert!(!cleaned.contains(secret), "{cleaned}");
        assert!(cleaned.contains("[REDACTED]"), "{cleaned}");
    }

    #[test]
    fn extracts_only_shell_command_blocks() {
        let md = "\
Here is a Python snippet to ignore:
```python
print('hello')
```

And a bash command:
```bash
ls -la /var/log
df -h
```

Also zsh and powershell:
```ZSH
grep -rn error .
```
```powershell
Get-Process
```
```cmd
dir /b
```
```sh
   
```
";
        let cmds = extract_suggested_commands(md);
        assert_eq!(cmds.len(), 4);
        assert_eq!(cmds[0].language, "bash");
        assert_eq!(cmds[0].command, "ls -la /var/log\ndf -h");
        assert_eq!(cmds[1].language, "zsh");
        assert_eq!(cmds[1].command, "grep -rn error .");
        assert_eq!(cmds[2].language, "powershell");
        assert_eq!(cmds[2].command, "Get-Process");
        assert_eq!(cmds[3].language, "cmd");
        assert_eq!(cmds[3].command, "dir /b");
    }

    #[test]
    fn redact_secret_strips_bidi_hidden_and_control_chars() {
        let secret = "sk-secret-42";
        let dirty = format!("bad\u{202E}txt\u{200B}\u{2066}\x1b[31m {secret}\x07\u{FEFF}");
        let cleaned = redact_secret(&dirty, Some(secret));
        assert!(!cleaned.contains(secret));
        assert!(cleaned.contains("[REDACTED]"));
        assert!(!cleaned.contains('\u{202E}'));
        assert!(!cleaned.contains('\u{200B}'));
        assert!(!cleaned.contains('\u{2066}'));
        assert!(!cleaned.contains('\u{FEFF}'));
        assert!(!cleaned.chars().any(char::is_control));
    }

    #[test]
    fn extract_suggested_commands_skips_oversized_blocks() {
        let huge = "echo x\n".repeat(300);
        let too_many_bytes = "a".repeat(MAX_SUGGESTED_COMMAND_BYTES + 100);
        let md = format!("```sh\n{huge}```\n```bash\n{too_many_bytes}\n```\n```sh\necho ok\n```\n");
        let cmds = extract_suggested_commands(&md);
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].command, "echo ok");
    }

    #[test]
    fn anthropic_request_drops_leading_assistant_turns() {
        let msgs = vec![
            ChatMessage::system("sys"),
            ChatMessage::assistant("stale assistant"),
            ChatMessage::user("hello"),
            ChatMessage::assistant("hi"),
        ];
        let req = build_anthropic_request("claude-sonnet-4-5", &msgs);
        let arr = req["messages"].as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["role"], "user");
        assert_eq!(arr[1]["role"], "assistant");
    }
}
