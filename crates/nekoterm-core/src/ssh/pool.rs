//! SSH connection sharing (multiplexing) pool and strict pooling identity.
//!
//! Multiple terminal shells, SFTP subsystems, and port forwards targeting the same SSH endpoint
//! can share one authenticated [`SshConnection`] transport instead of opening a new TCP handshake,
//! authentication, and 2FA prompt each time.
//!
//! Security boundaries enforced here:
//! - [`SshShareKey`] only matches when every security-relevant transport parameter matches
//!   identically (canonical target host/port/user, ordered jump chain, proxy settings, ordered
//!   auth methods & key/agent/certificate paths, non-secret cryptographic auth material digest,
//!   host-key verification policy & `known_hosts` path, X11 forwarding security flags, agent
//!   forwarding, forwards,
//!   keepalive/timeout, and legacy algorithm flags).
//! - Private / session-trusted connections (`ConnectOptions::session_trust.is_some()`) and
//!   unresolved user prompts (`Endpoint::ask_user`) NEVER pool: [`SshShareKey::from_options`]
//!   returns `None`.
//! - Forwarding is a grant of the whole connection, so a connection with X11 or agent forwarding
//!   is never pooled ([`SshShareKey::grants_forwarding`]), and a pooled connection takes no
//!   forwarding grant after connecting (`SshConnection::enable_agent_forward`,
//!   `x11_set_trusted(true)` return `false`). Stopping forwarding in one tab therefore cannot
//!   reach another.
//! - Plaintext secrets never appear in [`SshShareKey`], [`AuthMaterial`], logs, errors, or
//!   `Debug` output; credential material is hashed immediately with a per-process random salt.
//! - Each channel, shell, SFTP client, and port forward holds a [`SharedSshLease`] reference.
//!   Closing one pane drops only its channel and its lease; the underlying transport is only
//!   disconnected once the final lease drops (or on explicit `close_all`).

use super::connection::SshConnection;
use super::error::SshError;
use super::forward::ForwardId;
use super::options::{
    AuthMethod, ConnectOptions, Endpoint, ForwardSpec, Proxy, StrictHostKeyChecking,
};
use super::runtime;
use super::sftp::{SftpClient, SftpError, SftpOptions};
use super::shell::{ShellEvent, ShellOptions, ShellSession};
use super::util::expand_tilde;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::net::IpAddr;
use std::ops::Deref;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use tokio::sync::{mpsc, watch};
use tokio::task::AbortHandle;

// Trace of the pool's transitions for trace validation against specs/SshPool.tla (test-only cargo
// feature `pool-trace`, see `pool/trace.rs`). With the feature off, every `ptrace!` use expands to
// nothing and `TCall` is a zero-sized type: the compiled code is the same as without the calls.
#[cfg(feature = "pool-trace")]
mod trace;
#[cfg(feature = "pool-trace")]
use trace::TCall;

/// An acquire (or register) call in the trace. Zero-sized without the feature.
#[cfg(not(feature = "pool-trace"))]
#[derive(Clone, Copy)]
struct TCall;
#[cfg(not(feature = "pool-trace"))]
impl TCall {
    const NONE: TCall = TCall;
}

/// `ptrace!(&mut st, Some(&key), "event", field = value, ...)`: append one event while holding the
/// pool lock (`st` is the locked state).
#[cfg(feature = "pool-trace")]
macro_rules! ptrace {
    ($st:expr, $key:expr, $ev:literal $(, $k:ident = $v:expr)* $(,)?) => {{
        let fields = [$((stringify!($k), trace::Val::from($v))),*];
        trace::emit($st, $key, $ev, &fields);
    }};
}
#[cfg(not(feature = "pool-trace"))]
macro_rules! ptrace {
    // Keeps `let mut st` from being reported as unused; nothing else is evaluated.
    ($st:expr, $($t:tt)*) => {
        let _ = $st;
    };
}

/// Like `ptrace!`, for a place that does not hold the pool lock: takes it for the event.
#[cfg(feature = "pool-trace")]
macro_rules! ptrace_lock {
    ($core:expr, $key:expr, $ev:literal $(, $k:ident = $v:expr)* $(,)?) => {{
        let mut st = lock(&$core.state);
        ptrace!(&mut st, $key, $ev $(, $k = $v)*);
    }};
}
#[cfg(not(feature = "pool-trace"))]
macro_rules! ptrace_lock {
    ($($t:tt)*) => {};
}

/// Per-process random salt for hashing credential material in memory. Prevents offline
/// dictionary/rainbow matching against `AuthDigest` values within a running instance while
/// guaranteeing deterministic equality across identical secrets in the same process.
static PROCESS_SALT: LazyLock<[u8; 32]> = LazyLock::new(|| {
    let mut salt = [0u8; 32];
    if getrandom::fill(&mut salt).is_err() {
        let mut h = Sha256::new();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        h.update(now.to_le_bytes());
        h.update(std::process::id().to_le_bytes());
        let addr = (&salt as *const [u8; 32]) as usize;
        h.update(addr.to_le_bytes());
        let tid = format!("{:?}", std::thread::current().id());
        h.update(tid.as_bytes());
        salt.copy_from_slice(&h.finalize());
    }
    salt
});

/// A fixed-size non-secret digest of credential material. `Debug` never reveals the hash bytes in
/// full nor any secret bytes.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct AuthDigest([u8; 32]);

impl AuthDigest {
    fn compute(domain: &[u8], tag: &[u8], secret: &[u8]) -> Self {
        let mut h = Sha256::new();
        h.update(*PROCESS_SALT);
        h.update((domain.len() as u64).to_le_bytes());
        h.update(domain);
        h.update((tag.len() as u64).to_le_bytes());
        h.update(tag);
        h.update((secret.len() as u64).to_le_bytes());
        h.update(secret);
        let out = h.finalize();
        let mut buf = [0u8; 32];
        buf.copy_from_slice(&out);
        Self(buf)
    }
}

impl fmt::Debug for AuthDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AuthDigest({:02x}{:02x}..)", self.0[0], self.0[1])
    }
}

/// Non-secret summary of credential material supplied for a connection attempt (saved passwords,
/// key passphrases, proxy password, or explicit credential scope). Plaintext values are hashed on
/// entry and never stored in this struct.
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct AuthMaterial {
    hop_passwords: Vec<(usize, AuthDigest)>,
    hop_passphrases: Vec<(usize, AuthDigest)>,
    proxy_password: Option<AuthDigest>,
    identity_tag: Option<String>,
}

impl AuthMaterial {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a password for hop `hop` (hashed immediately; plaintext is not retained).
    pub fn with_hop_password(mut self, hop: usize, secret: &[u8]) -> Self {
        self.set_hop_password(hop, secret);
        self
    }

    pub fn set_hop_password(&mut self, hop: usize, secret: &[u8]) {
        let digest = AuthDigest::compute(b"hop-password", &hop.to_le_bytes(), secret);
        if let Some(slot) = self.hop_passwords.iter_mut().find(|(i, _)| *i == hop) {
            slot.1 = digest;
        } else {
            self.hop_passwords.push((hop, digest));
            self.hop_passwords.sort_by_key(|(i, _)| *i);
        }
    }

    /// Record a private-key passphrase for hop `hop` (hashed immediately; plaintext is not retained).
    pub fn with_hop_passphrase(mut self, hop: usize, secret: &[u8]) -> Self {
        self.set_hop_passphrase(hop, secret);
        self
    }

    pub fn set_hop_passphrase(&mut self, hop: usize, secret: &[u8]) {
        let digest = AuthDigest::compute(b"hop-passphrase", &hop.to_le_bytes(), secret);
        if let Some(slot) = self.hop_passphrases.iter_mut().find(|(i, _)| *i == hop) {
            slot.1 = digest;
        } else {
            self.hop_passphrases.push((hop, digest));
            self.hop_passphrases.sort_by_key(|(i, _)| *i);
        }
    }

    /// Record a proxy password (hashed immediately; plaintext is not retained).
    pub fn with_proxy_password(mut self, secret: &[u8]) -> Self {
        self.set_proxy_password(secret);
        self
    }

    pub fn set_proxy_password(&mut self, secret: &[u8]) {
        self.proxy_password = Some(AuthDigest::compute(b"proxy-password", b"", secret));
    }

    /// Optional non-secret credential identity scope (e.g. a bookmark credential profile tag).
    pub fn with_identity_tag(mut self, tag: impl Into<String>) -> Self {
        self.identity_tag = Some(tag.into());
        self
    }

    pub fn fingerprint(&self) -> AuthFingerprint {
        let mut h = Sha256::new();
        h.update(*PROCESS_SALT);
        h.update(b"auth-fingerprint-v1");
        h.update((self.hop_passwords.len() as u64).to_le_bytes());
        for (hop, digest) in &self.hop_passwords {
            h.update((*hop as u64).to_le_bytes());
            h.update(digest.0);
        }
        h.update((self.hop_passphrases.len() as u64).to_le_bytes());
        for (hop, digest) in &self.hop_passphrases {
            h.update((*hop as u64).to_le_bytes());
            h.update(digest.0);
        }
        match &self.proxy_password {
            Some(d) => {
                h.update([1u8]);
                h.update(d.0);
            }
            None => h.update([0u8]),
        }
        match &self.identity_tag {
            Some(tag) => {
                h.update([1u8]);
                h.update((tag.len() as u64).to_le_bytes());
                h.update(tag.as_bytes());
            }
            None => h.update([0u8]),
        }
        let out = h.finalize();
        let mut buf = [0u8; 32];
        buf.copy_from_slice(&out);
        AuthFingerprint(buf)
    }
}

impl fmt::Debug for AuthMaterial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthMaterial")
            .field("hop_passwords", &self.hop_passwords.len())
            .field("hop_passphrases", &self.hop_passphrases.len())
            .field("has_proxy_password", &self.proxy_password.is_some())
            .field("has_identity_tag", &self.identity_tag.is_some())
            .finish()
    }
}

/// Cryptographic digest over all authentication credentials in an [`AuthMaterial`].
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct AuthFingerprint([u8; 32]);

impl fmt::Debug for AuthFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "AuthFingerprint({:02x}{:02x}{:02x}{:02x}..)",
            self.0[0], self.0[1], self.0[2], self.0[3]
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct EndpointShareKey {
    host: String,
    port: u16,
    user: String,
    auth: Vec<AuthMethod>,
    identity_files: Vec<PathBuf>,
    certificate_files: Vec<PathBuf>,
    identities_only: bool,
    agent_socket: Option<PathBuf>,
    known_hosts: PathBuf,
    strict_host_key_checking: StrictHostKeyChecking,
    hash_known_hosts: bool,
    host_key_alias: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ProxyShareKey {
    Socks5 {
        host: String,
        port: u16,
        username: Option<String>,
        password: Option<AuthDigest>,
    },
    HttpConnect {
        host: String,
        port: u16,
        username: Option<String>,
        password: Option<AuthDigest>,
    },
    Command {
        command: String,
        name: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct X11ShareKey {
    forward_x11: bool,
    forward_x11_trusted: bool,
    forward_x11_timeout_secs: Option<u64>,
    x11_display: Option<String>,
    x11_xauthority: Option<PathBuf>,
    allow_remote_display: bool,
    xauth_location: Option<PathBuf>,
}

/// Strict transport pooling identity. Two sessions share an SSH connection ONLY if their
/// [`SshShareKey`]s are equal.
///
/// Channel-local options (`term`, `cols`, `rows`, `env`, `startup_command`) are intentionally NOT
/// part of this key because each multiplexed shell opens its own channel with its own
/// [`ShellOptions`]. All security-relevant transport, auth, proxy, host-key, X11, forward, and
/// isolation properties ARE part of the key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SshShareKey {
    target: EndpointShareKey,
    jumps: Vec<EndpointShareKey>,
    proxy: Option<ProxyShareKey>,
    keepalive_interval_secs: Option<u64>,
    keepalive_max: u32,
    connect_timeout_secs: u64,
    legacy_algorithms: bool,
    forwards: Vec<ForwardSpec>,
    x11: X11ShareKey,
    /// Agent forwarding is a grant of the whole connection: a tab that did not ask for it must
    /// never share a transport that carries it (and the other way round).
    forward_agent: bool,
    auth_fingerprint: AuthFingerprint,
}

impl SshShareKey {
    /// Build a pooling key from `opts` and credential digest `auth`.
    ///
    /// Returns `None` if the connection MUST remain isolated and unpooled:
    /// - `opts.session_trust.is_some()` (Private / temporary host-key isolation)
    /// - empty target host
    /// - any hop has `ask_user == true` (the authenticated user name is not yet fixed)
    pub fn from_options(opts: &ConnectOptions, auth: &AuthMaterial) -> Option<Self> {
        if opts.session_trust.is_some()
            || opts.target.host.trim().is_empty()
            || opts.target.ask_user
            || opts.jumps.iter().any(|j| j.ask_user)
        {
            return None;
        }
        let target = endpoint_key(opts, &opts.target);
        let jumps = opts.jumps.iter().map(|ep| endpoint_key(opts, ep)).collect();
        let proxy = opts.proxy.as_ref().map(proxy_key);
        let forwards = opts.forwards.iter().map(canonical_forward).collect();
        let x11 = if opts.forward_x11 {
            X11ShareKey {
                forward_x11: true,
                forward_x11_trusted: opts.forward_x11_trusted,
                forward_x11_timeout_secs: opts.forward_x11_timeout_secs,
                x11_display: opts.x11_display.clone(),
                x11_xauthority: opts.x11_xauthority.as_deref().map(canonical_path),
                allow_remote_display: opts.allow_remote_display,
                xauth_location: opts.xauth_location.as_deref().map(canonical_path),
            }
        } else {
            X11ShareKey {
                forward_x11: false,
                forward_x11_trusted: false,
                forward_x11_timeout_secs: None,
                x11_display: None,
                x11_xauthority: None,
                allow_remote_display: false,
                xauth_location: None,
            }
        };
        Some(SshShareKey {
            target,
            jumps,
            proxy,
            keepalive_interval_secs: opts.keepalive_interval_secs.filter(|s| *s > 0),
            keepalive_max: opts.keepalive_max.max(1),
            connect_timeout_secs: opts.connect_timeout_secs.max(1),
            legacy_algorithms: opts.legacy_algorithms,
            forwards,
            x11,
            forward_agent: opts.forward_agent,
            auth_fingerprint: auth.fingerprint(),
        })
    }

    /// True if an active connection with key `self` can safely serve an SFTP subsystem channel for
    /// a Files view whose transport options produced `files_key`.
    ///
    /// Matches identically on target, jump chain, proxy, auth fingerprint, host-key verification
    /// policies, keepalives/timeouts, and algorithm preferences, while allowing X11 and startup
    /// forward differences (since SFTP opens a pure subsystem channel with no PTY/X11 and does
    /// not bind port forwards).
    pub fn matches_for_sftp(&self, files_key: &SshShareKey) -> bool {
        self.target == files_key.target
            && self.jumps == files_key.jumps
            && self.proxy == files_key.proxy
            && self.keepalive_interval_secs == files_key.keepalive_interval_secs
            && self.keepalive_max == files_key.keepalive_max
            && self.connect_timeout_secs == files_key.connect_timeout_secs
            && self.legacy_algorithms == files_key.legacy_algorithms
            && self.auth_fingerprint == files_key.auth_fingerprint
    }

    /// True if the connection this key describes carries X11 or agent forwarding. Forwarding is a
    /// grant of the whole connection (the server opens X11 and agent channels on it, with no way
    /// to tell which shell they belong to), so such a connection belongs to the one tab that
    /// asked: the pool never hands it to another request and never registers it.
    pub fn grants_forwarding(&self) -> bool {
        self.x11.forward_x11 || self.forward_agent
    }

    /// Canonical target host for display/diagnostics (non-secret).
    pub fn target_host(&self) -> &str {
        &self.target.host
    }

    pub fn target_port(&self) -> u16 {
        self.target.port
    }

    pub fn target_user(&self) -> &str {
        &self.target.user
    }
}

fn canonical_host(host: &str) -> String {
    let trimmed = host.trim();
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    if let Ok(ip) = unbracketed.parse::<IpAddr>() {
        return ip.to_string();
    }
    unbracketed.to_ascii_lowercase()
}

fn canonical_path(path: &Path) -> PathBuf {
    let expanded = expand_tilde(&path.to_string_lossy());
    let mut out = PathBuf::new();
    for comp in expanded.components() {
        match comp {
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        expanded
    } else {
        out
    }
}

fn endpoint_key(opts: &ConnectOptions, ep: &Endpoint) -> EndpointShareKey {
    let known = match ep.known_hosts.as_ref().or(opts.known_hosts.as_ref()) {
        Some(p) => canonical_path(p),
        None => canonical_path(&crate::platform::default_known_hosts()),
    };
    EndpointShareKey {
        host: canonical_host(&ep.host),
        port: ep.port,
        user: ep.user.clone(),
        auth: ep.auth.clone(),
        identity_files: ep
            .identity_files
            .iter()
            .map(|p| canonical_path(p))
            .collect(),
        certificate_files: ep
            .certificate_files
            .iter()
            .map(|p| canonical_path(p))
            .collect(),
        identities_only: ep.identities_only,
        agent_socket: ep.agent_socket.as_deref().map(canonical_path),
        known_hosts: known,
        strict_host_key_checking: ep
            .strict_host_key_checking
            .unwrap_or(opts.strict_host_key_checking),
        hash_known_hosts: ep.hash_known_hosts.unwrap_or(opts.hash_known_hosts),
        host_key_alias: ep.host_key_alias.as_deref().map(canonical_host),
    }
}

fn proxy_key(proxy: &Proxy) -> ProxyShareKey {
    match proxy {
        Proxy::Socks5 {
            host,
            port,
            username,
            password,
        } => ProxyShareKey::Socks5 {
            host: canonical_host(host),
            port: *port,
            username: username.clone(),
            password: password
                .as_ref()
                .map(|s| AuthDigest::compute(b"opts-proxy-socks5", b"", s.expose().as_bytes())),
        },
        Proxy::HttpConnect {
            host,
            port,
            username,
            password,
        } => ProxyShareKey::HttpConnect {
            host: canonical_host(host),
            port: *port,
            username: username.clone(),
            password: password
                .as_ref()
                .map(|s| AuthDigest::compute(b"opts-proxy-http", b"", s.expose().as_bytes())),
        },
        Proxy::Command { command, name } => ProxyShareKey::Command {
            command: command.clone(),
            name: name.clone(),
        },
    }
}

fn canonical_forward(spec: &ForwardSpec) -> ForwardSpec {
    match spec {
        ForwardSpec::Local {
            bind_host,
            bind_port,
            dest_host,
            dest_port,
        } => ForwardSpec::Local {
            bind_host: bind_host.as_deref().map(canonical_host),
            bind_port: *bind_port,
            dest_host: canonical_host(dest_host),
            dest_port: *dest_port,
        },
        ForwardSpec::Remote {
            bind_host,
            bind_port,
            dest_host,
            dest_port,
        } => ForwardSpec::Remote {
            bind_host: bind_host.as_deref().map(canonical_host),
            bind_port: *bind_port,
            dest_host: canonical_host(dest_host),
            dest_port: *dest_port,
        },
        ForwardSpec::Dynamic {
            bind_host,
            bind_port,
        } => ForwardSpec::Dynamic {
            bind_host: bind_host.as_deref().map(canonical_host),
            bind_port: *bind_port,
        },
    }
}

fn spawn_detached<F>(fut: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(fut);
    } else {
        let _ = runtime::spawn(fut);
    }
}

fn try_spawn<F>(fut: F) -> Option<AbortHandle>
where
    F: Future<Output = ()> + Send + 'static,
{
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        Some(handle.spawn(fut).abort_handle())
    } else {
        runtime::spawn(fut).ok().map(|j| j.abort_handle())
    }
}

/// Whether [`SshConnectionPool::acquire_or_connect`] opened a new connection or reused a live one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcquireStatus {
    Connected,
    Reused,
}

/// Result of [`SshConnectionPool::acquire_or_connect`].
pub struct AcquiredSsh {
    pub lease: SharedSshLease,
    pub status: AcquireStatus,
}

#[derive(Clone)]
enum FlightOutcome {
    Ready(Weak<PoolEntry>),
    Failed(SshError),
    LeaderDropped,
    Detached,
}

#[cfg(feature = "pool-trace")]
impl FlightOutcome {
    /// The word the trace logs for this outcome (the spec's name for it).
    fn trace_name(&self) -> &'static str {
        match self {
            FlightOutcome::Ready(_) => "ready",
            FlightOutcome::Failed(_) => "Failed",
            FlightOutcome::LeaderDropped => "LeaderDropped",
            FlightOutcome::Detached => "Detached",
        }
    }
}

struct InFlight {
    id: u64,
    tx: watch::Sender<Option<FlightOutcome>>,
}

struct PoolEntry {
    id: u64,
    key: SshShareKey,
    conn: Arc<SshConnection>,
    leases_tx: watch::Sender<usize>,
}

/// Where one pooled transport is in its life. Every path that evicts, detaches, loses or
/// disconnects an entry moves it along this one enum under the pool lock, instead of editing
/// several maps and a flag. Phases only move forward: `Active`, `Draining`, `Disconnected`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryPhase {
    /// In the key index: hands out leases; disconnects politely when its last lease drops.
    Active,
    /// Out of the key index (replaced, detached, lending forbidden, transport lost): existing
    /// leases keep running, no new lease is handed out, the last one still disconnects politely.
    Draining,
    /// Already disconnected by us, or dead: no new lease, and nothing to disconnect when the last
    /// lease drops.
    Disconnected,
}

/// What the pool knows about one pooled transport besides its identity.
struct EntryRecord {
    entry: Weak<PoolEntry>,
    /// Active leases (shells, SFTP clients, forwards). The record goes when the last one drops.
    leases: usize,
    phase: EntryPhase,
    /// The task that evicts the entry when the transport is lost.
    watcher: Option<AbortHandle>,
}

struct UnpooledCounter {
    leases: Mutex<usize>,
    leases_tx: watch::Sender<usize>,
    lending_disabled: AtomicBool,
}

#[derive(Default)]
struct PoolState {
    next_id: u64,
    epoch: u64,
    /// Lookup by key: `Active` entries only.
    entries: HashMap<SshShareKey, Arc<PoolEntry>>,
    in_flight: HashMap<SshShareKey, InFlight>,
    /// One record per pooled entry that still has leases (draining and disconnected ones too),
    /// removed when its final lease drops. `close_all*()` walks it on shutdown.
    records: HashMap<u64, EntryRecord>,
    #[cfg(feature = "pool-trace")]
    trace: trace::TraceState,
}

impl PoolState {
    fn leases_of(&self, id: u64) -> usize {
        self.records.get(&id).map_or(0, |r| r.leases)
    }

    /// Count one more lease on `id`; `None` when it has no record (nothing may lease it).
    fn add_lease(&mut self, id: u64) -> Option<usize> {
        let r = self.records.get_mut(&id)?;
        r.leases += 1;
        Some(r.leases)
    }

    fn is_active(&self, id: u64) -> bool {
        self.records
            .get(&id)
            .is_some_and(|r| r.phase == EntryPhase::Active)
    }

    /// Take `id` out of future lookups: an `Active` entry becomes `Draining`, later phases stay.
    fn mark_draining(&mut self, id: u64) {
        if let Some(r) = self.records.get_mut(&id)
            && r.phase == EntryPhase::Active
        {
            r.phase = EntryPhase::Draining;
        }
    }

    /// `id` is disconnected by us, or dead: nothing to disconnect when its last lease drops.
    /// Returns its loss watcher for the caller to abort.
    fn mark_disconnected(&mut self, id: u64) -> Option<AbortHandle> {
        let r = self.records.get_mut(&id)?;
        r.phase = EntryPhase::Disconnected;
        r.watcher.take()
    }

    /// Stop `entry` lending and remove it from the key index if it is still the one there.
    fn detach(&mut self, entry: &PoolEntry) -> Option<Arc<PoolEntry>> {
        self.mark_draining(entry.id);
        let removed = if self
            .entries
            .get(&entry.key)
            .is_some_and(|e| e.id == entry.id)
        {
            self.entries.remove(&entry.key)
        } else {
            None
        };
        ptrace!(
            self,
            Some(&entry.key),
            "detach",
            eid = entry.id,
            was_index = removed.is_some()
        );
        removed
    }
}

struct PoolCore {
    state: Mutex<PoolState>,
}

impl Default for PoolCore {
    fn default() -> Self {
        Self {
            state: Mutex::new(PoolState::default()),
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl PoolCore {
    fn next_id(st: &mut PoolState) -> u64 {
        st.next_id = st.next_id.wrapping_add(1).max(1);
        st.next_id
    }

    fn insert_entry(
        self: &Arc<Self>,
        key: SshShareKey,
        conn: Arc<SshConnection>,
        flight_id: Option<u64>,
    ) -> SharedSshLease {
        self.insert_entry_if_epoch(None, key, conn, flight_id, TCall::NONE)
    }

    /// `call` is the acquire call that inserts (`TCall::NONE` for `register` and
    /// `register_if_epoch`, which log their own call here); only the trace uses it.
    fn insert_entry_if_epoch(
        self: &Arc<Self>,
        expected_epoch: Option<u64>,
        key: SshShareKey,
        conn: Arc<SshConnection>,
        flight_id: Option<u64>,
        call: TCall,
    ) -> SharedSshLease {
        let mut evicted_old: Option<(Arc<PoolEntry>, Option<AbortHandle>, bool)> = None;
        #[cfg(not(feature = "pool-trace"))]
        let _ = call;
        // A `register_if_epoch` call is one call of its own in the trace: `reg_begin` (the app read
        // the epoch before connecting), `insert`, `finish`. Plain `register` is outside the spec.
        #[cfg(feature = "pool-trace")]
        let (call, _call_end) = {
            let mut call = call;
            let mut end = None;
            if call == TCall::NONE && !key.grants_forwarding() {
                let mut st = lock(&self.state);
                if let Some(exp) = expected_epoch {
                    call = trace::new_call();
                    ptrace!(
                        &mut st,
                        Some(&key),
                        "reg_begin",
                        call = call.id(),
                        epoch = exp
                    );
                    end = Some(trace::CallEnd {
                        core: self.clone(),
                        key: key.clone(),
                        call,
                    });
                } else {
                    ptrace!(
                        &mut st,
                        None::<&SshShareKey>,
                        "unmodelled",
                        what = "register"
                    );
                }
            }
            (call, end)
        };
        let inserted = {
            let mut st = lock(&self.state);
            if key.grants_forwarding() {
                // Never pooled: see `SshShareKey::grants_forwarding`.
                None
            } else if let Some(exp) = expected_epoch
                && st.epoch != exp
            {
                ptrace!(
                    &mut st,
                    Some(&key),
                    "insert",
                    call = call.id(),
                    ok = false,
                    eid = 0u64,
                    old = 0u64,
                    old_closed = false
                );
                None
            } else {
                if let Some(fid) = flight_id
                    && st.in_flight.get(&key).is_some_and(|f| f.id == fid)
                {
                    st.in_flight.remove(&key);
                }
                #[cfg(feature = "pool-trace")]
                let mut traced_old = (0u64, false);
                if let Some(old) = st.entries.remove(&key) {
                    #[cfg(feature = "pool-trace")]
                    {
                        traced_old = (old.id, old.conn.is_closed());
                    }
                    st.mark_draining(old.id);
                    if st.leases_of(old.id) > 0 {
                        // Keep draining existing leases on `old`, just evict from future lookup.
                        evicted_old = None;
                    } else if let Some(rec) = st.records.remove(&old.id) {
                        let should_disc = rec.phase != EntryPhase::Disconnected;
                        evicted_old = Some((old, rec.watcher, should_disc));
                    }
                }
                let id = Self::next_id(&mut st);
                let (leases_tx, _) = watch::channel(1usize);
                let entry = Arc::new(PoolEntry {
                    id,
                    key: key.clone(),
                    conn: conn.clone(),
                    leases_tx,
                });
                st.entries.insert(key.clone(), entry.clone());
                conn.mark_pooled();
                let watcher = self.spawn_loss_watcher(id, key, &conn);
                st.records.insert(
                    id,
                    EntryRecord {
                        entry: Arc::downgrade(&entry),
                        leases: 1,
                        phase: EntryPhase::Active,
                        watcher,
                    },
                );
                ptrace!(
                    &mut st,
                    Some(&entry.key),
                    "insert",
                    call = call.id(),
                    ok = true,
                    eid = id,
                    old = traced_old.0,
                    old_closed = traced_old.1
                );
                Some(entry)
            }
        };
        if let Some((old, abort, should_disc)) = evicted_old {
            if let Some(a) = abort {
                a.abort();
            }
            if should_disc && !old.conn.is_closed() {
                let c = old.conn.clone();
                spawn_detached(async move {
                    c.disconnect().await;
                });
            }
        }
        match inserted {
            Some(entry) => SharedSshLease {
                inner: LeaseInner::Pooled {
                    core: self.clone(),
                    entry,
                },
            },
            None => SharedSshLease::unpooled(conn),
        }
    }

    fn spawn_loss_watcher(
        self: &Arc<Self>,
        entry_id: u64,
        key: SshShareKey,
        conn: &SshConnection,
    ) -> Option<AbortHandle> {
        let mut loss_rx = conn.subscribe_loss();
        let weak_core = Arc::downgrade(self);
        try_spawn(async move {
            loop {
                if loss_rx.borrow().is_some() {
                    break;
                }
                if loss_rx.changed().await.is_err() {
                    break;
                }
            }
            let Some(core) = weak_core.upgrade() else {
                return;
            };
            let removed = {
                let mut st = lock(&core.state);
                #[cfg(feature = "pool-trace")]
                let had_record = st.records.contains_key(&entry_id);
                if let Some(r) = st.records.get_mut(&entry_id) {
                    r.watcher = None;
                }
                let removed = if st.entries.get(&key).is_some_and(|e| e.id == entry_id) {
                    st.mark_draining(entry_id);
                    st.entries.remove(&key)
                } else {
                    None
                };
                ptrace!(
                    &mut st,
                    Some(&key),
                    "loss_watch",
                    eid = entry_id,
                    rec = had_record,
                    was_index = removed.is_some()
                );
                removed
            };
            drop(removed);
        })
    }

    fn try_lease_key(self: &Arc<Self>, key: &SshShareKey) -> Option<SharedSshLease> {
        let mut stale: Option<(Arc<PoolEntry>, Option<AbortHandle>)> = None;
        let lease = {
            let mut st = lock(&self.state);
            let entry = st.entries.get(key).cloned()?;
            if !st.is_active(entry.id) || entry.conn.is_closed() {
                #[cfg(feature = "pool-trace")]
                let was = trace::phase(&st, entry.id);
                st.entries.remove(key);
                let abort = st.mark_disconnected(entry.id);
                ptrace!(
                    &mut st,
                    Some(key),
                    "get_stale",
                    eid = entry.id,
                    phase = was,
                    closed = entry.conn.is_closed()
                );
                stale = Some((entry, abort));
                None
            } else {
                let n = st.add_lease(entry.id)?;
                let _ = entry.leases_tx.send(n);
                ptrace!(&mut st, Some(key), "get_hit", eid = entry.id, leases = n);
                Some(SharedSshLease {
                    inner: LeaseInner::Pooled {
                        core: self.clone(),
                        entry,
                    },
                })
            }
        };
        if let Some((entry, abort)) = stale {
            if let Some(a) = abort {
                a.abort();
            }
            drop(entry);
        }
        lease
    }

    /// `call` is the follower's acquire call (`TCall::NONE` for an observer); only the trace uses it.
    fn try_lease_entry(
        self: &Arc<Self>,
        entry: &Arc<PoolEntry>,
        call: TCall,
    ) -> Option<SharedSshLease> {
        #[cfg(not(feature = "pool-trace"))]
        let _ = call;
        if entry.conn.is_closed() {
            ptrace_lock!(
                self,
                Some(&entry.key),
                "lease_miss",
                call = call.id(),
                eid = entry.id,
                closed = true
            );
            return None;
        }
        let mut st = lock(&self.state);
        // Only an `Active` entry with a record lends: never one whose last lease already
        // initiated disconnect (no record), and never one that was detached (e.g. via
        // `detach_lease` or `detach_all`).
        if !st.is_active(entry.id) || entry.conn.is_closed() {
            ptrace!(
                &mut st,
                Some(&entry.key),
                "lease_miss",
                call = call.id(),
                eid = entry.id,
                closed = entry.conn.is_closed()
            );
            return None;
        }
        let n = st.add_lease(entry.id)?;
        let _ = entry.leases_tx.send(n);
        ptrace!(
            &mut st,
            Some(&entry.key),
            "lease_ok",
            call = call.id(),
            eid = entry.id,
            leases = n
        );
        Some(SharedSshLease {
            inner: LeaseInner::Pooled {
                core: self.clone(),
                entry: entry.clone(),
            },
        })
    }
}

/// Process-wide (or scoped) pool of live shared SSH connections.
///
/// Cheap to clone (`Arc`-backed) and safe to share across async tasks and UI threads.
#[derive(Clone, Default)]
pub struct SshConnectionPool {
    core: Arc<PoolCore>,
}

impl fmt::Debug for SshConnectionPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SshConnectionPool")
            .field("active_entries", &self.len())
            .field("in_flight", &self.in_flight_len())
            .field("total_leases", &self.total_leases())
            .finish()
    }
}

/// A login that failed, at the target or a jump host, where somebody who can be asked might
/// succeed.
fn wants_an_answer(e: &SshError) -> bool {
    match e {
        SshError::Jump { source, .. } => wants_an_answer(source),
        SshError::AuthFailed { .. } | SshError::KeyLoad { .. } => true,
        _ => false,
    }
}

struct FlightGuard<'a> {
    core: &'a Arc<PoolCore>,
    key: SshShareKey,
    id: u64,
    start_epoch: u64,
    tx: watch::Sender<Option<FlightOutcome>>,
    finished: bool,
    /// The leader's acquire call, for the trace.
    #[cfg_attr(not(feature = "pool-trace"), allow(dead_code))]
    call: TCall,
}

impl Drop for FlightGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let (removed, outcome) = {
                let mut st = lock(&self.core.state);
                let removed = if st.in_flight.get(&self.key).is_some_and(|f| f.id == self.id) {
                    st.in_flight.remove(&self.key)
                } else {
                    None
                };
                let outcome = if st.epoch != self.start_epoch {
                    FlightOutcome::Detached
                } else {
                    FlightOutcome::LeaderDropped
                };
                ptrace!(
                    &mut st,
                    Some(&self.key),
                    "lead_err",
                    call = self.call.id(),
                    outcome = outcome.trace_name()
                );
                (removed, outcome)
            };
            drop(removed);
            let _ = self.tx.send(Some(outcome));
        }
    }
}

impl SshConnectionPool {
    pub fn new() -> Self {
        Self::default()
    }

    /// Monotonic generation counter incremented whenever `detach_all()` or `close_all*()` runs.
    /// Callers doing post-connect registration (e.g. `ask_user`) can pass this to
    /// [`register_if_epoch`](Self::register_if_epoch) to avoid re-populating a pool that was
    /// cleared while connecting.
    pub fn epoch(&self) -> u64 {
        lock(&self.core.state).epoch
    }

    /// The epoch a follower reads after its wait ended without a lease (`kind` is the outcome it
    /// woke with); the trace logs the wake-up at that read.
    #[cfg_attr(not(feature = "pool-trace"), allow(unused_variables))]
    fn epoch_after_retry(&self, call: TCall, key: &SshShareKey, kind: &'static str) -> u64 {
        let mut st = lock(&self.core.state);
        ptrace!(
            &mut st,
            Some(key),
            "follow_retry",
            call = call.id(),
            outcome = kind
        );
        st.epoch
    }

    /// Number of currently pooled live connections available for reuse.
    pub fn len(&self) -> usize {
        lock(&self.core.state).entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Number of connections currently in the middle of establishing.
    pub fn in_flight_len(&self) -> usize {
        lock(&self.core.state).in_flight.len()
    }

    /// Total active leases across all pooled (and draining detached) entries.
    pub fn total_leases(&self) -> usize {
        lock(&self.core.state)
            .records
            .values()
            .map(|r| r.leases)
            .sum()
    }

    /// Look up an existing healthy pooled connection by `key`, returning a fresh lease.
    /// Automatically evicts a dead/closed entry if discovered.
    pub fn get(&self, key: &SshShareKey) -> Option<SharedSshLease> {
        self.core.try_lease_key(key)
    }

    /// Register an already-established `SshConnection` under `key`, returning its first lease.
    pub fn register(&self, key: SshShareKey, conn: Arc<SshConnection>) -> SharedSshLease {
        self.core.insert_entry(key, conn, None)
    }

    /// Register an already-established `SshConnection` under `key` ONLY if `epoch()` still equals
    /// `expected_epoch`. If the pool was detached/closed in the meantime, returns an unpooled lease
    /// without inserting into the pool.
    pub fn register_if_epoch(
        &self,
        expected_epoch: u64,
        key: SshShareKey,
        conn: Arc<SshConnection>,
    ) -> SharedSshLease {
        self.core
            .insert_entry_if_epoch(Some(expected_epoch), key, conn, None, TCall::NONE)
    }

    /// Acquire a live pooled lease for `key`, or establish a new connection once via `connect`.
    ///
    /// Concurrent callers with equal `key` coalesce onto the single in-flight connection attempt
    /// instead of opening duplicate TCP/SSH handshakes and prompting the user twice.
    pub async fn acquire_or_connect<F, Fut>(
        &self,
        key: SshShareKey,
        connect: F,
    ) -> Result<AcquiredSsh, SshError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<SshConnection, SshError>>,
    {
        self.acquire_or_connect_with_wait(key, connect, || {}).await
    }

    /// Like [`acquire_or_connect`](Self::acquire_or_connect), invoking `on_wait` the first time this
    /// caller waits as a Follower behind an in-flight Leader connection attempt.
    pub async fn acquire_or_connect_with_wait<F, Fut, W>(
        &self,
        key: SshShareKey,
        connect: F,
        on_wait: W,
    ) -> Result<AcquiredSsh, SshError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<SshConnection, SshError>>,
        W: FnMut(),
    {
        self.acquire_or_connect_with_wait_if(key, connect, on_wait, |_| true)
            .await
    }

    /// Like [`acquire_or_connect_with_wait`](Self::acquire_or_connect_with_wait), evaluating
    /// `should_pool(&conn)` after the Leader connects and **before** inserting the connection into
    /// the pool or waking Followers with `Ready`. When `should_pool` returns `false` (e.g. a saved
    /// password was refused and an interactive password was used), the connection is returned as
    /// unpooled and waiting Followers receive `Detached` so they never reuse the stale-key entry.
    pub async fn acquire_or_connect_with_wait_if<F, Fut, W, P>(
        &self,
        key: SshShareKey,
        connect: F,
        on_wait: W,
        should_pool: P,
    ) -> Result<AcquiredSsh, SshError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<SshConnection, SshError>>,
        W: FnMut(),
        P: FnOnce(&SshConnection) -> bool,
    {
        self.acquire(key, connect, on_wait, should_pool, false)
            .await
    }

    /// [`acquire_or_connect_with_wait_if`](Self::acquire_or_connect_with_wait_if) for a caller
    /// whose login cannot ask anybody (a [`Prompter`](super::prompter::Prompter) that is not
    /// interactive). When such a Leader is refused for want of a login answer, Followers are
    /// not failed with it: one of them takes over and can ask.
    pub async fn acquire_or_connect_unattended_if<F, Fut, P>(
        &self,
        key: SshShareKey,
        connect: F,
        should_pool: P,
    ) -> Result<AcquiredSsh, SshError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<SshConnection, SshError>>,
        P: FnOnce(&SshConnection) -> bool,
    {
        self.acquire(key, connect, || {}, should_pool, true).await
    }

    async fn acquire<F, Fut, W, P>(
        &self,
        key: SshShareKey,
        connect: F,
        mut on_wait: W,
        should_pool: P,
        unattended: bool,
    ) -> Result<AcquiredSsh, SshError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<SshConnection, SshError>>,
        W: FnMut(),
        P: FnOnce(&SshConnection) -> bool,
    {
        #[cfg(not(feature = "pool-trace"))]
        let start_epoch = self.epoch();
        // The trace logs `begin` under the same lock hold that reads the epoch, and `finish`
        // however this call ends (also when its future is dropped).
        #[cfg(feature = "pool-trace")]
        let (start_epoch, call, _call_end) = {
            let mut st = lock(&self.core.state);
            let (epoch, call) = trace::begin(&mut st, &key);
            (
                epoch,
                call,
                trace::CallEnd {
                    core: self.core.clone(),
                    key: key.clone(),
                    call,
                },
            )
        };
        #[cfg(not(feature = "pool-trace"))]
        let call = TCall::NONE;
        let mut connect = Some(connect);
        let mut should_pool = Some(should_pool);
        let mut waited = false;
        let run_unpooled = loop {
            enum Step {
                Hit(SharedSshLease),
                Follower(watch::Receiver<Option<FlightOutcome>>),
                Leader(u64, watch::Sender<Option<FlightOutcome>>),
                Retry,
                Unpooled,
            }
            let mut stale: Option<(Arc<PoolEntry>, Option<AbortHandle>)> = None;
            let step = {
                let mut st = lock(&self.core.state);
                if st.epoch != start_epoch || key.grants_forwarding() {
                    ptrace!(&mut st, Some(&key), "unpooled", call = call.id());
                    Step::Unpooled
                } else if let Some(entry) = st.entries.get(&key).cloned() {
                    let lendable = st.is_active(entry.id) && !entry.conn.is_closed();
                    match lendable.then(|| st.add_lease(entry.id)).flatten() {
                        Some(n) => {
                            let _ = entry.leases_tx.send(n);
                            ptrace!(
                                &mut st,
                                Some(&key),
                                "hit",
                                call = call.id(),
                                eid = entry.id,
                                leases = n
                            );
                            Step::Hit(SharedSshLease {
                                inner: LeaseInner::Pooled {
                                    core: self.core.clone(),
                                    entry,
                                },
                            })
                        }
                        None => {
                            #[cfg(feature = "pool-trace")]
                            let was = trace::phase(&st, entry.id);
                            st.entries.remove(&key);
                            let abort = st.mark_disconnected(entry.id);
                            ptrace!(
                                &mut st,
                                Some(&key),
                                "retry",
                                call = call.id(),
                                eid = entry.id,
                                phase = was,
                                closed = entry.conn.is_closed()
                            );
                            stale = Some((entry, abort));
                            Step::Retry
                        }
                    }
                } else if let Some(rx) = st.in_flight.get(&key).map(|f| f.tx.subscribe()) {
                    ptrace!(&mut st, Some(&key), "follower", call = call.id());
                    Step::Follower(rx)
                } else {
                    let id = PoolCore::next_id(&mut st);
                    let (tx, _rx) = watch::channel(None);
                    st.in_flight
                        .insert(key.clone(), InFlight { id, tx: tx.clone() });
                    ptrace!(&mut st, Some(&key), "leader", call = call.id());
                    Step::Leader(id, tx)
                }
            };
            // Always clean up stale entry before proceeding.
            if let Some((entry, abort)) = stale {
                if let Some(a) = abort {
                    a.abort();
                }
                drop(entry);
            }

            match step {
                Step::Unpooled => break true,
                Step::Retry => continue,
                Step::Hit(lease) => {
                    return Ok(AcquiredSsh {
                        lease,
                        status: AcquireStatus::Reused,
                    });
                }
                Step::Follower(mut rx) => {
                    if !waited {
                        waited = true;
                        on_wait();
                    }
                    let outcome = loop {
                        if let Some(v) = rx.borrow().clone() {
                            break v;
                        }
                        if rx.changed().await.is_err() {
                            break FlightOutcome::LeaderDropped;
                        }
                    };
                    match outcome {
                        FlightOutcome::Ready(weak) => {
                            if let Some(entry) = weak.upgrade()
                                && let Some(lease) = self.core.try_lease_entry(&entry, call)
                            {
                                return Ok(AcquiredSsh {
                                    lease,
                                    status: AcquireStatus::Reused,
                                });
                            }
                            if self.epoch_after_retry(call, &key, "Ready") != start_epoch {
                                break true;
                            }
                            // Entry closed or was detached between publish and lease: retry loop.
                            continue;
                        }
                        FlightOutcome::Detached => {
                            ptrace_lock!(
                                self.core,
                                Some(&key),
                                "follow_end",
                                call = call.id(),
                                outcome = "Detached"
                            );
                            break true;
                        }
                        FlightOutcome::Failed(err) => {
                            ptrace_lock!(
                                self.core,
                                Some(&key),
                                "follow_end",
                                call = call.id(),
                                outcome = "Failed"
                            );
                            return Err(err);
                        }
                        FlightOutcome::LeaderDropped => {
                            if self.epoch_after_retry(call, &key, "LeaderDropped") != start_epoch {
                                break true;
                            }
                            continue;
                        }
                    }
                }
                Step::Leader(id, tx) => {
                    let mut guard = FlightGuard {
                        core: &self.core,
                        key: key.clone(),
                        id,
                        start_epoch,
                        tx: tx.clone(),
                        finished: false,
                        call,
                    };
                    let res = (connect.take().expect("connect called once"))().await;
                    match res {
                        Ok(conn) => {
                            let conn = Arc::new(conn);
                            ptrace_lock!(self.core, Some(&key), "lead_ok", call = call.id());
                            let pool_it = should_pool.take().is_none_or(|f| f(&conn));
                            if !pool_it {
                                guard.finished = true;
                                let removed = {
                                    let mut st = lock(&self.core.state);
                                    let removed =
                                        if st.in_flight.get(&key).is_some_and(|f| f.id == id) {
                                            st.in_flight.remove(&key)
                                        } else {
                                            None
                                        };
                                    ptrace!(&mut st, Some(&key), "not_pooled", call = call.id());
                                    removed
                                };
                                drop(removed);
                                let _ = tx.send(Some(FlightOutcome::Detached));
                                return Ok(AcquiredSsh {
                                    lease: SharedSshLease::unpooled(conn),
                                    status: AcquireStatus::Connected,
                                });
                            }
                            // Check if our in-flight entry is still live and epoch has not changed
                            // (e.g., `detach_all()` did not clear the pool while awaiting).
                            let still_pooled = {
                                let mut st = lock(&self.core.state);
                                let ok = st.epoch == start_epoch
                                    && st.in_flight.get(&key).is_some_and(|f| f.id == id);
                                ptrace!(
                                    &mut st,
                                    Some(&key),
                                    "still_pooled",
                                    call = call.id(),
                                    ok = ok
                                );
                                ok
                            };
                            guard.finished = true;
                            if still_pooled {
                                let lease = self.core.insert_entry_if_epoch(
                                    Some(start_epoch),
                                    key,
                                    conn,
                                    Some(id),
                                    call,
                                );
                                if lease.is_pooled() {
                                    let weak = match &lease.inner {
                                        LeaseInner::Pooled { entry, .. } => Arc::downgrade(entry),
                                        LeaseInner::Unpooled { .. } => Weak::new(),
                                    };
                                    let _ = tx.send(Some(FlightOutcome::Ready(weak)));
                                } else {
                                    let _ = tx.send(Some(FlightOutcome::Detached));
                                }
                                return Ok(AcquiredSsh {
                                    lease,
                                    status: AcquireStatus::Connected,
                                });
                            }
                            let _ = tx.send(Some(FlightOutcome::Detached));
                            return Ok(AcquiredSsh {
                                lease: SharedSshLease::unpooled(conn),
                                status: AcquireStatus::Connected,
                            });
                        }
                        Err(e) => {
                            guard.finished = true;
                            let (removed, outcome) = {
                                let mut st = lock(&self.core.state);
                                let removed = if st.in_flight.get(&key).is_some_and(|f| f.id == id)
                                {
                                    st.in_flight.remove(&key)
                                } else {
                                    None
                                };
                                let outcome = if st.epoch != start_epoch {
                                    FlightOutcome::Detached
                                } else if matches!(e, SshError::Cancelled)
                                    || (unattended && wants_an_answer(&e))
                                {
                                    // Cancelled prompt/connect lets waiting Followers promote and prompt
                                    // independently instead of failing all queued panes together.
                                    FlightOutcome::LeaderDropped
                                } else {
                                    FlightOutcome::Failed(e.clone())
                                };
                                ptrace!(
                                    &mut st,
                                    Some(&key),
                                    "lead_err",
                                    call = call.id(),
                                    outcome = outcome.trace_name()
                                );
                                (removed, outcome)
                            };
                            drop(removed);
                            let _ = tx.send(Some(outcome));
                            return Err(e);
                        }
                    }
                }
            }
        };
        debug_assert!(run_unpooled);
        let conn = (connect.take().expect("connect called once"))().await?;
        Ok(AcquiredSsh {
            lease: SharedSshLease::unpooled(Arc::new(conn)),
            status: AcquireStatus::Connected,
        })
    }

    /// Remove `key` from the pool so future connects open a new transport. Existing leases on the
    /// evicted connection keep running until their panes/channels close. Returns true if an entry
    /// was removed.
    pub fn evict(&self, key: &SshShareKey) -> bool {
        let removed = {
            let mut st = lock(&self.core.state);
            let removed = st.entries.remove(key);
            if let Some(e) = &removed {
                st.mark_draining(e.id);
                ptrace!(&mut st, Some(key), "evict", eid = e.id);
            }
            removed
        };
        let found = removed.is_some();
        drop(removed);
        found
    }

    /// Remove `entry` from future pool lookups ONLY if `entry` is currently the active pooled
    /// entry for its key. Existing sibling leases continue uninterrupted; once all leases drop,
    /// the detached connection still disconnects politely.
    pub fn detach_lease(&self, lease: &SharedSshLease) -> bool {
        let LeaseInner::Pooled { core, entry } = &lease.inner else {
            return false;
        };
        if !Arc::ptr_eq(core, &self.core) {
            return false;
        }
        let removed = lock(&self.core.state).detach(entry);
        let detached = removed.is_some();
        drop(removed);
        detached
    }

    /// Evict every pooled entry and cancel any pending in-flight coalescing (e.g. on vault lock).
    /// Already-open sessions continue uninterrupted until their channels close; nothing cached in
    /// the pool remains available for new connections.
    pub fn detach_all(&self) {
        let (drained_entries, drained_flights): (Vec<_>, Vec<_>) = {
            let mut st = lock(&self.core.state);
            st.epoch = st.epoch.wrapping_add(1);
            let entries: Vec<_> = st.entries.drain().map(|(_, v)| v).collect();
            for r in st.records.values_mut() {
                if r.phase == EntryPhase::Active {
                    r.phase = EntryPhase::Draining;
                }
            }
            let flights = st.in_flight.drain().map(|(_, f)| f).collect();
            ptrace!(&mut st, None::<&SshShareKey>, "detach_all");
            (entries, flights)
        };
        for f in drained_flights {
            let _ = f.tx.send(Some(FlightOutcome::Detached));
        }
        drop(drained_entries);
    }

    /// Evict every pooled entry and disconnect all live connections immediately (including any
    /// previously detached entries that still have active leases).
    pub async fn close_all(&self) {
        let (targets, aborts, flights) = self.take_all_for_disconnect();
        for f in flights {
            let _ = f.tx.send(Some(FlightOutcome::Detached));
        }
        for a in aborts {
            a.abort();
        }
        for conn in targets {
            conn.disconnect().await;
        }
    }

    /// Non-blocking version of [`close_all`](Self::close_all) for synchronous teardown hooks (e.g.
    /// UI quit handlers): clears the pool immediately and disconnects each connection on the SSH
    /// runtime.
    pub fn close_all_in_background(&self) {
        let (targets, aborts, flights) = self.take_all_for_disconnect();
        for f in flights {
            let _ = f.tx.send(Some(FlightOutcome::Detached));
        }
        for a in aborts {
            a.abort();
        }
        for conn in targets {
            spawn_detached(async move {
                conn.disconnect().await;
            });
        }
    }

    fn take_all_for_disconnect(
        &self,
    ) -> (Vec<Arc<SshConnection>>, Vec<AbortHandle>, Vec<InFlight>) {
        let mut st = lock(&self.core.state);
        st.epoch = st.epoch.wrapping_add(1);
        let entries: Vec<Arc<PoolEntry>> = st.entries.drain().map(|(_, v)| v).collect();
        let mut conns = Vec::with_capacity(entries.len());
        let mut aborts = Vec::new();
        for entry in entries {
            if let Some(a) = st.mark_disconnected(entry.id) {
                aborts.push(a);
            }
            conns.push(entry.conn.clone());
        }
        // Draining entries (detached, but with leases still running) are disconnected too.
        for r in st.records.values_mut() {
            if r.phase == EntryPhase::Disconnected {
                continue;
            }
            r.phase = EntryPhase::Disconnected;
            if let Some(a) = r.watcher.take() {
                aborts.push(a);
            }
            if let Some(entry) = r.entry.upgrade() {
                conns.push(entry.conn.clone());
            }
        }
        let flights = st.in_flight.drain().map(|(_, f)| f).collect();
        ptrace!(&mut st, None::<&SshShareKey>, "close_all");
        (conns, aborts, flights)
    }
}

enum LeaseInner {
    Pooled {
        core: Arc<PoolCore>,
        entry: Arc<PoolEntry>,
    },
    Unpooled {
        conn: Arc<SshConnection>,
        counter: Arc<UnpooledCounter>,
    },
}

/// Reference-counted lease on an [`SshConnection`] (either pooled or standalone).
///
/// Each active terminal shell, SFTP client, and port forward holds a [`SharedSshLease`].
/// Dropping the last lease closes/disconnects a pooled transport cleanly (and drops an unpooled
/// transport). Closing one pane or exiting one shell only drops its own lease and leaves sibling
/// channels untouched.
pub struct SharedSshLease {
    inner: LeaseInner,
}

impl fmt::Debug for SharedSshLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedSshLease")
            .field("peer", &self.conn().peer())
            .field("pooled", &self.is_pooled())
            .field("leases", &self.lease_count())
            .finish()
    }
}

impl Clone for SharedSshLease {
    fn clone(&self) -> Self {
        match &self.inner {
            LeaseInner::Pooled { core, entry } => {
                let mut st = lock(&core.state);
                // A live lease always has its record; the count is only ever missing for a
                // transport the pool already dropped, where there is nothing left to count.
                let counted = st.add_lease(entry.id);
                let n = counted.unwrap_or(1);
                let _ = entry.leases_tx.send(n);
                ptrace!(
                    &mut st,
                    Some(&entry.key),
                    "clone",
                    eid = entry.id,
                    rec = counted.is_some(),
                    leases = n
                );
                SharedSshLease {
                    inner: LeaseInner::Pooled {
                        core: core.clone(),
                        entry: entry.clone(),
                    },
                }
            }
            LeaseInner::Unpooled { conn, counter } => {
                {
                    let mut leases = lock(&counter.leases);
                    *leases += 1;
                    let _ = counter.leases_tx.send(*leases);
                }
                SharedSshLease {
                    inner: LeaseInner::Unpooled {
                        conn: conn.clone(),
                        counter: counter.clone(),
                    },
                }
            }
        }
    }
}

impl Drop for SharedSshLease {
    fn drop(&mut self) {
        let cleanup: Option<(Arc<PoolEntry>, Option<AbortHandle>, bool)> = match &self.inner {
            LeaseInner::Pooled { core, entry } => {
                let mut st = lock(&core.state);
                let remaining = match st.records.get_mut(&entry.id) {
                    Some(r) if r.leases > 1 => {
                        r.leases -= 1;
                        r.leases
                    }
                    _ => 0,
                };
                let _ = entry.leases_tx.send(remaining);
                if remaining == 0 {
                    if st.entries.get(&entry.key).is_some_and(|e| e.id == entry.id) {
                        st.entries.remove(&entry.key);
                    }
                    let (abort, should_disconnect) = match st.records.remove(&entry.id) {
                        Some(r) => (r.watcher, r.phase != EntryPhase::Disconnected),
                        None => (None, false),
                    };
                    ptrace!(
                        &mut st,
                        Some(&entry.key),
                        "drop",
                        eid = entry.id,
                        leases = 0u64,
                        closed = entry.conn.is_closed()
                    );
                    Some((entry.clone(), abort, should_disconnect))
                } else {
                    ptrace!(
                        &mut st,
                        Some(&entry.key),
                        "drop",
                        eid = entry.id,
                        leases = remaining,
                        closed = false
                    );
                    None
                }
            }
            LeaseInner::Unpooled { conn, counter } => {
                let prev = {
                    let mut leases = lock(&counter.leases);
                    let prev = *leases;
                    *leases = prev.saturating_sub(1);
                    let _ = counter.leases_tx.send(*leases);
                    prev
                };
                if prev == 1 && conn.carries_forwarding() && !conn.is_closed() {
                    // The last holder of a connection that carries a forwarding grant is gone
                    // (the tab's shell ended). The tab can no longer reach the connection to stop
                    // forwarding, and anything else still holding an `Arc` must not keep the grant
                    // alive: stop forwarding (open X11 channels close, later ones are refused),
                    // give the closes a moment to go out, then disconnect.
                    conn.x11_halt();
                    conn.stop_agent_forward();
                    let conn = conn.clone();
                    spawn_detached(async move {
                        for _ in 0..50 {
                            if conn.x11_status().is_none_or(|s| s.open_windows == 0) {
                                break;
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                        }
                        conn.disconnect().await;
                    });
                }
                None
            }
        };
        if let Some((entry, abort, should_disconnect)) = cleanup {
            if let Some(a) = abort {
                a.abort();
            }
            if should_disconnect && !entry.conn.is_closed() {
                let conn = entry.conn.clone();
                spawn_detached(async move {
                    conn.disconnect().await;
                });
            }
        }
    }
}

impl Deref for SharedSshLease {
    type Target = SshConnection;

    fn deref(&self) -> &Self::Target {
        self.conn()
    }
}

impl SharedSshLease {
    /// Wrap a connection in an unpooled lease (used when connection sharing is disabled, for
    /// private/temporary tabs, or when explicitly requesting a fresh independent connection).
    pub fn unpooled(conn: Arc<SshConnection>) -> Self {
        let (leases_tx, _) = watch::channel(1usize);
        SharedSshLease {
            inner: LeaseInner::Unpooled {
                conn,
                counter: Arc::new(UnpooledCounter {
                    leases: Mutex::new(1),
                    leases_tx,
                    lending_disabled: AtomicBool::new(false),
                }),
            },
        }
    }

    /// Borrow the underlying [`Arc<SshConnection>`]. Callers should retain a [`SharedSshLease`]
    /// rather than cloning the bare `Arc<SshConnection>` when keeping the connection alive.
    pub fn conn(&self) -> &Arc<SshConnection> {
        match &self.inner {
            LeaseInner::Pooled { entry, .. } => &entry.conn,
            LeaseInner::Unpooled { conn, .. } => conn,
        }
    }

    pub fn is_pooled(&self) -> bool {
        matches!(self.inner, LeaseInner::Pooled { .. })
    }

    pub fn key(&self) -> Option<&SshShareKey> {
        match &self.inner {
            LeaseInner::Pooled { entry, .. } => Some(&entry.key),
            LeaseInner::Unpooled { .. } => None,
        }
    }

    /// Current active lease count sharing this transport (1 when sole owner; >=2 when multiplexed).
    pub fn lease_count(&self) -> usize {
        match &self.inner {
            LeaseInner::Pooled { core, entry } => lock(&core.state).leases_of(entry.id),
            LeaseInner::Unpooled { counter, .. } => *lock(&counter.leases),
        }
    }

    pub fn is_shared(&self) -> bool {
        self.lease_count() > 1
    }

    /// Watch changes to [`lease_count`](Self::lease_count) without holding an extra lease.
    pub fn subscribe_count(&self) -> watch::Receiver<usize> {
        match &self.inner {
            LeaseInner::Pooled { entry, .. } => entry.leases_tx.subscribe(),
            LeaseInner::Unpooled { counter, .. } => counter.leases_tx.subscribe(),
        }
    }

    /// Subscribe to transport loss notifications without holding an `Arc<SshConnection>`.
    pub fn subscribe_loss(&self) -> watch::Receiver<Option<SshError>> {
        self.conn().subscribe_loss()
    }

    /// Non-owning weak observer for UI status/badges or borrowing an active lease for SFTP.
    pub fn observer(&self) -> SharedSshObserver {
        match &self.inner {
            LeaseInner::Pooled { core, entry } => SharedSshObserver {
                inner: ObserverInner::Pooled {
                    core: Arc::downgrade(core),
                    entry: Arc::downgrade(entry),
                },
            },
            LeaseInner::Unpooled { conn, counter } => SharedSshObserver {
                inner: ObserverInner::Unpooled {
                    conn: Arc::downgrade(conn),
                    counter: Arc::downgrade(counter),
                },
            },
        }
    }

    /// Detach this lease's connection from future pool lookups (existing leases keep running).
    /// Returns `true` if it was the active pooled entry for its key.
    pub fn detach(&self) -> bool {
        let LeaseInner::Pooled { core, entry } = &self.inner else {
            return false;
        };
        let removed = lock(&core.state).detach(entry);
        let ok = removed.is_some();
        drop(removed);
        ok
    }

    /// Open a shell or startup command channel on this connection, keeping this lease alive for the
    /// lifetime of the running channel.
    pub async fn open_shell(
        &self,
        opts: &ShellOptions,
    ) -> Result<(ShellSession, mpsc::Receiver<ShellEvent>), SshError> {
        let (shell, rx) = self.conn().open_shell(opts).await?;
        let owned = shell.with_owner(Arc::new(self.clone()));
        Ok((owned, rx))
    }

    /// Open a shell or startup command channel on this connection, moving `self` directly into the
    /// channel owner slot without creating a temporary `+1` lease during handshake.
    pub async fn into_open_shell(
        self,
        opts: &ShellOptions,
    ) -> Result<(ShellSession, mpsc::Receiver<ShellEvent>), SshError> {
        let (shell, rx) = self.conn().open_shell(opts).await?;
        let owned = shell.with_owner(Arc::new(self));
        Ok((owned, rx))
    }

    /// Open an SFTP subsystem client on a new channel of this connection, keeping a lease alive
    /// until the last clone of [`SftpClient`] drops.
    pub async fn open_sftp(&self, opts: SftpOptions) -> Result<SftpClient, SftpError> {
        SftpClient::open_with_owner(self.conn(), opts, Arc::new(self.clone())).await
    }

    /// Open an SFTP subsystem client on a new channel of this connection, moving `self` directly
    /// into [`SftpClient`] without creating a temporary `+1` lease during handshake.
    pub async fn into_open_sftp(self, opts: SftpOptions) -> Result<SftpClient, SftpError> {
        let conn = self.conn().clone();
        SftpClient::open_with_owner(&conn, opts, Arc::new(self)).await
    }

    /// Start a port forward on this connection, keeping a lease alive until the returned
    /// [`LeasedForward`] is removed or dropped.
    pub async fn add_forward(&self, spec: ForwardSpec) -> Result<LeasedForward, SshError> {
        let id = self.conn().add_forward(spec).await?;
        Ok(LeasedForward {
            id: Some(id),
            lease: self.clone(),
        })
    }
}

#[derive(Clone)]
enum ObserverInner {
    Pooled {
        core: Weak<PoolCore>,
        entry: Weak<PoolEntry>,
    },
    Unpooled {
        conn: Weak<SshConnection>,
        counter: Weak<UnpooledCounter>,
    },
}

/// Non-owning observer of a [`SharedSshLease`]. Holds only weak references so storing it on a UI
/// view never prevents teardown when channels/panes finish.
#[derive(Clone)]
pub struct SharedSshObserver {
    inner: ObserverInner,
}

impl SharedSshObserver {
    /// Current active lease count sharing the observed connection (`0` once closed/dropped).
    pub fn lease_count(&self) -> usize {
        match &self.inner {
            ObserverInner::Pooled { core, entry } => {
                let (Some(core), Some(entry)) = (core.upgrade(), entry.upgrade()) else {
                    return 0;
                };
                lock(&core.state).leases_of(entry.id)
            }
            ObserverInner::Unpooled { counter, .. } => {
                counter.upgrade().map_or(0, |c| *lock(&c.leases))
            }
        }
    }

    /// Subscribe to transport loss notifications without holding an `Arc<SshConnection>`, or
    /// `None` if the observed connection has already been dropped.
    pub fn subscribe_loss(&self) -> Option<watch::Receiver<Option<SshError>>> {
        match &self.inner {
            ObserverInner::Pooled { entry, .. } => entry.upgrade().map(|e| e.conn.subscribe_loss()),
            ObserverInner::Unpooled { conn, .. } => conn.upgrade().map(|c| c.subscribe_loss()),
        }
    }

    /// True if the observed connection is dead or all leases have dropped.
    pub fn is_closed(&self) -> bool {
        match &self.inner {
            ObserverInner::Pooled { entry, .. } => {
                entry.upgrade().is_none_or(|e| e.conn.is_closed())
            }
            ObserverInner::Unpooled { conn, .. } => conn.upgrade().is_none_or(|c| c.is_closed()),
        }
    }

    /// The pooling key if this connection is pooled.
    pub fn share_key(&self) -> Option<SshShareKey> {
        match &self.inner {
            ObserverInner::Pooled { entry, .. } => entry.upgrade().map(|e| e.key.clone()),
            ObserverInner::Unpooled { .. } => None,
        }
    }

    /// Try to acquire a new [`SharedSshLease`] on the observed connection (e.g. opening SFTP from
    /// an active SSH pane) if the transport is still alive and has at least one active lease.
    pub fn try_lease(&self) -> Option<SharedSshLease> {
        match &self.inner {
            ObserverInner::Pooled { core, entry } => {
                let (core, entry) = (core.upgrade()?, entry.upgrade()?);
                core.try_lease_entry(&entry, TCall::NONE)
            }
            ObserverInner::Unpooled { conn, counter } => {
                let (conn, counter) = (conn.upgrade()?, counter.upgrade()?);
                if conn.is_closed() || counter.lending_disabled.load(Ordering::Acquire) {
                    return None;
                }
                let mut leases = lock(&counter.leases);
                if *leases == 0 || counter.lending_disabled.load(Ordering::Acquire) {
                    return None;
                }
                *leases += 1;
                let _ = counter.leases_tx.send(*leases);
                drop(leases);
                Some(SharedSshLease {
                    inner: LeaseInner::Unpooled { conn, counter },
                })
            }
        }
    }

    /// Detach the observed pooled connection from future pool lookups (does not drop active
    /// channels).
    pub fn detach(&self) -> bool {
        let ObserverInner::Pooled { core, entry } = &self.inner else {
            return false;
        };
        let (Some(core), Some(entry)) = (core.upgrade(), entry.upgrade()) else {
            return false;
        };
        let removed = lock(&core.state).detach(&entry);
        let ok = removed.is_some();
        drop(removed);
        ok
    }

    /// Forbid any future [`try_lease`](Self::try_lease) borrows from this observer (used on vault
    /// lock or when sharing is disabled, keeping the owner's own running channel alive).
    pub fn forbid_lending(&self) {
        match &self.inner {
            ObserverInner::Pooled { .. } => {
                let _ = self.detach();
            }
            ObserverInner::Unpooled { counter, .. } => {
                if let Some(counter) = counter.upgrade() {
                    let _g = lock(&counter.leases);
                    counter.lending_disabled.store(true, Ordering::Release);
                }
            }
        }
    }
}

/// An active port forward that retains a [`SharedSshLease`] until removed or dropped.
///
/// Keeping this alongside a forward ensures closing sibling shell panes does not tear down the
/// underlying transport while this forward is still active.
pub struct LeasedForward {
    id: Option<ForwardId>,
    lease: SharedSshLease,
}

impl LeasedForward {
    pub fn id(&self) -> Option<ForwardId> {
        self.id
    }

    pub fn lease(&self) -> &SharedSshLease {
        &self.lease
    }

    /// Stop this forward asynchronously and release its lease.
    pub async fn remove(mut self) -> Result<(), SshError> {
        if let Some(id) = self.id.take() {
            self.lease.conn().remove_forward(id).await?;
        }
        Ok(())
    }
}

impl Drop for LeasedForward {
    fn drop(&mut self) {
        if let Some(id) = self.id.take()
            && !self.lease.conn().is_closed()
        {
            let conn = self.lease.conn().clone();
            spawn_detached(async move {
                let _ = conn.remove_forward(id).await;
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::{
        ChangedHostKey, KbdIntRequest, PassphraseRequest, PasswordRequest, Prompter, Secret,
        SessionHostKeys, ShellEnd, UnknownHost,
    };
    use futures_util::future::BoxFuture;
    use russh::keys::{PrivateKey, ssh_key};
    use russh::server::{self, Auth, Msg, Session};
    use russh::{Channel, ChannelId};
    use std::sync::atomic::AtomicU32;
    use std::time::Duration;
    use tokio::net::TcpListener;

    fn base_opts() -> ConnectOptions {
        let mut opts = ConnectOptions::new("Example.COM", 22, "alice");
        opts.known_hosts = Some(PathBuf::from("/tmp/kh_test"));
        opts
    }

    #[test]
    fn share_key_canonicalizes_host_ip_and_paths() {
        let auth = AuthMaterial::new();
        let a = base_opts();
        let mut b = base_opts();
        b.target.host = "example.com".into();
        assert_eq!(
            SshShareKey::from_options(&a, &auth),
            SshShareKey::from_options(&b, &auth)
        );

        let mut ip1 = base_opts();
        ip1.target.host = "[0:0:0:0:0:0:0:1]".into();
        let mut ip2 = base_opts();
        ip2.target.host = "::1".into();
        assert_eq!(
            SshShareKey::from_options(&ip1, &auth),
            SshShareKey::from_options(&ip2, &auth)
        );

        let mut p1 = base_opts();
        p1.target.identity_files = vec![PathBuf::from("~/./id_ed25519")];
        let mut p2 = base_opts();
        p2.target.identity_files = vec![PathBuf::from("~/id_ed25519")];
        assert_eq!(
            SshShareKey::from_options(&p1, &auth),
            SshShareKey::from_options(&p2, &auth)
        );

        // Equivalent empty/zero keepalive normalizes cleanly.
        let mut k1 = base_opts();
        k1.keepalive_interval_secs = None;
        let mut k2 = base_opts();
        k2.keepalive_interval_secs = Some(0);
        assert_eq!(
            SshShareKey::from_options(&k1, &auth),
            SshShareKey::from_options(&k2, &auth)
        );
    }

    #[test]
    fn share_key_ignores_channel_only_shell_options() {
        let auth = AuthMaterial::new();
        let mut a = base_opts();
        a.term = "xterm-256color".into();
        a.cols = 80;
        a.rows = 24;
        a.env = vec![("FOO".into(), "1".into())];
        a.startup_command = Some("tmux".into());

        let mut b = base_opts();
        b.term = "vt100".into();
        b.cols = 132;
        b.rows = 40;
        b.env = vec![("BAR".into(), "2".into())];
        b.startup_command = None;

        assert_eq!(
            SshShareKey::from_options(&a, &auth),
            SshShareKey::from_options(&b, &auth)
        );
    }

    #[test]
    fn share_key_rejects_private_session_trust_ask_user_and_empty_host() {
        let auth = AuthMaterial::new();

        let mut priv_opts = base_opts();
        priv_opts.session_trust = Some(Arc::new(SessionHostKeys::new()));
        assert!(SshShareKey::from_options(&priv_opts, &auth).is_none());

        let mut ask_target = base_opts();
        ask_target.target.ask_user = true;
        assert!(SshShareKey::from_options(&ask_target, &auth).is_none());

        let mut ask_jump = base_opts();
        let mut jump = Endpoint::new("jump.example", 22, "bob");
        jump.ask_user = true;
        ask_jump.jumps.push(jump);
        assert!(SshShareKey::from_options(&ask_jump, &auth).is_none());

        let mut empty = base_opts();
        empty.target.host = "   ".into();
        assert!(SshShareKey::from_options(&empty, &auth).is_none());
    }

    #[test]
    fn share_key_separates_every_security_parameter() {
        let auth = AuthMaterial::new();
        let baseline = SshShareKey::from_options(&base_opts(), &auth).expect("baseline");

        let mut diff_port = base_opts();
        diff_port.target.port = 2222;
        assert_ne!(
            SshShareKey::from_options(&diff_port, &auth).unwrap(),
            baseline
        );

        let mut diff_user = base_opts();
        diff_user.target.user = "bob".into();
        assert_ne!(
            SshShareKey::from_options(&diff_user, &auth).unwrap(),
            baseline
        );

        let mut diff_auth_order = base_opts();
        diff_auth_order.target.auth = vec![AuthMethod::Password, AuthMethod::Agent];
        assert_ne!(
            SshShareKey::from_options(&diff_auth_order, &auth).unwrap(),
            baseline
        );

        let mut diff_keys = base_opts();
        diff_keys.target.identity_files = vec![PathBuf::from("/tmp/key_a")];
        assert_ne!(
            SshShareKey::from_options(&diff_keys, &auth).unwrap(),
            baseline
        );

        let mut diff_identities_only = base_opts();
        diff_identities_only.target.identities_only = true;
        assert_ne!(
            SshShareKey::from_options(&diff_identities_only, &auth).unwrap(),
            baseline
        );

        let mut diff_certs = base_opts();
        diff_certs.target.certificate_files = vec![PathBuf::from("/tmp/id-cert.pub")];
        assert_ne!(
            SshShareKey::from_options(&diff_certs, &auth).unwrap(),
            baseline
        );

        let mut diff_agent = base_opts();
        diff_agent.target.agent_socket = Some(PathBuf::from("/tmp/agent.sock"));
        assert_ne!(
            SshShareKey::from_options(&diff_agent, &auth).unwrap(),
            baseline
        );

        let mut diff_jump = base_opts();
        diff_jump.jumps = vec![Endpoint::new("bastion.example", 22, "jump")];
        assert_ne!(
            SshShareKey::from_options(&diff_jump, &auth).unwrap(),
            baseline
        );

        let mut diff_proxy = base_opts();
        diff_proxy.proxy = Some(Proxy::Command {
            command: "nc -X connect -x proxy:8080 %h %p".into(),
            name: None,
        });
        assert_ne!(
            SshShareKey::from_options(&diff_proxy, &auth).unwrap(),
            baseline
        );

        let mut diff_strict = base_opts();
        diff_strict.strict_host_key_checking = StrictHostKeyChecking::Yes;
        assert_ne!(
            SshShareKey::from_options(&diff_strict, &auth).unwrap(),
            baseline
        );

        let mut diff_known = base_opts();
        diff_known.known_hosts = Some(PathBuf::from("/tmp/kh_other"));
        assert_ne!(
            SshShareKey::from_options(&diff_known, &auth).unwrap(),
            baseline
        );

        let mut diff_alias = base_opts();
        diff_alias.target.host_key_alias = Some("alias.example".into());
        assert_ne!(
            SshShareKey::from_options(&diff_alias, &auth).unwrap(),
            baseline
        );

        let mut diff_hash = base_opts();
        diff_hash.hash_known_hosts = true;
        assert_ne!(
            SshShareKey::from_options(&diff_hash, &auth).unwrap(),
            baseline
        );

        let mut diff_legacy = base_opts();
        diff_legacy.legacy_algorithms = true;
        assert_ne!(
            SshShareKey::from_options(&diff_legacy, &auth).unwrap(),
            baseline
        );

        let mut diff_keepalive = base_opts();
        diff_keepalive.keepalive_interval_secs = Some(10);
        assert_ne!(
            SshShareKey::from_options(&diff_keepalive, &auth).unwrap(),
            baseline
        );

        let mut diff_x11 = base_opts();
        diff_x11.forward_x11 = true;
        assert_ne!(
            SshShareKey::from_options(&diff_x11, &auth).unwrap(),
            baseline
        );

        let mut diff_x11_trusted = diff_x11.clone();
        diff_x11_trusted.forward_x11_trusted = true;
        assert_ne!(
            SshShareKey::from_options(&diff_x11_trusted, &auth).unwrap(),
            SshShareKey::from_options(&diff_x11, &auth).unwrap()
        );

        let mut diff_forward = base_opts();
        diff_forward.forwards.push(ForwardSpec::Local {
            bind_host: None,
            bind_port: 8080,
            dest_host: "127.0.0.1".into(),
            dest_port: 80,
        });
        assert_ne!(
            SshShareKey::from_options(&diff_forward, &auth).unwrap(),
            baseline
        );
    }

    #[test]
    fn credential_secrets_separate_keys_and_never_leak_into_debug() {
        let secret_a = b"correct-horse-battery-staple";
        let secret_b = b"different-secret-value-here";
        let auth_a = AuthMaterial::new()
            .with_hop_password(0, secret_a)
            .with_hop_passphrase(0, b"passphrase-1")
            .with_proxy_password(b"proxy-secret-1");
        let auth_b = AuthMaterial::new()
            .with_hop_password(0, secret_b)
            .with_hop_passphrase(0, b"passphrase-1")
            .with_proxy_password(b"proxy-secret-1");
        let auth_a_dup = AuthMaterial::new()
            .with_hop_password(0, secret_a)
            .with_hop_passphrase(0, b"passphrase-1")
            .with_proxy_password(b"proxy-secret-1");

        let mut opts_proxy_a = base_opts();
        opts_proxy_a.proxy = Some(Proxy::Socks5 {
            host: "127.0.0.1".into(),
            port: 1080,
            username: Some("u".into()),
            password: Some(Secret::new("inline-proxy-pw-A")),
        });
        let mut opts_proxy_b = base_opts();
        opts_proxy_b.proxy = Some(Proxy::Socks5 {
            host: "127.0.0.1".into(),
            port: 1080,
            username: Some("u".into()),
            password: Some(Secret::new("inline-proxy-pw-B")),
        });

        let key_a = SshShareKey::from_options(&opts_proxy_a, &auth_a).unwrap();
        let key_a_dup = SshShareKey::from_options(&opts_proxy_a, &auth_a_dup).unwrap();
        let key_b = SshShareKey::from_options(&opts_proxy_a, &auth_b).unwrap();
        let key_proxy_b = SshShareKey::from_options(&opts_proxy_b, &auth_a).unwrap();

        assert_eq!(key_a, key_a_dup);
        assert_ne!(key_a, key_b);
        assert_ne!(key_a, key_proxy_b);

        let dbg_auth = format!("{auth_a:?}");
        let dbg_key = format!("{key_a:?}");
        for forbidden in [
            "correct-horse-battery-staple",
            "passphrase-1",
            "proxy-secret-1",
            "inline-proxy-pw-A",
        ] {
            assert!(
                !dbg_auth.contains(forbidden),
                "AuthMaterial Debug leaked {forbidden}"
            );
            assert!(
                !dbg_key.contains(forbidden),
                "SshShareKey Debug leaked {forbidden}"
            );
        }
    }

    #[test]
    fn matches_for_sftp_allows_only_x11_and_forwards_to_differ() {
        let auth = AuthMaterial::new();
        let mut term = base_opts();
        term.forward_x11 = true;
        term.forward_x11_trusted = true;
        term.forwards.push(ForwardSpec::Dynamic {
            bind_host: None,
            bind_port: 1080,
        });
        let files = base_opts();
        let term_key = SshShareKey::from_options(&term, &auth).unwrap();
        let files_key = SshShareKey::from_options(&files, &auth).unwrap();
        assert_ne!(term_key, files_key);
        assert!(term_key.matches_for_sftp(&files_key));

        let mut other_user = base_opts();
        other_user.target.user = "other".into();
        let other_key = SshShareKey::from_options(&other_user, &auth).unwrap();
        assert!(!term_key.matches_for_sftp(&other_key));
    }

    // ---- In-process russh server harness for pooling lifecycle & multiplexing tests ----

    const TEST_HOST_KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW
QyNTUxOQAAACAhpRvOObRv8tPCotBlhMd3JS17QsB6pLmeTXCnWNFdugAAAJgV8A77FfAO
+wAAAAtzc2gtZWQyNTUxOQAAACAhpRvOObRv8tPCotBlhMd3JS17QsB6pLmeTXCnWNFdug
AAAEDOHu5L0+UWR0iDjQOFuLJSa7JndXqvoaVF8WZjpQMDYyGlG845tG/y08Ki0GWEx3cl
LXtCwHqkuZ5NcKdY0V26AAAAEWhvc3RpbGUtdGVzdC1vbmx5AQIDBA==
-----END OPENSSH PRIVATE KEY-----
";

    struct MiniSshServer {
        addr: std::net::SocketAddr,
        host_fp: String,
        connects: Arc<AtomicU32>,
        channels: Arc<AtomicU32>,
        disconnect_tx: tokio::sync::broadcast::Sender<()>,
        task: tokio::task::JoinHandle<()>,
    }

    impl MiniSshServer {
        fn drop_all_clients(&self) {
            let _ = self.disconnect_tx.send(());
        }
    }

    impl Drop for MiniSshServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    /// How the test server answers `env` requests (the reply flag is the client's to set).
    #[derive(Clone, Copy)]
    enum EnvMode {
        /// Never answers, as a server that ignores the reply flag for them.
        Silent,
        /// Takes the names in the list and refuses the rest, as `AcceptEnv` does.
        Accept(&'static [&'static str]),
        /// Refuses every name, but only after this long (the handler is sequential, so the
        /// shell request after them is answered later still).
        RefuseAfter(Duration),
    }

    struct MiniHandler {
        channels: Arc<AtomicU32>,
        conn_channels: u32,
        max_channels_per_conn: Option<u32>,
        exit_immediately: bool,
        env_mode: EnvMode,
    }

    impl server::Handler for MiniHandler {
        type Error = russh::Error;

        async fn auth_password(
            &mut self,
            _user: &str,
            password: &str,
        ) -> Result<Auth, Self::Error> {
            if password == "good" {
                Ok(Auth::Accept)
            } else {
                Ok(Auth::Reject {
                    proceed_with_methods: None,
                    partial_success: false,
                })
            }
        }

        async fn channel_open_session(
            &mut self,
            _channel: Channel<Msg>,
            reply: russh::server::ChannelOpenHandle,
            _session: &mut Session,
        ) -> Result<(), Self::Error> {
            if let Some(max) = self.max_channels_per_conn
                && self.conn_channels >= max
            {
                reply
                    .reject(russh::ChannelOpenFailure::AdministrativelyProhibited)
                    .await;
                return Ok(());
            }
            self.conn_channels += 1;
            self.channels.fetch_add(1, Ordering::SeqCst);
            reply.accept().await;
            Ok(())
        }

        async fn pty_request(
            &mut self,
            channel: ChannelId,
            _term: &str,
            _col_width: u32,
            _row_height: u32,
            _pix_width: u32,
            _pix_height: u32,
            _modes: &[(russh::Pty, u32)],
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            session.channel_success(channel)?;
            Ok(())
        }

        async fn env_request(
            &mut self,
            channel: ChannelId,
            variable_name: &str,
            _variable_value: &str,
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            match self.env_mode {
                EnvMode::Silent => {}
                EnvMode::Accept(names) if names.contains(&variable_name) => {
                    session.channel_success(channel)?;
                }
                EnvMode::Accept(_) => session.channel_failure(channel)?,
                EnvMode::RefuseAfter(d) => {
                    tokio::time::sleep(d).await;
                    session.channel_failure(channel)?;
                }
            }
            Ok(())
        }

        async fn shell_request(
            &mut self,
            channel: ChannelId,
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            session.channel_success(channel)?;
            if self.exit_immediately {
                session.exit_status_request(channel, 7)?;
                session.close(channel)?;
            } else {
                session.data(channel, b"ready\n".as_slice())?;
            }
            Ok(())
        }

        async fn x11_request(
            &mut self,
            channel: ChannelId,
            _single_connection: bool,
            _x11_auth_protocol: &str,
            _x11_auth_cookie: &str,
            _x11_screen_number: u32,
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            session.channel_success(channel)?;
            Ok(())
        }

        async fn exec_request(
            &mut self,
            channel: ChannelId,
            data: &[u8],
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            session.channel_success(channel)?;
            let cmd = String::from_utf8_lossy(data);
            if cmd == "echo-exit" {
                session.data(channel, b"ran\n".as_slice())?;
                session.exit_status_request(channel, 0)?;
                session.close(channel)?;
            } else if cmd == "fail-exit" {
                session.exit_status_request(channel, 42)?;
                session.close(channel)?;
            } else {
                session.data(channel, format!("cmd:{cmd}\n").into_bytes())?;
            }
            Ok(())
        }

        async fn subsystem_request(
            &mut self,
            channel_id: ChannelId,
            name: &str,
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            if name == "sftp" {
                session.channel_success(channel_id)?;
            } else {
                session.channel_failure(channel_id)?;
            }
            Ok(())
        }

        async fn data(
            &mut self,
            channel: ChannelId,
            data: &[u8],
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            if data.len() >= 9 && data[4] == 1 {
                let mut version = Vec::with_capacity(9);
                version.extend_from_slice(&5u32.to_be_bytes());
                version.push(2); // SSH_FXP_VERSION
                version.extend_from_slice(&3u32.to_be_bytes());
                session.data(channel, version)?;
            } else if data == b"ping\n" {
                session.data(channel, b"pong\n".as_slice())?;
            } else if data == b"bye\n" {
                session.exit_status_request(channel, 0)?;
                session.close(channel)?;
            }
            Ok(())
        }
    }

    async fn spawn_mini_server(
        exit_immediately: bool,
        gate: Option<watch::Receiver<bool>>,
    ) -> MiniSshServer {
        spawn_mini_server_with_limit(exit_immediately, gate, None).await
    }

    async fn spawn_mini_server_with_limit(
        exit_immediately: bool,
        gate: Option<watch::Receiver<bool>>,
        max_channels_per_conn: Option<u32>,
    ) -> MiniSshServer {
        spawn_mini_server_env(
            exit_immediately,
            gate,
            max_channels_per_conn,
            EnvMode::Silent,
        )
        .await
    }

    async fn spawn_mini_server_env(
        exit_immediately: bool,
        gate: Option<watch::Receiver<bool>>,
        max_channels_per_conn: Option<u32>,
        env_mode: EnvMode,
    ) -> MiniSshServer {
        let key = PrivateKey::from_openssh(TEST_HOST_KEY).unwrap();
        let host_fp = key
            .public_key()
            .fingerprint(ssh_key::HashAlg::Sha256)
            .to_string();
        let cfg = Arc::new(server::Config {
            keys: vec![key],
            auth_rejection_time: Duration::from_millis(10),
            ..Default::default()
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let connects = Arc::new(AtomicU32::new(0));
        let channels = Arc::new(AtomicU32::new(0));
        let (disconnect_tx, _) = tokio::sync::broadcast::channel::<()>(4);
        let connects_c = connects.clone();
        let channels_c = channels.clone();
        let disc_tx_c = disconnect_tx.clone();
        let gate_c = gate.clone();

        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let mut gate_sock = gate_c.clone();
                let cfg = cfg.clone();
                let connects_s = connects_c.clone();
                let channels_s = channels_c.clone();
                let mut disc_rx = disc_tx_c.subscribe();
                tokio::spawn(async move {
                    if let Some(ref mut g) = gate_sock {
                        let _ = g.wait_for(|open| *open).await;
                    }
                    connects_s.fetch_add(1, Ordering::SeqCst);
                    let handler = MiniHandler {
                        channels: channels_s,
                        conn_channels: 0,
                        max_channels_per_conn,
                        exit_immediately,
                        env_mode,
                    };
                    if let Ok(session) = server::run_stream(cfg, stream, handler).await {
                        let handle = session.handle();
                        tokio::select! {
                            _ = session => {}
                            _ = disc_rx.recv() => {
                                let _ = handle.disconnect(russh::Disconnect::ByApplication, "bye".into(), "en".into()).await;
                            }
                        }
                    }
                });
            }
        });

        MiniSshServer {
            addr,
            host_fp,
            connects,
            channels,
            disconnect_tx,
            task,
        }
    }

    struct AcceptHostAndPassword {
        expected_fp: String,
        password: &'static str,
        prompts: Arc<AtomicU32>,
    }

    impl Prompter for AcceptHostAndPassword {
        fn password(&self, _req: PasswordRequest) -> BoxFuture<'_, Option<Secret>> {
            self.prompts.fetch_add(1, Ordering::SeqCst);
            let pw = self.password;
            Box::pin(async move { Some(Secret::new(pw)) })
        }

        fn key_passphrase(&self, _req: PassphraseRequest) -> BoxFuture<'_, Option<Secret>> {
            Box::pin(async { None })
        }

        fn keyboard_interactive(&self, _req: KbdIntRequest) -> BoxFuture<'_, Option<Vec<Secret>>> {
            Box::pin(async { None })
        }

        fn confirm_unknown_host(&self, info: UnknownHost) -> BoxFuture<'_, bool> {
            let ok = info.fingerprint == self.expected_fp;
            Box::pin(async move { ok })
        }

        fn confirm_changed_host_key(&self, _info: ChangedHostKey) -> BoxFuture<'_, bool> {
            Box::pin(async { false })
        }
    }

    /// Cannot ask anybody and has nothing saved, as a multi-host run without a password.
    struct NobodyToAsk;

    impl Prompter for NobodyToAsk {
        fn password(&self, _: PasswordRequest) -> BoxFuture<'_, Option<Secret>> {
            Box::pin(async { None })
        }
        fn key_passphrase(&self, _: PassphraseRequest) -> BoxFuture<'_, Option<Secret>> {
            Box::pin(async { None })
        }
        fn keyboard_interactive(&self, _: KbdIntRequest) -> BoxFuture<'_, Option<Vec<Secret>>> {
            Box::pin(async { None })
        }
        fn confirm_unknown_host(&self, _: UnknownHost) -> BoxFuture<'_, bool> {
            Box::pin(async { true })
        }
        fn confirm_changed_host_key(&self, _: ChangedHostKey) -> BoxFuture<'_, bool> {
            Box::pin(async { false })
        }
        fn is_interactive(&self) -> bool {
            false
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_follower_takes_over_from_a_leader_that_could_not_ask() {
        let (open, gate) = watch::channel(false);
        let srv = spawn_mini_server(false, Some(gate)).await;
        let dir = tempfile::tempdir().expect("dir");
        let opts = server_opts(&srv, dir.path());
        let key = SshShareKey::from_options(&opts, &AuthMaterial::new()).expect("key");
        let pool = SshConnectionPool::new();

        let (leader_pool, leader_key, leader_opts) = (pool.clone(), key.clone(), opts.clone());
        let leader = tokio::spawn(async move {
            leader_pool
                .acquire_or_connect_unattended_if(
                    leader_key,
                    move || async move {
                        SshConnection::connect(&leader_opts, Arc::new(NobodyToAsk)).await
                    },
                    |_| true,
                )
                .await
                .map(|_| ())
        });
        while pool.in_flight_len() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let prompts = Arc::new(AtomicU32::new(0));
        let asks = Arc::new(AcceptHostAndPassword {
            expected_fp: srv.host_fp.clone(),
            password: "good",
            prompts: prompts.clone(),
        });
        let (waiting_tx, waiting) = tokio::sync::oneshot::channel();
        let follower_pool = pool.clone();
        let follower = tokio::spawn(async move {
            let mut waiting_tx = Some(waiting_tx);
            follower_pool
                .acquire_or_connect_with_wait(
                    key,
                    move || async move { SshConnection::connect(&opts, asks).await },
                    move || {
                        if let Some(tx) = waiting_tx.take() {
                            let _ = tx.send(());
                        }
                    },
                )
                .await
        });
        waiting.await.expect("the follower waits");
        open.send(true).expect("open the gate");

        let refused = leader.await.expect("leader");
        assert!(
            matches!(refused, Err(SshError::AuthFailed { .. })),
            "{refused:?}"
        );
        let acquired = follower.await.expect("follower").expect("asked and let in");
        assert_eq!(acquired.status, AcquireStatus::Connected);
        assert_eq!(prompts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_refusal_behind_a_jump_host_also_wants_an_answer() {
        let refused = SshError::AuthFailed { tried: Vec::new() };
        assert!(wants_an_answer(&SshError::Jump {
            hop: 0,
            host: "via".into(),
            source: Box::new(refused),
        }));
        assert!(!wants_an_answer(&SshError::Timeout { stage: "tcp" }));
    }

    fn server_opts(srv: &MiniSshServer, kh_dir: &Path) -> ConnectOptions {
        let mut opts = ConnectOptions::new("127.0.0.1", srv.addr.port(), "tester");
        opts.known_hosts = Some(kh_dir.join("known_hosts"));
        opts.strict_host_key_checking = StrictHostKeyChecking::AcceptNew;
        opts.target.auth = vec![AuthMethod::Password];
        opts
    }

    async fn read_until(
        rx: &mut mpsc::Receiver<ShellEvent>,
        needle: &str,
    ) -> Result<String, Option<ShellEnd>> {
        let mut buf = String::new();
        while let Some(ev) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("shell recv timeout")
        {
            match ev {
                ShellEvent::Data(d) => {
                    buf.push_str(&String::from_utf8_lossy(&d));
                    if buf.contains(needle) {
                        return Ok(buf);
                    }
                }
                ShellEvent::End(end) => return Err(Some(end)),
                ShellEvent::EnvRefused(_) => {}
            }
        }
        Err(None)
    }

    /// Open one shell with these bookmark variables and return what was reported about them
    /// (the first event, when the server did not take every name), plus whether the shell came up.
    async fn open_with_env(
        mode: EnvMode,
        names: &[&str],
        command: Option<&str>,
    ) -> (Option<crate::ssh::EnvNotAccepted>, String) {
        let srv = spawn_mini_server_env(false, None, None, mode).await;
        let dir = tempfile::tempdir().unwrap();
        let opts = server_opts(&srv, dir.path());
        let pool = SshConnectionPool::new();
        let acq = acquire_with(&pool, &srv, &opts).await;
        let shell_opts = ShellOptions {
            env: names
                .iter()
                .map(|n| (n.to_string(), "v".to_string()))
                .collect(),
            command: command.map(str::to_string),
            ..ShellOptions::default()
        };
        let started = std::time::Instant::now();
        let (_sh, mut rx) = acq
            .lease
            .open_shell(&shell_opts)
            .await
            .expect("the shell must open whatever the server does with the environment");
        assert!(
            started.elapsed() < crate::ssh::shell::REQUEST_REPLY_TIMEOUT,
            "the shell must not wait out the request timeout: {:?}",
            started.elapsed()
        );
        let mut not_accepted = None;
        let mut data = String::new();
        while let Some(ev) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("shell recv timeout")
        {
            match ev {
                ShellEvent::EnvRefused(n) => not_accepted = Some(n),
                ShellEvent::Data(d) => {
                    data.push_str(&String::from_utf8_lossy(&d));
                    if data.contains("ready") || data.contains("cmd:") {
                        break;
                    }
                }
                ShellEvent::End(e) => panic!("shell ended: {e}"),
            }
        }
        (not_accepted, data)
    }

    #[tokio::test]
    async fn a_server_that_never_answers_env_requests_still_opens_the_shell() {
        let (n, data) = open_with_env(EnvMode::Silent, &["A", "B"], None).await;
        let n = n.expect("the silence is reported");
        assert!(n.refused.is_empty(), "{n:?}");
        assert_eq!(n.unanswered, vec!["A".to_string(), "B".to_string()]);
        assert!(data.contains("ready"));
        // The same for a startup command.
        let (n, data) = open_with_env(EnvMode::Silent, &["A"], Some("hello")).await;
        assert_eq!(n.expect("reported").unanswered, vec!["A".to_string()]);
        assert!(data.contains("cmd:hello"), "{data}");
    }

    #[tokio::test]
    async fn names_the_server_refuses_are_reported_and_the_accepted_ones_are_not() {
        let (n, data) =
            open_with_env(EnvMode::Accept(&["LANG"]), &["LANG", "EDITOR", "FOO"], None).await;
        let n = n.expect("two names were refused");
        assert_eq!(n.refused, vec!["EDITOR".to_string(), "FOO".to_string()]);
        assert!(n.unanswered.is_empty(), "{n:?}");
        assert!(data.contains("ready"));
    }

    #[tokio::test]
    async fn no_notice_when_every_name_is_accepted_or_there_are_none() {
        let (n, data) = open_with_env(EnvMode::Accept(&["A", "B"]), &["A", "B"], None).await;
        assert!(n.is_none(), "{n:?}");
        assert!(data.contains("ready"));
        let (n, data) = open_with_env(EnvMode::Silent, &[], None).await;
        assert!(n.is_none() && data.contains("ready"));
    }

    #[tokio::test]
    async fn an_answer_after_the_wait_does_not_break_the_shell_request() {
        // The refusal comes after the environment wait; the shell's answer follows it, and the
        // refusal must not be taken for it.
        let (n, data) = open_with_env(
            EnvMode::RefuseAfter(Duration::from_millis(700)),
            &["A"],
            None,
        )
        .await;
        let n = n.expect("reported");
        assert_eq!(n.unanswered, vec!["A".to_string()]);
        assert!(data.contains("ready"), "{data}");
    }

    #[tokio::test]
    async fn pool_reuses_transport_and_isolates_shell_lifecycles() {
        let srv = spawn_mini_server(false, None).await;
        let dir = tempfile::tempdir().unwrap();
        let opts = server_opts(&srv, dir.path());
        let auth = AuthMaterial::new().with_hop_password(0, b"good");
        let key = SshShareKey::from_options(&opts, &auth).unwrap();
        let prompts = Arc::new(AtomicU32::new(0));
        let prompter = Arc::new(AcceptHostAndPassword {
            expected_fp: srv.host_fp.clone(),
            password: "good",
            prompts: prompts.clone(),
        });

        let pool = SshConnectionPool::new();
        let o1 = opts.clone();
        let p1 = prompter.clone();
        let acq1 = pool
            .acquire_or_connect(key.clone(), move || async move {
                SshConnection::connect(&o1, p1).await
            })
            .await
            .expect("first connect");
        assert_eq!(acq1.status, AcquireStatus::Connected);
        assert_eq!(pool.len(), 1);
        assert_eq!(acq1.lease.lease_count(), 1);
        assert_eq!(prompts.load(Ordering::SeqCst), 1);

        let o2 = opts.clone();
        let p2 = prompter.clone();
        let acq2 = pool
            .acquire_or_connect(key.clone(), move || async move {
                SshConnection::connect(&o2, p2).await
            })
            .await
            .expect("second acquire");
        assert_eq!(acq2.status, AcquireStatus::Reused);
        assert_eq!(srv.connects.load(Ordering::SeqCst), 1);
        assert_eq!(prompts.load(Ordering::SeqCst), 1);
        assert_eq!(acq1.lease.lease_count(), 2);

        let (sh1, mut rx1) = acq1
            .lease
            .open_shell(&ShellOptions::default())
            .await
            .expect("shell 1");
        let (sh2, mut rx2) = acq2
            .lease
            .open_shell(&ShellOptions::default())
            .await
            .expect("shell 2");
        assert_eq!(srv.channels.load(Ordering::SeqCst), 2);
        // Dropping original acquire handles leaves sh1 and sh2 retaining leases!
        drop(acq1);
        drop(acq2);
        assert_eq!(pool.total_leases(), 2);

        read_until(&mut rx1, "ready").await.unwrap();
        read_until(&mut rx2, "ready").await.unwrap();

        // Closing pane 1 must NOT disturb pane 2.
        drop(sh1);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(pool.len(), 1);
        assert_eq!(pool.total_leases(), 1);
        assert!(sh2.try_write(bytes::Bytes::from_static(b"ping\n")));
        read_until(&mut rx2, "pong").await.unwrap();

        // Closing pane 2 releases final lease and disconnects/evicts transport.
        drop(sh2);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(pool.total_leases(), 0);
        assert_eq!(pool.len(), 0);
    }

    #[tokio::test]
    async fn exited_shell_drops_lease_even_before_shell_session_is_dropped() {
        let srv = spawn_mini_server(true, None).await;
        let dir = tempfile::tempdir().unwrap();
        let opts = server_opts(&srv, dir.path());
        let auth = AuthMaterial::new().with_hop_password(0, b"good");
        let key = SshShareKey::from_options(&opts, &auth).unwrap();
        let prompter = Arc::new(AcceptHostAndPassword {
            expected_fp: srv.host_fp.clone(),
            password: "good",
            prompts: Arc::new(AtomicU32::new(0)),
        });

        let pool = SshConnectionPool::new();
        let acq = pool
            .acquire_or_connect(key, move || async move {
                SshConnection::connect(&opts, prompter).await
            })
            .await
            .unwrap();
        let (sh, mut rx) = acq
            .lease
            .open_shell(&ShellOptions::default())
            .await
            .unwrap();
        // Keep `sh` alive (mimicking EndedSession holding Terminal) while dropping `acq`.
        drop(acq);
        let end = read_until(&mut rx, "never").await.unwrap_err();
        assert_eq!(end, Some(ShellEnd::Exited(7)));
        // Even with `sh` still in scope, lease MUST have dropped when the channel ended!
        assert_eq!(pool.total_leases(), 0);
        assert_eq!(pool.len(), 0);
        drop(sh);
    }

    #[tokio::test]
    async fn sftp_and_forward_retain_transport_across_shell_close() {
        let srv = spawn_mini_server(false, None).await;
        let dir = tempfile::tempdir().unwrap();
        let opts = server_opts(&srv, dir.path());
        let auth = AuthMaterial::new().with_hop_password(0, b"good");
        let key = SshShareKey::from_options(&opts, &auth).unwrap();
        let prompter = Arc::new(AcceptHostAndPassword {
            expected_fp: srv.host_fp.clone(),
            password: "good",
            prompts: Arc::new(AtomicU32::new(0)),
        });

        let pool = SshConnectionPool::new();
        let acq = pool
            .acquire_or_connect(key, move || async move {
                SshConnection::connect(&opts, prompter).await
            })
            .await
            .unwrap();

        let (sh, mut rx) = acq
            .lease
            .open_shell(&ShellOptions::default())
            .await
            .unwrap();
        read_until(&mut rx, "ready").await.unwrap();

        let sftp = acq
            .lease
            .open_sftp(SftpOptions::default())
            .await
            .expect("sftp");
        let fwd = acq
            .lease
            .add_forward(ForwardSpec::Local {
                bind_host: None,
                bind_port: 0,
                dest_host: "127.0.0.1".into(),
                dest_port: 8080,
            })
            .await
            .expect("local forward");
        let lease_obs = acq.lease.observer();
        drop(acq);

        // Shell + SFTP + Forward = 3 leases.
        assert_eq!(lease_obs.lease_count(), 3);
        assert!(!sftp.is_closed());

        // Close shell: SFTP and Forward remain alive.
        drop(sh);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(lease_obs.lease_count(), 2);
        assert!(!sftp.is_closed());
        assert_eq!(pool.len(), 1);

        // Drop SFTP: Forward still keeps transport alive.
        drop(sftp);
        assert_eq!(lease_obs.lease_count(), 1);
        assert_eq!(pool.len(), 1);

        // Remove Forward: last lease drops and transport tears down cleanly.
        fwd.remove().await.unwrap();
        assert_eq!(lease_obs.lease_count(), 0);
        assert_eq!(pool.len(), 0);
    }

    #[tokio::test]
    async fn concurrent_acquire_coalesces_single_flight() {
        let (gate_tx, gate_rx) = watch::channel(false);
        let srv = spawn_mini_server(false, Some(gate_rx)).await;
        let dir = tempfile::tempdir().unwrap();
        let opts = server_opts(&srv, dir.path());
        let auth = AuthMaterial::new().with_hop_password(0, b"good");
        let key = SshShareKey::from_options(&opts, &auth).unwrap();
        let prompts = Arc::new(AtomicU32::new(0));
        let prompter = Arc::new(AcceptHostAndPassword {
            expected_fp: srv.host_fp.clone(),
            password: "good",
            prompts: prompts.clone(),
        });

        let pool = Arc::new(SshConnectionPool::new());
        let o1 = opts.clone();
        let p1 = prompter.clone();
        let pool1 = pool.clone();
        let k1 = key.clone();
        let h1 = tokio::spawn(async move {
            pool1
                .acquire_or_connect(
                    k1,
                    move || async move { SshConnection::connect(&o1, p1).await },
                )
                .await
        });
        // Give h1 a moment to register in-flight and block on the server gate.
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(pool.in_flight_len(), 1);

        let o2 = opts.clone();
        let p2 = prompter.clone();
        let pool2 = pool.clone();
        let k2 = key.clone();
        let h2 = tokio::spawn(async move {
            pool2
                .acquire_or_connect(
                    k2,
                    move || async move { SshConnection::connect(&o2, p2).await },
                )
                .await
        });
        tokio::time::sleep(Duration::from_millis(40)).await;
        // Release the accept gate -> both tasks should complete from 1 connect.
        let _ = gate_tx.send(true);

        let r1 = h1.await.unwrap().unwrap();
        let r2 = h2.await.unwrap().unwrap();
        assert_eq!(r1.status, AcquireStatus::Connected);
        assert_eq!(r2.status, AcquireStatus::Reused);
        assert_eq!(srv.connects.load(Ordering::SeqCst), 1);
        assert_eq!(prompts.load(Ordering::SeqCst), 1);
        assert_eq!(pool.total_leases(), 2);
    }

    #[tokio::test]
    async fn dead_transport_is_evicted_and_detach_preserves_siblings() {
        let srv = spawn_mini_server(false, None).await;
        let dir = tempfile::tempdir().unwrap();
        let opts = server_opts(&srv, dir.path());
        let auth = AuthMaterial::new().with_hop_password(0, b"good");
        let key = SshShareKey::from_options(&opts, &auth).unwrap();
        let prompter = Arc::new(AcceptHostAndPassword {
            expected_fp: srv.host_fp.clone(),
            password: "good",
            prompts: Arc::new(AtomicU32::new(0)),
        });

        let pool = SshConnectionPool::new();
        let o1 = opts.clone();
        let p1 = prompter.clone();
        let a1 = pool
            .acquire_or_connect(key.clone(), move || async move {
                SshConnection::connect(&o1, p1).await
            })
            .await
            .unwrap();
        assert_eq!(srv.connects.load(Ordering::SeqCst), 1);

        // Detaching removes from future lookups without dropping a1's running connection.
        assert!(pool.detach_lease(&a1.lease));
        assert_eq!(pool.len(), 0);
        assert!(!a1.lease.is_closed());
        assert_eq!(pool.total_leases(), 1);

        // Next connect establishes a fresh connection (#2) while a1 stays open.
        let o2 = opts.clone();
        let p2 = prompter.clone();
        let a2 = pool
            .acquire_or_connect(key.clone(), move || async move {
                SshConnection::connect(&o2, p2).await
            })
            .await
            .unwrap();
        assert_eq!(a2.status, AcquireStatus::Connected);
        assert_eq!(srv.connects.load(Ordering::SeqCst), 2);
        assert_eq!(pool.len(), 1);
        assert!(!a1.lease.is_closed());

        // Server drops all transports -> watcher evicts dead entry -> next acquire opens #3.
        srv.drop_all_clients();
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(a2.lease.is_closed());
        assert_eq!(pool.len(), 0);
        drop(a1);
        drop(a2);

        let o3 = opts.clone();
        let p3 = prompter.clone();
        let a3 = pool
            .acquire_or_connect(key.clone(), move || async move {
                SshConnection::connect(&o3, p3).await
            })
            .await
            .unwrap();
        assert_eq!(a3.status, AcquireStatus::Connected);
        assert_eq!(srv.connects.load(Ordering::SeqCst), 3);

        // close_all disconnects immediately and empties pool.
        pool.close_all().await;
        assert_eq!(pool.len(), 0);
        let _ = tokio::time::timeout(Duration::from_secs(2), a3.lease.lost()).await;
        assert!(a3.lease.is_closed());
    }

    #[tokio::test]
    async fn cancelling_in_flight_leader_lets_follower_connect() {
        let (gate_tx, gate_rx) = watch::channel(false);
        let srv = spawn_mini_server(false, Some(gate_rx)).await;
        let dir = tempfile::tempdir().unwrap();
        let opts = server_opts(&srv, dir.path());
        let auth = AuthMaterial::new().with_hop_password(0, b"good");
        let key = SshShareKey::from_options(&opts, &auth).unwrap();
        let prompter = Arc::new(AcceptHostAndPassword {
            expected_fp: srv.host_fp.clone(),
            password: "good",
            prompts: Arc::new(AtomicU32::new(0)),
        });

        let pool = Arc::new(SshConnectionPool::new());
        let o1 = opts.clone();
        let p1 = prompter.clone();
        let pool1 = pool.clone();
        let k1 = key.clone();
        let h1 = tokio::spawn(async move {
            pool1
                .acquire_or_connect(
                    k1,
                    move || async move { SshConnection::connect(&o1, p1).await },
                )
                .await
        });
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(pool.in_flight_len(), 1);

        let o2 = opts.clone();
        let p2 = prompter.clone();
        let pool2 = pool.clone();
        let k2 = key.clone();
        let h2 = tokio::spawn(async move {
            pool2
                .acquire_or_connect(
                    k2,
                    move || async move { SshConnection::connect(&o2, p2).await },
                )
                .await
        });
        tokio::time::sleep(Duration::from_millis(40)).await;

        // Abort leader mid-handshake -> follower becomes leader.
        h1.abort();
        let _ = h1.await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = gate_tx.send(true);

        let acq = h2.await.unwrap().expect("follower took over");
        assert_eq!(acq.status, AcquireStatus::Connected);
        assert_eq!(pool.len(), 1);
    }

    #[tokio::test]
    async fn follower_does_not_reinsert_when_detach_all_runs_mid_flight() {
        let (gate_tx, gate_rx) = watch::channel(false);
        let srv = spawn_mini_server(false, Some(gate_rx)).await;
        let dir = tempfile::tempdir().unwrap();
        let opts = server_opts(&srv, dir.path());
        let auth = AuthMaterial::new().with_hop_password(0, b"good");
        let key = SshShareKey::from_options(&opts, &auth).unwrap();
        let prompter = Arc::new(AcceptHostAndPassword {
            expected_fp: srv.host_fp.clone(),
            password: "good",
            prompts: Arc::new(AtomicU32::new(0)),
        });

        let pool = Arc::new(SshConnectionPool::new());
        let o1 = opts.clone();
        let p1 = prompter.clone();
        let pool1 = pool.clone();
        let k1 = key.clone();
        let h1 = tokio::spawn(async move {
            pool1
                .acquire_or_connect(
                    k1,
                    move || async move { SshConnection::connect(&o1, p1).await },
                )
                .await
        });
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(pool.in_flight_len(), 1);

        let o2 = opts.clone();
        let p2 = prompter.clone();
        let pool2 = pool.clone();
        let k2 = key.clone();
        let h2 = tokio::spawn(async move {
            pool2
                .acquire_or_connect(
                    k2,
                    move || async move { SshConnection::connect(&o2, p2).await },
                )
                .await
        });
        tokio::time::sleep(Duration::from_millis(40)).await;

        // Detach all (simulating vault lock / sharing disabled) while in-flight.
        pool.detach_all();
        assert_eq!(pool.in_flight_len(), 0);
        assert_eq!(pool.epoch(), 1);
        let _ = gate_tx.send(true);

        let r1 = h1.await.unwrap().expect("leader unpooled");
        let r2 = h2.await.unwrap().expect("follower unpooled");
        assert!(!r1.lease.is_pooled());
        assert!(!r2.lease.is_pooled());
        assert_eq!(pool.len(), 0);
        assert_eq!(pool.total_leases(), 0);
        assert!(pool.get(&key).is_none());
    }

    #[tokio::test]
    async fn observer_try_lease_returns_none_after_detach_lease_and_detach_all() {
        let srv = spawn_mini_server(false, None).await;
        let dir = tempfile::tempdir().unwrap();
        let opts = server_opts(&srv, dir.path());
        let auth = AuthMaterial::new().with_hop_password(0, b"good");
        let key = SshShareKey::from_options(&opts, &auth).unwrap();
        let prompter = Arc::new(AcceptHostAndPassword {
            expected_fp: srv.host_fp.clone(),
            password: "good",
            prompts: Arc::new(AtomicU32::new(0)),
        });

        let pool = SshConnectionPool::new();
        let o1 = opts.clone();
        let p1 = prompter.clone();
        let a1 = pool
            .acquire_or_connect(key.clone(), move || async move {
                SshConnection::connect(&o1, p1).await
            })
            .await
            .unwrap();
        let obs1 = a1.lease.observer();
        assert!(obs1.try_lease().is_some());

        assert!(pool.detach_lease(&a1.lease));
        assert!(obs1.try_lease().is_none(), "detached lease must not lend");
        assert!(!a1.lease.is_closed(), "existing lease stays alive");

        let o2 = opts.clone();
        let p2 = prompter.clone();
        let a2 = pool
            .acquire_or_connect(key.clone(), move || async move {
                SshConnection::connect(&o2, p2).await
            })
            .await
            .unwrap();
        let obs2 = a2.lease.observer();
        assert!(obs2.try_lease().is_some());

        pool.detach_all();
        assert!(
            obs2.try_lease().is_none(),
            "detach_all must forbid try_lease"
        );

        // Unpooled observer forbid_lending also blocks try_lease while keeping live lease alive.
        let unpooled_lease = SharedSshLease::unpooled(a2.lease.conn().clone());
        let unpooled_obs = unpooled_lease.observer();
        assert!(unpooled_obs.try_lease().is_some());
        unpooled_obs.forbid_lending();
        assert!(unpooled_obs.try_lease().is_none());
        assert!(!unpooled_lease.is_closed());
    }

    #[tokio::test]
    async fn register_if_epoch_refuses_registration_after_epoch_advances() {
        let srv = spawn_mini_server(false, None).await;
        let dir = tempfile::tempdir().unwrap();
        let opts = server_opts(&srv, dir.path());
        let auth = AuthMaterial::new().with_hop_password(0, b"good");
        let key = SshShareKey::from_options(&opts, &auth).unwrap();
        let prompter = Arc::new(AcceptHostAndPassword {
            expected_fp: srv.host_fp.clone(),
            password: "good",
            prompts: Arc::new(AtomicU32::new(0)),
        });

        let pool = SshConnectionPool::new();
        let expected_epoch = pool.epoch();
        let conn = Arc::new(SshConnection::connect(&opts, prompter).await.unwrap());
        pool.detach_all();
        assert_ne!(pool.epoch(), expected_epoch);

        let lease = pool.register_if_epoch(expected_epoch, key.clone(), conn);
        assert!(!lease.is_pooled());
        assert_eq!(pool.len(), 0);
        assert!(pool.get(&key).is_none());
    }

    #[tokio::test]
    async fn leader_cancelled_error_promotes_follower_and_invokes_on_wait() {
        let (gate_tx, gate_rx) = watch::channel(false);
        let srv = spawn_mini_server(false, Some(gate_rx)).await;
        let dir = tempfile::tempdir().unwrap();
        let opts = server_opts(&srv, dir.path());
        let auth = AuthMaterial::new().with_hop_password(0, b"good");
        let key = SshShareKey::from_options(&opts, &auth).unwrap();
        let prompter = Arc::new(AcceptHostAndPassword {
            expected_fp: srv.host_fp.clone(),
            password: "good",
            prompts: Arc::new(AtomicU32::new(0)),
        });

        let pool = Arc::new(SshConnectionPool::new());
        let (leader_go_tx, leader_go_rx) = tokio::sync::oneshot::channel::<()>();
        let pool1 = pool.clone();
        let k1 = key.clone();
        let leader_waited = Arc::new(AtomicU32::new(0));
        let lw = leader_waited.clone();
        let h1 = tokio::spawn(async move {
            pool1
                .acquire_or_connect_with_wait(
                    k1,
                    move || async move {
                        let _ = leader_go_rx.await;
                        Err(SshError::Cancelled)
                    },
                    move || {
                        lw.fetch_add(1, Ordering::SeqCst);
                    },
                )
                .await
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(pool.in_flight_len(), 1);

        let pool2 = pool.clone();
        let k2 = key.clone();
        let o2 = opts.clone();
        let p2 = prompter.clone();
        let follower_waited = Arc::new(AtomicU32::new(0));
        let fw = follower_waited.clone();
        let h2 = tokio::spawn(async move {
            pool2
                .acquire_or_connect_with_wait(
                    k2,
                    move || async move { SshConnection::connect(&o2, p2).await },
                    move || {
                        fw.fetch_add(1, Ordering::SeqCst);
                    },
                )
                .await
        });
        tokio::time::sleep(Duration::from_millis(30)).await;

        let _ = gate_tx.send(true);
        let _ = leader_go_tx.send(());

        let r1 = h1.await.unwrap();
        assert!(matches!(r1, Err(SshError::Cancelled)));
        let r2 = h2.await.unwrap().expect("follower promoted after cancel");
        assert_eq!(r2.status, AcquireStatus::Connected);
        assert_eq!(leader_waited.load(Ordering::SeqCst), 0);
        assert_eq!(follower_waited.load(Ordering::SeqCst), 1);
        assert_eq!(pool.len(), 1);
    }

    #[tokio::test]
    async fn into_open_shell_and_sftp_have_zero_transient_lease_spike() {
        let srv = spawn_mini_server(false, None).await;
        let dir = tempfile::tempdir().unwrap();
        let opts = server_opts(&srv, dir.path());
        let auth = AuthMaterial::new().with_hop_password(0, b"good");
        let key = SshShareKey::from_options(&opts, &auth).unwrap();
        let prompter = Arc::new(AcceptHostAndPassword {
            expected_fp: srv.host_fp.clone(),
            password: "good",
            prompts: Arc::new(AtomicU32::new(0)),
        });

        let pool = SshConnectionPool::new();
        let o1 = opts.clone();
        let p1 = prompter.clone();
        let acq1 = pool
            .acquire_or_connect(key.clone(), move || async move {
                SshConnection::connect(&o1, p1).await
            })
            .await
            .unwrap();
        let mut rx_watch = acq1.lease.subscribe_count();
        assert_eq!(*rx_watch.borrow_and_update(), 1);

        let seen = Arc::new(Mutex::new(Vec::<usize>::new()));
        let seen_c = seen.clone();
        let watcher = tokio::spawn(async move {
            while rx_watch.changed().await.is_ok() {
                seen_c.lock().unwrap().push(*rx_watch.borrow_and_update());
            }
        });
        tokio::task::yield_now().await;

        let (sh1, mut rx1) = acq1
            .lease
            .into_open_shell(&ShellOptions::default())
            .await
            .unwrap();
        read_until(&mut rx1, "ready").await.unwrap();
        assert_eq!(pool.total_leases(), 1);
        assert!(
            !seen.lock().unwrap().contains(&2),
            "single pane must not spike to 2: {:?}",
            *seen.lock().unwrap()
        );

        let o2 = opts.clone();
        let p2 = prompter.clone();
        let acq2 = pool
            .acquire_or_connect(
                key,
                move || async move { SshConnection::connect(&o2, p2).await },
            )
            .await
            .unwrap();
        assert_eq!(pool.total_leases(), 2);

        let sftp = acq2
            .lease
            .into_open_sftp(SftpOptions::default())
            .await
            .unwrap();
        assert_eq!(pool.total_leases(), 2);
        assert!(
            !seen.lock().unwrap().contains(&3),
            "two panes must not spike to 3: {:?}",
            *seen.lock().unwrap()
        );

        drop(sftp);
        drop(sh1);
        watcher.abort();
    }

    #[tokio::test]
    async fn detach_all_followed_by_close_all_disconnects_live_connection() {
        let srv = spawn_mini_server(false, None).await;
        let dir = tempfile::tempdir().unwrap();
        let opts = server_opts(&srv, dir.path());
        let auth = AuthMaterial::new().with_hop_password(0, b"good");
        let key = SshShareKey::from_options(&opts, &auth).unwrap();
        let prompter = Arc::new(AcceptHostAndPassword {
            expected_fp: srv.host_fp.clone(),
            password: "good",
            prompts: Arc::new(AtomicU32::new(0)),
        });

        let pool = SshConnectionPool::new();
        let a1 = pool
            .acquire_or_connect(key, move || async move {
                SshConnection::connect(&opts, prompter).await
            })
            .await
            .unwrap();
        pool.detach_all();
        assert_eq!(pool.len(), 0);
        assert!(!a1.lease.is_closed());

        pool.close_all().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), a1.lease.lost()).await;
        assert!(a1.lease.is_closed());
    }

    #[tokio::test]
    async fn max_sessions_channel_refusal_on_reused_lease_detaches_and_allows_fresh_retry() {
        let srv = spawn_mini_server_with_limit(false, None, Some(1)).await;
        let dir = tempfile::tempdir().unwrap();
        let opts = server_opts(&srv, dir.path());
        let auth = AuthMaterial::new().with_hop_password(0, b"good");
        let key = SshShareKey::from_options(&opts, &auth).unwrap();
        let prompter = Arc::new(AcceptHostAndPassword {
            expected_fp: srv.host_fp.clone(),
            password: "good",
            prompts: Arc::new(AtomicU32::new(0)),
        });

        let pool = SshConnectionPool::new();
        let o1 = opts.clone();
        let p1 = prompter.clone();
        let acq1 = pool
            .acquire_or_connect(key.clone(), move || async move {
                SshConnection::connect(&o1, p1).await
            })
            .await
            .unwrap();
        let (sh1, mut rx1) = acq1
            .lease
            .into_open_shell(&ShellOptions::default())
            .await
            .unwrap();
        read_until(&mut rx1, "ready").await.unwrap();

        // Second acquire reuses connection #1, then channel open #2 hits MaxSessions=1.
        let o2 = opts.clone();
        let p2 = prompter.clone();
        let acq2 = pool
            .acquire_or_connect(key.clone(), move || async move {
                SshConnection::connect(&o2, p2).await
            })
            .await
            .unwrap();
        assert_eq!(acq2.status, AcquireStatus::Reused);
        let obs2 = acq2.lease.observer();
        assert!(
            acq2.lease
                .into_open_shell(&ShellOptions::default())
                .await
                .is_err(),
            "MaxSessions=1 must refuse second session channel on conn #1"
        );
        // Detaching the saturated entry lets a fresh connection succeed cleanly while sh1 stays up.
        obs2.detach();
        assert_eq!(pool.len(), 0);
        let fresh = SharedSshLease::unpooled(Arc::new(
            SshConnection::connect(&opts, prompter).await.unwrap(),
        ));
        let (sh2, mut rx2) = fresh
            .into_open_shell(&ShellOptions::default())
            .await
            .unwrap();
        read_until(&mut rx2, "ready").await.unwrap();
        assert_eq!(srv.connects.load(Ordering::SeqCst), 2);
        assert!(sh1.try_write(bytes::Bytes::from_static(b"ping\n")));
        read_until(&mut rx1, "pong").await.unwrap();

        drop(sh1);
        drop(sh2);
    }

    #[test]
    fn forwarding_grants_are_part_of_the_share_key() {
        let auth = AuthMaterial::new();
        let plain = SshShareKey::from_options(&base_opts(), &auth).unwrap();

        let mut agent = base_opts();
        agent.forward_agent = true;
        let agent_key = SshShareKey::from_options(&agent, &auth).unwrap();
        assert_ne!(
            agent_key, plain,
            "agent forwarding must not share with a tab that did not ask"
        );
        assert_eq!(
            agent_key,
            SshShareKey::from_options(&agent, &auth).unwrap(),
            "tabs that asked identically may share"
        );

        let mut x11 = base_opts();
        x11.forward_x11 = true;
        let mut x11_trusted = x11.clone();
        x11_trusted.forward_x11_trusted = true;
        let both = {
            let mut o = x11.clone();
            o.forward_agent = true;
            o
        };
        let keys: Vec<_> = [&x11, &x11_trusted, &both, &agent]
            .into_iter()
            .map(|o| SshShareKey::from_options(o, &auth).unwrap())
            .collect();
        for (i, a) in keys.iter().enumerate() {
            assert_ne!(a, &plain);
            for b in &keys[i + 1..] {
                assert_ne!(a, b);
            }
        }

        // SFTP opens a pure subsystem channel: it may borrow from an agent-forwarding tab.
        assert!(agent_key.matches_for_sftp(&plain));
        assert!(plain.matches_for_sftp(&agent_key));
    }

    async fn acquire_with(
        pool: &SshConnectionPool,
        srv: &MiniSshServer,
        opts: &ConnectOptions,
    ) -> AcquiredSsh {
        let auth = AuthMaterial::new().with_hop_password(0, b"good");
        let key = SshShareKey::from_options(opts, &auth).unwrap();
        let prompter = Arc::new(AcceptHostAndPassword {
            expected_fp: srv.host_fp.clone(),
            password: "good",
            prompts: Arc::new(AtomicU32::new(0)),
        });
        let opts = opts.clone();
        pool.acquire_or_connect(key, move || async move {
            SshConnection::connect(&opts, prompter).await
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn pool_request_with_a_different_forwarding_grant_does_not_reuse_the_entry() {
        let srv = spawn_mini_server(false, None).await;
        let dir = tempfile::tempdir().unwrap();
        let pool = SshConnectionPool::new();
        let plain = server_opts(&srv, dir.path());
        let mut agent = plain.clone();
        agent.forward_agent = true;

        // A plain tab opens first and is pooled; a tab that forwards the agent must not join it.
        let first = acquire_with(&pool, &srv, &plain).await;
        let fwd = acquire_with(&pool, &srv, &agent).await;
        assert_eq!(fwd.status, AcquireStatus::Connected);
        assert!(!Arc::ptr_eq(first.lease.conn(), fwd.lease.conn()));
        // ... and a plain tab must not join the forwarding tab's connection either.
        let second = acquire_with(&pool, &srv, &plain).await;
        assert_eq!(second.status, AcquireStatus::Reused);
        assert!(Arc::ptr_eq(first.lease.conn(), second.lease.conn()));
        assert_eq!(srv.connects.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn forwarding_connections_are_never_shared_between_pool_requests() {
        let srv = spawn_mini_server(false, None).await;
        let dir = tempfile::tempdir().unwrap();
        let pool = SshConnectionPool::new();
        let mut agent = server_opts(&srv, dir.path());
        agent.forward_agent = true;
        let mut x11 = server_opts(&srv, dir.path());
        x11.forward_x11 = true;
        x11.forward_x11_trusted = true;
        x11.x11_display = Some("127.0.0.1:0".into());

        for opts in [agent, x11] {
            let a = acquire_with(&pool, &srv, &opts).await;
            let b = acquire_with(&pool, &srv, &opts).await;
            assert_eq!(a.status, AcquireStatus::Connected);
            assert_eq!(
                b.status,
                AcquireStatus::Connected,
                "a grant is never reused"
            );
            assert!(!Arc::ptr_eq(a.lease.conn(), b.lease.conn()));
            assert!(!a.lease.is_pooled() && !b.lease.is_pooled());
        }
        assert_eq!(
            pool.len(),
            0,
            "nothing carrying a grant is left in the pool"
        );
    }

    #[tokio::test]
    async fn stopping_x11_on_one_tab_leaves_the_other_tabs_forwarding_active() {
        let srv = spawn_mini_server(false, None).await;
        let dir = tempfile::tempdir().unwrap();
        let pool = SshConnectionPool::new();
        let mut x11 = server_opts(&srv, dir.path());
        x11.forward_x11 = true;
        x11.forward_x11_trusted = true;
        x11.x11_display = Some("127.0.0.1:0".into());

        let a = acquire_with(&pool, &srv, &x11).await;
        let b = acquire_with(&pool, &srv, &x11).await;
        a.lease.conn().x11_halt();
        assert_eq!(
            a.lease.conn().x11_status().unwrap().state,
            crate::ssh::X11State::Halted
        );
        assert_ne!(
            b.lease.conn().x11_status().unwrap().state,
            crate::ssh::X11State::Halted,
            "Stop X11 in one tab must not stop it in another"
        );
        // Same for the agent: stopping one tab's forwarding leaves the other's enabled.
        let mut agent = server_opts(&srv, dir.path());
        agent.forward_agent = true;
        let c = acquire_with(&pool, &srv, &agent).await;
        let d = acquire_with(&pool, &srv, &agent).await;
        assert!(c.lease.conn().agent_forward_status().enabled);
        c.lease.conn().stop_agent_forward();
        assert!(!c.lease.conn().agent_forward_status().enabled);
        assert!(d.lease.conn().agent_forward_status().enabled);
    }

    #[tokio::test]
    async fn a_connection_reports_that_it_carries_forwarding_to_whoever_borrows_it() {
        let srv = spawn_mini_server(false, None).await;
        let dir = tempfile::tempdir().unwrap();
        let pool = SshConnectionPool::new();
        let plain = server_opts(&srv, dir.path());
        let a = acquire_with(&pool, &srv, &plain).await;
        assert!(!a.lease.conn().carries_forwarding());

        let mut x11 = plain.clone();
        x11.forward_x11 = true;
        let b = acquire_with(&pool, &srv, &x11).await;
        assert!(b.lease.conn().carries_forwarding());

        // The agent is granted after connecting; it counts from the moment it is reserved.
        let c = SharedSshLease::unpooled(Arc::new(
            SshConnection::connect(
                &plain,
                Arc::new(AcceptHostAndPassword {
                    expected_fp: srv.host_fp.clone(),
                    password: "good",
                    prompts: Arc::new(AtomicU32::new(0)),
                }),
            )
            .await
            .unwrap(),
        ));
        assert!(!c.conn().carries_forwarding());
        c.conn().reserve_forwarding();
        assert!(c.conn().carries_forwarding());
    }

    #[tokio::test]
    async fn a_pooled_connection_refuses_forwarding_grants_made_after_connecting() {
        let srv = spawn_mini_server(false, None).await;
        let dir = tempfile::tempdir().unwrap();
        let pool = SshConnectionPool::new();
        let plain = server_opts(&srv, dir.path());
        let a = acquire_with(&pool, &srv, &plain).await;
        let b = acquire_with(&pool, &srv, &plain).await;
        assert!(a.lease.is_pooled() && b.lease.is_shared());
        assert!(
            !a.lease.conn().enable_agent_forward(),
            "enabling the agent on a connection other tabs share would hand it to them"
        );
        assert!(!b.lease.conn().agent_forward_status().enabled);

        // An unpooled connection can still be granted (the tab that asked owns it alone).
        let own = SharedSshLease::unpooled(Arc::new(
            SshConnection::connect(
                &plain,
                Arc::new(AcceptHostAndPassword {
                    expected_fp: srv.host_fp.clone(),
                    password: "good",
                    prompts: Arc::new(AtomicU32::new(0)),
                }),
            )
            .await
            .unwrap(),
        ));
        assert!(own.conn().enable_agent_forward());
    }

    #[tokio::test]
    async fn shell_that_ends_with_x11_armed_releases_its_lease_at_once() {
        let srv = spawn_mini_server(true, None).await;
        let dir = tempfile::tempdir().unwrap();
        let pool = SshConnectionPool::new();
        let mut opts = server_opts(&srv, dir.path());
        opts.forward_x11 = true;
        opts.forward_x11_trusted = true;
        opts.x11_display = Some("127.0.0.1:0".into());

        let acq = acquire_with(&pool, &srv, &opts).await;
        let conn = acq.lease.conn().clone();
        let obs = acq.lease.observer();
        let (sh, mut rx) = acq
            .lease
            .into_open_shell(&ShellOptions::default())
            .await
            .unwrap();
        let end = read_until(&mut rx, "never").await.unwrap_err();
        assert_eq!(end, Some(ShellEnd::Exited(7)));
        // The server accepted forwarding for this shell, so X11 really was armed.
        assert!(
            matches!(
                conn.x11_status().unwrap().state,
                crate::ssh::X11State::Ended
                    | crate::ssh::X11State::Halted
                    | crate::ssh::X11State::Stopped
            ),
            "{:?}",
            conn.x11_status()
        );
        // The ended shell (still held by the "tab") must not keep the transport alive.
        let mut left = obs.lease_count();
        for _ in 0..100 {
            if left == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            left = obs.lease_count();
        }
        assert_eq!(
            left, 0,
            "an ended shell keeps its lease until the tab closes"
        );
        drop(sh);
    }

    /// The tab can reach its connection only through the lease its shell owns, so when that lease
    /// was the last one on a connection that carries forwarding, releasing it must stop the
    /// forwarding (open X connections close, later ones are refused) and disconnect. Something
    /// else holding an `Arc` to the connection (here the test) must not keep it forwarding.
    #[tokio::test]
    async fn the_last_lease_of_a_forwarding_connection_halts_it_and_disconnects() {
        let srv = spawn_mini_server(true, None).await;
        let dir = tempfile::tempdir().unwrap();
        let pool = SshConnectionPool::new();
        let mut opts = server_opts(&srv, dir.path());
        opts.forward_x11 = true;
        opts.forward_x11_trusted = true;
        opts.x11_display = Some("127.0.0.1:0".into());

        let acq = acquire_with(&pool, &srv, &opts).await;
        assert!(!acq.lease.is_pooled());
        let conn = acq.lease.conn().clone();
        let (sh, mut rx) = acq
            .lease
            .into_open_shell(&ShellOptions::default())
            .await
            .unwrap();
        let end = read_until(&mut rx, "never").await.unwrap_err();
        assert_eq!(end, Some(ShellEnd::Exited(7)));
        let mut closed = false;
        for _ in 0..100 {
            if conn.is_closed() {
                closed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(closed, "the connection outlived its last lease");
        assert!(
            matches!(
                conn.x11_status().unwrap().state,
                crate::ssh::X11State::Halted | crate::ssh::X11State::Stopped
            ),
            "forwarding was not stopped when its last lease went"
        );
        drop(sh);
    }
    fn phase_of(pool: &SshConnectionPool, lease: &SharedSshLease) -> Option<EntryPhase> {
        let LeaseInner::Pooled { entry, .. } = &lease.inner else {
            return None;
        };
        lock(&pool.core.state)
            .records
            .get(&entry.id)
            .map(|r| r.phase)
    }

    #[tokio::test]
    async fn entry_phase_moves_forward_only_and_gates_lending_and_disconnect() {
        let srv = spawn_mini_server(false, None).await;
        let dir = tempfile::tempdir().unwrap();
        let opts = server_opts(&srv, dir.path());
        let auth = AuthMaterial::new().with_hop_password(0, b"good");
        let key = SshShareKey::from_options(&opts, &auth).unwrap();
        let prompter = Arc::new(AcceptHostAndPassword {
            expected_fp: srv.host_fp.clone(),
            password: "good",
            prompts: Arc::new(AtomicU32::new(0)),
        });
        let pool = SshConnectionPool::new();
        let o = opts.clone();
        let acq = pool
            .acquire_or_connect(key.clone(), move || async move {
                SshConnection::connect(&o, prompter).await
            })
            .await
            .unwrap();
        let lease = acq.lease;
        let obs = lease.observer();
        assert_eq!(phase_of(&pool, &lease), Some(EntryPhase::Active));
        let extra = obs.try_lease().expect("an active entry lends");
        assert_eq!(lease.lease_count(), 2);

        // Detaching: out of the key index, no new lease, existing ones keep counting.
        assert!(lease.detach());
        assert_eq!(phase_of(&pool, &lease), Some(EntryPhase::Draining));
        assert!(pool.get(&key).is_none());
        assert!(obs.try_lease().is_none());
        assert_eq!(pool.total_leases(), 2);
        // A second detach changes nothing.
        assert!(!lease.detach());
        assert_eq!(phase_of(&pool, &lease), Some(EntryPhase::Draining));

        // Closing everything disconnects the draining entry and never moves it back.
        pool.close_all().await;
        assert_eq!(phase_of(&pool, &lease), Some(EntryPhase::Disconnected));
        assert!(obs.try_lease().is_none());
        lease.detach();
        assert_eq!(phase_of(&pool, &lease), Some(EntryPhase::Disconnected));

        // The record goes with the last lease.
        drop(lease);
        assert_eq!(pool.total_leases(), 1);
        drop(extra);
        assert_eq!(pool.total_leases(), 0);
    }

    #[tokio::test]
    async fn should_pool_false_never_inserts_into_pool_and_wakes_followers_detached() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let (gate_tx, gate_rx) = watch::channel(false);
            let srv = spawn_mini_server(false, Some(gate_rx)).await;
            let dir = tempfile::tempdir().unwrap();
            let opts = server_opts(&srv, dir.path());
            let auth = AuthMaterial::new().with_hop_password(0, b"good");
            let key = SshShareKey::from_options(&opts, &auth).unwrap();
            let prompter = Arc::new(AcceptHostAndPassword {
                expected_fp: srv.host_fp.clone(),
                password: "good",
                prompts: Arc::new(AtomicU32::new(0)),
            });

            let pool = Arc::new(SshConnectionPool::new());
            let pool1 = pool.clone();
            let k1 = key.clone();
            let o1 = opts.clone();
            let p1 = prompter.clone();
            let h1 = tokio::spawn(async move {
                pool1
                    .acquire_or_connect_with_wait_if(
                        k1,
                        move || async move { SshConnection::connect(&o1, p1).await },
                        || {},
                        |_| false,
                    )
                    .await
            });

            tokio::time::sleep(Duration::from_millis(30)).await;
            assert_eq!(pool.in_flight_len(), 1);

            let pool2 = pool.clone();
            let k2 = key.clone();
            let o2 = opts.clone();
            let p2 = prompter.clone();
            let waited = Arc::new(AtomicU32::new(0));
            let w2 = waited.clone();
            let h2 = tokio::spawn(async move {
                pool2
                    .acquire_or_connect_with_wait_if(
                        k2,
                        move || async move { SshConnection::connect(&o2, p2).await },
                        move || {
                            w2.fetch_add(1, Ordering::SeqCst);
                        },
                        |_| true,
                    )
                    .await
            });

            tokio::time::sleep(Duration::from_millis(30)).await;
            let _ = gate_tx.send(true);

            let r1 = h1.await.unwrap().expect("leader connects");
            let r2 = h2.await.unwrap().expect("follower reconnects unpooled");
            assert_eq!(r1.status, AcquireStatus::Connected);
            assert!(!r1.lease.is_pooled());
            assert_eq!(r2.status, AcquireStatus::Connected);
            assert!(!r2.lease.is_pooled());
            assert!(!Arc::ptr_eq(r1.lease.conn(), r2.lease.conn()));
            assert_eq!(waited.load(Ordering::SeqCst), 1);
            assert_eq!(pool.len(), 0);
            assert!(pool.get(&key).is_none());
            assert_eq!(srv.connects.load(Ordering::SeqCst), 2);
        })
        .await
        .expect("timed out");
    }

    #[tokio::test]
    async fn unpooled_counter_watch_stays_consistent_under_concurrent_clone_and_drop() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let srv = spawn_mini_server(false, None).await;
            let dir = tempfile::tempdir().unwrap();
            let opts = server_opts(&srv, dir.path());
            let prompter = Arc::new(AcceptHostAndPassword {
                expected_fp: srv.host_fp.clone(),
                password: "good",
                prompts: Arc::new(AtomicU32::new(0)),
            });
            let conn = Arc::new(SshConnection::connect(&opts, prompter).await.unwrap());
            let root = SharedSshLease::unpooled(conn);
            let obs = root.observer();
            let rx = root.subscribe_count();

            let barrier = Arc::new(tokio::sync::Barrier::new(9));
            let mut handles = Vec::new();
            for _ in 0..8 {
                let obs = obs.clone();
                let b = barrier.clone();
                handles.push(tokio::spawn(async move {
                    b.wait().await;
                    for _ in 0..100 {
                        if let Some(l) = obs.try_lease() {
                            let c = l.clone();
                            tokio::task::yield_now().await;
                            drop(c);
                            drop(l);
                        }
                    }
                }));
            }
            barrier.wait().await;
            for h in handles {
                h.await.unwrap();
            }
            assert_eq!(root.lease_count(), 1);
            assert_eq!(*rx.borrow(), 1);
            drop(root);
            assert_eq!(obs.lease_count(), 0);
            assert_eq!(*rx.borrow(), 0);
        })
        .await
        .expect("timed out");
    }

    mod model;
}
