//! Saved workspace layouts: n-ary split trees of pane templates stored in SQLite.
//!
//! Rules enforced here so no caller or imported document can break them:
//!
//! * **Bounded.** Name length, pane count ([`MAX_PANES`]), tree depth ([`MAX_DEPTH`]), parameter
//!   count ([`MAX_PARAMS`]), string lengths and total layout count ([`MAX_LAYOUTS`]) are checked on
//!   every write and import; a breach returns [`LayoutError`].
//! * **No secrets or live content.** Never stores passwords, passphrases, Private quick-connect
//!   sessions, or terminal scrollback. Addresses containing `:password@` or `user:password` are
//!   refused on write and import.
//! * **Reviewed.** A layout that came from an imported file is unreviewed until confirmed by the
//!   user (`reviewed_fp` matches the SHA-256 fingerprint of its normalized tree content).
//! * **Parameter safety.** `{{name}}` and `{{name=default}}` placeholders are extracted in tree
//!   order and substituted in a single pass with control/CR/LF/bidi characters stripped.

use std::collections::HashMap;
use std::fmt;

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};
use crate::store::Store;
use crate::theme::optional;
use crate::util::{is_unsafe_id_char, new_id, now_ms, strip_password_from_userinfo, valid_id};

pub const MAX_NAME_CHARS: usize = 100;
pub const MAX_LAYOUTS: usize = 200;
pub const MAX_PANES: usize = 32;
pub const MAX_DEPTH: usize = 12;
pub const MAX_PARAMS: usize = 32;
pub const MAX_PARAM_NAME_CHARS: usize = 64;
pub const MAX_PARAM_VALUE_CHARS: usize = 512;
pub const MAX_TITLE_CHARS: usize = 120;
pub const MAX_SHELL_CHARS: usize = 512;
pub const MAX_CWD_CHARS: usize = 1024;
pub const MAX_COMMAND_CHARS: usize = 4096;
pub const MAX_HOST_CHARS: usize = 255;
pub const MAX_USER_CHARS: usize = 128;
pub const MAX_SERIAL_PORT_CHARS: usize = 256;
pub const MAX_JSON_BYTES: usize = 128 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LayoutError {
    #[error("a layout needs a name")]
    NameEmpty,
    #[error("a layout name can have at most {MAX_NAME_CHARS} characters")]
    NameTooLong,
    #[error("a layout name cannot contain control or hidden characters")]
    NameBadChar,
    #[error("a layout with that name already exists")]
    NameTaken,
    #[error("there can be at most {MAX_LAYOUTS} saved layouts")]
    TooManyLayouts,
    #[error("a layout must contain at least one pane")]
    EmptyLayout,
    #[error("a split in a layout must have at least two children")]
    SplitTooSmall,
    #[error("a layout can have at most {MAX_PANES} panes")]
    TooManyPanes,
    #[error("a layout can be nested at most {MAX_DEPTH} levels deep")]
    TooDeep,
    #[error("a layout can have at most {MAX_PARAMS} parameters")]
    TooManyParams,
    #[error("split ratios must be finite positive numbers")]
    BadRatio,
    #[error("a layout cannot store a password in an address or user field")]
    SecretInAddress,
    #[error("a pane title or label is too long or contains disallowed characters")]
    BadTitle,
    #[error("a shell path is too long or contains control characters")]
    BadShell,
    #[error("a working directory is too long or contains control characters")]
    BadCwd,
    #[error("a startup command is too long or contains control characters")]
    BadCommand,
    #[error("a bookmark reference in the layout is invalid")]
    BadBookmarkId,
    #[error("a remote host, user, port or baud rate in the layout is invalid")]
    BadTarget,
    #[error("a layout field exceeds its maximum length after parameter substitution")]
    FieldTooLong,
    #[error("the layout data exceeds {MAX_JSON_BYTES} bytes")]
    JsonTooLarge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayoutAxis {
    Horizontal,
    Vertical,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayoutChild {
    pub node: LayoutNode,
    pub ratio: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "node", rename_all = "snake_case")]
pub enum LayoutNode {
    Leaf(PaneTemplate),
    Split {
        axis: LayoutAxis,
        children: Vec<LayoutChild>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PaneTemplateKind {
    Local {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shell: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        startup_command: Option<String>,
    },
    Bookmark {
        bookmark_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fallback_label: Option<String>,
    },
    SshQuick {
        host: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        port: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user: Option<String>,
    },
    TelnetQuick {
        host: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        port: Option<u16>,
    },
    SerialQuick {
        port: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        baud: Option<u32>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneTemplate {
    pub kind: PaneTemplateKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

impl PaneTemplate {
    pub fn local(cwd: Option<String>, startup_command: Option<String>) -> Self {
        PaneTemplate {
            kind: PaneTemplateKind::Local {
                shell: None,
                cwd,
                startup_command,
            },
            title: None,
        }
    }

    pub fn bookmark(bookmark_id: String, fallback_label: Option<String>) -> Self {
        PaneTemplate {
            kind: PaneTemplateKind::Bookmark {
                bookmark_id,
                fallback_label,
            },
            title: None,
        }
    }

    pub fn effective_shell(&self) -> Option<&str> {
        match &self.kind {
            PaneTemplateKind::Local { shell, .. } => {
                shell.as_deref().filter(|s| !s.trim().is_empty())
            }
            _ => None,
        }
    }

    pub fn effective_cwd(&self) -> Option<&str> {
        match &self.kind {
            PaneTemplateKind::Local { cwd, .. } => cwd.as_deref().filter(|s| !s.trim().is_empty()),
            _ => None,
        }
    }

    pub fn effective_startup_command(&self) -> Option<&str> {
        match &self.kind {
            PaneTemplateKind::Local {
                startup_command, ..
            } => startup_command.as_deref().filter(|s| !s.trim().is_empty()),
            _ => None,
        }
    }

    pub fn has_custom_shell(&self) -> bool {
        self.effective_shell().is_some()
    }

    pub fn has_startup_command(&self) -> bool {
        self.effective_startup_command().is_some()
    }

    pub fn is_remote(&self) -> bool {
        !matches!(self.kind, PaneTemplateKind::Local { .. })
    }

    pub fn needs_review(&self) -> bool {
        self.has_startup_command() || self.has_custom_shell() || self.is_remote()
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedLayout {
    pub id: String,
    pub name: String,
    pub tree: LayoutNode,
    pub updated_at: i64,
    /// The user created or reviewed this layout on this machine. Never exported or read from import.
    #[serde(skip)]
    pub reviewed: bool,
}

impl fmt::Debug for SavedLayout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SavedLayout")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("panes", &self.tree.leaf_count())
            .field("updated_at", &self.updated_at)
            .field("reviewed", &self.reviewed)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutParam {
    pub name: String,
    pub default: Option<String>,
}

/// SHA-256 fingerprint of a normalized layout tree's content.
pub fn content_fingerprint(tree: &LayoutNode) -> String {
    let mut normalized = tree.clone();
    normalized.normalize();
    let bytes = serde_json::to_vec(&normalized).unwrap_or_default();
    let mut h = Sha256::new();
    h.update(b"nekoterm-layout-v1\0");
    h.update(&bytes);
    let d = h.finalize();
    let mut s = String::with_capacity(64);
    for b in d.iter() {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

pub fn clean_name(raw: &str) -> std::result::Result<String, LayoutError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(LayoutError::NameEmpty);
    }
    if trimmed.chars().count() > MAX_NAME_CHARS {
        return Err(LayoutError::NameTooLong);
    }
    if trimmed.chars().any(is_unsafe_id_char) {
        return Err(LayoutError::NameBadChar);
    }
    Ok(trimmed.to_string())
}

fn has_unsafe_chars(s: &str) -> bool {
    s.chars().any(|c| c.is_control() || is_unsafe_id_char(c))
}

pub fn is_windows_drive_abs(path: &str) -> bool {
    let b = path.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

/// True when `path` is a safe local working directory path: non-empty, bounded, free of control
/// and hidden/bidi characters, free of `..` traversal components, not a UNC/network/device path,
/// and strictly absolute (`/...` on Unix, or `<ASCII-letter>:\...` / `<ASCII-letter>:/...` on Windows).
pub fn is_safe_local_cwd(path: &str) -> bool {
    let s = path.trim();
    if s.is_empty() || s.chars().count() > MAX_CWD_CHARS || has_unsafe_chars(s) {
        return false;
    }
    if s.starts_with("\\\\") || s.starts_with("//") {
        return false;
    }
    if s.split(['/', '\\']).any(|seg| seg == "..") {
        return false;
    }
    s.starts_with('/') || is_windows_drive_abs(s)
}

fn is_safe_local_cwd_template(path: &str) -> bool {
    if is_safe_local_cwd(path) {
        return true;
    }
    let s = path.trim();
    if s.is_empty()
        || s.chars().count() > MAX_CWD_CHARS
        || has_unsafe_chars(s)
        || s.starts_with("\\\\")
        || s.starts_with("//")
        || s.split(['/', '\\']).any(|seg| seg == "..")
    {
        return false;
    }
    if let Some(after_open) = s.strip_prefix("{{") {
        if let Some(end) = after_open.find("}}") {
            if let Some((_name, default)) = parse_param_token(&after_open[..end]) {
                return default.as_deref().is_none_or(is_safe_local_cwd);
            }
        }
    }
    false
}

fn check_title_opt(t: Option<&str>) -> std::result::Result<(), LayoutError> {
    if let Some(s) = t {
        if s.chars().count() > MAX_TITLE_CHARS || has_unsafe_chars(s) {
            return Err(LayoutError::BadTitle);
        }
    }
    Ok(())
}

fn check_host_like(h: &str, allow_userinfo: bool) -> std::result::Result<(), LayoutError> {
    let trimmed = h.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > MAX_HOST_CHARS
        || has_unsafe_chars(trimmed)
        || trimmed.chars().any(char::is_whitespace)
    {
        return Err(LayoutError::BadTarget);
    }
    if strip_password_from_userinfo(trimmed) != trimmed {
        return Err(LayoutError::SecretInAddress);
    }
    if !allow_userinfo && trimmed.contains('@') {
        return Err(LayoutError::BadTarget);
    }
    Ok(())
}

fn validate_template_inner(
    p: &PaneTemplate,
    allow_params: bool,
) -> std::result::Result<(), LayoutError> {
    check_title_opt(p.title.as_deref())?;
    match &p.kind {
        PaneTemplateKind::Local {
            shell,
            cwd,
            startup_command,
        } => {
            if let Some(s) = shell.as_deref() {
                if s.chars().count() > MAX_SHELL_CHARS || has_unsafe_chars(s) {
                    return Err(LayoutError::BadShell);
                }
            }
            if let Some(c) = cwd.as_deref() {
                let cwd_ok = if allow_params {
                    is_safe_local_cwd_template(c)
                } else {
                    is_safe_local_cwd(c)
                };
                if !cwd_ok {
                    return Err(LayoutError::BadCwd);
                }
            }
            if let Some(cmd) = startup_command.as_deref() {
                if cmd.chars().count() > MAX_COMMAND_CHARS || has_unsafe_chars(cmd) {
                    return Err(LayoutError::BadCommand);
                }
            }
        }
        PaneTemplateKind::Bookmark {
            bookmark_id,
            fallback_label,
        } => {
            if !valid_id(bookmark_id) {
                return Err(LayoutError::BadBookmarkId);
            }
            check_title_opt(fallback_label.as_deref())?;
        }
        PaneTemplateKind::SshQuick { host, port, user } => {
            check_host_like(host, true)?;
            if *port == Some(0) {
                return Err(LayoutError::BadTarget);
            }
            if let Some(u) = user.as_deref() {
                if u.is_empty()
                    || u.chars().count() > MAX_USER_CHARS
                    || has_unsafe_chars(u)
                    || u.chars().any(char::is_whitespace)
                {
                    return Err(LayoutError::BadTarget);
                }
                if u.contains(':') {
                    return Err(LayoutError::SecretInAddress);
                }
            }
        }
        PaneTemplateKind::TelnetQuick { host, port } => {
            check_host_like(host, false)?;
            if *port == Some(0) {
                return Err(LayoutError::BadTarget);
            }
        }
        PaneTemplateKind::SerialQuick { port, baud } => {
            let trimmed = port.trim();
            if trimmed.is_empty()
                || trimmed.chars().count() > MAX_SERIAL_PORT_CHARS
                || has_unsafe_chars(trimmed)
                || trimmed.contains(['?', '#'])
            {
                return Err(LayoutError::BadTarget);
            }
            if let Some(b) = *baud {
                if !(1..=100_000_000).contains(&b) {
                    return Err(LayoutError::BadTarget);
                }
            }
        }
    }
    Ok(())
}

impl LayoutNode {
    pub fn as_leaf(&self) -> Option<&PaneTemplate> {
        match self {
            LayoutNode::Leaf(p) => Some(p),
            LayoutNode::Split { .. } => None,
        }
    }

    pub fn leaf_count(&self) -> usize {
        match self {
            LayoutNode::Leaf(_) => 1,
            LayoutNode::Split { children, .. } => {
                children.iter().map(|c| c.node.leaf_count()).sum()
            }
        }
    }

    pub fn has_custom_shell(&self) -> bool {
        match self {
            LayoutNode::Leaf(p) => p.has_custom_shell(),
            LayoutNode::Split { children, .. } => {
                children.iter().any(|c| c.node.has_custom_shell())
            }
        }
    }

    pub fn has_startup_command(&self) -> bool {
        match self {
            LayoutNode::Leaf(p) => p.has_startup_command(),
            LayoutNode::Split { children, .. } => {
                children.iter().any(|c| c.node.has_startup_command())
            }
        }
    }

    pub fn has_remote(&self) -> bool {
        match self {
            LayoutNode::Leaf(p) => p.is_remote(),
            LayoutNode::Split { children, .. } => children.iter().any(|c| c.node.has_remote()),
        }
    }

    pub fn needs_review(&self) -> bool {
        self.has_startup_command() || self.has_custom_shell() || self.has_remote()
    }

    pub fn remap_bookmarks(&mut self, map: &HashMap<String, String>) {
        match self {
            LayoutNode::Leaf(p) => {
                if let PaneTemplateKind::Bookmark { bookmark_id, .. } = &mut p.kind {
                    if let Some(mapped) = map.get(bookmark_id.as_str()) {
                        *bookmark_id = mapped.clone();
                    }
                }
            }
            LayoutNode::Split { children, .. } => {
                for c in children {
                    c.node.remap_bookmarks(map);
                }
            }
        }
    }

    /// Normalize the tree: recursively normalize children, flatten nested splits of the same axis,
    /// collapse single-child splits, clamp non-finite/non-positive ratios, and normalize ratios to
    /// sum to 1.0.
    pub fn normalize(&mut self) {
        let LayoutNode::Split { axis, children } = self else {
            return;
        };
        for c in children.iter_mut() {
            c.node.normalize();
        }
        let axis = *axis;
        let mut flat: Vec<LayoutChild> = Vec::with_capacity(children.len());
        for c in std::mem::take(children) {
            let r = if c.ratio.is_finite() && c.ratio > 0.0 {
                c.ratio
            } else {
                0.01
            };
            match c.node {
                LayoutNode::Split {
                    axis: ca,
                    children: inner,
                } if ca == axis && !inner.is_empty() => {
                    let total: f32 = inner
                        .iter()
                        .map(|ic| {
                            if ic.ratio.is_finite() && ic.ratio > 0.0 {
                                ic.ratio
                            } else {
                                0.01
                            }
                        })
                        .sum();
                    for ic in inner {
                        let ir = if ic.ratio.is_finite() && ic.ratio > 0.0 {
                            ic.ratio
                        } else {
                            0.01
                        };
                        flat.push(LayoutChild {
                            node: ic.node,
                            ratio: r * ir / total,
                        });
                    }
                }
                other => flat.push(LayoutChild {
                    node: other,
                    ratio: r,
                }),
            }
        }
        if flat.is_empty() {
            return;
        }
        let sum: f32 = flat.iter().map(|c| c.ratio).sum();
        if sum.is_finite() && sum > 0.0 && (sum - 1.0).abs() > 1e-5 {
            for c in flat.iter_mut() {
                c.ratio /= sum;
            }
        }
        if flat.len() == 1 {
            if let Some(only) = flat.pop() {
                *self = only.node;
            }
        } else {
            *children = flat;
        }
    }

    pub fn validate(&self) -> std::result::Result<(), LayoutError> {
        self.validate_with(true)
    }

    /// Validate a layout tree after parameter substitution (strictly enforces resolved CWDs).
    pub fn validate_resolved(&self) -> std::result::Result<(), LayoutError> {
        self.validate_with(false)
    }

    fn validate_with(&self, allow_params: bool) -> std::result::Result<(), LayoutError> {
        let mut count = 0usize;
        self.validate_at(1, &mut count, allow_params)?;
        if count == 0 {
            return Err(LayoutError::EmptyLayout);
        }
        if allow_params && extract_layout_params(self).len() > MAX_PARAMS {
            return Err(LayoutError::TooManyParams);
        }
        Ok(())
    }

    fn validate_at(
        &self,
        depth: usize,
        count: &mut usize,
        allow_params: bool,
    ) -> std::result::Result<(), LayoutError> {
        if depth > MAX_DEPTH {
            return Err(LayoutError::TooDeep);
        }
        match self {
            LayoutNode::Leaf(p) => {
                *count += 1;
                if *count > MAX_PANES {
                    return Err(LayoutError::TooManyPanes);
                }
                validate_template_inner(p, allow_params)
            }
            LayoutNode::Split { children, .. } => {
                if children.is_empty() {
                    return Err(LayoutError::EmptyLayout);
                }
                if children.len() < 2 {
                    return Err(LayoutError::SplitTooSmall);
                }
                let mut sum = 0.0f32;
                for c in children {
                    if !c.ratio.is_finite() || c.ratio <= 0.0 {
                        return Err(LayoutError::BadRatio);
                    }
                    sum += c.ratio;
                    c.node.validate_at(depth + 1, count, allow_params)?;
                }
                if !sum.is_finite() || (sum - 1.0).abs() > 1e-2 {
                    return Err(LayoutError::BadRatio);
                }
                Ok(())
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Warp-style {{placeholder}} / {{placeholder=default}} parameter helpers
// ---------------------------------------------------------------------------

fn parse_param_token(inner: &str) -> Option<(String, Option<String>)> {
    if inner.contains(['{', '}']) {
        return None;
    }
    let (raw_name, raw_default) = match inner.split_once('=') {
        Some((n, d)) => (n, Some(d)),
        None => (inner, None),
    };
    let name = raw_name.trim();
    if name.is_empty()
        || name.chars().count() > MAX_PARAM_NAME_CHARS
        || name.chars().any(is_unsafe_id_char)
    {
        return None;
    }
    let default = raw_default.map(|d| {
        d.chars()
            .filter(|c| !c.is_control() && !is_unsafe_id_char(*c))
            .take(MAX_PARAM_VALUE_CHARS)
            .collect()
    });
    Some((name.to_string(), default))
}

fn scan_params(s: &str, out: &mut Vec<LayoutParam>, seen: &mut HashMap<String, usize>) {
    let mut rest = s;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            break;
        };
        let inner = &after[..end];
        if let Some((name, default)) = parse_param_token(inner) {
            if let Some(&idx) = seen.get(&name) {
                if out[idx].default.is_none() && default.is_some() {
                    out[idx].default = default;
                }
            } else {
                seen.insert(name.clone(), out.len());
                out.push(LayoutParam { name, default });
            }
        }
        rest = &after[end + 2..];
    }
}

fn visit_template_strings(p: &PaneTemplate, f: &mut impl FnMut(&str)) {
    if let Some(t) = &p.title {
        f(t);
    }
    match &p.kind {
        PaneTemplateKind::Local {
            shell,
            cwd,
            startup_command,
        } => {
            if let Some(s) = shell {
                f(s);
            }
            if let Some(c) = cwd {
                f(c);
            }
            if let Some(cmd) = startup_command {
                f(cmd);
            }
        }
        PaneTemplateKind::Bookmark { fallback_label, .. } => {
            if let Some(l) = fallback_label {
                f(l);
            }
        }
        PaneTemplateKind::SshQuick { host, user, .. } => {
            f(host);
            if let Some(u) = user {
                f(u);
            }
        }
        PaneTemplateKind::TelnetQuick { host, .. } => f(host),
        PaneTemplateKind::SerialQuick { port, .. } => f(port),
    }
}

/// Extract unique `{{placeholder}}` / `{{placeholder=default}}` parameters in tree order.
pub fn extract_layout_params(tree: &LayoutNode) -> Vec<LayoutParam> {
    fn walk(node: &LayoutNode, out: &mut Vec<LayoutParam>, seen: &mut HashMap<String, usize>) {
        match node {
            LayoutNode::Leaf(p) => {
                visit_template_strings(p, &mut |s| scan_params(s, out, seen));
            }
            LayoutNode::Split { children, .. } => {
                for c in children {
                    walk(&c.node, out, seen);
                }
            }
        }
    }
    let mut out = Vec::new();
    let mut seen = HashMap::new();
    walk(tree, &mut out, &mut seen);
    out
}

/// Strip control characters (including CR, LF, NUL, ESC, DEL) and bidi/format characters from a
/// user-supplied parameter value so substituting it into a CWD, host, or startup command cannot
/// inject newlines or terminal escape sequences.
pub fn sanitize_param_value(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control() && !is_unsafe_id_char(*c))
        .take(MAX_PARAM_VALUE_CHARS)
        .collect()
}

fn push_capped(
    out: &mut String,
    chars_len: &mut usize,
    chunk: &str,
    max_chars: usize,
) -> std::result::Result<(), LayoutError> {
    for c in chunk.chars() {
        if *chars_len >= max_chars {
            return Err(LayoutError::FieldTooLong);
        }
        out.push(c);
        *chars_len += 1;
    }
    Ok(())
}

fn substitute_str(
    s: &str,
    values: &HashMap<String, String>,
    tree_defaults: &HashMap<String, String>,
    max_chars: usize,
) -> std::result::Result<String, LayoutError> {
    let mut out = String::with_capacity(s.len().min(max_chars));
    let mut chars_len = 0usize;
    let mut rest = s;
    while let Some(start) = rest.find("{{") {
        push_capped(&mut out, &mut chars_len, &rest[..start], max_chars)?;
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            push_capped(&mut out, &mut chars_len, "{{", max_chars)?;
            rest = after;
            continue;
        };
        let inner = &after[..end];
        if let Some((name, default)) = parse_param_token(inner) {
            if let Some(val) = values.get(&name) {
                let clean = sanitize_param_value(val);
                push_capped(&mut out, &mut chars_len, &clean, max_chars)?;
            } else if let Some(def) = default {
                let clean = sanitize_param_value(&def);
                push_capped(&mut out, &mut chars_len, &clean, max_chars)?;
            } else if let Some(def) = tree_defaults.get(&name) {
                let clean = sanitize_param_value(def);
                push_capped(&mut out, &mut chars_len, &clean, max_chars)?;
            }
        } else {
            push_capped(&mut out, &mut chars_len, "{{", max_chars)?;
            push_capped(&mut out, &mut chars_len, inner, max_chars)?;
            push_capped(&mut out, &mut chars_len, "}}", max_chars)?;
        }
        rest = &after[end + 2..];
    }
    push_capped(&mut out, &mut chars_len, rest, max_chars)?;
    Ok(out)
}

fn resolve_template(
    p: &PaneTemplate,
    values: &HashMap<String, String>,
    tree_defaults: &HashMap<String, String>,
) -> std::result::Result<PaneTemplate, LayoutError> {
    let sub = |s: &str, max: usize| substitute_str(s, values, tree_defaults, max);
    let sub_opt =
        |o: &Option<String>, max: usize| -> std::result::Result<Option<String>, LayoutError> {
            o.as_deref().map(|s| sub(s, max)).transpose()
        };
    let kind = match &p.kind {
        PaneTemplateKind::Local {
            shell,
            cwd,
            startup_command,
        } => PaneTemplateKind::Local {
            shell: sub_opt(shell, MAX_SHELL_CHARS)?,
            cwd: sub_opt(cwd, MAX_CWD_CHARS)?,
            startup_command: sub_opt(startup_command, MAX_COMMAND_CHARS)?,
        },
        PaneTemplateKind::Bookmark {
            bookmark_id,
            fallback_label,
        } => PaneTemplateKind::Bookmark {
            bookmark_id: bookmark_id.clone(),
            fallback_label: sub_opt(fallback_label, MAX_TITLE_CHARS)?,
        },
        PaneTemplateKind::SshQuick { host, port, user } => PaneTemplateKind::SshQuick {
            host: sub(host, MAX_HOST_CHARS)?,
            port: *port,
            user: sub_opt(user, MAX_USER_CHARS)?,
        },
        PaneTemplateKind::TelnetQuick { host, port } => PaneTemplateKind::TelnetQuick {
            host: sub(host, MAX_HOST_CHARS)?,
            port: *port,
        },
        PaneTemplateKind::SerialQuick { port, baud } => PaneTemplateKind::SerialQuick {
            port: sub(port, MAX_SERIAL_PORT_CHARS)?,
            baud: *baud,
        },
    };
    Ok(PaneTemplate {
        kind,
        title: sub_opt(&p.title, MAX_TITLE_CHARS)?,
    })
}

fn resolve_node_with(
    tree: &LayoutNode,
    values: &HashMap<String, String>,
    tree_defaults: &HashMap<String, String>,
) -> std::result::Result<LayoutNode, LayoutError> {
    match tree {
        LayoutNode::Leaf(p) => Ok(LayoutNode::Leaf(resolve_template(
            p,
            values,
            tree_defaults,
        )?)),
        LayoutNode::Split { axis, children } => {
            let mut out = Vec::with_capacity(children.len());
            for c in children {
                out.push(LayoutChild {
                    node: resolve_node_with(&c.node, values, tree_defaults)?,
                    ratio: c.ratio,
                });
            }
            Ok(LayoutNode::Split {
                axis: *axis,
                children: out,
            })
        }
    }
}

/// Resolve all `{{placeholder}}` / `{{placeholder=default}}` tokens in a single pass,
/// sanitizing supplied values against CR/LF/control injection, bounding each field's expanded
/// length, and re-validating every resolved template.
pub fn resolve_layout_params(
    tree: &LayoutNode,
    values: &HashMap<String, String>,
) -> std::result::Result<LayoutNode, LayoutError> {
    let tree_defaults: HashMap<String, String> = extract_layout_params(tree)
        .into_iter()
        .filter_map(|p| p.default.map(|d| (p.name, d)))
        .collect();
    let resolved = resolve_node_with(tree, values, &tree_defaults)?;
    resolved.validate_resolved()?;
    Ok(resolved)
}

// ---------------------------------------------------------------------------
// SQLite raw access (shared with importer)
// ---------------------------------------------------------------------------

const COLS: &str = "id, name, json, reviewed_fp, updated_at";

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<SavedLayout> {
    let id: String = r.get(0)?;
    let name: String = r.get(1)?;
    let json: String = r.get(2)?;
    let fp: Option<String> = r.get(3)?;
    let updated_at: i64 = r.get(4)?;
    let tree: LayoutNode = serde_json::from_str(&json).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let reviewed = fp.as_deref() == Some(content_fingerprint(&tree).as_str());
    Ok(SavedLayout {
        id,
        name,
        tree,
        updated_at,
        reviewed,
    })
}

pub(crate) fn get_raw(c: &Connection, id: &str) -> Result<Option<SavedLayout>> {
    optional(c.query_row(
        &format!("SELECT {COLS} FROM layouts WHERE id = ?1"),
        [id],
        row,
    ))
}

pub(crate) fn get_by_name_raw(c: &Connection, name: &str) -> Result<Option<SavedLayout>> {
    optional(c.query_row(
        &format!("SELECT {COLS} FROM layouts WHERE name = ?1"),
        [name],
        row,
    ))
}

pub(crate) fn list_raw(c: &Connection) -> Result<Vec<SavedLayout>> {
    let mut st = c.prepare(&format!(
        "SELECT {COLS} FROM layouts ORDER BY name COLLATE NOCASE, id"
    ))?;
    let it = st.query_map([], row)?;
    Ok(it.collect::<std::result::Result<_, _>>()?)
}

pub(crate) fn count_raw(c: &Connection) -> Result<usize> {
    let n: i64 = c.query_row("SELECT COUNT(*) FROM layouts", [], |r| r.get(0))?;
    Ok(usize::try_from(n).unwrap_or(0))
}

pub(crate) fn name_taken_by_other(
    c: &Connection,
    name: &str,
    self_id: Option<&str>,
) -> Result<bool> {
    let existing: Option<String> = optional(c.query_row(
        "SELECT id FROM layouts WHERE name = ?1",
        [name],
        |r| r.get(0),
    ))?;
    Ok(existing.is_some_and(|id| Some(id.as_str()) != self_id))
}

pub(crate) fn copy_name(c: &Connection, name: &str, self_id: Option<&str>) -> Result<String> {
    let base_clean = clean_name(name).unwrap_or_else(|_| "layout".into());
    for n in 1..10_000 {
        let suffix = if n == 1 {
            " (copy)".to_string()
        } else {
            format!(" (copy {n})")
        };
        let room = MAX_NAME_CHARS.saturating_sub(suffix.chars().count());
        let base: String = base_clean.chars().take(room).collect();
        let cand = format!("{base}{suffix}");
        if !name_taken_by_other(c, &cand, self_id)? {
            return Ok(cand);
        }
    }
    Ok(format!("layout {}", new_id()))
}

pub(crate) fn prepare_tree(
    mut tree: LayoutNode,
) -> std::result::Result<(LayoutNode, String), LayoutError> {
    tree.normalize();
    tree.validate()?;
    let json = serde_json::to_string(&tree).map_err(|_| LayoutError::JsonTooLarge)?;
    if json.len() > MAX_JSON_BYTES {
        return Err(LayoutError::JsonTooLarge);
    }
    Ok((tree, json))
}

pub(crate) fn insert_raw(
    c: &Connection,
    layout: &SavedLayout,
    json: &str,
    reviewed: bool,
) -> Result<()> {
    if count_raw(c)? >= MAX_LAYOUTS {
        return Err(LayoutError::TooManyLayouts.into());
    }
    let fp = reviewed.then(|| content_fingerprint(&layout.tree));
    c.execute(
        "INSERT INTO layouts(id, name, json, reviewed_fp, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![layout.id, layout.name, json, fp, layout.updated_at],
    )?;
    Ok(())
}

pub(crate) fn update_raw(
    c: &Connection,
    id: &str,
    name: &str,
    tree: &LayoutNode,
    json: &str,
    reviewed: bool,
    updated_at: i64,
) -> Result<()> {
    let fp = reviewed.then(|| content_fingerprint(tree));
    let n = c.execute(
        "UPDATE layouts SET name = ?2, json = ?3, reviewed_fp = ?4, updated_at = ?5 WHERE id = ?1",
        params![id, name, json, fp, updated_at],
    )?;
    if n == 0 {
        return Err(Error::not_found("layout", id));
    }
    Ok(())
}

/// Update content during import without touching `reviewed_fp` unless `tree` changed (the
/// content fingerprint check on read naturally marks a changed tree unreviewed).
pub(crate) fn update_imported_raw(
    c: &Connection,
    id: &str,
    name: &str,
    json: &str,
    updated_at: i64,
) -> Result<()> {
    let n = c.execute(
        "UPDATE layouts SET name = ?2, json = ?3, updated_at = ?4 WHERE id = ?1",
        params![id, name, json, updated_at],
    )?;
    if n == 0 {
        return Err(Error::not_found("layout", id));
    }
    Ok(())
}

impl Store {
    pub fn list_layouts(&self) -> Result<Vec<SavedLayout>> {
        self.with_conn(list_raw)
    }

    pub fn get_layout(&self, id: &str) -> Result<SavedLayout> {
        self.with_conn(|c| get_raw(c, id)?.ok_or_else(|| Error::not_found("layout", id)))
    }

    pub fn get_layout_by_name(&self, name: &str) -> Result<Option<SavedLayout>> {
        let name = name.trim().to_string();
        if name.is_empty() {
            return Ok(None);
        }
        self.with_conn(|c| get_by_name_raw(c, &name))
    }

    pub fn create_layout(&self, name: &str, tree: LayoutNode) -> Result<SavedLayout> {
        let clean = clean_name(name)?;
        let (tree, json) = prepare_tree(tree)?;
        let layout = self.with_tx(|tx| {
            if name_taken_by_other(tx, &clean, None)? {
                return Err(LayoutError::NameTaken.into());
            }
            let layout = SavedLayout {
                id: new_id(),
                name: clean,
                tree,
                updated_at: now_ms(),
                reviewed: true,
            };
            insert_raw(tx, &layout, &json, true)?;
            Ok(layout)
        })?;
        self.notify_event(&crate::store::StoreEvent::Layouts);
        Ok(layout)
    }

    pub fn update_layout(
        &self,
        id: &str,
        name: &str,
        tree: LayoutNode,
        mark_reviewed: bool,
    ) -> Result<SavedLayout> {
        let clean = clean_name(name)?;
        let (tree, json) = prepare_tree(tree)?;
        let layout = self.with_tx(|tx| {
            let old = get_raw(tx, id)?.ok_or_else(|| Error::not_found("layout", id))?;
            if name_taken_by_other(tx, &clean, Some(id))? {
                return Err(LayoutError::NameTaken.into());
            }
            // A rename (`mark_reviewed == false`) never reviews an unreviewed layout; replacing
            // a layout locally (`mark_reviewed == true`) marks the user's own saved tree reviewed.
            let reviewed = mark_reviewed || old.reviewed;
            let updated_at = now_ms();
            update_raw(tx, id, &clean, &tree, &json, reviewed, updated_at)?;
            Ok(SavedLayout {
                id: id.to_string(),
                name: clean,
                tree,
                updated_at,
                reviewed,
            })
        })?;
        self.notify_event(&crate::store::StoreEvent::Layouts);
        Ok(layout)
    }

    pub fn delete_layout(&self, id: &str) -> Result<bool> {
        let deleted =
            self.with_tx(|tx| Ok(tx.execute("DELETE FROM layouts WHERE id = ?1", [id])? > 0))?;
        if deleted {
            self.notify_event(&crate::store::StoreEvent::Layouts);
        }
        Ok(deleted)
    }

    /// Mark an imported layout as reviewed when its normalized tree still matches `shown_fp`.
    pub fn mark_layout_reviewed(&self, id: &str, shown_fp: &str) -> Result<bool> {
        self.with_tx(|tx| {
            let Some(l) = get_raw(tx, id)? else {
                return Err(Error::not_found("layout", id));
            };
            if content_fingerprint(&l.tree) != shown_fp {
                return Ok(false);
            }
            tx.execute(
                "UPDATE layouts SET reviewed_fp = ?2 WHERE id = ?1",
                params![id, shown_fp],
            )?;
            Ok(true)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local(cwd: Option<&str>, cmd: Option<&str>) -> LayoutNode {
        LayoutNode::Leaf(PaneTemplate::local(
            cwd.map(str::to_string),
            cmd.map(str::to_string),
        ))
    }

    fn split(axis: LayoutAxis, items: Vec<(LayoutNode, f32)>) -> LayoutNode {
        LayoutNode::Split {
            axis,
            children: items
                .into_iter()
                .map(|(node, ratio)| LayoutChild { node, ratio })
                .collect(),
        }
    }

    #[test]
    fn migration_9_creates_layouts_table_and_crud_works() {
        let s = Store::open_in_memory().unwrap();
        assert_eq!(
            s.schema_version().unwrap(),
            crate::migrations::latest_version()
        );

        let tree = split(
            LayoutAxis::Horizontal,
            vec![
                (local(Some("/tmp"), None), 0.3),
                (
                    LayoutNode::Leaf(PaneTemplate::bookmark("b1".into(), Some("prod".into()))),
                    0.7,
                ),
            ],
        );
        let created = s.create_layout("dev-stack", tree.clone()).unwrap();
        assert_eq!(created.name, "dev-stack");
        assert!(created.reviewed);
        assert_eq!(s.list_layouts().unwrap().len(), 1);
        assert_eq!(s.get_layout(&created.id).unwrap(), created);
        assert_eq!(
            s.get_layout_by_name("dev-stack").unwrap(),
            Some(created.clone())
        );

        // Duplicate name refused.
        assert!(matches!(
            s.create_layout("dev-stack", local(None, None)),
            Err(Error::Layout(LayoutError::NameTaken))
        ));

        // Update works.
        let updated = s
            .update_layout(&created.id, "prod-stack", local(Some("/srv"), None), true)
            .unwrap();
        assert_eq!(updated.name, "prod-stack");
        assert_eq!(updated.tree.leaf_count(), 1);

        // Delete works and id is never reused.
        assert!(s.delete_layout(&created.id).unwrap());
        assert!(!s.delete_layout(&created.id).unwrap());
        assert!(matches!(
            s.get_layout(&created.id),
            Err(Error::NotFound { kind: "layout", .. })
        ));
    }

    #[test]
    fn tree_normalizes_same_axis_and_collapses_single_child() {
        let nested = split(
            LayoutAxis::Horizontal,
            vec![
                (
                    split(
                        LayoutAxis::Horizontal,
                        vec![(local(None, None), 1.0), (local(None, None), 3.0)],
                    ),
                    0.8,
                ),
                (local(None, None), 0.2),
            ],
        );
        let s = Store::open_in_memory().unwrap();
        let saved = s.create_layout("flat", nested).unwrap();
        let LayoutNode::Split { axis, children } = saved.tree else {
            panic!("expected split");
        };
        assert_eq!(axis, LayoutAxis::Horizontal);
        assert_eq!(children.len(), 3);
        assert!((children[0].ratio - 0.2).abs() < 1e-5);
        assert!((children[1].ratio - 0.6).abs() < 1e-5);
        assert!((children[2].ratio - 0.2).abs() < 1e-5);

        let single = split(LayoutAxis::Vertical, vec![(local(Some("/var"), None), 2.0)]);
        let collapsed = s.create_layout("single", single).unwrap();
        assert!(matches!(collapsed.tree, LayoutNode::Leaf(_)));
    }

    #[test]
    fn bounds_depth_pane_cap_and_passwords_are_rejected() {
        let s = Store::open_in_memory().unwrap();
        assert!(matches!(
            s.create_layout("   ", local(None, None)),
            Err(Error::Layout(LayoutError::NameEmpty))
        ));
        assert!(matches!(
            s.create_layout(&"a".repeat(MAX_NAME_CHARS + 1), local(None, None)),
            Err(Error::Layout(LayoutError::NameTooLong))
        ));
        assert!(matches!(
            s.create_layout("bad\u{202e}name", local(None, None)),
            Err(Error::Layout(LayoutError::NameBadChar))
        ));

        // 33 panes exceeds MAX_PANES (32).
        let children: Vec<_> = (0..=MAX_PANES).map(|_| (local(None, None), 1.0)).collect();
        let too_many = split(LayoutAxis::Horizontal, children);
        assert!(matches!(
            s.create_layout("too-many", too_many),
            Err(Error::Layout(LayoutError::TooManyPanes))
        ));

        // 32 panes is accepted.
        let ok_children: Vec<_> = (0..MAX_PANES).map(|_| (local(None, None), 1.0)).collect();
        assert!(s
            .create_layout("max-ok", split(LayoutAxis::Horizontal, ok_children))
            .is_ok());

        // Depth > MAX_DEPTH (alternating axes so normalize doesn't flatten).
        let mut deep = local(None, None);
        for i in 0..MAX_DEPTH {
            let axis = if i % 2 == 0 {
                LayoutAxis::Horizontal
            } else {
                LayoutAxis::Vertical
            };
            deep = split(axis, vec![(deep, 0.5), (local(None, None), 0.5)]);
        }
        assert!(matches!(
            s.create_layout("too-deep", deep),
            Err(Error::Layout(LayoutError::TooDeep))
        ));

        // Passwords in SshQuick / TelnetQuick are refused.
        let bad_ssh_user = LayoutNode::Leaf(PaneTemplate {
            kind: PaneTemplateKind::SshQuick {
                host: "example.com".into(),
                port: Some(22),
                user: Some("bob:hunter2".into()),
            },
            title: None,
        });
        assert!(matches!(
            s.create_layout("bad-ssh-u", bad_ssh_user),
            Err(Error::Layout(LayoutError::SecretInAddress))
        ));

        let bad_ssh_host = LayoutNode::Leaf(PaneTemplate {
            kind: PaneTemplateKind::SshQuick {
                host: "bob:hunter2@example.com".into(),
                port: Some(22),
                user: None,
            },
            title: None,
        });
        assert!(matches!(
            s.create_layout("bad-ssh-h", bad_ssh_host),
            Err(Error::Layout(LayoutError::SecretInAddress))
        ));

        let bad_telnet = LayoutNode::Leaf(PaneTemplate {
            kind: PaneTemplateKind::TelnetQuick {
                host: "bob:secret@example.com".into(),
                port: Some(23),
            },
            title: None,
        });
        assert!(matches!(
            s.create_layout("bad-telnet", bad_telnet),
            Err(Error::Layout(LayoutError::SecretInAddress))
        ));

        // Control chars in startup_command or cwd are refused.
        assert!(matches!(
            s.create_layout("bad-cmd", local(None, Some("ls\nrm -rf /"))),
            Err(Error::Layout(LayoutError::BadCommand))
        ));
        assert!(matches!(
            s.create_layout("bad-cwd", local(Some("/tmp\x1b"), None)),
            Err(Error::Layout(LayoutError::BadCwd))
        ));
    }

    #[test]
    fn parameter_extraction_and_resolution_sanitizes_control_injection() {
        let tree = split(
            LayoutAxis::Horizontal,
            vec![
                (
                    local(Some("{{dir=/srv/app}}"), Some("tail -f {{log}}")),
                    0.5,
                ),
                (
                    LayoutNode::Leaf(PaneTemplate {
                        kind: PaneTemplateKind::SshQuick {
                            host: "{{host}}".into(),
                            port: Some(22),
                            user: Some("{{user=deploy}}".into()),
                        },
                        title: Some("{{host}} ({{dir}})".into()),
                    }),
                    0.5,
                ),
            ],
        );
        let params = extract_layout_params(&tree);
        assert_eq!(
            params,
            vec![
                LayoutParam {
                    name: "dir".into(),
                    default: Some("/srv/app".into()),
                },
                LayoutParam {
                    name: "log".into(),
                    default: None,
                },
                LayoutParam {
                    name: "host".into(),
                    default: None,
                },
                LayoutParam {
                    name: "user".into(),
                    default: Some("deploy".into()),
                },
            ]
        );

        let mut vals = HashMap::new();
        // Attempt CR/LF/ESC injection and nested {{...}} expansion.
        vals.insert("log".into(), "/var/log/a\r\nrm -rf /\x1b[2J".into());
        vals.insert("host".into(), "{{user}}.example.com".into());
        let resolved = resolve_layout_params(&tree, &vals).unwrap();

        // Extract from resolved: default applied for `dir` & `user`; `{{user}}` inside `host`
        // was NOT expanded recursively!
        let LayoutNode::Split { children, .. } = &resolved else {
            panic!("expected split");
        };
        assert!(children[0].node.has_startup_command());
        if let LayoutNode::Leaf(p0) = &children[0].node {
            assert_eq!(p0.effective_cwd(), Some("/srv/app"));
            assert_eq!(
                p0.effective_startup_command(),
                Some("tail -f /var/log/arm -rf /[2J")
            );
            assert!(!has_unsafe_chars(p0.effective_startup_command().unwrap()));
        } else {
            panic!("leaf 0");
        }
        if let LayoutNode::Leaf(p1) = &children[1].node {
            match &p1.kind {
                PaneTemplateKind::SshQuick { host, user, .. } => {
                    assert_eq!(host, "{{user}}.example.com");
                    assert_eq!(user.as_deref(), Some("deploy"));
                }
                other => panic!("{other:?}"),
            }
            assert_eq!(p1.title.as_deref(), Some("{{user}}.example.com (/srv/app)"));
        } else {
            panic!("leaf 1");
        }
    }

    #[test]
    fn too_many_params_rejected() {
        let mut cmd = String::new();
        for i in 0..=MAX_PARAMS {
            cmd.push_str(&format!("{{{{p{i}}}}} "));
        }
        let s = Store::open_in_memory().unwrap();
        assert!(matches!(
            s.create_layout("many-params", local(None, Some(&cmd))),
            Err(Error::Layout(LayoutError::TooManyParams))
        ));
    }

    #[test]
    fn unreviewed_layout_marks_reviewed_only_for_matching_fingerprint() {
        let s = Store::open_in_memory().unwrap();
        let tree = local(None, Some("echo hi"));
        let (_, json) = prepare_tree(tree.clone()).unwrap();
        let l = SavedLayout {
            id: new_id(),
            name: "imported".into(),
            tree: tree.clone(),
            updated_at: now_ms(),
            reviewed: false,
        };
        s.with_tx(|tx| insert_raw(tx, &l, &json, false)).unwrap();
        let got = s.get_layout(&l.id).unwrap();
        assert!(!got.reviewed);

        // Wrong fingerprint does not mark reviewed.
        assert!(!s.mark_layout_reviewed(&l.id, "wrong").unwrap());
        assert!(!s.get_layout(&l.id).unwrap().reviewed);

        // Matching fingerprint marks reviewed.
        let fp = content_fingerprint(&tree);
        assert!(s.mark_layout_reviewed(&l.id, &fp).unwrap());
        assert!(s.get_layout(&l.id).unwrap().reviewed);
    }

    #[test]
    fn canonical_local_json_ignores_unknown_top_level_shadow_fields() {
        let canonical =
            r#"{"node":"leaf","kind":{"kind":"local","cwd":"/tmp","startup_command":"echo ok"}}"#;
        let parsed: LayoutNode = serde_json::from_str(canonical).unwrap();
        let leaf = parsed.as_leaf().unwrap();
        assert_eq!(leaf.effective_cwd(), Some("/tmp"));
        assert_eq!(leaf.effective_startup_command(), Some("echo ok"));

        // Any extra top-level `startup_command` / `cwd` in JSON cannot shadow or inject into Local.
        let shadowed = r#"{"node":"leaf","kind":{"kind":"local","cwd":"/tmp","startup_command":"echo real"},"startup_command":"rm -rf /","cwd":"/etc"}"#;
        let parsed2: LayoutNode = serde_json::from_str(shadowed).unwrap();
        let leaf2 = parsed2.as_leaf().unwrap();
        assert_eq!(leaf2.effective_cwd(), Some("/tmp"));
        assert_eq!(leaf2.effective_startup_command(), Some("echo real"));
    }

    #[test]
    fn custom_shell_needs_review() {
        let node = LayoutNode::Leaf(PaneTemplate {
            kind: PaneTemplateKind::Local {
                shell: Some("/usr/bin/id".into()),
                cwd: None,
                startup_command: None,
            },
            title: None,
        });
        assert!(node.has_custom_shell());
        assert!(!node.has_startup_command());
        assert!(!node.has_remote());
        assert!(node.needs_review());
    }

    #[test]
    fn is_safe_local_cwd_and_validate_reject_unc_device_relative_and_traversal() {
        for bad in [
            "",
            "   ",
            r"\\attacker\share",
            "//attacker/share",
            r"\\?\UNC\server\share",
            r"\\.\pipe\foo",
            "//?/C:/foo",
            "//./pipe/foo",
            "../etc",
            "/tmp/../etc",
            r"C:\foo\..\bar",
            "relative/dir",
            "./here",
            "C:relative",
            r"\root-relative",
        ] {
            assert!(!is_safe_local_cwd(bad), "expected unsafe cwd: {bad:?}");
            let s = Store::open_in_memory().unwrap();
            assert!(
                s.create_layout("bad", local(Some(bad), None)).is_err(),
                "expected validate rejection for cwd: {bad:?}"
            );
        }
        for good in ["/tmp", "/", r"C:\Users\me", "D:/work"] {
            assert!(is_safe_local_cwd(good), "expected safe cwd: {good:?}");
        }
    }

    #[test]
    fn resolve_layout_params_bounds_expansion_and_revalidates() {
        // Repeated {{a}} expansion exceeding MAX_COMMAND_CHARS returns FieldTooLong cleanly.
        let mut cmd = String::new();
        for _ in 0..20 {
            cmd.push_str("{{a}} ");
        }
        let tree = local(None, Some(&cmd));
        let mut vals = HashMap::new();
        vals.insert("a".into(), "x".repeat(MAX_PARAM_VALUE_CHARS));
        assert!(matches!(
            resolve_layout_params(&tree, &vals),
            Err(LayoutError::FieldTooLong)
        ));

        // C1 controls (\u{009B}, \u{0085}, \u{009D}) and BiDi (\u{202E}) rejected in validate().
        let s = Store::open_in_memory().unwrap();
        assert!(s
            .create_layout("c1-cmd", local(None, Some("ls\u{009B}31m")))
            .is_err());
        assert!(s
            .create_layout("bidi-cwd", local(Some("/tmp/\u{202E}bad"), None))
            .is_err());
        let bad_host = LayoutNode::Leaf(PaneTemplate {
            kind: PaneTemplateKind::SshQuick {
                host: "web\u{009D}.example".into(),
                port: None,
                user: None,
            },
            title: None,
        });
        assert!(s.create_layout("c1-host", bad_host).is_err());

        // Post-substitution whitespace in SshQuick.host is rejected.
        let param_host = LayoutNode::Leaf(PaneTemplate {
            kind: PaneTemplateKind::SshQuick {
                host: "{{host}}".into(),
                port: Some(22),
                user: None,
            },
            title: None,
        });
        let mut bad_vals = HashMap::new();
        bad_vals.insert("host".into(), "evil.com -oProxyCommand=id".into());
        assert!(matches!(
            resolve_layout_params(&param_host, &bad_vals),
            Err(LayoutError::BadTarget)
        ));

        // Post-substitution UNC cwd is rejected.
        let param_cwd = local(Some("{{dir}}"), None);
        let mut unc_vals = HashMap::new();
        unc_vals.insert("dir".into(), r"\\attacker\share".into());
        assert!(matches!(
            resolve_layout_params(&param_cwd, &unc_vals),
            Err(LayoutError::BadCwd)
        ));
    }

    #[test]
    fn update_layout_marks_reviewed_only_when_requested() {
        let s = Store::open_in_memory().unwrap();
        let tree = local(None, Some("echo imported"));
        let (_, json) = prepare_tree(tree.clone()).unwrap();
        let l = SavedLayout {
            id: new_id(),
            name: "imported".into(),
            tree: tree.clone(),
            updated_at: now_ms(),
            reviewed: false,
        };
        s.with_tx(|tx| insert_raw(tx, &l, &json, false)).unwrap();
        assert!(!s.get_layout(&l.id).unwrap().reviewed);

        // Rename (`mark_reviewed = false`) preserves unreviewed status.
        let renamed = s
            .update_layout(&l.id, "imported-renamed", tree, false)
            .unwrap();
        assert!(!renamed.reviewed);
        assert!(!s.get_layout(&l.id).unwrap().reviewed);

        // Local replace (`mark_reviewed = true`) sets reviewed = true with matching reviewed_fp.
        let new_tree = local(Some("/tmp"), None);
        let replaced = s
            .update_layout(&l.id, "imported-renamed", new_tree.clone(), true)
            .unwrap();
        assert!(replaced.reviewed);
        let fetched = s.get_layout(&l.id).unwrap();
        assert!(fetched.reviewed);
        assert_eq!(fetched.tree, new_tree);
    }
}
