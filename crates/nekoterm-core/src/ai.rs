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

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::io::{BufRead, BufReader};
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use ureq::Agent;
use ureq::http::Uri;
use ureq::tls::{RootCerts, TlsConfig};
use zeroize::Zeroizing;

/// Total HTTP timeout for non-streaming AI completion requests.
pub const AI_TIMEOUT: Duration = Duration::from_secs(30);
/// Connect timeout for AI completion requests.
pub const AI_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Per-read idle timeout for streaming AI completion requests.
pub const AI_STREAM_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// Total wall-clock timeout for streaming AI completion requests.
pub const AI_STREAM_TOTAL_TIMEOUT: Duration = Duration::from_secs(180);
/// Maximum AI response body size (2 MiB).
pub const MAX_AI_RESPONSE_BYTES: u64 = 2 * 1024 * 1024;
/// Maximum single SSE/NDJSON line length (256 KiB).
pub const MAX_SSE_LINE_BYTES: usize = 256 * 1024;
/// Maximum number of models returned by live discovery.
pub const MAX_DISCOVERED_MODELS: usize = 256;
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
/// Maximum number of tool definitions encoded in a single AI request.
pub const MAX_AI_TOOLS: usize = 64;
/// Maximum number of tool calls accepted from a single assistant reply.
pub const MAX_AI_TOOL_CALLS_PER_TURN: usize = 8;
/// Maximum UTF-8 byte length of a single tool result sent back to the AI provider (32 KiB).
pub const MAX_TOOL_RESULT_BYTES: usize = 32 * 1024;
/// Maximum number of tool-execution rounds allowed per user prompt.
pub const MAX_TOOL_ROUNDS: usize = 8;
/// Suffix appended when a tool result is truncated to [`MAX_TOOL_RESULT_BYTES`].
const TOOL_RESULT_TRUNCATED_MARKER: &str = "\n[tool output truncated]";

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

/// Tool definition advertised to an AI provider in a tool-calling request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiToolDef {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// A single tool call requested by an assistant turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

/// Result of executing (or declining) one [`AiToolCall`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiToolResult {
    pub tool_call_id: String,
    pub name: String,
    pub content: String,
    pub is_error: bool,
}

/// Parsed reply from a tool-calling completion request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiReply {
    pub text: String,
    pub tool_calls: Vec<AiToolCall>,
}

/// Structured conversation message supporting system, user, assistant (with optional tool calls),
/// and tool-result turns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AiMessage {
    System(String),
    User(String),
    Assistant {
        text: String,
        tool_calls: Vec<AiToolCall>,
    },
    ToolResult(AiToolResult),
}

impl AiMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self::System(content.into())
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self::User(content.into())
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self::Assistant {
            text: content.into(),
            tool_calls: Vec::new(),
        }
    }

    pub fn assistant_with_tools(content: impl Into<String>, tool_calls: Vec<AiToolCall>) -> Self {
        Self::Assistant {
            text: content.into(),
            tool_calls,
        }
    }

    pub fn tool_result(result: AiToolResult) -> Self {
        Self::ToolResult(result)
    }
}

impl From<ChatMessage> for AiMessage {
    fn from(m: ChatMessage) -> Self {
        match m.role {
            ChatRole::System => AiMessage::System(m.content),
            ChatRole::User => AiMessage::User(m.content),
            ChatRole::Assistant => AiMessage::assistant(m.content),
        }
    }
}

/// Cap a tool result string UTF-8 safely to [`MAX_TOOL_RESULT_BYTES`], appending a truncation
/// marker if it had to be shortened.
pub fn cap_tool_result_content(content: &str) -> String {
    cap_tool_result_utf8(content, MAX_TOOL_RESULT_BYTES)
}

fn cap_tool_result_utf8(content: &str, max_bytes: usize) -> String {
    if content.len() <= max_bytes {
        return content.to_string();
    }
    let marker = TOOL_RESULT_TRUNCATED_MARKER;
    let keep = max_bytes.saturating_sub(marker.len());
    let mut end = keep.min(content.len());
    while end > 0 && !content.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + marker.len());
    out.push_str(&content[..end]);
    if max_bytes >= marker.len() {
        out.push_str(marker);
    }
    out
}

fn normalized_tool_schema(schema: &Value) -> Value {
    let mut obj = match schema {
        Value::Object(map) => map.clone(),
        _ => serde_json::Map::new(),
    };
    if !obj.contains_key("type") {
        obj.insert("type".into(), json!("object"));
    }
    if obj.get("type").and_then(Value::as_str) == Some("object") && !obj.contains_key("properties")
    {
        obj.insert("properties".into(), json!({}));
    }
    Value::Object(obj)
}

fn normalized_tool_input(args: &Value) -> Value {
    match args {
        Value::Object(_) => args.clone(),
        Value::Null => json!({}),
        other => json!({ "value": other }),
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

/// Scrub common secrets (API keys, Bearer/Basic auth headers, PEM private key blocks,
/// `password=`/`token=`/`secret=` assignments, and an optional explicit `extra_secret`)
/// while preserving multiline structure and harmless hostnames/commands.
pub fn scrub_secrets(text: &str, extra_secret: Option<&str>) -> String {
    let mut out = text.to_string();
    if let Some(s) = extra_secret.filter(|s| !s.is_empty()) {
        out = out.replace(s, "[REDACTED]");
    }
    out = scrub_pem_blocks(&out);
    out = scrub_auth_schemes(&out);
    out = scrub_key_prefixes(&out);
    out = scrub_key_value_secrets(&out);
    out = scrub_url_passwords(&out);
    scrub_command_passwords(&out)
}

const REDACTED: &str = "[REDACTED]";

/// `scheme://user:password@host`: the password goes.
fn scrub_url_passwords(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(at) = rest.find("://") {
        let start = at + 3;
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        // The authority ends where a path, query or fragment starts.
        let end = rest
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '/' | '?' | '#' | '"' | '\'' | '<' | '>')
            })
            .unwrap_or(rest.len());
        let authority = &rest[..end];
        if let Some(host) = authority.rfind('@')
            && let Some(colon) = authority[..host].find(':')
            && is_password(&authority[colon + 1..host])
        {
            out.push_str(&authority[..colon + 1]);
            out.push_str(REDACTED);
            out.push_str(&authority[host..]);
        } else {
            out.push_str(authority);
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// Whether what stands where a password goes is one: not empty, not a variable the shell fills
/// in, not redacted already.
fn is_password(value: &str) -> bool {
    let v = value.trim_matches(['"', '\'']);
    !v.is_empty() && !v.starts_with('$') && !v.starts_with(REDACTED)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Word,
    /// `;` `|` `&` `(` `)` a backtick, `$(` or the end of a line: a new command follows.
    Separator,
    /// `<` or `>` and their kin: the word after it is a file.
    Redirect,
}

#[derive(Clone, Copy)]
struct Token {
    kind: TokenKind,
    start: usize,
    end: usize,
}

/// Where the quote at `at` is closed on the same line.
fn closing_quote(bytes: &[u8], at: usize) -> Option<usize> {
    let quote = bytes[at];
    let mut i = at + 1;
    while i < bytes.len() && bytes[i] != b'\n' {
        if bytes[i] == b'\\' && quote == b'"' {
            i += 1;
        } else if bytes[i] == quote {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// The words and operators of `input[from..to]`. Not a shell parser: just enough to tell where a
/// command starts and where an argument ends.
fn shell_tokens(input: &str, from: usize, to: usize) -> Vec<Token> {
    let bytes = &input.as_bytes()[..to];
    let mut out = Vec::new();
    let mut i = from;
    let token = |kind, start, end| Token { kind, start, end };
    while i < to {
        let b = bytes[i];
        let next = bytes.get(i + 1).copied();
        match b {
            b'\\' if matches!(next, Some(b'\n' | b'\r')) => {
                i += if bytes.get(i + 1..i + 3) == Some(b"\r\n") {
                    3
                } else {
                    2
                };
            }
            b'\n' | b';' | b'|' | b'(' | b')' | b'`' => {
                out.push(token(TokenKind::Separator, i, i + 1));
                i += 1;
            }
            b'$' if next == Some(b'(') => {
                out.push(token(TokenKind::Separator, i, i + 2));
                i += 2;
            }
            b'&' if next != Some(b'>') => {
                out.push(token(TokenKind::Separator, i, i + 1));
                i += 1;
            }
            b'<' | b'>' | b'&' => {
                let start = i;
                while i < to && matches!(bytes[i], b'<' | b'>' | b'&') {
                    i += 1;
                }
                out.push(token(TokenKind::Redirect, start, i));
            }
            _ if b.is_ascii_whitespace() => i += 1,
            _ => {
                let start = i;
                while i < to {
                    let b = bytes[i];
                    if b.is_ascii_whitespace()
                        || matches!(b, b';' | b'|' | b'&' | b'<' | b'>' | b'(' | b')' | b'`')
                        || (b == b'$' && bytes.get(i + 1) == Some(&b'('))
                        || (b == b'\\' && matches!(bytes.get(i + 1), Some(b'\n' | b'\r')))
                    {
                        break;
                    }
                    // A quote without a partner (an apostrophe in prose) is an ordinary
                    // character.
                    if matches!(b, b'"' | b'\'')
                        && let Some(close) = closing_quote(bytes, i)
                    {
                        i = close;
                    } else if b == b'\\' && i + 1 < to {
                        i += 1;
                    }
                    i += 1;
                }
                // Skipping an escaped multi-byte character can stop inside it.
                let mut end = i.min(to);
                while !input.is_char_boundary(end) {
                    end += 1;
                }
                i = end;
                // The `2` of `2>file` belongs to the redirection.
                let digits = input[start..end].bytes().all(|b| b.is_ascii_digit());
                if !(digits && matches!(bytes.get(end), Some(b'<' | b'>'))) {
                    out.push(token(TokenKind::Word, start, end));
                }
            }
        }
    }
    out
}

/// Words that run the command named after them.
const WRAPPERS: &[&str] = &[
    "sudo", "doas", "env", "time", "nohup", "nice", "exec", "command", "builtin", "then", "do",
    "else", "elif", "if", "while", "until", "!", "{", "$",
];

/// Commands that run another one named among their arguments.
const RUNNERS: &[&str] = &[
    "docker",
    "podman",
    "docker-compose",
    "kubectl",
    "ssh",
    "xargs",
];

/// The commands found among a runner's arguments.
const RUN_BY_RUNNERS: &[&str] = &[
    "mysql",
    "mysqldump",
    "mysqladmin",
    "mariadb",
    "mariadb-dump",
    "curl",
    "sshpass",
];

/// Commands after which `--password value` is read as a password (elsewhere it is prose).
const PASSWORD_COMMANDS: &[&str] = &[
    "mysql",
    "mysqldump",
    "mysqladmin",
    "mariadb",
    "mariadb-dump",
    "psql",
    "pg_dump",
    "mongo",
    "mongosh",
    "mongodump",
    "mongorestore",
    "redis-cli",
    "curl",
    "wget",
    "docker",
    "podman",
    "helm",
    "az",
    "vault",
    "smbclient",
    "ldapsearch",
    "xfreerdp",
    "gpg",
    "borg",
    "restic",
    "ssh-keygen",
    "sshpass",
];

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

/// One simple command being read.
enum Reading<'a> {
    /// The next word names a command.
    Command,
    Wrapper(&'a str),
    Arguments {
        name: &'a str,
        path: bool,
    },
}

/// Find the passwords in the commands of `input[from..to]`; quoted words are looked into.
fn find_passwords(input: &str, from: usize, to: usize, depth: u8, cuts: &mut Vec<(usize, usize)>) {
    let tokens = shell_tokens(input, from, to);
    let mut reading = Reading::Command;
    let mut i = 0;
    while i < tokens.len() {
        let t = tokens[i];
        i += 1;
        match t.kind {
            TokenKind::Separator => {
                reading = Reading::Command;
                continue;
            }
            TokenKind::Redirect => {
                if tokens.get(i).is_some_and(|n| n.kind == TokenKind::Word) {
                    i += 1;
                }
                continue;
            }
            TokenKind::Word => {}
        }
        let (start, end) = (t.start, t.end);
        let word = &input[start..end];
        // The argument of the option being read: the next word, unless it is another option.
        let following = tokens
            .get(i)
            .filter(|n| n.kind == TokenKind::Word && !input[n.start..n.end].starts_with('-'))
            .map(|n| (n.start, n.end));
        if let Some(value) = word.strip_prefix("SSHPASS=")
            && is_password(value)
        {
            cuts.push((end - value.len(), end));
            continue;
        }
        match reading {
            Reading::Command if is_assignment(word) => {}
            Reading::Command => {
                let bare = word.trim_matches(['"', '\'']);
                let name = bare.rsplit('/').next().unwrap_or(bare);
                reading = if WRAPPERS.contains(&name) {
                    Reading::Wrapper(name)
                } else {
                    Reading::Arguments {
                        name,
                        // A path to a program, not `docs/usage.md:12:` in a listing.
                        path: bare.contains('/') && !bare.contains(':'),
                    }
                };
            }
            Reading::Wrapper(wrapper) => {
                if word.starts_with('-') {
                    let takes_value = match wrapper {
                        "sudo" | "doas" => {
                            matches!(word, "-u" | "-g" | "-h" | "-p" | "-C" | "-D" | "-r" | "-t")
                        }
                        "env" => matches!(word, "-u" | "-C" | "-S"),
                        "nice" => word == "-n",
                        _ => false,
                    };
                    if takes_value && following.is_some() {
                        i += 1;
                    }
                } else if !is_assignment(word) {
                    // The command itself: read this word again.
                    reading = Reading::Command;
                    i -= 1;
                    continue;
                }
            }
            Reading::Arguments { name: runner, .. }
                if RUNNERS.contains(&runner)
                    && RUN_BY_RUNNERS.contains(&word.rsplit('/').next().unwrap_or(word)) =>
            {
                // `--name mysql` is a name, and `ssh mysql` a host.
                let previous = i
                    .checked_sub(2)
                    .map(|p| &input[tokens[p].start..tokens[p].end])
                    .unwrap_or("");
                let value = previous.starts_with('-') && previous != "--";
                let host = runner == "ssh" && previous.rsplit('/').next() == Some("ssh");
                if !value && !host {
                    reading = Reading::Arguments {
                        name: word.rsplit('/').next().unwrap_or(word),
                        path: false,
                    };
                }
            }
            Reading::Arguments { name, path } => {
                if matches!(word, "--password" | "--passwd" | "--passphrase") {
                    if (path || PASSWORD_COMMANDS.contains(&name))
                        && let Some((s, e)) = following
                        && is_password(&input[s..e])
                    {
                        cuts.push((s, e));
                        i += 1;
                    }
                    continue;
                }
                // Short options written together (`-su`): the letters before the one that takes
                // a value are flags.
                let short = word
                    .strip_prefix('-')
                    .filter(|w| !w.is_empty() && !w.starts_with('-'));
                let option = |wanted: &[u8], with_value: &str| {
                    let letters = short?;
                    for (at, b) in letters.bytes().enumerate() {
                        let glued = (at + 2 < word.len()).then_some((start + at + 2, end));
                        if wanted.contains(&b) {
                            return Some((true, glued));
                        }
                        if with_value.as_bytes().contains(&b) {
                            return Some((false, glued));
                        }
                        if !b.is_ascii_alphabetic() && b != b'#' {
                            break;
                        }
                    }
                    None
                };
                match name {
                    "mysql" | "mysqldump" | "mysqladmin" | "mariadb" | "mariadb-dump" => {
                        match option(b"p", "uhPDeS") {
                            // Only a glued password: `-p db` asks and then opens `db`.
                            Some((true, Some((s, e)))) if is_password(&input[s..e]) => {
                                cuts.push((s, e));
                                continue;
                            }
                            Some((false, None)) if following.is_some() => {
                                i += 1;
                                continue;
                            }
                            _ => {}
                        }
                    }
                    "sshpass" => {
                        if !word.starts_with('-') {
                            // The command sshpass runs; its options are its own.
                            reading = Reading::Command;
                            i -= 1;
                            continue;
                        }
                        if let Some((wanted, glued)) = option(b"p", "fdP") {
                            let value = glued.or(following);
                            if wanted
                                && let Some((s, e)) = value
                                && is_password(&input[s..e])
                            {
                                cuts.push((s, e));
                            }
                            if glued.is_none() && value.is_some() {
                                i += 1;
                            }
                            continue;
                        }
                    }
                    "curl" => {
                        let user = if matches!(word, "--user" | "--proxy-user") {
                            following.inspect(|_| i += 1)
                        } else if let Some(p) = ["--user=", "--proxy-user="]
                            .iter()
                            .find(|p| word.starts_with(**p))
                        {
                            Some((start + p.len(), end))
                        } else {
                            match option(b"uU", "oHdXAebcFmwxTrEKDyYzCQPt") {
                                Some((wanted, glued)) => {
                                    let value = glued.or_else(|| following.inspect(|_| i += 1));
                                    value.filter(|_| wanted)
                                }
                                None => None,
                            }
                        };
                        // `user:password`: only what follows the colon.
                        if let Some((s, e)) = user {
                            let value = &input[s..e];
                            if let Some(colon) = value.find(':') {
                                let first = s + colon + 1;
                                let last = e - usize::from(value.ends_with(['"', '\'']));
                                if first < last && is_password(&input[first..last]) {
                                    cuts.push((first, last));
                                }
                            }
                            continue;
                        }
                    }
                    _ => {}
                }
            }
        }
        // `bob@host:~$ ` or `root@db:/# `: a shell prompt, the command follows. Not `https://h/#`.
        if word.ends_with(['$', '#']) && !word.contains(['"', '\'']) && !word.contains("://") {
            reading = Reading::Command;
        }
        // A quoted stretch may be a command of its own: `ssh h '...'`, `sh -c "..."`.
        if depth < 3 {
            let bytes = &input.as_bytes()[..end];
            let mut at = start;
            while at < end {
                // An escaped quote opens nothing; looking for its partner each time would
                // take quadratic time.
                if bytes[at] == b'\\' {
                    at += 2;
                    continue;
                }
                if matches!(bytes[at], b'"' | b'\'')
                    && let Some(close) = closing_quote(bytes, at)
                {
                    find_passwords(input, at + 1, close, depth + 1, cuts);
                    at = close;
                }
                at += 1;
            }
        }
    }
}

/// Passwords given on a command line as an argument of their own, or glued to a short option.
fn scrub_command_passwords(input: &str) -> String {
    let mut cuts = Vec::new();
    find_passwords(input, 0, input.len(), 0, &mut cuts);
    cuts.sort_unstable();
    let mut out = String::with_capacity(input.len());
    let mut at = 0;
    for (s, e) in cuts {
        if s >= at {
            out.push_str(&input[at..s]);
            out.push_str(REDACTED);
            at = e;
        }
    }
    out.push_str(&input[at..]);
    out
}

fn scrub_pem_blocks(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(begin_idx) = rest.find("-----BEGIN ") {
        let after_begin = &rest[begin_idx..];
        let Some(header_end) = after_begin.find("-----") else {
            break;
        };
        let header_rest = &after_begin[header_end + 5..];
        let Some(second_dash) = header_rest.find("-----") else {
            break;
        };
        let header_label = &header_rest[..second_dash];
        let is_private = header_label.contains("PRIVATE KEY")
            || header_label.contains("OPENSSH PRIVATE")
            || header_label.contains("PGP PRIVATE");
        if !is_private {
            let advance = begin_idx + header_end + 5 + second_dash + 5;
            out.push_str(&rest[..advance]);
            rest = &rest[advance..];
            continue;
        }
        out.push_str(&rest[..begin_idx]);
        out.push_str("[REDACTED PRIVATE KEY]");
        let body_start = begin_idx + header_end + 5 + second_dash + 5;
        let tail = &rest[body_start..];
        if let Some(end_pos) = tail.find("-----END ") {
            let after_end = &tail[end_pos + 9..];
            if let Some(close_pos) = after_end.find("-----") {
                rest = &after_end[close_pos + 5..];
                continue;
            }
        }
        // Unclosed PEM block: redact the remainder to avoid leaking truncated key material.
        return out;
    }
    out.push_str(rest);
    out
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+' | b'/' | b'=' | b'~' | b':')
}

fn scrub_auth_schemes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let rem = &input[i..];
        let scheme_len = if rem.len() >= 7 && rem.as_bytes()[..7].eq_ignore_ascii_case(b"bearer ") {
            Some(7)
        } else if rem.len() >= 6 && rem.as_bytes()[..6].eq_ignore_ascii_case(b"basic ") {
            Some(6)
        } else {
            None
        };
        if let Some(slen) = scheme_len {
            let boundary_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            if boundary_ok {
                let mut j = i + slen;
                while j < bytes.len() && bytes[j] == b' ' {
                    j += 1;
                }
                let tok_start = j;
                while j < bytes.len() && is_token_char(bytes[j]) {
                    j += 1;
                }
                if j.saturating_sub(tok_start) >= 6 {
                    out.push_str(&input[i..tok_start]);
                    out.push_str("[REDACTED]");
                    i = j;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn scrub_key_prefixes(input: &str) -> String {
    const PREFIXES: &[(&str, usize)] = &[
        ("sk-ant-", 16),
        ("sk-proj-", 16),
        ("sk-", 16),
        ("github_pat_", 16),
        ("ghp_", 16),
        ("gho_", 16),
        ("ghu_", 16),
        ("ghs_", 16),
        ("glpat-", 12),
        ("xoxb-", 12),
        ("xoxp-", 12),
        ("xoxa-", 12),
        ("xoxr-", 12),
        ("xoxs-", 12),
        ("AIza", 20),
        ("AKIA", 20),
    ];
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let boundary_ok = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        if boundary_ok {
            let rem = &input[i..];
            let mut matched = false;
            for &(prefix, min_total) in PREFIXES {
                if rem.starts_with(prefix) {
                    let mut j = i + prefix.len();
                    while j < bytes.len()
                        && (bytes[j].is_ascii_alphanumeric() || matches!(bytes[j], b'-' | b'_'))
                    {
                        j += 1;
                    }
                    if j - i >= min_total {
                        out.push_str("[REDACTED]");
                        i = j;
                        matched = true;
                        break;
                    }
                }
            }
            if matched {
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn scrub_key_value_secrets(input: &str) -> String {
    const KEYS: &[&str] = &[
        "password",
        "pgpassword",
        "mysql_pwd",
        "passwd",
        "passphrase",
        "secret_access_key",
        "secret_key",
        "client_secret",
        "access_key",
        "secret",
        "api_key",
        "apikey",
        "api-key",
        "x-api-key",
        "access_token",
        "refresh_token",
        "auth_token",
        "token",
        "private_key",
        "session_id",
        "cookie",
    ];
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // Allow `_` and `-` before key names so env vars like `DATABASE_PASSWORD=...`,
        // `AWS_SECRET_ACCESS_KEY=...`, `NEKOTERM_AI_API_KEY=...`, `GITHUB_TOKEN=...` match.
        let boundary_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if boundary_ok {
            let rem = &input[i..];
            let mut matched = false;
            for &key in KEYS {
                if rem.len() > key.len()
                    && rem.as_bytes()[..key.len()].eq_ignore_ascii_case(key.as_bytes())
                {
                    let mut j = i + key.len();
                    // Allow closing quote for JSON keys like `"password": "val"`.
                    if j < bytes.len() && matches!(bytes[j], b'"' | b'\'') {
                        j += 1;
                    }
                    while j < bytes.len() && bytes[j] == b' ' {
                        j += 1;
                    }
                    if j < bytes.len() && matches!(bytes[j], b'=' | b':') {
                        j += 1;
                        while j < bytes.len() && bytes[j] == b' ' {
                            j += 1;
                        }
                        let quote = if j < bytes.len() && matches!(bytes[j], b'"' | b'\'') {
                            let q = bytes[j];
                            j += 1;
                            Some(q)
                        } else {
                            None
                        };
                        let val_start = j;
                        if let Some(q) = quote {
                            while j < bytes.len() && bytes[j] != q && bytes[j] != b'\n' {
                                if bytes[j] == b'\\' && j + 1 < bytes.len() {
                                    j += 2;
                                } else {
                                    j += 1;
                                }
                            }
                        } else {
                            while j < bytes.len()
                                && !bytes[j].is_ascii_whitespace()
                                && !matches!(bytes[j], b',' | b';' | b'&' | b'}' | b']' | b')')
                            {
                                j += 1;
                            }
                        }
                        let val = &input[val_start..j];
                        if !val.is_empty()
                            // Redacted before: an unquoted value ends at its `]`.
                            && !input[val_start..].starts_with("[REDACTED]")
                            && !matches!(val, "null" | "true" | "false" | "none" | "None")
                        {
                            out.push_str(&input[i..val_start]);
                            out.push_str("[REDACTED]");
                            if let Some(q) = quote
                                && j < bytes.len()
                                && bytes[j] == q
                            {
                                out.push(q as char);
                                j += 1;
                            }
                            i = j;
                            matched = true;
                            break;
                        }
                    }
                }
            }
            if matched {
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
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
        AiProvider::OpenAiCompat => {
            // Preserve Ollama native `/api/chat` endpoints without appending `/chat/completions`.
            if validated.base_url.ends_with("/api/chat") {
                Ok(validated.base_url.clone())
            } else {
                Ok(format!("{}/chat/completions", validated.base_url))
            }
        }
        AiProvider::Anthropic => {
            if validated.base_url.ends_with("/v1") {
                Ok(format!("{}/messages", validated.base_url))
            } else {
                Ok(format!("{}/v1/messages", validated.base_url))
            }
        }
    }
}

/// Build the GET URL for live model discovery (`/v1/models` or Ollama `/api/tags`).
pub fn build_models_url(
    validated: &ValidatedEndpoint,
    provider: AiProvider,
) -> Result<String, AiError> {
    match provider {
        AiProvider::Disabled => Err(AiError::Disabled),
        AiProvider::OpenAiCompat => {
            if let Some(prefix) = validated.base_url.strip_suffix("/api/chat") {
                Ok(format!("{prefix}/api/tags"))
            } else if validated.base_url.ends_with("/api") {
                Ok(format!("{}/tags", validated.base_url))
            } else if validated.base_url.ends_with("/v1") {
                Ok(format!("{}/models", validated.base_url))
            } else {
                Ok(format!("{}/v1/models", validated.base_url))
            }
        }
        AiProvider::Anthropic => {
            if validated.base_url.ends_with("/v1") {
                Ok(format!("{}/models", validated.base_url))
            } else {
                Ok(format!("{}/v1/models", validated.base_url))
            }
        }
    }
}

/// Parse an OpenAI/Anthropic `{"data":[{"id":...}]}` or Ollama `{"models":[{"name":...}]}`
/// model list response, sanitizing, deduplicating, sorting, and capping at [`MAX_DISCOVERED_MODELS`].
pub fn parse_models_response(body: &[u8]) -> Result<Vec<String>, AiError> {
    let v: Value =
        serde_json::from_slice(body).map_err(|_| AiError::Parse("invalid JSON response".into()))?;
    let mut raw_ids: Vec<&str> = Vec::new();
    if let Some(arr) = v.get("data").and_then(Value::as_array) {
        for item in arr {
            if let Some(id) = item.get("id").and_then(Value::as_str) {
                raw_ids.push(id);
            }
        }
    } else if let Some(arr) = v.get("models").and_then(Value::as_array) {
        for item in arr {
            if let Some(name) = item
                .get("name")
                .or_else(|| item.get("model"))
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
            {
                raw_ids.push(name);
            }
        }
    } else {
        return Err(AiError::Parse(
            "response did not contain a models or data array".into(),
        ));
    }

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in raw_ids {
        let cleaned = crate::stream::text::clean_line(raw.trim(), MAX_MODEL_LEN);
        let trimmed = cleaned.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
        }
    }
    out.sort();
    out.truncate(MAX_DISCOVERED_MODELS);
    Ok(out)
}

/// Fetch the list of available models from the configured endpoint (`/v1/models` or Ollama
/// `/api/tags`).
///
/// Blocking I/O: call off the UI thread.
pub fn fetch_models(
    config: &AiConfig,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<String>, AiError> {
    if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
        return Err(AiError::Cancelled);
    }
    if config.provider == AiProvider::Disabled {
        return Err(AiError::Disabled);
    }
    let validated = validate_endpoint_url(&config.endpoint)?;
    let url = build_models_url(&validated, config.provider)?;

    let secret = config
        .api_key
        .as_ref()
        .map(|k| k.as_str())
        .filter(|k| !k.is_empty());

    let agent = build_agent(validated.is_loopback);
    let mut req = agent.get(&url).header("Accept", "application/json");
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

    let resp = req.call().map_err(|e| match e {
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

    parse_models_response(&raw_body)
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
    build_openai_request_streaming(model, messages, false)
}

/// Build an OpenAI-compatible Chat Completions JSON request payload with configurable `stream`.
pub fn build_openai_request_streaming(
    model: &str,
    messages: &[ChatMessage],
    stream: bool,
) -> Value {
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
        "stream": stream,
    })
}

fn push_anthropic_message(out: &mut Vec<Value>, role: &str, content: Value) {
    let same_role = out
        .last()
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        == Some(role);
    if !same_role {
        out.push(json!({
            "role": role,
            "content": content,
        }));
        return;
    }

    let Some(prev_content) = out.last_mut().and_then(|m| m.get_mut("content")) else {
        return;
    };
    let merged = match (std::mem::replace(prev_content, Value::Null), content) {
        (Value::String(a), Value::String(b)) => {
            if a.is_empty() {
                Value::String(b)
            } else if b.is_empty() {
                Value::String(a)
            } else {
                Value::String(format!("{a}\n\n{b}"))
            }
        }
        (Value::Array(mut a), Value::Array(b)) => {
            a.extend(b);
            Value::Array(a)
        }
        (Value::Array(mut a), Value::String(b)) => {
            if !b.is_empty() {
                a.push(json!({ "type": "text", "text": b }));
            }
            Value::Array(a)
        }
        (Value::String(a), Value::Array(b)) => {
            let mut blocks = Vec::with_capacity(b.len() + 1);
            if !a.is_empty() {
                blocks.push(json!({ "type": "text", "text": a }));
            }
            blocks.extend(b);
            Value::Array(blocks)
        }
        (other, _) => other,
    };
    *prev_content = merged;
}

/// Build an Anthropic Messages API JSON request payload.
pub fn build_anthropic_request(model: &str, messages: &[ChatMessage]) -> Value {
    build_anthropic_request_streaming(model, messages, false)
}

/// Build an Anthropic Messages API JSON request payload with configurable `stream`.
pub fn build_anthropic_request_streaming(
    model: &str,
    messages: &[ChatMessage],
    stream: bool,
) -> Value {
    let system_parts: Vec<&str> = messages
        .iter()
        .filter(|m| m.role == ChatRole::System && !m.content.trim().is_empty())
        .map(|m| m.content.as_str())
        .collect();
    let mut wire_msgs: Vec<Value> = Vec::new();
    for m in messages
        .iter()
        .filter(|m| m.role != ChatRole::System)
        // Anthropic Messages API requires the conversation to begin with a user turn.
        .skip_while(|m| m.role != ChatRole::User)
    {
        push_anthropic_message(
            &mut wire_msgs,
            m.role.as_wire(),
            Value::String(m.content.clone()),
        );
    }
    let mut obj = serde_json::Map::new();
    obj.insert("model".into(), json!(model));
    obj.insert("max_tokens".into(), json!(ANTHROPIC_MAX_TOKENS));
    if stream {
        obj.insert("stream".into(), json!(true));
    }
    if !system_parts.is_empty() {
        obj.insert("system".into(), json!(system_parts.join("\n\n")));
    }
    obj.insert("messages".into(), Value::Array(wire_msgs));
    Value::Object(obj)
}

/// Build an OpenAI-compatible Chat Completions JSON request payload with structured tool support.
pub fn build_openai_request_with_tools(
    model: &str,
    messages: &[AiMessage],
    tools: &[AiToolDef],
) -> Value {
    build_openai_request_with_tools_streaming(model, messages, tools, false)
}

/// Build an OpenAI-compatible Chat Completions JSON request payload with structured tool support
/// and configurable `stream`.
pub fn build_openai_request_with_tools_streaming(
    model: &str,
    messages: &[AiMessage],
    tools: &[AiToolDef],
    stream: bool,
) -> Value {
    let mut wire_msgs: Vec<Value> = Vec::with_capacity(messages.len());
    for msg in messages {
        match msg {
            AiMessage::System(s) => {
                wire_msgs.push(json!({
                    "role": "system",
                    "content": s,
                }));
            }
            AiMessage::User(u) => {
                wire_msgs.push(json!({
                    "role": "user",
                    "content": u,
                }));
            }
            AiMessage::Assistant { text, tool_calls } => {
                if tool_calls.is_empty() {
                    wire_msgs.push(json!({
                        "role": "assistant",
                        "content": text,
                    }));
                } else {
                    let wire_calls: Vec<Value> = tool_calls
                        .iter()
                        .take(MAX_AI_TOOL_CALLS_PER_TURN)
                        .map(|tc| {
                            let args_json = serde_json::to_string(&tc.arguments)
                                .unwrap_or_else(|_| "{}".to_string());
                            json!({
                                "id": tc.id,
                                "type": "function",
                                "function": {
                                    "name": tc.name,
                                    "arguments": args_json,
                                }
                            })
                        })
                        .collect();
                    let content_val = if text.is_empty() {
                        Value::Null
                    } else {
                        Value::String(text.clone())
                    };
                    wire_msgs.push(json!({
                        "role": "assistant",
                        "content": content_val,
                        "tool_calls": wire_calls,
                    }));
                }
            }
            AiMessage::ToolResult(tr) => {
                wire_msgs.push(json!({
                    "role": "tool",
                    "tool_call_id": tr.tool_call_id,
                    "content": cap_tool_result_content(&tr.content),
                }));
            }
        }
    }

    let mut obj = serde_json::Map::new();
    obj.insert("model".into(), json!(model));
    obj.insert("messages".into(), Value::Array(wire_msgs));
    obj.insert("stream".into(), json!(stream));
    if !tools.is_empty() {
        let wire_tools: Vec<Value> = tools
            .iter()
            .take(MAX_AI_TOOLS)
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": normalized_tool_schema(&t.input_schema),
                    }
                })
            })
            .collect();
        obj.insert("tools".into(), Value::Array(wire_tools));
    }
    Value::Object(obj)
}

/// Build an Anthropic Messages API JSON request payload with structured tool support.
pub fn build_anthropic_request_with_tools(
    model: &str,
    messages: &[AiMessage],
    tools: &[AiToolDef],
) -> Value {
    build_anthropic_request_with_tools_streaming(model, messages, tools, false)
}

/// Build an Anthropic Messages API JSON request payload with structured tool support and
/// configurable `stream`.
pub fn build_anthropic_request_with_tools_streaming(
    model: &str,
    messages: &[AiMessage],
    tools: &[AiToolDef],
    stream: bool,
) -> Value {
    let system_parts: Vec<&str> = messages
        .iter()
        .filter_map(|m| match m {
            AiMessage::System(s) if !s.trim().is_empty() => Some(s.as_str()),
            _ => None,
        })
        .collect();

    let mut wire_msgs: Vec<Value> = Vec::new();
    let mut pending_tool_results: Vec<Value> = Vec::new();
    let flush_tool_results = |pending: &mut Vec<Value>, out: &mut Vec<Value>| {
        if !pending.is_empty() {
            let blocks = std::mem::take(pending);
            push_anthropic_message(out, "user", Value::Array(blocks));
        }
    };

    // Anthropic Messages API requires the conversation to begin with a real User message
    // (dropping any leading assistant or orphaned tool-result turns).
    let non_system = messages
        .iter()
        .filter(|m| !matches!(m, AiMessage::System(_)))
        .skip_while(|m| !matches!(m, AiMessage::User(_)));

    for msg in non_system {
        match msg {
            AiMessage::System(_) => {}
            AiMessage::ToolResult(tr) => {
                pending_tool_results.push(json!({
                    "type": "tool_result",
                    "tool_use_id": tr.tool_call_id,
                    "content": cap_tool_result_content(&tr.content),
                    "is_error": tr.is_error,
                }));
            }
            AiMessage::User(u) => {
                flush_tool_results(&mut pending_tool_results, &mut wire_msgs);
                push_anthropic_message(&mut wire_msgs, "user", Value::String(u.clone()));
            }
            AiMessage::Assistant { text, tool_calls } => {
                flush_tool_results(&mut pending_tool_results, &mut wire_msgs);
                if tool_calls.is_empty() {
                    push_anthropic_message(
                        &mut wire_msgs,
                        "assistant",
                        Value::String(text.clone()),
                    );
                } else {
                    let mut blocks = Vec::new();
                    if !text.is_empty() {
                        blocks.push(json!({
                            "type": "text",
                            "text": text,
                        }));
                    }
                    for tc in tool_calls.iter().take(MAX_AI_TOOL_CALLS_PER_TURN) {
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": tc.id,
                            "name": tc.name,
                            "input": normalized_tool_input(&tc.arguments),
                        }));
                    }
                    push_anthropic_message(&mut wire_msgs, "assistant", Value::Array(blocks));
                }
            }
        }
    }
    flush_tool_results(&mut pending_tool_results, &mut wire_msgs);

    let mut obj = serde_json::Map::new();
    obj.insert("model".into(), json!(model));
    obj.insert("max_tokens".into(), json!(ANTHROPIC_MAX_TOKENS));
    if stream {
        obj.insert("stream".into(), json!(true));
    }
    if !system_parts.is_empty() {
        obj.insert("system".into(), json!(system_parts.join("\n\n")));
    }
    if !tools.is_empty() {
        let wire_tools: Vec<Value> = tools
            .iter()
            .take(MAX_AI_TOOLS)
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": normalized_tool_schema(&t.input_schema),
                })
            })
            .collect();
        obj.insert("tools".into(), Value::Array(wire_tools));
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

/// Parse an OpenAI-compatible Chat Completions JSON response that may contain text and/or
/// `tool_calls`.
pub fn parse_openai_reply(body: &[u8]) -> Result<AiReply, AiError> {
    let v: Value =
        serde_json::from_slice(body).map_err(|_| AiError::Parse("invalid JSON response".into()))?;
    let Some(msg) = v
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|c| c.get("message"))
        .and_then(Value::as_object)
    else {
        return Err(AiError::Parse(
            "response did not contain choices[0].message".into(),
        ));
    };

    let text = match msg.get("content") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(_) => {
            return Err(AiError::Parse(
                "choices[0].message.content must be a string or null".into(),
            ));
        }
    };

    let mut tool_calls = Vec::new();
    if let Some(raw_calls) = msg.get("tool_calls")
        && !raw_calls.is_null()
    {
        let Some(arr) = raw_calls.as_array() else {
            return Err(AiError::Parse(
                "choices[0].message.tool_calls must be an array".into(),
            ));
        };
        let mut seen_ids = HashSet::new();
        for item in arr.iter().take(MAX_AI_TOOL_CALLS_PER_TURN) {
            let id = item
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AiError::Parse("tool call is missing a non-empty id".into()))?
                .to_string();
            if !seen_ids.insert(id.clone()) {
                return Err(AiError::Parse("duplicate tool call id".into()));
            }
            let Some(func) = item.get("function").and_then(Value::as_object) else {
                return Err(AiError::Parse(
                    "tool call is missing function object".into(),
                ));
            };
            let name = func
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AiError::Parse("tool call is missing a non-empty name".into()))?
                .to_string();
            let arguments = match func.get("arguments") {
                None | Some(Value::Null) => json!({}),
                Some(Value::String(s)) if s.trim().is_empty() => json!({}),
                Some(Value::String(s)) => {
                    let parsed = serde_json::from_str::<Value>(s).map_err(|_| {
                        AiError::Parse("tool call function.arguments is not valid JSON".into())
                    })?;
                    match parsed {
                        Value::Object(_) => parsed,
                        Value::Null => json!({}),
                        _ => {
                            return Err(AiError::Parse(
                                "tool call function.arguments must decode to a JSON object".into(),
                            ));
                        }
                    }
                }
                Some(Value::Object(_)) => {
                    func.get("arguments").cloned().unwrap_or_else(|| json!({}))
                }
                Some(_) => {
                    return Err(AiError::Parse(
                        "tool call function.arguments must be a JSON string or object".into(),
                    ));
                }
            };
            tool_calls.push(AiToolCall {
                id,
                name,
                arguments,
            });
        }
    }

    if text.is_empty() && tool_calls.is_empty() {
        return Err(AiError::Parse(
            "response contained neither message content nor tool calls".into(),
        ));
    }
    Ok(AiReply { text, tool_calls })
}

/// Parse an Anthropic Messages API JSON response that may contain `text` and/or `tool_use` blocks.
pub fn parse_anthropic_reply(body: &[u8]) -> Result<AiReply, AiError> {
    let v: Value =
        serde_json::from_slice(body).map_err(|_| AiError::Parse("invalid JSON response".into()))?;
    let Some(blocks) = v.get("content").and_then(Value::as_array) else {
        return Err(AiError::Parse(
            "response did not contain content array".into(),
        ));
    };

    let mut text = String::new();
    let mut tool_calls = Vec::new();
    let mut seen_ids = HashSet::new();
    for b in blocks {
        match b.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(txt) = b.get("text").and_then(Value::as_str) {
                    text.push_str(txt);
                }
            }
            Some("tool_use") if tool_calls.len() < MAX_AI_TOOL_CALLS_PER_TURN => {
                let id = b
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        AiError::Parse("tool_use block is missing a non-empty id".into())
                    })?
                    .to_string();
                if !seen_ids.insert(id.clone()) {
                    return Err(AiError::Parse("duplicate tool call id".into()));
                }
                let name = b
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        AiError::Parse("tool_use block is missing a non-empty name".into())
                    })?
                    .to_string();
                let arguments = match b.get("input") {
                    None | Some(Value::Null) => json!({}),
                    Some(v @ Value::Object(_)) => v.clone(),
                    Some(_) => {
                        return Err(AiError::Parse(
                            "tool_use block input must be a JSON object".into(),
                        ));
                    }
                };
                tool_calls.push(AiToolCall {
                    id,
                    name,
                    arguments,
                });
            }
            _ => {}
        }
    }

    if text.is_empty() && tool_calls.is_empty() {
        return Err(AiError::Parse(
            "response contained neither text nor tool_use blocks".into(),
        ));
    }
    Ok(AiReply { text, tool_calls })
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
    build_agent_with_timeouts(allow_loopback_http, AI_TIMEOUT, AI_TIMEOUT)
}

fn build_agent_streaming(allow_loopback_http: bool) -> Agent {
    build_agent_with_timeouts(
        allow_loopback_http,
        AI_STREAM_TOTAL_TIMEOUT,
        AI_STREAM_READ_TIMEOUT,
    )
}

fn build_agent_with_timeouts(
    allow_loopback_http: bool,
    global_timeout: Duration,
    per_read_timeout: Duration,
) -> Agent {
    let mut builder = Agent::config_builder()
        .user_agent(concat!("NekoTerm/", env!("CARGO_PKG_VERSION")))
        .https_only(!allow_loopback_http)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .http_status_as_error(false)
        .timeout_global(Some(global_timeout))
        .timeout_connect(Some(AI_CONNECT_TIMEOUT))
        .timeout_per_read(Some(per_read_timeout))
        .tls_config(
            TlsConfig::builder()
                .root_certs(RootCerts::PlatformVerifier)
                .unversioned_rustls_crypto_provider(Arc::new(crate::tls_crypto_provider()))
                .build(),
        );
    if allow_loopback_http {
        builder = builder.proxy(None);
    }
    builder.build().new_agent()
}

/// Read one line from `reader` bounded by `MAX_SSE_LINE_BYTES` and cumulative `total_bytes <= MAX_AI_RESPONSE_BYTES`.
fn read_bounded_stream_line<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    total_bytes: &mut u64,
    cancel: Option<&AtomicBool>,
    deadline: Option<Instant>,
    secret: Option<&str>,
) -> Result<Option<String>, AiError> {
    buf.clear();
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
            return Err(AiError::Cancelled);
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(AiError::Timeout);
        }
        let available = match reader.fill_buf() {
            Ok(b) => b,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                return Err(AiError::Timeout);
            }
            Err(e) => return Err(AiError::Network(redact_secret(&e.to_string(), secret))),
        };
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        let nl_pos = available.iter().position(|&b| b == b'\n');
        let take = nl_pos.map_or(available.len(), |p| p + 1);
        *total_bytes = total_bytes.saturating_add(take as u64);
        if *total_bytes > MAX_AI_RESPONSE_BYTES {
            return Err(AiError::TooLarge);
        }
        if buf.len().saturating_add(take) > MAX_SSE_LINE_BYTES {
            return Err(AiError::TooLarge);
        }
        buf.extend_from_slice(&available[..take]);
        reader.consume(take);
        if nl_pos.is_some() {
            break;
        }
    }
    let s = String::from_utf8(buf.clone())
        .map_err(|_| AiError::Parse("stream contained invalid UTF-8".into()))?;
    Ok(Some(s.trim_end_matches(['\r', '\n']).to_string()))
}

#[derive(Default)]
struct OpenAiToolAccum {
    id: String,
    name: String,
    arguments: String,
}

fn finalize_openai_tool_calls(
    acc: BTreeMap<usize, OpenAiToolAccum>,
) -> Result<Vec<AiToolCall>, AiError> {
    let mut out = Vec::new();
    let mut seen_ids = HashSet::new();
    for (_, item) in acc.into_iter().take(MAX_AI_TOOL_CALLS_PER_TURN) {
        let id = item.id.trim().to_string();
        if id.is_empty() {
            return Err(AiError::Parse("tool call is missing a non-empty id".into()));
        }
        if !seen_ids.insert(id.clone()) {
            return Err(AiError::Parse("duplicate tool call id".into()));
        }
        let name = item.name.trim().to_string();
        if name.is_empty() {
            return Err(AiError::Parse(
                "tool call is missing a non-empty name".into(),
            ));
        }
        let arguments = if item.arguments.trim().is_empty() {
            json!({})
        } else {
            let parsed = serde_json::from_str::<Value>(&item.arguments).map_err(|_| {
                AiError::Parse("tool call function.arguments is not valid JSON".into())
            })?;
            match parsed {
                Value::Object(_) => parsed,
                Value::Null => json!({}),
                _ => {
                    return Err(AiError::Parse(
                        "tool call function.arguments must decode to a JSON object".into(),
                    ));
                }
            }
        };
        out.push(AiToolCall {
            id,
            name,
            arguments,
        });
    }
    Ok(out)
}

/// Parse an OpenAI-compatible Server-Sent Events (`text/event-stream`) stream, invoking `on_delta`
/// for each text chunk and returning the full assembled [`AiReply`].
pub fn parse_openai_sse_stream<R: BufRead>(
    mut reader: R,
    cancel: Option<&AtomicBool>,
    deadline: Option<Instant>,
    secret: Option<&str>,
    on_delta: &mut dyn FnMut(&str),
) -> Result<AiReply, AiError> {
    let mut line_buf = Vec::new();
    let mut total_bytes = 0u64;
    let mut full_text = String::new();
    let mut tool_acc: BTreeMap<usize, OpenAiToolAccum> = BTreeMap::new();
    let mut saw_any_event = false;

    while let Some(line) = read_bounded_stream_line(
        &mut reader,
        &mut line_buf,
        &mut total_bytes,
        cancel,
        deadline,
        secret,
    )? {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(':') {
            continue;
        }
        let Some(data) = trimmed.strip_prefix("data:").map(str::trim) else {
            continue;
        };
        if data == "[DONE]" {
            break;
        }
        if data.is_empty() {
            continue;
        }
        saw_any_event = true;
        let v: Value = serde_json::from_str(data)
            .map_err(|_| AiError::Parse("invalid JSON in OpenAI SSE chunk".into()))?;
        if let Some(err_obj) = v.get("error") {
            let msg = err_obj
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("streaming error from provider");
            return Err(AiError::Parse(redact_secret(msg, secret)));
        }
        let Some(choice) = v
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
        else {
            continue;
        };
        let Some(delta) = choice.get("delta").and_then(Value::as_object) else {
            continue;
        };
        if let Some(txt) = delta.get("content").and_then(Value::as_str)
            && !txt.is_empty()
        {
            full_text.push_str(txt);
            on_delta(txt);
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for item in calls {
                let idx = item
                    .get("index")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
                    .unwrap_or(tool_acc.len());
                if idx >= MAX_AI_TOOL_CALLS_PER_TURN && !tool_acc.contains_key(&idx) {
                    continue;
                }
                let entry = tool_acc.entry(idx).or_default();
                if let Some(id) = item.get("id").and_then(Value::as_str)
                    && !id.is_empty()
                    && entry.id != id
                {
                    entry.id.push_str(id);
                }
                if let Some(func) = item.get("function").and_then(Value::as_object) {
                    if let Some(name) = func.get("name").and_then(Value::as_str)
                        && !name.is_empty()
                        && entry.name != name
                    {
                        entry.name.push_str(name);
                    }
                    if let Some(args) = func.get("arguments").and_then(Value::as_str) {
                        entry.arguments.push_str(args);
                    }
                }
            }
        }
    }

    let tool_calls = finalize_openai_tool_calls(tool_acc)?;
    if full_text.is_empty() && tool_calls.is_empty() {
        let msg = if saw_any_event {
            "stream contained neither message content nor tool calls"
        } else {
            "empty SSE stream from AI provider"
        };
        return Err(AiError::Parse(msg.into()));
    }
    Ok(AiReply {
        text: full_text,
        tool_calls,
    })
}

/// Parse an Anthropic Messages SSE (`text/event-stream`) stream, invoking `on_delta` for each
/// `text_delta` chunk and returning the full assembled [`AiReply`].
pub fn parse_anthropic_sse_stream<R: BufRead>(
    mut reader: R,
    cancel: Option<&AtomicBool>,
    deadline: Option<Instant>,
    secret: Option<&str>,
    on_delta: &mut dyn FnMut(&str),
) -> Result<AiReply, AiError> {
    let mut line_buf = Vec::new();
    let mut total_bytes = 0u64;
    let mut full_text = String::new();
    let mut tool_calls: Vec<AiToolCall> = Vec::new();
    let mut seen_ids = HashSet::new();
    // Active tool_use block being streamed: (index, id, name, partial_json, initial_input)
    let mut active_tool: Option<(usize, String, String, String, Option<Value>)> = None;
    let mut saw_any_event = false;

    let finalize_active_tool =
        |active: &mut Option<(usize, String, String, String, Option<Value>)>,
         tool_calls: &mut Vec<AiToolCall>,
         seen_ids: &mut HashSet<String>|
         -> Result<(), AiError> {
            let Some((_, id, name, partial_json, initial_input)) = active.take() else {
                return Ok(());
            };
            if tool_calls.len() >= MAX_AI_TOOL_CALLS_PER_TURN {
                return Ok(());
            }
            let id = id.trim().to_string();
            if id.is_empty() {
                return Err(AiError::Parse(
                    "tool_use block is missing a non-empty id".into(),
                ));
            }
            if !seen_ids.insert(id.clone()) {
                return Err(AiError::Parse("duplicate tool call id".into()));
            }
            let name = name.trim().to_string();
            if name.is_empty() {
                return Err(AiError::Parse(
                    "tool_use block is missing a non-empty name".into(),
                ));
            }
            let arguments = if !partial_json.trim().is_empty() {
                let parsed = serde_json::from_str::<Value>(&partial_json).map_err(|_| {
                    AiError::Parse("tool_use input_json_delta is not valid JSON".into())
                })?;
                match parsed {
                    Value::Object(_) => parsed,
                    Value::Null => json!({}),
                    _ => {
                        return Err(AiError::Parse(
                            "tool_use input must decode to a JSON object".into(),
                        ));
                    }
                }
            } else if let Some(init @ Value::Object(_)) = initial_input {
                init
            } else {
                json!({})
            };
            tool_calls.push(AiToolCall {
                id,
                name,
                arguments,
            });
            Ok(())
        };

    while let Some(line) = read_bounded_stream_line(
        &mut reader,
        &mut line_buf,
        &mut total_bytes,
        cancel,
        deadline,
        secret,
    )? {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(':') || trimmed.starts_with("event:") {
            continue;
        }
        let Some(data) = trimmed.strip_prefix("data:").map(str::trim) else {
            continue;
        };
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        saw_any_event = true;
        let v: Value = serde_json::from_str(data)
            .map_err(|_| AiError::Parse("invalid JSON in Anthropic SSE chunk".into()))?;
        match v.get("type").and_then(Value::as_str) {
            Some("content_block_start") => {
                finalize_active_tool(&mut active_tool, &mut tool_calls, &mut seen_ids)?;
                let idx = v.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if let Some(cb) = v.get("content_block").and_then(Value::as_object) {
                    match cb.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(t) = cb.get("text").and_then(Value::as_str)
                                && !t.is_empty()
                            {
                                full_text.push_str(t);
                                on_delta(t);
                            }
                        }
                        Some("tool_use") => {
                            let id = cb
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let name = cb
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let init = cb.get("input").cloned();
                            active_tool = Some((idx, id, name, String::new(), init));
                        }
                        _ => {}
                    }
                }
            }
            Some("content_block_delta") => {
                if let Some(delta) = v.get("delta").and_then(Value::as_object) {
                    match delta.get("type").and_then(Value::as_str) {
                        Some("text_delta") => {
                            if let Some(t) = delta.get("text").and_then(Value::as_str)
                                && !t.is_empty()
                            {
                                full_text.push_str(t);
                                on_delta(t);
                            }
                        }
                        Some("input_json_delta") => {
                            if let Some(pj) = delta.get("partial_json").and_then(Value::as_str)
                                && let Some((_, _, _, buf, _)) = active_tool.as_mut()
                            {
                                buf.push_str(pj);
                            }
                        }
                        _ => {}
                    }
                }
            }
            Some("content_block_stop") => {
                finalize_active_tool(&mut active_tool, &mut tool_calls, &mut seen_ids)?;
            }
            Some("message_stop") => {
                finalize_active_tool(&mut active_tool, &mut tool_calls, &mut seen_ids)?;
                break;
            }
            Some("error") => {
                let msg = v
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("streaming error from Anthropic");
                return Err(AiError::Parse(redact_secret(msg, secret)));
            }
            _ => {}
        }
    }

    finalize_active_tool(&mut active_tool, &mut tool_calls, &mut seen_ids)?;
    if full_text.is_empty() && tool_calls.is_empty() {
        let msg = if saw_any_event {
            "stream contained neither text nor tool_use blocks"
        } else {
            "empty SSE stream from AI provider"
        };
        return Err(AiError::Parse(msg.into()));
    }
    Ok(AiReply {
        text: full_text,
        tool_calls,
    })
}

/// Parse an Ollama NDJSON (`/api/chat`) or OpenAI-chunk NDJSON stream, invoking `on_delta` for
/// each text chunk and returning the full assembled [`AiReply`].
pub fn parse_ndjson_stream<R: BufRead>(
    mut reader: R,
    cancel: Option<&AtomicBool>,
    deadline: Option<Instant>,
    secret: Option<&str>,
    on_delta: &mut dyn FnMut(&str),
) -> Result<AiReply, AiError> {
    let mut line_buf = Vec::new();
    let mut total_bytes = 0u64;
    let mut full_text = String::new();
    let mut tool_calls: Vec<AiToolCall> = Vec::new();
    let mut openai_tool_acc: BTreeMap<usize, OpenAiToolAccum> = BTreeMap::new();
    let mut saw_any_line = false;

    while let Some(line) = read_bounded_stream_line(
        &mut reader,
        &mut line_buf,
        &mut total_bytes,
        cancel,
        deadline,
        secret,
    )? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        saw_any_line = true;
        let v: Value = serde_json::from_str(trimmed)
            .map_err(|_| AiError::Parse("invalid JSON in NDJSON stream".into()))?;
        if let Some(err) = v.get("error").and_then(Value::as_str) {
            return Err(AiError::Parse(redact_secret(err, secret)));
        }
        // Ollama native `/api/chat` chunk: `{"message":{"role":"assistant","content":"...","tool_calls":[...]},"done":false}`
        if let Some(msg) = v.get("message").and_then(Value::as_object) {
            if let Some(txt) = msg.get("content").and_then(Value::as_str)
                && !txt.is_empty()
            {
                full_text.push_str(txt);
                on_delta(txt);
            }
            if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
                for (i, item) in calls.iter().enumerate() {
                    if tool_calls.len() >= MAX_AI_TOOL_CALLS_PER_TURN {
                        break;
                    }
                    if let Some(func) = item.get("function").and_then(Value::as_object)
                        && let Some(name) = func
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    {
                        let id = item
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("ollama_tc_{}", tool_calls.len() + i + 1));
                        let arguments = match func.get("arguments") {
                            Some(obj @ Value::Object(_)) => obj.clone(),
                            Some(Value::String(s)) if !s.trim().is_empty() => {
                                serde_json::from_str::<Value>(s)
                                    .ok()
                                    .filter(Value::is_object)
                                    .unwrap_or_else(|| json!({}))
                            }
                            _ => json!({}),
                        };
                        tool_calls.push(AiToolCall {
                            id,
                            name: name.to_string(),
                            arguments,
                        });
                    }
                }
            }
            if v.get("done").and_then(Value::as_bool) == Some(true) {
                break;
            }
            continue;
        }
        // Fallback: OpenAI delta JSON lines without SSE `data:` prefix.
        if let Some(delta) = v
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(|c| c.get("delta"))
            .and_then(Value::as_object)
        {
            if let Some(txt) = delta.get("content").and_then(Value::as_str)
                && !txt.is_empty()
            {
                full_text.push_str(txt);
                on_delta(txt);
            }
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for item in calls {
                    let idx = item
                        .get("index")
                        .and_then(Value::as_u64)
                        .map(|n| n as usize)
                        .unwrap_or(openai_tool_acc.len());
                    if idx >= MAX_AI_TOOL_CALLS_PER_TURN && !openai_tool_acc.contains_key(&idx) {
                        continue;
                    }
                    let entry = openai_tool_acc.entry(idx).or_default();
                    if let Some(id) = item.get("id").and_then(Value::as_str)
                        && !id.is_empty()
                        && entry.id != id
                    {
                        entry.id.push_str(id);
                    }
                    if let Some(func) = item.get("function").and_then(Value::as_object) {
                        if let Some(name) = func.get("name").and_then(Value::as_str)
                            && !name.is_empty()
                            && entry.name != name
                        {
                            entry.name.push_str(name);
                        }
                        if let Some(args) = func.get("arguments").and_then(Value::as_str) {
                            entry.arguments.push_str(args);
                        }
                    }
                }
            }
        }
    }

    if !openai_tool_acc.is_empty() {
        let mut oa_calls = finalize_openai_tool_calls(openai_tool_acc)?;
        tool_calls.append(&mut oa_calls);
        tool_calls.truncate(MAX_AI_TOOL_CALLS_PER_TURN);
    }

    if full_text.is_empty() && tool_calls.is_empty() {
        let msg = if saw_any_line {
            "NDJSON stream contained neither message content nor tool calls"
        } else {
            "empty NDJSON stream from AI provider"
        };
        return Err(AiError::Parse(msg.into()));
    }
    Ok(AiReply {
        text: full_text,
        tool_calls,
    })
}

fn post_chat_stream_payload(
    config: &AiConfig,
    payload: &Value,
    cancel: Option<&AtomicBool>,
    on_delta: &mut dyn FnMut(&str),
) -> Result<AiReply, AiError> {
    if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
        return Err(AiError::Cancelled);
    }
    if config.provider == AiProvider::Disabled {
        return Err(AiError::Disabled);
    }
    let validated = validate_endpoint_url(&config.endpoint)?;
    let url = build_request_url(&validated, config.provider)?;
    let is_ollama_chat = url.ends_with("/api/chat");

    let body_bytes =
        serde_json::to_vec(payload).map_err(|_| AiError::Parse("failed to encode JSON".into()))?;

    let secret = config
        .api_key
        .as_ref()
        .map(|k| k.as_str())
        .filter(|k| !k.is_empty());

    let deadline = Instant::now() + AI_STREAM_TOTAL_TIMEOUT;
    let agent = build_agent_streaming(validated.is_loopback);
    let mut req = agent
        .post(&url)
        .header("Content-Type", "application/json")
        .header(
            "Accept",
            "text/event-stream, application/x-ndjson, application/json",
        );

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
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    if !(200..300).contains(&status) {
        let raw_body = resp
            .into_body()
            .with_config()
            .limit(MAX_AI_RESPONSE_BYTES)
            .read_to_vec()
            .unwrap_or_default();
        return Err(AiError::HttpStatus {
            status,
            detail: parse_error_detail(&raw_body, secret),
        });
    }

    if content_type.contains("text/event-stream") {
        let reader = BufReader::new(resp.into_body().into_reader());
        return match config.provider {
            AiProvider::Disabled => Err(AiError::Disabled),
            AiProvider::OpenAiCompat => {
                parse_openai_sse_stream(reader, cancel, Some(deadline), secret, on_delta)
            }
            AiProvider::Anthropic => {
                parse_anthropic_sse_stream(reader, cancel, Some(deadline), secret, on_delta)
            }
        };
    }

    if content_type.contains("application/x-ndjson")
        || content_type.contains("application/ndjson")
        || (is_ollama_chat && !content_type.contains("application/json"))
    {
        let reader = BufReader::new(resp.into_body().into_reader());
        return parse_ndjson_stream(reader, cancel, Some(deadline), secret, on_delta);
    }

    if let Some(declared) = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        && declared > MAX_AI_RESPONSE_BYTES
    {
        return Err(AiError::TooLarge);
    }

    if is_ollama_chat {
        let reader = BufReader::new(resp.into_body().into_reader());
        return parse_ndjson_stream(reader, cancel, Some(deadline), secret, on_delta);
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

    let reply = match config.provider {
        AiProvider::Disabled => return Err(AiError::Disabled),
        AiProvider::OpenAiCompat => parse_openai_reply(&raw_body)?,
        AiProvider::Anthropic => parse_anthropic_reply(&raw_body)?,
    };
    if !reply.text.is_empty() {
        on_delta(&reply.text);
    }
    Ok(reply)
}

/// Send a streaming chat completion request, invoking `on_delta` for each incoming text chunk and
/// returning the full assembled assistant text (falling back cleanly to non-streaming JSON).
///
/// Blocking I/O: call off the UI thread.
pub fn send_chat_stream(
    config: &AiConfig,
    messages: &[ChatMessage],
    cancel: Option<&AtomicBool>,
    mut on_delta: impl FnMut(&str),
) -> Result<String, AiError> {
    if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
        return Err(AiError::Cancelled);
    }
    if config.provider == AiProvider::Disabled {
        return Err(AiError::Disabled);
    }
    let model = validate_model(&config.model)?;
    let payload = match config.provider {
        AiProvider::Disabled => return Err(AiError::Disabled),
        AiProvider::OpenAiCompat => build_openai_request_streaming(model, messages, true),
        AiProvider::Anthropic => build_anthropic_request_streaming(model, messages, true),
    };
    let reply = post_chat_stream_payload(config, &payload, cancel, &mut on_delta)?;
    if reply.text.is_empty() {
        return Err(AiError::Parse(
            "response did not contain any text content".into(),
        ));
    }
    Ok(reply.text)
}

/// Send a streaming chat completion request with structured tool definitions, invoking `on_delta`
/// for each incoming text chunk and returning the complete [`AiReply`] (text + tool calls).
///
/// Blocking I/O: call off the UI thread.
pub fn send_chat_with_tools_stream(
    config: &AiConfig,
    messages: &[AiMessage],
    tools: &[AiToolDef],
    cancel: Option<&AtomicBool>,
    mut on_delta: impl FnMut(&str),
) -> Result<AiReply, AiError> {
    if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
        return Err(AiError::Cancelled);
    }
    if config.provider == AiProvider::Disabled {
        return Err(AiError::Disabled);
    }
    let model = validate_model(&config.model)?;
    let payload = match config.provider {
        AiProvider::Disabled => return Err(AiError::Disabled),
        AiProvider::OpenAiCompat => {
            build_openai_request_with_tools_streaming(model, messages, tools, true)
        }
        AiProvider::Anthropic => {
            build_anthropic_request_with_tools_streaming(model, messages, tools, true)
        }
    };
    post_chat_stream_payload(config, &payload, cancel, &mut on_delta)
}

fn post_chat_payload(
    config: &AiConfig,
    payload: &Value,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<u8>, AiError> {
    if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
        return Err(AiError::Cancelled);
    }
    if config.provider == AiProvider::Disabled {
        return Err(AiError::Disabled);
    }
    let validated = validate_endpoint_url(&config.endpoint)?;
    let url = build_request_url(&validated, config.provider)?;

    let body_bytes =
        serde_json::to_vec(payload).map_err(|_| AiError::Parse("failed to encode JSON".into()))?;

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

    Ok(raw_body)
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
    let model = validate_model(&config.model)?;
    let payload = match config.provider {
        AiProvider::Disabled => return Err(AiError::Disabled),
        AiProvider::OpenAiCompat => build_openai_request(model, messages),
        AiProvider::Anthropic => build_anthropic_request(model, messages),
    };
    let raw_body = post_chat_payload(config, &payload, cancel)?;
    match config.provider {
        AiProvider::Disabled => Err(AiError::Disabled),
        AiProvider::OpenAiCompat => parse_openai_response(&raw_body),
        AiProvider::Anthropic => parse_anthropic_response(&raw_body),
    }
}

/// Send a synchronous chat completion request with structured tool definitions and tool-call
/// parsing, sharing the exact HTTP/TLS/timeout/redaction/size-cap logic with [`send_chat`].
///
/// Blocking I/O: call off the UI thread.
pub fn send_chat_with_tools(
    config: &AiConfig,
    messages: &[AiMessage],
    tools: &[AiToolDef],
    cancel: Option<&AtomicBool>,
) -> Result<AiReply, AiError> {
    if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
        return Err(AiError::Cancelled);
    }
    if config.provider == AiProvider::Disabled {
        return Err(AiError::Disabled);
    }
    let model = validate_model(&config.model)?;
    let payload = match config.provider {
        AiProvider::Disabled => return Err(AiError::Disabled),
        AiProvider::OpenAiCompat => build_openai_request_with_tools(model, messages, tools),
        AiProvider::Anthropic => build_anthropic_request_with_tools(model, messages, tools),
    };
    let raw_body = post_chat_payload(config, &payload, cancel)?;
    match config.provider {
        AiProvider::Disabled => Err(AiError::Disabled),
        AiProvider::OpenAiCompat => parse_openai_reply(&raw_body),
        AiProvider::Anthropic => parse_anthropic_reply(&raw_body),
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

    #[test]
    fn openai_tools_request_encodes_tools_calls_and_capped_results() {
        let tools: Vec<AiToolDef> = (0..(MAX_AI_TOOLS + 5))
            .map(|i| AiToolDef {
                name: format!("tool_{i}"),
                description: format!("desc {i}"),
                input_schema: if i == 0 {
                    json!({})
                } else {
                    json!({"type": "object", "properties": {"x": {"type": "string"}}})
                },
            })
            .collect();
        let big_result = "😀".repeat(MAX_TOOL_RESULT_BYTES);
        let msgs = vec![
            AiMessage::system("Sys"),
            AiMessage::user("Check panes"),
            AiMessage::assistant_with_tools(
                "",
                vec![AiToolCall {
                    id: "call_1".into(),
                    name: "tool_0".into(),
                    arguments: json!({"pane_id": 3}),
                }],
            ),
            AiMessage::tool_result(AiToolResult {
                tool_call_id: "call_1".into(),
                name: "tool_0".into(),
                content: big_result,
                is_error: false,
            }),
        ];

        let req = build_openai_request_with_tools("gpt-test", &msgs, &tools);
        assert_eq!(req["tools"].as_array().unwrap().len(), MAX_AI_TOOLS);
        assert_eq!(req["tools"][0]["type"], "function");
        assert_eq!(req["tools"][0]["function"]["name"], "tool_0");
        assert_eq!(req["tools"][0]["function"]["parameters"]["type"], "object");

        // Assistant turn with empty text encodes content: null and serialized arguments string.
        assert!(req["messages"][2]["content"].is_null());
        assert_eq!(req["messages"][2]["tool_calls"][0]["id"], "call_1");
        assert_eq!(req["messages"][2]["tool_calls"][0]["type"], "function");
        assert_eq!(
            req["messages"][2]["tool_calls"][0]["function"]["name"],
            "tool_0"
        );
        let arg_str = req["messages"][2]["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(arg_str).unwrap()["pane_id"],
            3
        );

        // Tool result is UTF-8 safely capped at MAX_TOOL_RESULT_BYTES with marker.
        assert_eq!(req["messages"][3]["role"], "tool");
        assert_eq!(req["messages"][3]["tool_call_id"], "call_1");
        let content = req["messages"][3]["content"].as_str().unwrap();
        assert!(content.len() <= MAX_TOOL_RESULT_BYTES);
        assert!(content.ends_with(TOOL_RESULT_TRUNCATED_MARKER));

        // Empty tools slice omits "tools" key.
        let req_no_tools = build_openai_request_with_tools("gpt-test", &msgs[..2], &[]);
        assert!(req_no_tools.get("tools").is_none());
    }

    #[test]
    fn openai_reply_parser_handles_text_tools_caps_and_errors() {
        // Tool calls only with null content + object arguments fallback.
        let body = br#"{
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [
                        {"id": "c1", "type": "function", "function": {"name": "nekoterm__list_panes", "arguments": ""}},
                        {"id": "c2", "type": "function", "function": {"name": "nekoterm__read_pane_output", "arguments": "{\"pane_id\":2}"}},
                        {"id": "c3", "type": "function", "function": {"name": "mcp__0__ping", "arguments": {"ok": true}}}
                    ]
                }
            }]
        }"#;
        let reply = parse_openai_reply(body).unwrap();
        assert!(reply.text.is_empty());
        assert_eq!(reply.tool_calls.len(), 3);
        assert_eq!(reply.tool_calls[0].arguments, json!({}));
        assert_eq!(reply.tool_calls[1].arguments, json!({"pane_id": 2}));
        assert_eq!(reply.tool_calls[2].arguments, json!({"ok": true}));

        // Cap at MAX_AI_TOOL_CALLS_PER_TURN.
        let many: Vec<Value> = (0..(MAX_AI_TOOL_CALLS_PER_TURN + 4))
            .map(|i| {
                json!({
                    "id": format!("id_{i}"),
                    "type": "function",
                    "function": {"name": "t", "arguments": "{}"}
                })
            })
            .collect();
        let capped_body = serde_json::to_vec(&json!({
            "choices": [{"message": {"role": "assistant", "content": "hi", "tool_calls": many}}]
        }))
        .unwrap();
        let capped = parse_openai_reply(&capped_body).unwrap();
        assert_eq!(capped.text, "hi");
        assert_eq!(capped.tool_calls.len(), MAX_AI_TOOL_CALLS_PER_TURN);

        // Malformed JSON arguments -> AiError::Parse.
        let bad_args = br#"{"choices":[{"message":{"content":null,"tool_calls":[{"id":"c1","type":"function","function":{"name":"t","arguments":"{not json"}}]}}]}"#;
        assert!(matches!(
            parse_openai_reply(bad_args),
            Err(AiError::Parse(_))
        ));

        // Empty id or name -> AiError::Parse.
        let bad_id = br#"{"choices":[{"message":{"content":null,"tool_calls":[{"id":"  ","type":"function","function":{"name":"t","arguments":"{}"}}]}}]}"#;
        assert!(matches!(parse_openai_reply(bad_id), Err(AiError::Parse(_))));
        let bad_name = br#"{"choices":[{"message":{"content":null,"tool_calls":[{"id":"c1","type":"function","function":{"name":"","arguments":"{}"}}]}}]}"#;
        assert!(matches!(
            parse_openai_reply(bad_name),
            Err(AiError::Parse(_))
        ));

        // Neither text nor tool_calls -> AiError::Parse.
        let empty = br#"{"choices":[{"message":{"content":"","tool_calls":[]}}]}"#;
        assert!(matches!(parse_openai_reply(empty), Err(AiError::Parse(_))));
    }

    #[test]
    fn anthropic_tools_request_drops_orphans_and_groups_parallel_results() {
        let tools: Vec<AiToolDef> = (0..(MAX_AI_TOOLS + 3))
            .map(|i| AiToolDef {
                name: format!("tool_{i}"),
                description: format!("d{i}"),
                input_schema: json!({}),
            })
            .collect();
        let big = "あ".repeat(MAX_TOOL_RESULT_BYTES);
        let msgs = vec![
            AiMessage::system("Rule 1"),
            AiMessage::system("Rule 2"),
            // Leading non-user turns (orphaned assistant + tool_result) must be dropped.
            AiMessage::assistant("orphan assistant"),
            AiMessage::tool_result(AiToolResult {
                tool_call_id: "orphan".into(),
                name: "x".into(),
                content: "orphan".into(),
                is_error: false,
            }),
            AiMessage::user("Inspect servers"),
            AiMessage::assistant_with_tools(
                "Checking now.",
                vec![
                    AiToolCall {
                        id: "tu_1".into(),
                        name: "tool_0".into(),
                        arguments: json!({"a": 1}),
                    },
                    AiToolCall {
                        id: "tu_2".into(),
                        name: "tool_1".into(),
                        arguments: json!({}),
                    },
                ],
            ),
            AiMessage::tool_result(AiToolResult {
                tool_call_id: "tu_1".into(),
                name: "tool_0".into(),
                content: big,
                is_error: false,
            }),
            AiMessage::tool_result(AiToolResult {
                tool_call_id: "tu_2".into(),
                name: "tool_1".into(),
                content: "Tool call declined by user".into(),
                is_error: true,
            }),
        ];

        let req = build_anthropic_request_with_tools("claude-sonnet-4-5", &msgs, &tools);
        assert_eq!(req["system"], "Rule 1\n\nRule 2");
        assert_eq!(req["tools"].as_array().unwrap().len(), MAX_AI_TOOLS);
        assert_eq!(req["tools"][0]["input_schema"]["type"], "object");

        let wire = req["messages"].as_array().unwrap();
        // Should be: [user, assistant(text+2 tool_use), user(2 grouped tool_result)]
        assert_eq!(wire.len(), 3);
        assert_eq!(wire[0]["role"], "user");
        assert_eq!(wire[0]["content"], "Inspect servers");

        assert_eq!(wire[1]["role"], "assistant");
        let asst_blocks = wire[1]["content"].as_array().unwrap();
        assert_eq!(asst_blocks.len(), 3);
        assert_eq!(asst_blocks[0]["type"], "text");
        assert_eq!(asst_blocks[1]["type"], "tool_use");
        assert_eq!(asst_blocks[1]["id"], "tu_1");
        assert_eq!(asst_blocks[2]["type"], "tool_use");
        assert_eq!(asst_blocks[2]["id"], "tu_2");

        assert_eq!(wire[2]["role"], "user");
        let res_blocks = wire[2]["content"].as_array().unwrap();
        assert_eq!(res_blocks.len(), 2);
        assert_eq!(res_blocks[0]["type"], "tool_result");
        assert_eq!(res_blocks[0]["tool_use_id"], "tu_1");
        assert_eq!(res_blocks[0]["is_error"], false);
        let r0 = res_blocks[0]["content"].as_str().unwrap();
        assert!(r0.len() <= MAX_TOOL_RESULT_BYTES);
        assert!(r0.ends_with(TOOL_RESULT_TRUNCATED_MARKER));
        assert_eq!(res_blocks[1]["type"], "tool_result");
        assert_eq!(res_blocks[1]["tool_use_id"], "tu_2");
        assert_eq!(res_blocks[1]["is_error"], true);

        // Empty tools omits "tools".
        let no_tools = build_anthropic_request_with_tools("claude-sonnet-4-5", &msgs[4..5], &[]);
        assert!(no_tools.get("tools").is_none());
    }

    #[test]
    fn anthropic_reply_parser_handles_text_tool_use_caps_and_errors() {
        let body = br#"{
            "id": "msg_2",
            "content": [
                {"type": "text", "text": "Let me check. "},
                {"type": "tool_use", "id": "toolu_1", "name": "nekoterm__list_bookmarks", "input": {}}
            ]
        }"#;
        let reply = parse_anthropic_reply(body).unwrap();
        assert_eq!(reply.text, "Let me check. ");
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(reply.tool_calls[0].id, "toolu_1");
        assert_eq!(reply.tool_calls[0].name, "nekoterm__list_bookmarks");
        assert_eq!(reply.tool_calls[0].arguments, json!({}));

        // Cap at MAX_AI_TOOL_CALLS_PER_TURN.
        let blocks: Vec<Value> = (0..(MAX_AI_TOOL_CALLS_PER_TURN + 3))
            .map(|i| json!({"type": "tool_use", "id": format!("tu_{i}"), "name": "t", "input": {}}))
            .collect();
        let capped =
            parse_anthropic_reply(&serde_json::to_vec(&json!({"content": blocks})).unwrap())
                .unwrap();
        assert_eq!(capped.tool_calls.len(), MAX_AI_TOOL_CALLS_PER_TURN);

        // Non-object input -> Parse error.
        let bad_input =
            br#"{"content":[{"type":"tool_use","id":"tu_1","name":"t","input":"bad"}]}"#;
        assert!(matches!(
            parse_anthropic_reply(bad_input),
            Err(AiError::Parse(_))
        ));

        // Missing id/name -> Parse error.
        let bad_id = br#"{"content":[{"type":"tool_use","id":"","name":"t","input":{}}]}"#;
        assert!(matches!(
            parse_anthropic_reply(bad_id),
            Err(AiError::Parse(_))
        ));

        // Empty content -> Parse error.
        assert!(matches!(
            parse_anthropic_reply(br#"{"content":[]}"#),
            Err(AiError::Parse(_))
        ));
    }

    #[test]
    fn send_chat_with_tools_loopback_roundtrip_openai_and_anthropic() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let spawn_once = |response_json: &'static str| {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut raw = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut expected_total: Option<usize> = None;
                loop {
                    let n = stream.read(&mut chunk).unwrap();
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                    if expected_total.is_none()
                        && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        let hdr = String::from_utf8_lossy(&raw[..pos]);
                        let cl = hdr
                            .lines()
                            .find_map(|line| {
                                let (k, v) = line.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        expected_total = Some(pos + 4 + cl);
                    }
                    if let Some(total) = expected_total
                        && raw.len() >= total
                    {
                        break;
                    }
                }
                let req = String::from_utf8_lossy(&raw).to_string();
                let http = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    response_json.len(),
                    response_json
                );
                stream.write_all(http.as_bytes()).unwrap();
                req
            });
            (addr, handle)
        };

        let tools = vec![AiToolDef {
            name: "nekoterm__list_panes".into(),
            description: "List panes".into(),
            input_schema: json!({"type": "object", "properties": {}}),
        }];
        let msgs = vec![AiMessage::system("Sys"), AiMessage::user("List panes")];

        // OpenAI-compatible loopback roundtrip.
        let (addr, handle) = spawn_once(
            r#"{"choices":[{"message":{"role":"assistant","content":null,"tool_calls":[{"id":"c1","type":"function","function":{"name":"nekoterm__list_panes","arguments":"{}"}}]}}]}"#,
        );
        let cfg = AiConfig {
            provider: AiProvider::OpenAiCompat,
            endpoint: format!("http://{addr}/v1"),
            model: "local-llm".into(),
            api_key: Some(Zeroizing::new("sk-local-test".into())),
        };
        let reply = send_chat_with_tools(&cfg, &msgs, &tools, None).unwrap();
        let raw_req = handle.join().unwrap();
        assert!(raw_req.contains("POST /v1/chat/completions"));
        assert!(raw_req.contains("nekoterm__list_panes"));
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(reply.tool_calls[0].id, "c1");

        // Anthropic loopback roundtrip.
        let (addr, handle) = spawn_once(
            r#"{"id":"m1","content":[{"type":"tool_use","id":"tu_1","name":"nekoterm__list_panes","input":{}}]}"#,
        );
        let cfg = AiConfig {
            provider: AiProvider::Anthropic,
            endpoint: format!("http://{addr}"),
            model: "claude-test".into(),
            api_key: Some(Zeroizing::new("sk-ant-local".into())),
        };
        let reply = send_chat_with_tools(&cfg, &msgs, &tools, None).unwrap();
        let raw_req = handle.join().unwrap();
        assert!(raw_req.contains("POST /v1/messages"));
        assert!(raw_req.contains("anthropic-version: 2023-06-01"));
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(reply.tool_calls[0].id, "tu_1");
    }

    #[test]
    fn openai_and_anthropic_parsers_reject_duplicate_tool_call_ids() {
        let oa_dup = br#"{"choices":[{"message":{"content":null,"tool_calls":[
            {"id":"dup_1","type":"function","function":{"name":"a","arguments":"{}"}},
            {"id":"dup_1","type":"function","function":{"name":"b","arguments":"{}"}}
        ]}}]}"#;
        assert!(matches!(
            parse_openai_reply(oa_dup),
            Err(AiError::Parse(msg)) if msg.contains("duplicate")
        ));

        let ant_dup = br#"{"content":[
            {"type":"tool_use","id":"tu_dup","name":"a","input":{}},
            {"type":"tool_use","id":"tu_dup","name":"b","input":{}}
        ]}"#;
        assert!(matches!(
            parse_anthropic_reply(ant_dup),
            Err(AiError::Parse(msg)) if msg.contains("duplicate")
        ));
    }

    #[test]
    fn openai_parser_rejects_string_encoded_non_object_arguments() {
        for bad in [
            r#"{"choices":[{"message":{"content":null,"tool_calls":[{"id":"c1","type":"function","function":{"name":"t","arguments":"[1,2]"}}]}}]}"#,
            r#"{"choices":[{"message":{"content":null,"tool_calls":[{"id":"c1","type":"function","function":{"name":"t","arguments":"\"str\""}}]}}]}"#,
            r#"{"choices":[{"message":{"content":null,"tool_calls":[{"id":"c1","type":"function","function":{"name":"t","arguments":"42"}}]}}]}"#,
            r#"{"choices":[{"message":{"content":null,"tool_calls":[{"id":"c1","type":"function","function":{"name":"t","arguments":"true"}}]}}]}"#,
        ] {
            assert!(
                matches!(parse_openai_reply(bad.as_bytes()), Err(AiError::Parse(_))),
                "expected Parse error for {bad}"
            );
        }

        // Empty string, "{}", and "null" all decode cleanly to {}.
        for ok in [
            r#"{"choices":[{"message":{"content":null,"tool_calls":[{"id":"c1","type":"function","function":{"name":"t","arguments":""}}]}}]}"#,
            r#"{"choices":[{"message":{"content":null,"tool_calls":[{"id":"c1","type":"function","function":{"name":"t","arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"message":{"content":null,"tool_calls":[{"id":"c1","type":"function","function":{"name":"t","arguments":"null"}}]}}]}"#,
        ] {
            let reply = parse_openai_reply(ok.as_bytes()).expect("valid empty/null args");
            assert_eq!(reply.tool_calls[0].arguments, json!({}));
        }
    }

    #[test]
    fn anthropic_builders_coalesce_consecutive_same_role_messages() {
        let assert_alternating = |arr: &[Value]| {
            assert!(!arr.is_empty());
            assert_eq!(arr[0]["role"], "user");
            for pair in arr.windows(2) {
                assert_ne!(
                    pair[0]["role"], pair[1]["role"],
                    "adjacent messages must alternate roles: {arr:?}"
                );
            }
        };

        // Plain build_anthropic_request: consecutive users and consecutive assistants coalesce.
        let plain = build_anthropic_request(
            "claude-sonnet-4-5",
            &[
                ChatMessage::user("first"),
                ChatMessage::user("second"),
                ChatMessage::assistant("a1"),
                ChatMessage::assistant("a2"),
                ChatMessage::user("third"),
            ],
        );
        let plain_msgs = plain["messages"].as_array().unwrap();
        assert_alternating(plain_msgs);
        assert_eq!(plain_msgs.len(), 3);
        assert_eq!(plain_msgs[0]["content"], "first\n\nsecond");
        assert_eq!(plain_msgs[1]["content"], "a1\n\na2");
        assert_eq!(plain_msgs[2]["content"], "third");

        // build_anthropic_request_with_tools: User + User, Assistant + Assistant, and
        // User + ToolResult + User all coalesce cleanly to strictly alternating roles.
        let with_tools = build_anthropic_request_with_tools(
            "claude-sonnet-4-5",
            &[
                AiMessage::user("u1"),
                AiMessage::user("u2"),
                AiMessage::assistant("a1"),
                AiMessage::assistant_with_tools(
                    "a2",
                    vec![AiToolCall {
                        id: "tu_1".into(),
                        name: "nekoterm__list_panes".into(),
                        arguments: json!({}),
                    }],
                ),
                AiMessage::tool_result(AiToolResult {
                    tool_call_id: "tu_1".into(),
                    name: "nekoterm__list_panes".into(),
                    content: "{}".into(),
                    is_error: false,
                }),
                AiMessage::user("u3"),
            ],
            &[],
        );
        let tool_msgs = with_tools["messages"].as_array().unwrap();
        assert_alternating(tool_msgs);
        assert_eq!(tool_msgs.len(), 3);
        assert_eq!(tool_msgs[0]["content"], "u1\n\nu2");
        assert_eq!(tool_msgs[1]["role"], "assistant");
        assert_eq!(tool_msgs[1]["content"].as_array().unwrap().len(), 3);
        assert_eq!(tool_msgs[2]["role"], "user");
        let u3_blocks = tool_msgs[2]["content"].as_array().unwrap();
        assert_eq!(u3_blocks.len(), 2);
        assert_eq!(u3_blocks[0]["type"], "tool_result");
        assert_eq!(u3_blocks[1]["type"], "text");
        assert_eq!(u3_blocks[1]["text"], "u3");
    }

    #[test]
    fn ollama_api_chat_url_is_preserved_and_models_url_maps_to_tags() {
        let ep = validate_endpoint_url("http://localhost:11434/api/chat").unwrap();
        assert_eq!(
            build_request_url(&ep, AiProvider::OpenAiCompat).unwrap(),
            "http://localhost:11434/api/chat"
        );
        assert_eq!(
            build_models_url(&ep, AiProvider::OpenAiCompat).unwrap(),
            "http://localhost:11434/api/tags"
        );

        let v1 = validate_endpoint_url("https://api.openai.com/v1").unwrap();
        assert_eq!(
            build_models_url(&v1, AiProvider::OpenAiCompat).unwrap(),
            "https://api.openai.com/v1/models"
        );
        let root = validate_endpoint_url("https://api.anthropic.com").unwrap();
        assert_eq!(
            build_models_url(&root, AiProvider::Anthropic).unwrap(),
            "https://api.anthropic.com/v1/models"
        );
    }

    #[test]
    fn parse_openai_sse_accumulates_text_and_tool_calls() {
        let sse = concat!(
            ": keepalive\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"list_panes\",\"arguments\":\"{\\\"a\\\":\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"1}\"}}]}}]}\n\n",
            "data: [DONE]\n\n"
        );
        let mut chunks = Vec::new();
        let reply = parse_openai_sse_stream(
            std::io::Cursor::new(sse.as_bytes()),
            None,
            None,
            None,
            &mut |d| chunks.push(d.to_string()),
        )
        .unwrap();
        assert_eq!(chunks, vec!["Hel", "lo"]);
        assert_eq!(reply.text, "Hello");
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(reply.tool_calls[0].id, "call_1");
        assert_eq!(reply.tool_calls[0].name, "list_panes");
        assert_eq!(reply.tool_calls[0].arguments, json!({"a": 1}));
    }

    #[test]
    fn parse_anthropic_sse_accumulates_text_and_tool_use_and_handles_error() {
        let sse = concat!(
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Check \"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"now\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_1\",\"name\":\"read_pane\",\"input\":{}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"pane_id\\\":\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"7}\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        );
        let mut chunks = Vec::new();
        let reply = parse_anthropic_sse_stream(
            std::io::Cursor::new(sse.as_bytes()),
            None,
            None,
            None,
            &mut |d| chunks.push(d.to_string()),
        )
        .unwrap();
        assert_eq!(chunks, vec!["Check ", "now"]);
        assert_eq!(reply.text, "Check now");
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(reply.tool_calls[0].id, "tu_1");
        assert_eq!(reply.tool_calls[0].arguments, json!({"pane_id": 7}));

        let err_sse =
            "data: {\"type\":\"error\",\"error\":{\"message\":\"bad key sk-ant-secret\"}}\n\n";
        let err = parse_anthropic_sse_stream(
            std::io::Cursor::new(err_sse.as_bytes()),
            None,
            None,
            Some("sk-ant-secret"),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(
            matches!(err, AiError::Parse(m) if !m.contains("sk-ant-secret") && m.contains("[REDACTED]"))
        );
    }

    #[test]
    fn parse_ndjson_stream_handles_ollama_and_cancel() {
        let ndjson = concat!(
            "{\"message\":{\"role\":\"assistant\",\"content\":\"ls \"},\"done\":false}\n",
            "{\"message\":{\"role\":\"assistant\",\"content\":\"-la\"},\"done\":false}\n",
            "{\"message\":{\"role\":\"assistant\",\"content\":\"\"},\"done\":true}\n"
        );
        let mut chunks = Vec::new();
        let reply = parse_ndjson_stream(
            std::io::Cursor::new(ndjson.as_bytes()),
            None,
            None,
            None,
            &mut |d| chunks.push(d.to_string()),
        )
        .unwrap();
        assert_eq!(chunks, vec!["ls ", "-la"]);
        assert_eq!(reply.text, "ls -la");

        let cancel = AtomicBool::new(true);
        let err = parse_ndjson_stream(
            std::io::Cursor::new(ndjson.as_bytes()),
            Some(&cancel),
            None,
            None,
            &mut |_| {},
        )
        .unwrap_err();
        assert_eq!(err, AiError::Cancelled);
    }

    #[test]
    fn parse_models_response_supports_openai_and_ollama_and_sanitizes() {
        let oa = br#"{"data":[{"id":"gpt-4o"},{"id":"gpt-4o"},{"id":"claude\u001b[31m-3\u202e"}]}"#;
        let models = parse_models_response(oa).unwrap();
        assert_eq!(models.len(), 2);
        assert!(models.contains(&"gpt-4o".to_string()));
        assert!(
            !models
                .iter()
                .any(|m| m.contains('\u{202e}') || m.contains('\x1b'))
        );

        let ollama = br#"{"models":[{"name":"llama3.2:latest"},{"name":"qwen2.5:7b"}]}"#;
        assert_eq!(
            parse_models_response(ollama).unwrap(),
            vec!["llama3.2:latest", "qwen2.5:7b"]
        );
    }

    #[test]
    fn scrub_secrets_redacts_tokens_keys_pem_and_kv_while_keeping_commands() {
        let raw = concat!(
            "curl -H 'Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.abcdef' https://api.example.com\n",
            "export OPENAI_API_KEY=sk-proj-1234567890abcdef123456\n",
            "mysql -u admin --password=supersecretpw prod-db.internal\n",
            "-----BEGIN OPENSSH PRIVATE KEY-----\nabcdef12345\n-----END OPENSSH PRIVATE KEY-----\n",
            "ssh ops@web-01.internal uname -a"
        );
        let scrubbed = scrub_secrets(raw, Some("my-custom-key"));
        assert!(!scrubbed.contains("eyJhbGciOiJIUzI1NiJ9"));
        assert!(!scrubbed.contains("sk-proj-1234567890abcdef123456"));
        assert!(!scrubbed.contains("supersecretpw"));
        assert!(!scrubbed.contains("abcdef12345"));
        assert!(scrubbed.contains("[REDACTED PRIVATE KEY]"));
        assert!(scrubbed.contains("ssh ops@web-01.internal uname -a"));
        assert!(scrubbed.contains("prod-db.internal"));

        // Underscore-prefixed env vars must also be scrubbed (H1 regression test).
        let env_secrets = concat!(
            "DATABASE_PASSWORD=db-super-secret\n",
            "AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY\n",
            "NEKOTERM_AI_API_KEY=custom-non-sk-value\n",
            "GITHUB_TOKEN=rawtokenvalue99\n",
            "SSH_PASSPHRASE=my-passphrase-123\n",
            "OAUTH_CLIENT_SECRET=cs_live_xyz\n",
            "Cookie: sid=abc123456\n",
            "Normal prose mentions secret words and token counts without equals signs."
        );
        let scrubbed_env = scrub_secrets(env_secrets, None);
        for leaked in [
            "db-super-secret",
            "wJalrXUtnFEMI",
            "custom-non-sk-value",
            "rawtokenvalue99",
            "my-passphrase-123",
            "cs_live_xyz",
            "sid=abc123456",
        ] {
            assert!(
                !scrubbed_env.contains(leaked),
                "expected {leaked:?} to be scrubbed, got:\n{scrubbed_env}"
            );
        }
        assert!(
            scrubbed_env.contains(
                "Normal prose mentions secret words and token counts without equals signs."
            )
        );
    }

    #[test]
    fn openai_sse_and_ndjson_deduplicate_repeated_tool_id_and_name() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"list_panes\",\"arguments\":\"{\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"list_panes\",\"arguments\":\"}\"}}]}}]}\n\n",
            "data: [DONE]\n\n"
        );
        let reply = parse_openai_sse_stream(
            std::io::Cursor::new(sse.as_bytes()),
            None,
            None,
            None,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(reply.tool_calls.len(), 1);
        assert_eq!(reply.tool_calls[0].id, "call_1");
        assert_eq!(reply.tool_calls[0].name, "list_panes");

        let ndjson = concat!(
            "{\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_2\",\"function\":{\"name\":\"read_pane\",\"arguments\":\"{\\\"id\\\":\"}}]}}]}\n",
            "{\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_2\",\"function\":{\"name\":\"read_pane\",\"arguments\":\"3}\"}}]}}]}\n"
        );
        let reply2 = parse_ndjson_stream(
            std::io::Cursor::new(ndjson.as_bytes()),
            None,
            None,
            None,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(reply2.tool_calls.len(), 1);
        assert_eq!(reply2.tool_calls[0].id, "call_2");
        assert_eq!(reply2.tool_calls[0].name, "read_pane");
        assert_eq!(reply2.tool_calls[0].arguments, json!({"id": 3}));
    }

    #[test]
    fn loopback_streaming_and_models_discovery_roundtrip() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let resp = if req.starts_with("GET /v1/models") {
                    let body = r#"{"data":[{"id":"llama3.2"},{"id":"mistral"}]}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else if req.starts_with("POST /v1/chat/completions") {
                    let body = concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"Stream \"}}]}\n\n",
                        "data: {\"choices\":[{\"delta\":{\"content\":\"OK\"}}]}\n\n",
                        "data: [DONE]\n\n"
                    );
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else {
                    // Non-streaming JSON fallback
                    let body = r#"{"choices":[{"message":{"content":"Fallback JSON"}}]}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let cfg = AiConfig {
            provider: AiProvider::OpenAiCompat,
            endpoint: format!("http://127.0.0.1:{port}/v1"),
            model: "llama3.2".into(),
            api_key: None,
        };
        let models = fetch_models(&cfg, None).unwrap();
        assert_eq!(models, vec!["llama3.2", "mistral"]);

        let mut deltas = Vec::new();
        let text = send_chat_stream(&cfg, &[ChatMessage::user("hi")], None, |d| {
            deltas.push(d.to_string())
        })
        .unwrap();
        assert_eq!(deltas, vec!["Stream ", "OK"]);
        assert_eq!(text, "Stream OK");

        let fallback_cfg = AiConfig {
            provider: AiProvider::OpenAiCompat,
            endpoint: format!("http://127.0.0.1:{port}/fallback"),
            model: "llama3.2".into(),
            api_key: None,
        };
        let mut fb_deltas = Vec::new();
        let fb_text = send_chat_stream(&fallback_cfg, &[ChatMessage::user("hi")], None, |d| {
            fb_deltas.push(d.to_string())
        })
        .unwrap();
        assert_eq!(fb_deltas, vec!["Fallback JSON"]);
        assert_eq!(fb_text, "Fallback JSON");

        handle.join().unwrap();
    }

    #[test]
    fn scrubbing_multibyte_text_does_not_panic() {
        // The key look-ahead used to slice the text at byte positions inside a character.
        for text in [
            "pas\u{e9}\u{e9}\u{e9}\u{e9}",
            "toke\u{1f600}n",
            "secre\u{e9}t=1",
            "a\u{e9}b",
        ] {
            assert_eq!(scrub_secrets(text, None), text);
        }
        assert!(!scrub_secrets("\u{e9} password=hunter22 \u{e9}", None).contains("hunter22"));
    }

    #[test]
    fn passwords_given_to_common_commands_are_scrubbed() {
        for (line, want) in [
            (
                "PGPASSWORD=hunter2 psql db",
                "PGPASSWORD=[REDACTED] psql db",
            ),
            ("export MYSQL_PWD=hunter2", "export MYSQL_PWD=[REDACTED]"),
            (
                "scripts/deploy.sh --password hunter2",
                "scripts/deploy.sh --password [REDACTED]",
            ),
            (
                "curl https://h/app# -u bob:hunter2",
                "curl https://h/app# -u bob:[REDACTED]",
            ),
            (
                "SSHPASS=hunter2 sshpass -e ssh h",
                "SSHPASS=[REDACTED] sshpass -e ssh h",
            ),
            (
                "mysql -u root -phunter2 db",
                "mysql -u root -p[REDACTED] db",
            ),
            (
                "sudo /usr/bin/mysqldump -p'hun ter2' db",
                "sudo /usr/bin/mysqldump -p[REDACTED] db",
            ),
            (
                "sudo -u www mysql -phunter2",
                "sudo -u www mysql -p[REDACTED]",
            ),
            (
                "env A=1 time mysql -phunter2",
                "env A=1 time mysql -p[REDACTED]",
            ),
            (
                "sshpass -p hunter2 ssh -p 22 host",
                "sshpass -p [REDACTED] ssh -p 22 host",
            ),
            (
                "sshpass -phunter2 ssh host",
                "sshpass -p[REDACTED] ssh host",
            ),
            (
                "curl -u bob:hunter2 https://h/x",
                "curl -u bob:[REDACTED] https://h/x",
            ),
            (
                "curl --user 'bob:hunter2' h",
                "curl --user 'bob:[REDACTED]' h",
            ),
            ("curl --user=bob:hunter2 h", "curl --user=bob:[REDACTED] h"),
            (
                "mysqladmin --password hunter2 ping",
                "mysqladmin --password [REDACTED] ping",
            ),
            (
                "./deploy --password hunter2 run",
                "./deploy --password [REDACTED] run",
            ),
            (
                "bob@host:~$ mysql -phunter2",
                "bob@host:~$ mysql -p[REDACTED]",
            ),
            (
                "root@db:/# mysql -phunter2",
                "root@db:/# mysql -p[REDACTED]",
            ),
            (
                "[bob@h ~]$ curl -u bob:hunter2 https://h",
                "[bob@h ~]$ curl -u bob:[REDACTED] https://h",
            ),
            (
                "docker exec db mysql -phunter2",
                "docker exec db mysql -p[REDACTED]",
            ),
            (
                "docker exec -it mysql mysql -uroot -phunter2",
                "docker exec -it mysql mysql -uroot -p[REDACTED]",
            ),
            ("ssh host mysql -phunter2", "ssh host mysql -p[REDACTED]"),
            (
                "ssh h \"docker exec db mysql -phunter2\"",
                "ssh h \"docker exec db mysql -p[REDACTED]\"",
            ),
            (
                "kubectl exec p -- mysql -phunter2",
                "kubectl exec p -- mysql -p[REDACTED]",
            ),
            ("xargs mysql -phunter2", "xargs mysql -p[REDACTED]"),
            (
                "./bin/tool --password hunter2",
                "./bin/tool --password [REDACTED]",
            ),
            ("~/tool --password hunter2", "~/tool --password [REDACTED]"),
            (
                "git clone https://bob:hunter2@h/r.git",
                "git clone https://bob:[REDACTED]@h/r.git",
            ),
            (
                "ssh db 'mysql -phunter2 app'",
                "ssh db 'mysql -p[REDACTED] app'",
            ),
            (
                "docker exec db sh -c \"mysql -uroot -phunter2\"",
                "docker exec db sh -c \"mysql -uroot -p[REDACTED]\"",
            ),
            (
                "X=$(curl -u bob:hunter2 https://h)",
                "X=$(curl -u bob:[REDACTED] https://h)",
            ),
            (
                "echo \"$(mysql -phunter2)\"",
                "echo \"$(mysql -p[REDACTED])\"",
            ),
            (
                "curl -su bob:hunter2 https://h",
                "curl -su bob:[REDACTED] https://h",
            ),
            ("curl -subob:hunter2 h", "curl -subob:[REDACTED] h"),
            ("cat f |mysql -phunter2", "cat f |mysql -p[REDACTED]"),
            ("true;mysql -phunter2&&ls", "true;mysql -p[REDACTED]&&ls"),
            ("echo `mysql -phunter2`", "echo `mysql -p[REDACTED]`"),
            (
                "mysql -u root \\\n  -phunter2 db",
                "mysql -u root \\\n  -p[REDACTED] db",
            ),
            (
                "curl \\\r\n -u bob:hunter2 h",
                "curl \\\r\n -u bob:[REDACTED] h",
            ),
        ] {
            let got = scrub_secrets(line, None);
            assert_eq!(got, want);
            assert_eq!(
                scrub_secrets(&got, None),
                want,
                "a second pass changes nothing"
            );
        }
    }

    #[test]
    fn ordinary_commands_are_left_alone() {
        for line in [
            "mkdir -p x/y",
            "./docs/usage.md:12:the --password option is required",
            "ssh -p 22 host",
            "tar -cpf a.tar dir",
            "docker run -p 80:80 img",
            "curl -u bob https://h/x",
            "curl -u bob https://h:8443/a@b",
            "mysql -u root -p db",
            "mysql -h db1 -P 3306; mkdir -p x",
            "git clone git@github.com:org/repo.git",
            "psql postgres://bob@h/db",
            "sshpass -e ssh -p 22 host",
            "tool --password --verbose",
            "don't use cp -p here",
            "mysqldump --password | gzip",
            "mysql --password < dump.sql",
            "mysql --password 2>/dev/null",
            "mysql --password $(cat f)",
            "the --password option is required",
            "docs/usage.md:12: the --password option is required",
            "/etc/app.conf:3: the --password option is required",
            "docker stop mysql",
            "docker run -u 1000:1000 curlimages/curl",
            "ssh -t mysql",
            "Use --password <value> to set it.",
            "docker run --name mysql -p3306:3306 mysql:8",
            "ssh mysql -p2222",
            "cp /etc/mysql -pr /bak",
            "curl -u bob:$PW https://h",
            "curl -u \"bob:${PW}\" https://h",
            "mysql -p\"$PW\" db",
            "git clone https://bob:$TOKEN_VAR@h/r.git",
            "http://h:8080?x=a@b",
            "http://h:8080#a@b",
            "it's the user's data: é \\é",
        ] {
            let got = scrub_secrets(line, None);
            assert_eq!(got, line);
            assert_eq!(scrub_secrets(&got, None), line);
        }
    }

    #[test]
    fn a_long_line_of_quotes_is_scanned_without_trouble() {
        for text in [
            "'".repeat(100_001),
            "\"a ".repeat(50_000),
            "$(".repeat(50_000),
            "\\\"".repeat(50_000),
            "{\\\"a\\\":1,".repeat(50_000),
        ] {
            let started = std::time::Instant::now();
            assert_eq!(scrub_secrets(&text, None), text);
            // Linear work takes milliseconds even unoptimised; quadratic takes minutes.
            let took = started.elapsed();
            assert!(took.as_secs() < 10, "{took:?} for {} bytes", text.len());
        }
    }
}
