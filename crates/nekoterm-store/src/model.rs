//! Bookmark data model. Plain serde types; no behaviour besides small helpers.
//!
//! Forward compatibility: the persisted structs carry a flattened `extra` map,
//! and [`Session`] has an `Unknown` variant that keeps the raw JSON of session
//! types this build does not know (it is listed, never connected, and written
//! back byte for byte). Fields written by a newer version therefore survive a
//! load/save cycle unchanged.
//!
//! Secrets (passwords, passphrases, proxy passwords) are deliberately absent;
//! see [`crate::secrets::SecretKey`] for where they live.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub use crate::stream_model::*;
use crate::util::{is_false, new_id, now_ms};

pub type Extra = Map<String, Value>;

fn t() -> bool {
    true
}
fn is_true(b: &bool) -> bool {
    *b
}
fn default_ssh_port() -> u16 {
    22
}
fn default_rdp_port() -> u16 {
    3389
}
fn default_vnc_port() -> u16 {
    5900
}
fn default_rdp_width() -> u16 {
    1280
}
fn default_rdp_height() -> u16 {
    720
}
fn default_term() -> String {
    "xterm-256color".into()
}
/// The one default order for every SSH host (a bookmark, an inline jump host,
/// the editor's blank form).
pub fn default_auth_order() -> Vec<AuthMethod> {
    vec![
        AuthMethod::PublicKey,
        AuthMethod::Password,
        AuthMethod::KeyboardInteractive,
    ]
}

// ---------------------------------------------------------------------------
// Common
// ---------------------------------------------------------------------------

/// The session types this build can open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionKind {
    Local,
    Ssh,
    Telnet,
    Serial,
    Rdp,
    Vnc,
}

/// The one table of session tags (`"type"` in JSON, `kind` in SQL).
const KINDS: &[(SessionKind, &str)] = &[
    (SessionKind::Local, "local"),
    (SessionKind::Ssh, "ssh"),
    (SessionKind::Telnet, "telnet"),
    (SessionKind::Serial, "serial"),
    (SessionKind::Rdp, "rdp"),
    (SessionKind::Vnc, "vnc"),
];

impl SessionKind {
    pub fn as_str(self) -> &'static str {
        KINDS
            .iter()
            .find(|(k, _)| *k == self)
            .map_or("unknown", |(_, s)| s)
    }
    pub fn parse(s: &str) -> Option<SessionKind> {
        KINDS.iter().find(|(_, tag)| *tag == s).map(|(k, _)| *k)
    }
    pub fn default_port(self) -> Option<u16> {
        match self {
            SessionKind::Ssh => Some(22),
            SessionKind::Telnet => Some(23),
            SessionKind::Rdp => Some(3389),
            SessionKind::Vnc => Some(5900),
            SessionKind::Local | SessionKind::Serial => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthMethod {
    PublicKey,
    Password,
    KeyboardInteractive,
}

/// Outbound proxy for the first TCP connection of a chain (the first jump host, or the
/// target when there is none). The password of a SOCKS5 / HTTP proxy is the secret
/// `proxy.password`. One value, so "a proxy and a ProxyCommand at once" cannot exist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Proxy {
    Socks5 {
        host: String,
        port: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        username: Option<String>,
    },
    Http {
        host: String,
        port: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        username: Option<String>,
    },
    /// `sh -c <command>`, SSH spoken over its stdin/stdout (`%h %p %r` are expanded at connect time).
    Command { command: String },
}

impl Proxy {
    /// `(host, port, username)` of a network proxy; `None` for a command.
    pub fn endpoint(&self) -> Option<(&str, u16, Option<&str>)> {
        match self {
            Proxy::Socks5 {
                host,
                port,
                username,
            }
            | Proxy::Http {
                host,
                port,
                username,
            } => Some((host.as_str(), *port, username.as_deref())),
            Proxy::Command { .. } => None,
        }
    }
}

/// A port forward started when the connection comes up, in `ssh -L/-R/-D` terms.
/// `bind_host: None` is loopback only; anything else is an explicit choice (`Some("")` is invalid:
/// a blank form field must never expose a port).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PortForward {
    /// `ssh -L`: listen here, connect from the server side.
    Local {
        #[serde(default)]
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bind_host: Option<String>,
        bind_port: u16,
        #[serde(default)]
        dest_host: String,
        #[serde(default)]
        dest_port: u16,
    },
    /// `ssh -R`: the server listens, we connect from here.
    Remote {
        #[serde(default)]
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bind_host: Option<String>,
        bind_port: u16,
        #[serde(default)]
        dest_host: String,
        #[serde(default)]
        dest_port: u16,
    },
    /// `ssh -D`: a local SOCKS5 proxy whose connections leave from the server.
    Dynamic {
        #[serde(default)]
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bind_host: Option<String>,
        bind_port: u16,
    },
}

impl PortForward {
    pub fn name(&self) -> &str {
        match self {
            PortForward::Local { name, .. }
            | PortForward::Remote { name, .. }
            | PortForward::Dynamic { name, .. } => name,
        }
    }
    pub fn bind_host(&self) -> Option<&str> {
        match self {
            PortForward::Local { bind_host, .. }
            | PortForward::Remote { bind_host, .. }
            | PortForward::Dynamic { bind_host, .. } => bind_host.as_deref(),
        }
    }
    pub fn bind_port(&self) -> u16 {
        match self {
            PortForward::Local { bind_port, .. }
            | PortForward::Remote { bind_port, .. }
            | PortForward::Dynamic { bind_port, .. } => *bind_port,
        }
    }
    /// What is wrong with this forward, in words; `None` when it can be started.
    pub fn problem(&self) -> Option<&'static str> {
        if self.bind_host().is_some_and(|h| h.trim().is_empty()) {
            return Some(
                "a forward's listen address must be left out (loopback) or name an address",
            );
        }
        match self {
            PortForward::Local {
                dest_host,
                dest_port,
                ..
            }
            | PortForward::Remote {
                dest_host,
                dest_port,
                ..
            } if dest_host.trim().is_empty() || *dest_port == 0 => {
                Some("a local or remote forward needs a destination host and port")
            }
            _ => None,
        }
    }
}

/// A host to hop through, defined in place. Its secrets are stored under
/// `hop.<id>.password` / `hop.<id>.passphrase`, so `id` must stay with the host:
/// it is generated on creation, preserved on update and export/import, and
/// unique within the bookmark (reordering or removing other hops never moves a
/// credential to a different host). Documents without an id get a fresh one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InlineHost {
    #[serde(default = "new_id")]
    pub id: String,
    pub host: String,
    #[serde(default = "default_ssh_port")]
    pub port: u16,
    #[serde(default)]
    pub username: String,
    #[serde(default = "default_auth_order")]
    pub auth_order: Vec<AuthMethod>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_path: Option<String>,
    #[serde(default = "t")]
    pub use_agent: bool,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum JumpHost {
    /// Reuse another saved SSH bookmark.
    Bookmark {
        bookmark_id: String,
    },
    Inline(InlineHost),
}

// ---------------------------------------------------------------------------
// Session types
// ---------------------------------------------------------------------------

/// X11 forwarding for an SSH bookmark. Stored only when on (an old database, or a bookmark that
/// never set it, reads as `Off`), so it is part of the session JSON that the bookmark's
/// fingerprint covers: changing it makes a changed bookmark ask again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum X11Mode {
    /// Programs on the remote host cannot open windows here.
    #[default]
    Off,
    /// `ssh -X`: windows can open here, with the X server's security extension limiting what
    /// the remote program may do to the other windows. The default when forwarding is switched on.
    Restricted,
    /// `ssh -Y`: the remote host gets the full power of the local X session. Asks before its
    /// first use for each host.
    Trusted,
}

impl X11Mode {
    pub fn is_off(&self) -> bool {
        *self == X11Mode::Off
    }
}

/// How the terminal of an SSH bookmark is carried once the host is logged in to. Stored only when not plain SSH, so
/// an older build keeps the field (in `extra`) and connects with SSH.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SshTransport {
    #[default]
    Ssh,
    /// A `mosh-server` on the host, over UDP.
    Mosh,
    /// Eternal Terminal, over its own TCP connection.
    EternalTerminal,
    /// Written by a newer version; kept as it was, never connected.
    Unknown(String),
}

impl SshTransport {
    pub fn is_ssh(&self) -> bool {
        *self == SshTransport::Ssh
    }

    /// The text in the bookmark.
    pub fn tag(&self) -> &str {
        match self {
            SshTransport::Ssh => "ssh",
            SshTransport::Mosh => "mosh",
            SshTransport::EternalTerminal => "et",
            SshTransport::Unknown(t) => t,
        }
    }
}

impl From<String> for SshTransport {
    fn from(t: String) -> Self {
        match t.as_str() {
            "ssh" => SshTransport::Ssh,
            "mosh" => SshTransport::Mosh,
            "et" => SshTransport::EternalTerminal,
            _ => SshTransport::Unknown(t),
        }
    }
}

impl Serialize for SshTransport {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.tag())
    }
}

impl<'de> Deserialize<'de> for SshTransport {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d).map(SshTransport::from)
    }
}

/// The UDP ports `mosh-server` picks from when a bookmark names none.
pub const DEFAULT_MOSH_PORTS: (u16, u16) = (60000, 61000);
/// `etserver`'s port when a bookmark names none.
pub const DEFAULT_ET_PORT: u16 = 2022;

/// Settings of [`SshTransport::Mosh`] and [`SshTransport::EternalTerminal`].
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct TransportOptions {
    /// Mosh: the ports the server may listen on (`None`: [`DEFAULT_MOSH_PORTS`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub udp_ports: Option<(u16, u16)>,
    /// Eternal Terminal: the server's port (`None`: [`DEFAULT_ET_PORT`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub et_port: Option<u16>,
    /// The `mosh-server` or `etterminal` to run, when it is not on the host's usual path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_path: Option<String>,
    /// Where the session connects to, when not the host SSH connects to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_address: Option<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl TransportOptions {
    pub fn is_default(&self) -> bool {
        *self == TransportOptions::default()
    }

    /// The reason these settings cannot be saved, if there is one.
    pub fn problem(&self) -> Option<&'static str> {
        if let Some((low, high)) = self.udp_ports {
            if low == 0 || high < low {
                return Some("UDP ports are 1 to 65535, the first not above the last");
            }
        }
        if self.et_port == Some(0) {
            return Some("the Eternal Terminal port is 1 to 65535");
        }
        let text = |v: &Option<String>| v.as_deref().is_some_and(crate::util::has_control_chars);
        if text(&self.server_path) {
            return Some("the server program must not contain control characters");
        }
        if text(&self.session_address) {
            return Some("the session address must not contain control characters");
        }
        // It follows `env` on the command line, which would read these as its own words.
        if self
            .server_path
            .as_deref()
            .is_some_and(|p| p.starts_with('-') || p.contains('='))
        {
            return Some("the server program cannot start with '-' or contain '='");
        }
        None
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SshSession {
    pub host: String,
    #[serde(default = "default_ssh_port")]
    pub port: u16,
    #[serde(default)]
    pub username: String,
    /// Methods to try, in order.
    #[serde(default = "default_auth_order")]
    pub auth_order: Vec<AuthMethod>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certificate_path: Option<String>,
    /// Offer keys from the SSH agent.
    #[serde(default = "t")]
    pub use_agent: bool,
    /// Agent socket / pipe override (`None` = `$SSH_AUTH_SOCK`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_path: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jump_chain: Vec<JumpHost>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<Proxy>,
    /// Seconds between keepalives; `None` = global default, `Some(0)` = off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keepalive_interval_secs: Option<u32>,
    /// Unanswered keepalives before the connection is dropped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keepalive_max: Option<u32>,
    /// Allow old key-exchange / cipher / host-key algorithms (ssh-rsa, 3des, ...).
    #[serde(default, skip_serializing_if = "is_false")]
    pub legacy_algorithms: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_directory: Option<String>,
    /// Typed into the shell after login (one line, no control characters).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_input: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default = "default_term")]
    pub term: String,
    /// Started when the connection comes up.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forwards: Vec<PortForward>,
    /// X11 forwarding (`Off` when absent).
    #[serde(default, skip_serializing_if = "X11Mode::is_off")]
    pub x11: X11Mode,
    /// Forward the local SSH agent to the remote host (`false` when absent).
    #[serde(default, skip_serializing_if = "is_false")]
    pub agent_forwarding: bool,
    /// What carries the terminal after the login (plain SSH when absent).
    #[serde(default, skip_serializing_if = "SshTransport::is_ssh")]
    pub transport: SshTransport,
    #[serde(default, skip_serializing_if = "TransportOptions::is_default")]
    pub transport_options: TransportOptions,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for SshSession {
    fn default() -> Self {
        SshSession {
            host: String::new(),
            port: 22,
            username: String::new(),
            auth_order: default_auth_order(),
            key_path: None,
            certificate_path: None,
            use_agent: true,
            agent_path: None,
            jump_chain: Vec::new(),
            proxy: None,
            keepalive_interval_secs: None,
            keepalive_max: None,
            legacy_algorithms: false,
            start_directory: None,
            startup_input: None,
            env: BTreeMap::new(),
            term: default_term(),
            forwards: Vec::new(),
            x11: X11Mode::Off,
            agent_forwarding: false,
            transport: SshTransport::Ssh,
            transport_options: TransportOptions::default(),
            extra: Extra::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct LocalSession {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_directory: Option<String>,
    /// Typed into the shell after it starts (one line, no control characters).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_input: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// RDP security protocol negotiation mode stored on an [`RdpSession`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RdpSecurityMode {
    /// Negotiate CredSSP/NLA or TLS automatically (never plaintext RDP).
    #[default]
    Auto,
    /// Require CredSSP/NLA (`PROTOCOL_HYBRID`).
    NlaOnly,
    /// Offer TLS-only (`PROTOCOL_SSL`) for non-NLA hosts.
    TlsOnly,
}

impl RdpSecurityMode {
    fn is_default(&self) -> bool {
        *self == Self::Auto
    }
}

/// RDP clipboard redirection (`CLIPRDR`) mode stored on an [`RdpSession`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RdpClipboardMode {
    /// Do not open the `cliprdr` virtual channel.
    #[default]
    Off,
    /// Open `cliprdr`, buffer incoming remote text, and transfer only on explicit user action.
    Manual,
    /// Open `cliprdr` and sync clipboard text automatically on focus/paste.
    Bidirectional,
}

impl RdpClipboardMode {
    fn is_default(&self) -> bool {
        *self == Self::Off
    }
}

/// Remote Desktop Protocol (RDP) bookmark details. Passwords live in the secret store.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RdpSession {
    pub host: String,
    #[serde(default = "default_rdp_port")]
    pub port: u16,
    #[serde(default)]
    pub username: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub view_only: bool,
    #[serde(default = "t", skip_serializing_if = "is_true")]
    pub scale_to_fit: bool,
    #[serde(default = "default_rdp_width")]
    pub width: u16,
    #[serde(default = "default_rdp_height")]
    pub height: u16,
    #[serde(default, skip_serializing_if = "is_false")]
    pub tls_accept_self_signed: bool,
    #[serde(default, skip_serializing_if = "RdpSecurityMode::is_default")]
    pub security_mode: RdpSecurityMode,
    #[serde(default, skip_serializing_if = "RdpClipboardMode::is_default")]
    pub clipboard_mode: RdpClipboardMode,
    #[serde(default = "t", skip_serializing_if = "is_true")]
    pub dynamic_resize: bool,
    /// Whether to negotiate the RDP Graphics Pipeline Extension (`MS-RDPEGFX`).
    /// `None` uses the app's default so the default can evolve without rewriting bookmarks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gfx: Option<bool>,
    /// Redirect remote audio playback (`rdpsnd`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub play_sound: bool,
    /// Also share images over `cliprdr` when clipboard redirection is enabled.
    #[serde(default, skip_serializing_if = "is_false")]
    pub clipboard_images: bool,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for RdpSession {
    fn default() -> Self {
        RdpSession {
            host: String::new(),
            port: default_rdp_port(),
            username: String::new(),
            domain: None,
            view_only: false,
            scale_to_fit: true,
            width: default_rdp_width(),
            height: default_rdp_height(),
            tls_accept_self_signed: false,
            security_mode: RdpSecurityMode::Auto,
            clipboard_mode: RdpClipboardMode::Off,
            dynamic_resize: true,
            gfx: None,
            play_sound: false,
            clipboard_images: false,
            extra: Extra::new(),
        }
    }
}

impl RdpSession {
    pub fn problem(&self) -> Option<String> {
        if self.host.trim().is_empty() {
            return Some("an RDP bookmark needs a host".into());
        }
        if crate::util::has_control_chars(&self.host) || self.host.chars().any(char::is_whitespace)
        {
            return Some("the host must not contain spaces or control characters".into());
        }
        if self.port == 0 {
            return Some("the port must be 1 to 65535".into());
        }
        if crate::util::has_control_chars(&self.username) {
            return Some(
                "the user name must not contain control characters (it is one line of plain text)"
                    .into(),
            );
        }
        if self
            .domain
            .as_deref()
            .is_some_and(crate::util::has_control_chars)
        {
            return Some(
                "the domain must not contain control characters (it is one line of plain text)"
                    .into(),
            );
        }
        if self.width == 0
            || self.height == 0
            || self.width > 4096
            || self.height > 4096
            || (usize::from(self.width) * usize::from(self.height)) > 8_388_608
        {
            return Some("the RDP desktop resolution must be between 1x1 and 4096x2048".into());
        }
        None
    }
}

fn is_default_vnc_quality(s: &str) -> bool {
    let t = s.trim();
    t.is_empty() || t.eq_ignore_ascii_case("high")
}

/// VNC (RFB) bookmark details. Passwords live in the secret store.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VncSession {
    pub host: String,
    #[serde(default = "default_vnc_port")]
    pub port: u16,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub username: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub view_only: bool,
    #[serde(default = "t", skip_serializing_if = "is_true")]
    pub scale_to_fit: bool,
    /// Accept a self-signed VeNCrypt (TLS) certificate: the first one is pinned, a different one
    /// later is refused (the pins are shared with RDP, keyed by host and port).
    #[serde(default, skip_serializing_if = "is_false")]
    pub tls_accept_self_signed: bool,
    /// VNC quality preset (`"lossless"`, `"high"`, `"medium"`, `"low"`). Read leniently;
    /// empty or unknown values count as High. Both `""` and `"high"` are omitted on serialization
    /// so default bookmarks keep a single canonical wire form.
    #[serde(default, skip_serializing_if = "is_default_vnc_quality")]
    pub quality: String,
    /// Request VNC ExtendedDesktopSize resize when the pane changes size. Off by default
    /// because resizing changes the real desktop for everyone connected.
    #[serde(default, skip_serializing_if = "is_false")]
    pub dynamic_resize: bool,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Default for VncSession {
    fn default() -> Self {
        VncSession {
            host: String::new(),
            port: default_vnc_port(),
            username: String::new(),
            view_only: false,
            scale_to_fit: true,
            tls_accept_self_signed: false,
            quality: String::new(),
            dynamic_resize: false,
            extra: Extra::new(),
        }
    }
}

impl VncSession {
    pub fn problem(&self) -> Option<String> {
        if self.host.trim().is_empty() {
            return Some("a VNC bookmark needs a host".into());
        }
        if crate::util::has_control_chars(&self.host) || self.host.chars().any(char::is_whitespace)
        {
            return Some("the host must not contain spaces or control characters".into());
        }
        if self.port == 0 {
            return Some("the port must be 1 to 65535".into());
        }
        if crate::util::has_control_chars(&self.username) {
            return Some(
                "the user name must not contain control characters (it is one line of plain text)"
                    .into(),
            );
        }
        if crate::util::has_control_chars(&self.quality) || self.quality.len() > 64 {
            return Some("the VNC quality preset must be short plain text".into());
        }
        None
    }
}

/// Connection details, one variant per session type. Serialised as an object
/// with a `"type"` tag. A session type this build does not know is kept
/// verbatim as [`Session::Unknown`]: listed read-only, never connected, never rewritten.
// Boxing the SSH variant would make every `Session::Ssh(SshSession { .. })`
// construction noisier for callers; sessions are not held in large numbers
// (lists use the small `BookmarkSummary`).
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum Session {
    Local(LocalSession),
    Ssh(SshSession),
    Telnet(TelnetSession),
    Serial(SerialSession),
    Rdp(RdpSession),
    Vnc(VncSession),
    /// A "type" this build does not know.
    Unknown(Value),
}

impl Session {
    pub fn kind_str(&self) -> String {
        match self {
            Session::Local(_) => SessionKind::Local.as_str().into(),
            Session::Ssh(_) => SessionKind::Ssh.as_str().into(),
            Session::Telnet(_) => SessionKind::Telnet.as_str().into(),
            Session::Serial(_) => SessionKind::Serial.as_str().into(),
            Session::Rdp(_) => SessionKind::Rdp.as_str().into(),
            Session::Vnc(_) => SessionKind::Vnc.as_str().into(),
            Session::Unknown(v) => v
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string(),
        }
    }
    /// The place a session connects to, as one comparable string (protocol, host and port, and the
    /// user where the protocol has one; host and user compared case-insensitively); `None` for a
    /// session with no network or device address (a local shell, a type this build does not know).
    /// Two bookmarks with the same key go to the same place.
    pub fn destination_key(&self) -> Option<String> {
        match self {
            Session::Ssh(x) => Some(format!(
                "ssh|{}|{}|{}",
                x.host.to_lowercase(),
                x.port,
                x.username.to_lowercase()
            )),
            Session::Telnet(x) => Some(format!("telnet|{}|{}", x.host.to_lowercase(), x.port)),
            Session::Serial(x) => Some(format!("serial|{}|{}", x.port.to_lowercase(), x.baud)),
            Session::Rdp(x) => Some(format!(
                "rdp|{}|{}|{}",
                x.host.to_lowercase(),
                x.port,
                x.username.to_lowercase()
            )),
            Session::Vnc(x) => Some(format!(
                "vnc|{}|{}|{}",
                x.host.to_lowercase(),
                x.port,
                x.username.to_lowercase()
            )),
            Session::Local(_) | Session::Unknown(_) => None,
        }
    }
    pub fn kind(&self) -> Option<SessionKind> {
        match self {
            Session::Local(_) => Some(SessionKind::Local),
            Session::Ssh(_) => Some(SessionKind::Ssh),
            Session::Telnet(_) => Some(SessionKind::Telnet),
            Session::Serial(_) => Some(SessionKind::Serial),
            Session::Rdp(_) => Some(SessionKind::Rdp),
            Session::Vnc(_) => Some(SessionKind::Vnc),
            Session::Unknown(_) => None,
        }
    }
    /// Host name for display and search (for a serial bookmark, the port name).
    pub fn host(&self) -> &str {
        match self {
            Session::Ssh(s) => &s.host,
            Session::Telnet(s) => &s.host,
            Session::Serial(s) => &s.port,
            Session::Rdp(s) => &s.host,
            Session::Vnc(s) => &s.host,
            Session::Local(_) => "",
            Session::Unknown(v) => v.get("host").and_then(Value::as_str).unwrap_or(""),
        }
    }
    pub fn username(&self) -> &str {
        match self {
            Session::Ssh(s) => &s.username,
            Session::Telnet(s) => s.login_user(),
            Session::Rdp(s) => &s.username,
            Session::Vnc(s) => &s.username,
            Session::Serial(_) => "",
            Session::Local(_) => "",
            Session::Unknown(v) => v.get("username").and_then(Value::as_str).unwrap_or(""),
        }
    }
}

fn to_tagged<T: Serialize>(kind: SessionKind, v: &T) -> Value {
    let mut val = serde_json::to_value(v).unwrap_or(Value::Null);
    if let Value::Object(m) = &mut val {
        m.insert("type".into(), Value::String(kind.as_str().into()));
    }
    val
}

impl Serialize for Session {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let v = match self {
            Session::Local(x) => to_tagged(SessionKind::Local, x),
            Session::Ssh(x) => to_tagged(SessionKind::Ssh, x),
            Session::Telnet(x) => to_tagged(SessionKind::Telnet, x),
            Session::Serial(x) => to_tagged(SessionKind::Serial, x),
            Session::Rdp(x) => to_tagged(SessionKind::Rdp, x),
            Session::Vnc(x) => to_tagged(SessionKind::Vnc, x),
            Session::Unknown(v) => v.clone(),
        };
        v.serialize(s)
    }
}

impl<'de> Deserialize<'de> for Session {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let mut v = Value::deserialize(d)?;
        let tag = v.get("type").and_then(Value::as_str).map(str::to_string);
        let Some(tag) = tag else {
            return Ok(Session::Unknown(v));
        };
        let Some(kind) = SessionKind::parse(&tag) else {
            return Ok(Session::Unknown(v));
        };
        // Telnet, serial, RDP and VNC records may have been written by other builds in another shape: one that
        // does not fit today's stays what it was (kept verbatim, listed read-only); it never fails the list.
        let original = v.clone();
        if let Value::Object(m) = &mut v {
            m.remove("type");
        }
        let e = |e: serde_json::Error| D::Error::custom(format!("invalid {tag} session: {e}"));
        Ok(match kind {
            SessionKind::Telnet => match serde_json::from_value(v) {
                Ok(x) => Session::Telnet(x),
                Err(_) => Session::Unknown(original),
            },
            SessionKind::Serial => match serde_json::from_value(v) {
                Ok(x) => Session::Serial(x),
                Err(_) => Session::Unknown(original),
            },
            SessionKind::Rdp => match serde_json::from_value(v) {
                Ok(x) => Session::Rdp(x),
                Err(_) => Session::Unknown(original),
            },
            SessionKind::Vnc => match serde_json::from_value(v) {
                Ok(x) => Session::Vnc(x),
                Err(_) => Session::Unknown(original),
            },
            SessionKind::Local => Session::Local(serde_json::from_value(v).map_err(e)?),
            SessionKind::Ssh => Session::Ssh(serde_json::from_value(v).map_err(e)?),
        })
    }
}

/// What a bookmark does that goes beyond opening a connection: the things an imported
/// document must not be able to add without the user being told.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Risk {
    /// Runs a program to carry the SSH connection.
    ProxyCommand,
    /// Types text into the shell after login.
    StartupInput,
    /// Starts a chosen program (not just the default shell).
    LocalShell,
    /// Sets environment variables.
    Env,
    /// Writes what is typed (passwords at prompts included) to a log file.
    LogsInput,
    /// Telnet: sends the saved password without waiting for the server to take over echo.
    PasswordWithoutEchoCheck,
    /// Names an entry of an external password manager whose value would be sent to the host.
    ExternalSecretRef,
    /// Names the program the host runs to start a Mosh or Eternal Terminal session.
    ServerProgram,
}

impl Risk {
    pub fn label(self) -> &'static str {
        match self {
            Risk::LogsInput => "logs typed input",
            Risk::ProxyCommand => "proxy command",
            Risk::StartupInput => "startup input",
            Risk::LocalShell => "local shell",
            Risk::Env => "env",
            Risk::PasswordWithoutEchoCheck => {
                "login that sends the saved password without checking echo"
            }
            Risk::ExternalSecretRef => "password from an external password manager",
            Risk::ServerProgram => "program to run on the host",
        }
    }
}

// ---------------------------------------------------------------------------
// Bookmark and Group
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "BookmarkWire")]
pub struct Bookmark {
    pub id: String,
    pub title: String,
    /// `None` = top level.
    #[serde(default)]
    pub group_id: Option<String>,
    /// Colour label, `#rrggbb`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default)]
    pub sort_order: i64,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<i64>,
    #[serde(default)]
    pub use_count: u64,
    /// The named profile this bookmark uses (`None` = the default profile). An id that names no
    /// profile (a sync or an import brought it) resolves as no profile at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    /// Sparse connection layer of the settings (see [`crate::profiles`]): registry key to value,
    /// only the keys this bookmark sets. Builds before profiles stored three of them as a
    /// `terminal` object; that object is still accepted when reading and folded in here.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub overrides: Map<String, Value>,
    /// Session logging for this bookmark (`None` = the global settings).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<LogOverrides>,
    /// Slot (`password`, `passphrase`, `proxy.password`, `hop.<id>.password`, ...) to a reference
    /// into an external password manager (see [`crate::ext_secrets`]). Entry names only. Written as
    /// a list of pairs, under this name: older builds drop any key that looks like a credential
    /// (`password`, `secret`), at any depth, when they import or sync a bookmark.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        with = "crate::ext_secrets::pairs"
    )]
    pub external_refs: BTreeMap<String, String>,
    pub session: Session,
    #[serde(flatten)]
    pub extra: Extra,
}

/// A bookmark as it is on disk or in an export: the current shape plus the `terminal` object of
/// builds before profiles, which is folded into `overrides` when reading.
#[derive(Deserialize)]
struct BookmarkWire {
    id: String,
    title: String,
    #[serde(default)]
    group_id: Option<String>,
    #[serde(default)]
    color: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    sort_order: i64,
    #[serde(default)]
    description: String,
    #[serde(default)]
    created_at: i64,
    #[serde(default)]
    updated_at: i64,
    #[serde(default)]
    last_used_at: Option<i64>,
    #[serde(default)]
    use_count: u64,
    #[serde(default)]
    profile_id: Option<String>,
    #[serde(default)]
    overrides: Map<String, Value>,
    /// The old per-bookmark object: `theme_id`, `font_family`, `font_size` and unknown keys.
    #[serde(default)]
    terminal: Option<Map<String, Value>>,
    #[serde(default)]
    log: Option<LogOverrides>,
    #[serde(default, with = "crate::ext_secrets::pairs")]
    external_refs: BTreeMap<String, String>,
    session: Session,
    #[serde(flatten)]
    extra: Extra,
}

impl TryFrom<BookmarkWire> for Bookmark {
    type Error = String;

    fn try_from(w: BookmarkWire) -> std::result::Result<Bookmark, String> {
        let mut overrides = w.overrides;
        if let Some(old) = w.terminal {
            crate::profiles::fold_legacy_terminal(&mut overrides, old);
        }
        Ok(Bookmark {
            id: w.id,
            title: w.title,
            group_id: w.group_id,
            color: w.color,
            tags: w.tags,
            sort_order: w.sort_order,
            description: w.description,
            created_at: w.created_at,
            updated_at: w.updated_at,
            last_used_at: w.last_used_at,
            use_count: w.use_count,
            profile_id: w.profile_id,
            overrides,
            log: w.log,
            external_refs: w.external_refs,
            session: w.session,
            extra: w.extra,
        })
    }
}

impl Bookmark {
    /// The bookmark's own environment label id (see [`crate::env_label`]).
    pub fn env_label(&self) -> Option<&str> {
        crate::env_label::of_extra(&self.extra)
    }

    /// Set (`Some`) or clear (`None`) the bookmark's own environment label.
    pub fn set_env_label(&mut self, id: Option<&str>) {
        crate::env_label::set_extra(&mut self.extra, id);
    }
}

impl Group {
    /// The folder's own environment label id.
    pub fn env_label(&self) -> Option<&str> {
        crate::env_label::of_extra(&self.extra)
    }
}

impl Bookmark {
    /// The text override `key`, when set and a string.
    pub fn override_str(&self, key: &str) -> Option<&str> {
        self.overrides.get(key).and_then(Value::as_str)
    }

    /// The number override `key`, when set and a number.
    pub fn override_f64(&self, key: &str) -> Option<f64> {
        self.overrides.get(key).and_then(Value::as_f64)
    }

    /// Set (`Some`) or remove (`None`, or `null`) one override. Other keys, including ones this
    /// build does not know, are left alone.
    pub fn set_override(&mut self, key: &str, value: Option<Value>) {
        match value {
            Some(v) if !v.is_null() => {
                self.overrides.insert(key.to_string(), v);
            }
            _ => {
                self.overrides.remove(key);
            }
        }
    }

    pub fn new(title: impl Into<String>, session: Session) -> Bookmark {
        let now = now_ms();
        Bookmark {
            id: new_id(),
            title: title.into(),
            group_id: None,
            color: None,
            tags: Vec::new(),
            sort_order: 0,
            description: String::new(),
            created_at: now,
            updated_at: now,
            last_used_at: None,
            use_count: 0,
            profile_id: None,
            overrides: Map::new(),
            log: None,
            external_refs: BTreeMap::new(),
            session,
            extra: Extra::new(),
        }
    }

    pub fn ssh(
        title: impl Into<String>,
        host: impl Into<String>,
        user: impl Into<String>,
    ) -> Bookmark {
        Bookmark::new(
            title,
            Session::Ssh(SshSession {
                host: host.into(),
                username: user.into(),
                ..Default::default()
            }),
        )
    }

    pub fn rdp(
        title: impl Into<String>,
        host: impl Into<String>,
        user: impl Into<String>,
    ) -> Bookmark {
        Bookmark::new(
            title,
            Session::Rdp(RdpSession {
                host: host.into(),
                username: user.into(),
                ..Default::default()
            }),
        )
    }

    pub fn vnc(title: impl Into<String>, host: impl Into<String>) -> Bookmark {
        Bookmark::new(
            title,
            Session::Vnc(VncSession {
                host: host.into(),
                ..Default::default()
            }),
        )
    }

    pub fn kind_str(&self) -> String {
        self.session.kind_str()
    }

    /// What this bookmark runs or types beyond connecting (see [`Risk`]).
    pub fn risks(&self) -> Vec<Risk> {
        let mut out = Vec::new();
        let text = |s: &Option<String>| s.as_deref().is_some_and(|s| !s.trim().is_empty());
        match &self.session {
            Session::Ssh(s) => {
                if matches!(s.proxy, Some(Proxy::Command { .. })) {
                    out.push(Risk::ProxyCommand);
                }
                if text(&s.startup_input) {
                    out.push(Risk::StartupInput);
                }
                if !s.env.is_empty() {
                    out.push(Risk::Env);
                }
                if !s.transport.is_ssh() && text(&s.transport_options.server_path) {
                    out.push(Risk::ServerProgram);
                }
            }
            Session::Local(l) => {
                if text(&l.shell) || !l.args.is_empty() {
                    out.push(Risk::LocalShell);
                }
                if text(&l.startup_input) {
                    out.push(Risk::StartupInput);
                }
                if !l.env.is_empty() {
                    out.push(Risk::Env);
                }
            }
            Session::Telnet(t) => {
                if !t.env.is_empty() {
                    out.push(Risk::Env);
                }
                if t.login.as_ref().is_some_and(|l| !l.require_remote_echo) {
                    out.push(Risk::PasswordWithoutEchoCheck);
                }
            }
            Session::Serial(_) | Session::Rdp(_) | Session::Vnc(_) | Session::Unknown(_) => {}
        }
        if self
            .log
            .as_ref()
            .is_some_and(|l| l.log_input == Some(true) && l.mode != Some(LogKind::Off))
        {
            out.push(Risk::LogsInput);
        }
        if !self.external_refs.is_empty() {
            out.push(Risk::ExternalSecretRef);
        }
        out
    }
}

/// Lightweight row for lists and trees; built from indexed columns only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BookmarkSummary {
    pub id: String,
    pub title: String,
    pub group_id: Option<String>,
    pub kind: String,
    pub host: String,
    pub username: String,
    pub tags: Vec<String>,
    pub color: Option<String>,
    /// The environment label set on the bookmark itself (`env_label`), read from its document.
    #[serde(default)]
    pub env_label: Option<String>,
    /// The profile the bookmark uses (`profile_id`), read from its document the same way, so the
    /// sidebar can resolve the profile's environment label.
    #[serde(default)]
    pub profile_id: Option<String>,
    pub sort_order: i64,
    pub last_used_at: Option<i64>,
    pub use_count: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Group {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default)]
    pub sort_order: i64,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(flatten)]
    pub extra: Extra,
}

/// What to do with a deleted group's contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteMode {
    /// Delete the group, all sub-groups and every bookmark inside.
    DeleteChildren,
    /// Move child groups and bookmarks to the deleted group's parent.
    Reparent,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeleteReport {
    pub deleted_groups: Vec<String>,
    pub deleted_bookmarks: Vec<String>,
    pub moved_groups: Vec<String>,
    pub moved_bookmarks: Vec<String>,
    /// Secrets that belonged to the deleted bookmarks. Vault rows are already
    /// gone; with the OS keychain pass these to `SecretStore::delete_keys`.
    pub secret_keys: Vec<crate::secrets::SecretKey>,
    /// Of `secret_keys`, those that had a binding record: copies this profile proved it saved.
    pub proven_secret_keys: Vec<crate::secrets::SecretKey>,
    /// Remaining bookmarks whose jump chain referenced a deleted bookmark.
    /// They are not rewritten; the reference now dangles.
    pub dangling: Vec<DanglingRef>,
}

/// What a bookmark deletion removed and left behind.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeleteBookmarksReport {
    pub deleted: Vec<String>,
    pub secret_keys: Vec<crate::secrets::SecretKey>,
    /// Of `secret_keys`, those that had a binding record: copies this profile proved it saved.
    pub proven_secret_keys: Vec<crate::secrets::SecretKey>,
    pub dangling: Vec<DanglingRef>,
}

/// A jump-chain entry pointing at a bookmark that does not exist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DanglingRef {
    pub bookmark_id: String,
    pub bookmark_title: String,
    pub missing_id: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GroupNode {
    pub group: Group,
    pub groups: Vec<GroupNode>,
    pub bookmarks: Vec<BookmarkSummary>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Tree {
    pub groups: Vec<GroupNode>,
    /// Bookmarks at the top level (no group).
    pub bookmarks: Vec<BookmarkSummary>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ssh_defaults_from_minimal_json() {
        let b: Bookmark = serde_json::from_value(json!({
            "id": "1", "title": "x", "session": {"type": "ssh", "host": "h"}
        }))
        .unwrap();
        match &b.session {
            Session::Ssh(s) => {
                assert_eq!(s.port, 22);
                assert!(s.use_agent);
                assert_eq!(s.term, "xterm-256color");
                assert_eq!(s.auth_order, default_auth_order());
                assert_eq!(
                    s.auth_order,
                    vec![
                        AuthMethod::PublicKey,
                        AuthMethod::Password,
                        AuthMethod::KeyboardInteractive
                    ]
                );
            }
            _ => panic!("not ssh"),
        }
    }

    #[test]
    fn one_default_auth_order_for_every_host_kind() {
        let inline: InlineHost = serde_json::from_value(json!({"host": "h"})).unwrap();
        assert_eq!(inline.auth_order, default_auth_order());
        assert!(inline.use_agent);
        assert_eq!(SshSession::default().auth_order, default_auth_order());
    }

    #[test]
    fn x11_is_off_when_absent_is_stored_only_when_on_and_is_never_confused_with_extra() {
        let old: SshSession = serde_json::from_value(json!({"host": "h"})).unwrap();
        assert_eq!(old.x11, X11Mode::Off);
        assert!(old.extra.is_empty());
        assert!(serde_json::to_value(&old).unwrap().get("x11").is_none());
        for (text, mode) in [
            ("restricted", X11Mode::Restricted),
            ("trusted", X11Mode::Trusted),
        ] {
            let s: SshSession = serde_json::from_value(json!({"host": "h", "x11": text})).unwrap();
            assert_eq!(s.x11, mode);
            assert!(s.extra.is_empty(), "known field, not extra");
            assert_eq!(serde_json::to_value(&s).unwrap()["x11"], json!(text));
        }
    }

    #[test]
    fn agent_forwarding_is_off_when_absent_and_stored_only_when_on() {
        let old: SshSession = serde_json::from_value(json!({"host": "h"})).unwrap();
        assert!(!old.agent_forwarding);
        assert!(old.extra.is_empty());
        assert!(serde_json::to_value(&old)
            .unwrap()
            .get("agent_forwarding")
            .is_none());
        let on: SshSession =
            serde_json::from_value(json!({"host": "h", "agent_forwarding": true})).unwrap();
        assert!(on.agent_forwarding);
        assert!(on.extra.is_empty(), "known field, not extra");
        assert_eq!(
            serde_json::to_value(&on).unwrap()["agent_forwarding"],
            json!(true)
        );
    }

    #[test]
    fn a_plain_ssh_bookmark_keeps_its_json_and_other_transports_are_read_back() {
        let old: SshSession = serde_json::from_value(json!({"host": "h"})).unwrap();
        assert!(old.transport.is_ssh() && old.transport_options.is_default());
        let text = serde_json::to_string(&old).unwrap();
        assert!(!text.contains("transport"), "{text}");
        for (tag, transport) in [
            ("mosh", SshTransport::Mosh),
            ("et", SshTransport::EternalTerminal),
            ("quic", SshTransport::Unknown("quic".into())),
        ] {
            let src = json!({"host": "h", "transport": tag, "transport_options": {
                "udp_ports": [1000, 2000], "et_port": 3, "server_path": "/p",
                "session_address": "a", "later": true}});
            let s: SshSession = serde_json::from_value(src.clone()).unwrap();
            assert_eq!(s.transport, transport);
            assert_eq!(s.transport_options.udp_ports, Some((1000, 2000)));
            assert_eq!(s.transport_options.extra["later"], json!(true));
            assert!(s.extra.is_empty(), "known fields, not extra");
            let back = serde_json::to_value(&s).unwrap();
            assert_eq!(back["transport"], src["transport"]);
            assert_eq!(back["transport_options"], src["transport_options"]);
        }
    }

    /// A build from before these fields reads them into `extra`, and what it writes reads back unchanged.
    #[test]
    fn an_older_build_keeps_the_transport() {
        #[derive(Serialize, Deserialize)]
        struct Older {
            host: String,
            #[serde(flatten)]
            extra: Extra,
        }
        let new = SshSession {
            host: "h".into(),
            transport: SshTransport::Mosh,
            transport_options: TransportOptions {
                udp_ports: Some((1, 2)),
                ..Default::default()
            },
            ..Default::default()
        };
        let older: Older = serde_json::from_value(serde_json::to_value(&new).unwrap()).unwrap();
        assert!(older.extra.contains_key("transport"));
        let back: SshSession =
            serde_json::from_value(serde_json::to_value(&older).unwrap()).unwrap();
        assert_eq!(back, new);
    }

    #[test]
    fn transport_settings_are_checked_and_a_server_program_is_a_risk() {
        let ok = TransportOptions {
            udp_ports: Some((60000, 60000)),
            et_port: Some(1),
            server_path: Some("/opt/a b/mosh-server".into()),
            session_address: Some("10.0.0.1".into()),
            extra: Extra::new(),
        };
        assert_eq!(ok.problem(), None);
        let with = |f: &dyn Fn(&mut TransportOptions)| {
            let mut o = ok.clone();
            f(&mut o);
            o.problem()
        };
        assert!(with(&|o| o.udp_ports = Some((0, 5))).is_some());
        assert!(with(&|o| o.udp_ports = Some((5, 4))).is_some());
        assert!(with(&|o| o.et_port = Some(0)).is_some());
        assert!(with(&|o| o.server_path = Some("a\nb".into())).is_some());
        assert!(with(&|o| o.server_path = Some("-S".into())).is_some());
        assert!(with(&|o| o.server_path = Some("A=b".into())).is_some());
        assert!(with(&|o| o.session_address = Some("a\u{1b}".into())).is_some());

        let mut b = Bookmark::ssh("t", "h", "u");
        assert!(b.risks().is_empty());
        if let Session::Ssh(s) = &mut b.session {
            s.transport = SshTransport::Mosh;
        }
        assert!(b.risks().is_empty());
        if let Session::Ssh(s) = &mut b.session {
            s.transport_options.server_path = Some("/x".into());
        }
        assert_eq!(b.risks(), vec![Risk::ServerProgram]);
        // Switching back to plain SSH must not flag Risk::ServerProgram even if server_path lingered.
        if let Session::Ssh(s) = &mut b.session {
            s.transport = SshTransport::Ssh;
        }
        assert!(b.risks().is_empty());
    }

    #[test]
    fn unknown_fields_round_trip_where_extra_exists() {
        let src = json!({
            "id": "1", "title": "x", "future_top": [1, 2],
            "terminal": {"font_size": 12.0, "future_term": "t"},
            "session": {
                "type": "ssh", "host": "h", "future_ssh": {"a": 1},
                "jump_chain": [{"kind": "inline", "id": "j1", "host": "j", "future_hop": 1}, {"kind": "bookmark", "bookmark_id": "b"}],
                "proxy": {"kind": "socks5", "host": "p", "port": 1080},
                "forwards": [{"kind": "local", "bind_port": 8080, "dest_host": "d", "dest_port": 80}]
            }
        });
        let b: Bookmark = serde_json::from_value(src).unwrap();
        let out = serde_json::to_value(&b).unwrap();
        assert_eq!(out["future_top"], json!([1, 2]));
        assert_eq!(out["overrides"]["future_term"], json!("t"));
        assert_eq!(out["session"]["future_ssh"], json!({"a": 1}));
        assert_eq!(out["session"]["jump_chain"][0]["future_hop"], json!(1));
        let b2: Bookmark = serde_json::from_value(out).unwrap();
        assert_eq!(b, b2);
    }

    #[test]
    fn unknown_session_type_round_trips_verbatim() {
        // Every shape an unknown session can have: extra fields, nesting, no tag, odd value types.
        let sessions = [
            json!({"type": "quantum", "host": "q", "entangled": true, "nested": {"a": [1, {"b": null}]}, "n": 1.5}),
            json!({"type": "spice", "host": "r", "domain": "corp", "password": "kept-verbatim-here"}),
            json!({"host": "no-tag"}),
            json!("a bare string"),
            json!(null),
        ];
        for session in sessions {
            let src = json!({"id": "1", "title": "x", "session": session});
            let b: Bookmark = serde_json::from_value(src.clone()).unwrap();
            assert!(matches!(b.session, Session::Unknown(_)), "{session}");
            assert_eq!(b.session.kind(), None);
            let out = serde_json::to_value(&b).unwrap();
            assert_eq!(out["session"], session, "session written back unchanged");
            // And through a second cycle (what a database round trip does).
            let again: Bookmark =
                serde_json::from_str(&serde_json::to_string(&b).unwrap()).unwrap();
            assert_eq!(again, b);
        }
        let b: Bookmark = serde_json::from_value(
            json!({"id": "1", "title": "x", "session": {"type": "quantum", "host": "q"}}),
        )
        .unwrap();
        assert_eq!(b.session.kind_str(), "quantum");
        assert_eq!(b.session.host(), "q");
    }

    #[test]
    fn telnet_and_serial_are_known_and_never_become_unknown() {
        let b: Bookmark = serde_json::from_value(
            json!({"id": "1", "title": "x", "session": {"type": "telnet", "host": "h"}}),
        )
        .unwrap();
        assert!(matches!(b.session, Session::Telnet(_)));
        let b: Bookmark = serde_json::from_value(
            json!({"id": "1", "title": "x", "session": {"type": "serial", "port": "/dev/ttyS0"}}),
        )
        .unwrap();
        assert!(matches!(b.session, Session::Serial(_)));
        assert_eq!(b.session.host(), "/dev/ttyS0");
        // What this build writes, it reads back as the same kind.
        for s in [
            Session::Telnet(TelnetSession {
                host: "h".into(),
                ..Default::default()
            }),
            Session::Serial(SerialSession {
                port: "COM1".into(),
                ..Default::default()
            }),
        ] {
            let b = Bookmark::new("t", s);
            let back: Bookmark = serde_json::from_str(&serde_json::to_string(&b).unwrap()).unwrap();
            assert_eq!(b, back);
        }
        // A record of another shape (wrong value type) is kept verbatim, not an error.
        let odd = json!({"type": "telnet", "host": "h", "port": "twenty-three"});
        let b: Bookmark =
            serde_json::from_value(json!({"id": "1", "title": "x", "session": odd})).unwrap();
        assert_eq!(serde_json::to_value(&b).unwrap()["session"], odd);
        assert!(matches!(b.session, Session::Unknown(_)));
    }

    #[test]
    fn logging_typed_input_is_a_named_risk() {
        let mut b = Bookmark::new(
            "t",
            Session::Telnet(TelnetSession {
                host: "h".into(),
                ..Default::default()
            }),
        );
        assert!(b.risks().is_empty());
        b.log = Some(LogOverrides {
            mode: Some(LogKind::Text),
            log_input: Some(true),
            ..Default::default()
        });
        assert_eq!(b.risks(), vec![Risk::LogsInput]);
    }

    #[test]
    fn the_removed_session_kinds_are_unknown_now() {
        for tag in ["spice", "ftp"] {
            let b: Bookmark = serde_json::from_value(
                json!({"id": "1", "title": "x", "session": {"type": tag, "host": "h"}}),
            )
            .unwrap();
            assert!(matches!(b.session, Session::Unknown(_)), "{tag}");
            assert_eq!(b.session.kind_str(), tag);
        }
    }

    #[test]
    fn rdp_and_vnc_defaults_and_round_trip() {
        let r: Bookmark = serde_json::from_value(
            json!({"id": "1", "title": "win", "session": {"type": "rdp", "host": "r.lan"}}),
        )
        .unwrap();
        assert!(
            matches!(&r.session, Session::Rdp(x) if x.port == 3389 && x.scale_to_fit && !x.view_only)
        );
        let v: Bookmark = serde_json::from_value(
            json!({"id": "2", "title": "mac", "session": {"type": "vnc", "host": "v.lan"}}),
        )
        .unwrap();
        assert!(
            matches!(&v.session, Session::Vnc(x) if x.port == 5900 && x.scale_to_fit && !x.view_only)
        );
        for s in [
            Session::Rdp(RdpSession {
                host: "rdp.lan".into(),
                username: "alice".into(),
                domain: Some("CORP".into()),
                view_only: true,
                ..Default::default()
            }),
            Session::Vnc(VncSession {
                host: "vnc.lan".into(),
                port: 5901,
                scale_to_fit: false,
                ..Default::default()
            }),
        ] {
            let b = Bookmark::new("t", s);
            let back: Bookmark = serde_json::from_str(&serde_json::to_string(&b).unwrap()).unwrap();
            assert_eq!(b, back);
        }
    }

    #[test]
    fn every_known_kind_round_trips() {
        for s in [
            Session::Local(LocalSession {
                shell: Some("zsh".into()),
                ..Default::default()
            }),
            Session::Ssh(SshSession {
                host: "h".into(),
                ..Default::default()
            }),
        ] {
            let b = Bookmark::new("t", s);
            let back: Bookmark = serde_json::from_str(&serde_json::to_string(&b).unwrap()).unwrap();
            assert_eq!(b, back);
            assert!(b.session.kind().is_some());
        }
        assert_eq!(SessionKind::parse("ssh"), Some(SessionKind::Ssh));
        assert_eq!(SessionKind::parse("telnet"), Some(SessionKind::Telnet));
        assert_eq!(SessionKind::parse("rdp"), Some(SessionKind::Rdp));
        assert_eq!(SessionKind::parse("vnc"), Some(SessionKind::Vnc));
        assert_eq!(SessionKind::parse("spice"), None);
        assert_eq!(SessionKind::Local.as_str(), "local");
    }

    #[test]
    fn proxy_is_one_value_and_forwards_are_per_kind() {
        let s: SshSession = serde_json::from_value(json!({
            "host": "h",
            "proxy": {"kind": "command", "command": "nc %h %p"},
            "forwards": [
                {"kind": "local", "bind_port": 1, "dest_host": "d", "dest_port": 2},
                {"kind": "remote", "bind_host": "0.0.0.0", "bind_port": 3, "dest_host": "e", "dest_port": 4},
                {"kind": "dynamic", "name": "socks", "bind_port": 5}
            ]
        }))
        .unwrap();
        assert_eq!(
            s.proxy,
            Some(Proxy::Command {
                command: "nc %h %p".into()
            })
        );
        assert_eq!(
            s.forwards[0].bind_host(),
            None,
            "no bind host means loopback"
        );
        assert_eq!(s.forwards[1].bind_host(), Some("0.0.0.0"));
        assert_eq!(s.forwards[2].name(), "socks");
        assert!(serde_json::from_value::<SshSession>(
            json!({"host": "h", "proxy": {"kind": "socks4", "host": "p", "port": 1}})
        )
        .is_err());
        assert!(serde_json::from_value::<SshSession>(
            json!({"host": "h", "forwards": [{"kind": "remote_dynamic", "bind_port": 1}]})
        )
        .is_err());
    }

    #[test]
    fn forward_problems_are_named() {
        let bad_bind = PortForward::Dynamic {
            name: String::new(),
            bind_host: Some("  ".into()),
            bind_port: 1080,
        };
        assert!(bad_bind.problem().is_some());
        let no_dest = PortForward::Local {
            name: String::new(),
            bind_host: None,
            bind_port: 1,
            dest_host: String::new(),
            dest_port: 0,
        };
        assert!(no_dest.problem().is_some());
        let ok = PortForward::Remote {
            name: String::new(),
            bind_host: Some("0.0.0.0".into()),
            bind_port: 1,
            dest_host: "h".into(),
            dest_port: 2,
        };
        assert_eq!(ok.problem(), None);
    }

    #[test]
    fn bad_known_session_is_an_error_not_silent_loss() {
        let r: Result<Bookmark, _> = serde_json::from_value(
            json!({"id": "1", "title": "x", "session": {"type": "ssh", "port": "x"}}),
        );
        assert!(r.is_err());
    }

    #[test]
    fn risks_name_what_a_bookmark_runs_or_types() {
        assert!(Bookmark::ssh("t", "h", "u").risks().is_empty());
        assert!(
            Bookmark::new("l", Session::Local(LocalSession::default()))
                .risks()
                .is_empty(),
            "the default shell is not a risk"
        );
        let mut b = Bookmark::ssh("t", "h", "u");
        if let Session::Ssh(s) = &mut b.session {
            s.proxy = Some(Proxy::Command {
                command: "x".into(),
            });
            s.startup_input = Some("ls".into());
            s.env.insert("A".into(), "1".into());
        }
        assert_eq!(
            b.risks(),
            vec![Risk::ProxyCommand, Risk::StartupInput, Risk::Env]
        );
        let l = Bookmark::new(
            "l",
            Session::Local(LocalSession {
                shell: Some("/bin/sh".into()),
                startup_input: Some("id".into()),
                ..Default::default()
            }),
        );
        assert_eq!(l.risks(), vec![Risk::LocalShell, Risk::StartupInput]);
        assert_eq!(Risk::ProxyCommand.label(), "proxy command");
    }

    #[test]
    fn rdp_session_new_fields_serde_roundtrip_and_backwards_compat() {
        // Legacy JSON without security_mode, clipboard_mode, or dynamic_resize deserializes cleanly.
        let legacy: RdpSession = serde_json::from_value(json!({
            "host": "win.example",
            "port": 3389,
            "username": "alice"
        }))
        .unwrap();
        assert_eq!(legacy.security_mode, RdpSecurityMode::Auto);
        assert_eq!(legacy.clipboard_mode, RdpClipboardMode::Off);
        assert!(legacy.dynamic_resize);
        assert_eq!(legacy.gfx, None);
        assert!(!legacy.play_sound);
        assert!(!legacy.clipboard_images);

        // Default values are omitted on serialization for clean bookmarks.
        let serialized_default = serde_json::to_value(&legacy).unwrap();
        assert!(serialized_default.get("security_mode").is_none());
        assert!(serialized_default.get("clipboard_mode").is_none());
        assert!(serialized_default.get("dynamic_resize").is_none());
        assert!(serialized_default.get("gfx").is_none());
        assert!(serialized_default.get("play_sound").is_none());
        assert!(serialized_default.get("clipboard_images").is_none());

        // Non-default values round-trip cleanly as snake_case.
        let custom = RdpSession {
            host: "win.example".into(),
            security_mode: RdpSecurityMode::NlaOnly,
            clipboard_mode: RdpClipboardMode::Bidirectional,
            dynamic_resize: false,
            gfx: Some(true),
            play_sound: true,
            clipboard_images: true,
            ..Default::default()
        };
        let v = serde_json::to_value(&custom).unwrap();
        assert_eq!(v["security_mode"], "nla_only");
        assert_eq!(v["clipboard_mode"], "bidirectional");
        assert_eq!(v["dynamic_resize"], false);
        assert_eq!(v["gfx"], true);
        assert_eq!(v["play_sound"], true);
        assert_eq!(v["clipboard_images"], true);
        let decoded: RdpSession = serde_json::from_value(v).unwrap();
        assert_eq!(decoded, custom);

        // Explicit `gfx: Some(false)` is distinct from `None` and survives round-trip.
        let gfx_off = RdpSession {
            host: "win.example".into(),
            gfx: Some(false),
            ..Default::default()
        };
        let v_off = serde_json::to_value(&gfx_off).unwrap();
        assert_eq!(v_off["gfx"], false);
        assert_eq!(
            serde_json::from_value::<RdpSession>(v_off).unwrap(),
            gfx_off
        );
    }

    #[test]
    fn vnc_session_new_fields_serde_roundtrip_and_backwards_compat() {
        let legacy: VncSession = serde_json::from_value(json!({
            "host": "vnc.example",
            "port": 5900
        }))
        .unwrap();
        assert!(legacy.quality.is_empty());
        assert!(!legacy.dynamic_resize);

        let serialized_default = serde_json::to_value(&legacy).unwrap();
        assert!(serialized_default.get("quality").is_none());
        assert!(serialized_default.get("dynamic_resize").is_none());

        // Explicit `"high"` (case-insensitive) is the default and omitted on serialization.
        for q in ["high", "High", "  HIGH "] {
            let explicit_high = VncSession {
                host: "vnc.example".into(),
                quality: q.into(),
                ..Default::default()
            };
            assert!(
                serde_json::to_value(&explicit_high)
                    .unwrap()
                    .get("quality")
                    .is_none(),
                "quality={q:?} should be omitted"
            );
        }

        // Control characters or excessive length in `quality` are rejected by validation.
        let ctrl = VncSession {
            host: "vnc.example".into(),
            quality: "high\n".into(),
            ..Default::default()
        };
        assert!(ctrl.problem().is_some());
        let long = VncSession {
            host: "vnc.example".into(),
            quality: "a".repeat(65),
            ..Default::default()
        };
        assert!(long.problem().is_some());

        let custom = VncSession {
            host: "vnc.example".into(),
            quality: "lossless".into(),
            dynamic_resize: true,
            ..Default::default()
        };
        let v = serde_json::to_value(&custom).unwrap();
        assert_eq!(v["quality"], "lossless");
        assert_eq!(v["dynamic_resize"], true);
        let decoded: VncSession = serde_json::from_value(v).unwrap();
        assert_eq!(decoded, custom);

        // Unknown future quality strings deserialize without error (lenient parsing).
        let future: VncSession = serde_json::from_value(json!({
            "host": "vnc.example",
            "quality": "future_preset"
        }))
        .unwrap();
        assert_eq!(future.quality, "future_preset");

        // Default serialization emits no keys for the new optional fields.
        let rdp_def = serde_json::to_value(RdpSession {
            host: "win.example".into(),
            ..Default::default()
        })
        .unwrap();
        let vnc_def = serde_json::to_value(VncSession {
            host: "vnc.example".into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            rdp_def,
            json!({
                "host": "win.example",
                "port": 3389,
                "username": "",
                "width": 1280,
                "height": 720
            })
        );
        assert_eq!(
            vnc_def,
            json!({
                "host": "vnc.example",
                "port": 5900
            })
        );
    }
}
