//! Connection options: plain serde data, no UI types. A bookmark store or the
//! ssh_config resolver produces one of these; the GUI only passes it through.

use super::prompter::Secret;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// One way of authenticating, tried in the order given in [`Endpoint::auth`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuthMethod {
    /// Keys held by ssh-agent (`SSH_AUTH_SOCK` or [`Endpoint::agent_socket`]), certificates included.
    Agent,
    /// Private key files (and `-cert.pub` certificates next to them).
    PublicKey,
    /// Keyboard-interactive, any number of rounds and prompts.
    KeyboardInteractive,
    /// Plain password.
    Password,
}

/// What to do about host keys that are not in known_hosts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum StrictHostKeyChecking {
    /// Refuse unknown hosts.
    Yes,
    /// Ask the prompter (default).
    #[default]
    Ask,
    /// Accept and record unknown hosts silently; still refuse changed keys.
    AcceptNew,
    /// Accept and record unknown hosts silently; changed keys go to the prompter.
    No,
}

/// A host to log in to: the target itself or one jump host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Endpoint {
    pub host: String,
    pub port: u16,
    pub user: String,
    /// Methods to try, in order. Methods the server does not offer are skipped.
    pub auth: Vec<AuthMethod>,
    /// Private key files to try. When empty (and `identities_only` is false)
    /// `~/.ssh/id_ed25519`, `id_ecdsa` and `id_rsa` are tried if they exist.
    pub identity_files: Vec<PathBuf>,
    /// Certificates to present with the identity files. A `<key>-cert.pub`
    /// next to a key is picked up automatically.
    pub certificate_files: Vec<PathBuf>,
    /// Only use the listed `identity_files`: no default key names.
    pub identities_only: bool,
    /// ssh-agent socket; default `SSH_AUTH_SOCK`.
    pub agent_socket: Option<PathBuf>,
    /// Per-hop host key settings. `None` uses the value in [`ConnectOptions`], so a jump host
    /// can have its own known_hosts file, policy and `HostKeyAlias` (`ProxyJump` aliases take
    /// them from their own ssh_config block).
    pub known_hosts: Option<PathBuf>,
    pub strict_host_key_checking: Option<StrictHostKeyChecking>,
    pub hash_known_hosts: Option<bool>,
    /// Look the host key up under this name (and port 22) instead of `host:port`.
    pub host_key_alias: Option<String>,
    /// The user name is not known (none typed, none in ssh_config): ask the [`crate::ssh::Prompter`]
    /// for it after the host key is verified and before any authentication, with `user` (the local
    /// account name) as the suggestion. Set by the app for a quick connect; never by a bookmark.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub ask_user: bool,
}

impl Default for Endpoint {
    fn default() -> Self {
        Endpoint {
            host: String::new(),
            port: 22,
            user: String::new(),
            auth: default_auth_order(),
            identity_files: Vec::new(),
            certificate_files: Vec::new(),
            identities_only: false,
            agent_socket: None,
            known_hosts: None,
            strict_host_key_checking: None,
            hash_known_hosts: None,
            host_key_alias: None,
            ask_user: false,
        }
    }
}

/// OpenSSH's order: keys (agent first), keyboard-interactive, password.
pub fn default_auth_order() -> Vec<AuthMethod> {
    vec![
        AuthMethod::Agent,
        AuthMethod::PublicKey,
        AuthMethod::KeyboardInteractive,
        AuthMethod::Password,
    ]
}

impl Endpoint {
    pub fn new(host: impl Into<String>, port: u16, user: impl Into<String>) -> Endpoint {
        Endpoint {
            host: host.into(),
            port,
            user: user.into(),
            ..Endpoint::default()
        }
    }
}

/// Proxy used for the first TCP connection (to the first jump host, or to the target).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "type")]
pub enum Proxy {
    Socks5 {
        host: String,
        port: u16,
        username: Option<String>,
        #[serde(default, skip_serializing)]
        password: Option<Secret>,
    },
    HttpConnect {
        host: String,
        port: u16,
        username: Option<String>,
        #[serde(default, skip_serializing)]
        password: Option<Secret>,
    },
    /// Run `sh -c <command>` and speak SSH over its stdin/stdout. `%h %n %p %r %u %d %%` are
    /// expanded at connect time (and nowhere else) from the first hop; a substituted value that
    /// a shell would interpret makes the connection fail instead.
    Command {
        command: String,
        /// What `%n` means: the name the user typed (the ssh_config alias). Defaults to the host.
        #[serde(default)]
        name: Option<String>,
    },
}

/// A port forward, in `ssh -L/-R/-D` terms.
///
/// `bind_host` is where the listener goes: `None` is loopback only (the safe default, and what
/// an empty form field must mean). Listening on other interfaces needs an explicit value:
/// `Some("*")` or `Some("0.0.0.0")` for all IPv4 (`"::"` for IPv6), or a specific address.
/// `Some("")` is refused so that a blank text field can never silently expose a port.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "type")]
pub enum ForwardSpec {
    /// `-L bind_host:bind_port:dest_host:dest_port`: listen here, connect there via the server.
    Local {
        #[serde(default)]
        bind_host: Option<String>,
        bind_port: u16,
        dest_host: String,
        dest_port: u16,
    },
    /// `-R bind_host:bind_port:dest_host:dest_port`: the server listens, we connect here.
    Remote {
        #[serde(default)]
        bind_host: Option<String>,
        bind_port: u16,
        dest_host: String,
        dest_port: u16,
    },
    /// `-D bind_host:bind_port`: local SOCKS5 proxy whose connections leave from the server.
    Dynamic {
        #[serde(default)]
        bind_host: Option<String>,
        bind_port: u16,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ConnectOptions {
    pub target: Endpoint,
    /// Jump hosts, in the order they are traversed (`ProxyJump a,b` is `[a, b]`).
    pub jumps: Vec<Endpoint>,
    pub proxy: Option<Proxy>,
    /// Send an SSH keepalive after this many idle seconds (`None`: never).
    pub keepalive_interval_secs: Option<u64>,
    /// Give up after this many unanswered keepalives.
    pub keepalive_max: u32,
    /// Limit for TCP connect and the SSH handshake. Time spent in prompts does not count.
    pub connect_timeout_secs: u64,
    pub term: String,
    pub cols: u16,
    pub rows: u16,
    /// Environment variables requested for shells (servers usually accept only a few).
    pub env: Vec<(String, String)>,
    /// Also offer the old kex/cipher/MAC/host-key algorithms (see the README).
    pub legacy_algorithms: bool,
    /// Run this instead of the login shell.
    pub startup_command: Option<String>,
    /// known_hosts file; `None` is `~/.ssh/known_hosts`.
    pub known_hosts: Option<PathBuf>,
    pub strict_host_key_checking: StrictHostKeyChecking,
    /// Store new host keys hashed (`HashKnownHosts`).
    pub hash_known_hosts: bool,
    /// Forwards started right after login (from `LocalForward` etc. in ssh_config).
    pub forwards: Vec<ForwardSpec>,
    /// X11 forwarding (`ssh -X` / `-Y`, `ForwardX11`): request it on every shell and exec session
    /// of this connection. See the README section "X11 forwarding".
    pub forward_x11: bool,
    /// `ForwardX11Trusted`. `false` (the default, and `ssh -X`) forwards with a restricted
    /// authorization made with the X SECURITY extension: remote clients cannot read other
    /// windows or inject input. `true` (`ssh -Y`) lets them do everything the user can.
    pub forward_x11_trusted: bool,
    /// `ForwardX11Timeout` in seconds: X11 channels opened later than this after forwarding
    /// started are refused, and the restricted authorization expires. `None` is OpenSSH's default
    /// (20 minutes for untrusted forwarding, no limit for trusted); `Some(0)` disables it.
    pub forward_x11_timeout_secs: Option<u64>,
    /// The local display to forward, `host:number.screen` form; `None` is `$DISPLAY`
    /// (`localhost:0` on Windows when it is not set).
    pub x11_display: Option<String>,
    /// The X authority file to take the real cookie from; `None` is `$XAUTHORITY`, else
    /// `~/.Xauthority`.
    pub x11_xauthority: Option<PathBuf>,
    /// Allow a display that names a TCP host other than this machine (`remote:0`). Off by
    /// default: the X setup carries the real (or restricted) cookie in plaintext, so across a
    /// network anyone on the path could take it. Loopback hosts (`localhost`, `127.0.0.1`, `::1`)
    /// and Unix-socket displays are always allowed.
    pub allow_remote_display: bool,
    /// `XAuthLocation`, parsed for compatibility and otherwise unused: the authority file is read
    /// directly and no `xauth` program is ever started.
    pub xauth_location: Option<PathBuf>,
    /// SSH agent forwarding (`ForwardAgent`, `ssh -A`): request it on shell sessions when
    /// explicitly enabled. Default is `false` (off everywhere).
    pub forward_agent: bool,
    /// Host keys accepted for this session only (a private connection): when set, an accepted
    /// new or changed key is kept here and never written to `known_hosts`; the file is still
    /// read and a key recorded there is verified as usual. Not stored or exported.
    #[serde(skip)]
    pub session_trust: Option<std::sync::Arc<super::SessionHostKeys>>,
}

impl Default for ConnectOptions {
    fn default() -> Self {
        ConnectOptions {
            target: Endpoint::default(),
            jumps: Vec::new(),
            proxy: None,
            keepalive_interval_secs: Some(30),
            keepalive_max: 3,
            connect_timeout_secs: 15,
            term: "xterm-256color".into(),
            cols: 80,
            rows: 24,
            env: Vec::new(),
            legacy_algorithms: false,
            startup_command: None,
            known_hosts: None,
            strict_host_key_checking: StrictHostKeyChecking::Ask,
            hash_known_hosts: false,
            forwards: Vec::new(),
            forward_x11: false,
            forward_x11_trusted: false,
            forward_x11_timeout_secs: None,
            x11_display: None,
            x11_xauthority: None,
            allow_remote_display: false,
            xauth_location: None,
            forward_agent: false,
            session_trust: None,
        }
    }
}

impl ConnectOptions {
    pub fn new(host: impl Into<String>, port: u16, user: impl Into<String>) -> ConnectOptions {
        ConnectOptions {
            target: Endpoint::new(host, port, user),
            ..ConnectOptions::default()
        }
    }
}
