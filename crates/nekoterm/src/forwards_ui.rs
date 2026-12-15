//! Pure live port-forwarding formatting, validation and backend seam.
//!
//! No gpui types live here so every formatting rule, validation boundary and error
//! sanitiser is unit tested without a window. The modal dialog is in `forwards_dialog`.

use futures::future::BoxFuture;
use nekoterm_core::ssh::{
    ForwardId, ForwardInfo, ForwardSpec, ForwardState, SshConnection, valid_host,
};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

/// Default bind host shown in the Add forward form (loopback only).
pub const DEFAULT_BIND_HOST: &str = "127.0.0.1";

/// Maximum time an async add/remove port-forward operation may wait on the SSH connection.
pub const FORWARD_OP_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum length of a host shown in an endpoint summary.
const ENDPOINT_HOST_MAX: usize = 96;

/// Live forward backend used by the Port Forwards dialog so UI tests can substitute a mock.
pub trait ForwardBackend: Send + Sync {
    /// Human-readable session label (`user@host` or `host:port`).
    fn label(&self) -> String;

    /// Snapshot of all forwards currently tracked on the connection.
    fn forwards(&self) -> Vec<ForwardInfo>;

    /// Whether the underlying SSH connection is still open.
    fn is_connected(&self) -> bool;

    /// Start a new port forward asynchronously.
    fn add_forward(&self, spec: ForwardSpec) -> BoxFuture<'static, Result<ForwardId, String>>;

    /// Stop and remove a port forward asynchronously.
    fn remove_forward(&self, id: ForwardId) -> BoxFuture<'static, Result<(), String>>;
}

/// Real backend backed by a weak handle to a live [`SshConnection`] and an active flag
/// owned by the SSH view's RAII connection holder.
///
/// Holding a `Weak` ensures an open dialog never keeps a closed SSH connection alive, and the
/// `active` flag ensures an ended pane immediately reports disconnected even if another channel
/// still briefly holds an `Arc<SshConnection>`.
pub struct SshForwardBackend {
    conn: Weak<SshConnection>,
    active: Arc<AtomicBool>,
    label: String,
}

impl SshForwardBackend {
    pub fn new(
        conn: Weak<SshConnection>,
        active: Arc<AtomicBool>,
        label: impl Into<String>,
    ) -> Self {
        Self {
            conn,
            active,
            label: label.into(),
        }
    }

    fn upgrade_live(
        conn: &Weak<SshConnection>,
        active: &AtomicBool,
    ) -> Result<Arc<SshConnection>, String> {
        if !active.load(Ordering::SeqCst) {
            return Err("The SSH connection has closed.".into());
        }
        let Some(c) = conn.upgrade() else {
            return Err("The SSH connection has closed.".into());
        };
        if c.is_closed() {
            return Err("The SSH connection has closed.".into());
        }
        Ok(c)
    }
}

async fn run_add_bounded<AddFut, RemFut, RemFn, LostFut, LostFn, E>(
    active: &AtomicBool,
    timeout: Duration,
    add_fut: AddFut,
    remove_fn: RemFn,
    lost_fn: LostFn,
) -> Result<ForwardId, String>
where
    AddFut: std::future::Future<Output = Result<ForwardId, E>>,
    RemFn: FnOnce(ForwardId) -> RemFut,
    RemFut: std::future::Future<Output = Result<(), E>>,
    LostFn: Fn() -> LostFut,
    LostFut: std::future::Future<Output = String>,
    E: std::fmt::Display,
{
    let lost_during_add = lost_fn();
    let id = tokio::select! {
        res = tokio::time::timeout(timeout, add_fut) => match res {
            Ok(Ok(id)) => id,
            Ok(Err(e)) => return Err(e.to_string()),
            Err(_) => {
                return Err("Timed out waiting for the SSH server to start the port forward.".into());
            }
        },
        why = lost_during_add => return Err(why),
    };
    if !active.load(Ordering::SeqCst) {
        let lost_during_rollback = lost_fn();
        tokio::select! {
            _ = tokio::time::timeout(timeout, remove_fn(id)) => {}
            _ = lost_during_rollback => {}
        }
        return Err("The SSH connection has closed.".into());
    }
    Ok(id)
}

async fn run_remove_bounded<RemFut, LostFut, E>(
    timeout: Duration,
    remove_fut: RemFut,
    lost_fut: LostFut,
) -> Result<(), String>
where
    RemFut: std::future::Future<Output = Result<(), E>>,
    LostFut: std::future::Future<Output = String>,
    E: std::fmt::Display,
{
    tokio::select! {
        res = tokio::time::timeout(timeout, remove_fut) => match res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err("Timed out waiting for the SSH server to stop the port forward.".into()),
        },
        why = lost_fut => Err(why),
    }
}

impl ForwardBackend for SshForwardBackend {
    fn label(&self) -> String {
        self.label.clone()
    }

    fn forwards(&self) -> Vec<ForwardInfo> {
        if !self.active.load(Ordering::SeqCst) {
            return Vec::new();
        }
        self.conn.upgrade().map_or_else(Vec::new, |c| c.forwards())
    }

    fn is_connected(&self) -> bool {
        self.active.load(Ordering::SeqCst) && self.conn.upgrade().is_some_and(|c| !c.is_closed())
    }

    fn add_forward(&self, spec: ForwardSpec) -> BoxFuture<'static, Result<ForwardId, String>> {
        let conn = self.conn.clone();
        let active = self.active.clone();
        Box::pin(async move {
            let c = Self::upgrade_live(&conn, &active)?;
            let (tx, rx) = futures::channel::oneshot::channel();
            if let Err(e) = nekoterm_core::ssh::runtime::spawn(async move {
                let res = run_add_bounded(
                    &active,
                    FORWARD_OP_TIMEOUT,
                    c.add_forward(spec),
                    |id| c.remove_forward(id),
                    || async { c.lost().await.to_string() },
                )
                .await;
                let _ = tx.send(res);
            }) {
                return Err(e.to_string());
            }
            rx.await
                .unwrap_or_else(|_| Err("The port forward request was cancelled.".into()))
        })
    }

    fn remove_forward(&self, id: ForwardId) -> BoxFuture<'static, Result<(), String>> {
        let conn = self.conn.clone();
        let active = self.active.clone();
        Box::pin(async move {
            let c = Self::upgrade_live(&conn, &active)?;
            let (tx, rx) = futures::channel::oneshot::channel();
            if let Err(e) = nekoterm_core::ssh::runtime::spawn(async move {
                let res = run_remove_bounded(FORWARD_OP_TIMEOUT, c.remove_forward(id), async {
                    c.lost().await.to_string()
                })
                .await;
                let _ = tx.send(res);
            }) {
                return Err(e.to_string());
            }
            rx.await
                .unwrap_or_else(|_| Err("The port forward request was cancelled.".into()))
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForwardKind {
    Local,
    Remote,
    Dynamic,
}

impl ForwardKind {
    pub const ALL: [ForwardKind; 3] = [
        ForwardKind::Local,
        ForwardKind::Remote,
        ForwardKind::Dynamic,
    ];

    pub fn badge(self) -> &'static str {
        match self {
            ForwardKind::Local => "L",
            ForwardKind::Remote => "R",
            ForwardKind::Dynamic => "D",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ForwardKind::Local => "Local (-L)",
            ForwardKind::Remote => "Remote (-R)",
            ForwardKind::Dynamic => "Dynamic (-D)",
        }
    }

    pub fn uses_target(self) -> bool {
        !matches!(self, ForwardKind::Dynamic)
    }

    pub fn from_spec(spec: &ForwardSpec) -> Self {
        match spec {
            ForwardSpec::Local { .. } => ForwardKind::Local,
            ForwardSpec::Remote { .. } => ForwardKind::Remote,
            ForwardSpec::Dynamic { .. } => ForwardKind::Dynamic,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayState {
    Active,
    Starting,
    Failed,
    Stopped,
}

impl DisplayState {
    pub fn from_forward_state(state: &ForwardState) -> Self {
        match state {
            ForwardState::Active => DisplayState::Active,
            ForwardState::Failed => DisplayState::Failed,
            ForwardState::Stopped => DisplayState::Stopped,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            DisplayState::Active => "Active",
            DisplayState::Starting => "Starting",
            DisplayState::Failed => "Failed",
            DisplayState::Stopped => "Stopped",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForwardSummary {
    pub id: ForwardId,
    pub kind: ForwardKind,
    pub kind_badge: &'static str,
    pub endpoints: String,
    pub state: DisplayState,
    pub state_label: &'static str,
    pub bound_port: u16,
    pub active_connections: usize,
    pub total_connections: u64,
    pub connections_text: String,
    pub bytes_up: u64,
    pub bytes_down: u64,
    pub traffic_text: String,
    pub last_error: Option<String>,
    pub action_label: &'static str,
}

/// Format a byte count using binary IEC units (`B`, `KiB`, `MiB`, `GiB`, `TiB`).
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut idx = 0usize;
    while value >= 1024.0 && idx < UNITS.len() - 1 {
        value /= 1024.0;
        idx += 1;
    }
    if value < 10.0 {
        format!("{value:.1} {}", UNITS[idx])
    } else {
        format!("{value:.0} {}", UNITS[idx])
    }
}

pub fn format_traffic(bytes_up: u64, bytes_down: u64) -> String {
    format!(
        "\u{2191} {} \u{00b7} \u{2193} {}",
        format_bytes(bytes_up),
        format_bytes(bytes_down)
    )
}

pub fn format_connections(active: usize, total: u64) -> String {
    format!("{active} active / {total} total")
}

/// Sanitize a server- or OS-supplied error string for single-line UI display.
pub fn sanitize_error(err: &str) -> String {
    crate::ui::display::message_text(err)
}

fn format_endpoint_host(host: &str) -> String {
    let clean = crate::ui::display::display_text(host, ENDPOINT_HOST_MAX);
    if clean.contains(':') && !clean.starts_with('[') {
        format!("[{clean}]")
    } else {
        clean
    }
}

fn effective_port(spec: &ForwardSpec, bound_port: u16) -> u16 {
    if bound_port != 0 {
        bound_port
    } else {
        match spec {
            ForwardSpec::Local { bind_port, .. }
            | ForwardSpec::Remote { bind_port, .. }
            | ForwardSpec::Dynamic { bind_port, .. } => *bind_port,
        }
    }
}

/// Human-readable endpoint summary for a live forward.
pub fn format_endpoints(spec: &ForwardSpec, bound_port: u16) -> String {
    let port = effective_port(spec, bound_port);
    match spec {
        ForwardSpec::Local {
            bind_host,
            dest_host,
            dest_port,
            ..
        } => {
            let bind = bind_host
                .as_deref()
                .map(format_endpoint_host)
                .filter(|h| !h.is_empty())
                .unwrap_or_else(|| DEFAULT_BIND_HOST.to_string());
            let dest = format_endpoint_host(dest_host);
            format!("{bind}:{port} -> {dest}:{dest_port}")
        }
        ForwardSpec::Remote {
            bind_host,
            dest_host,
            dest_port,
            ..
        } => {
            let bind = match bind_host.as_deref() {
                None => "remote".to_string(),
                Some(h) => {
                    let clean = format_endpoint_host(h);
                    if clean.is_empty() {
                        "remote".to_string()
                    } else {
                        clean
                    }
                }
            };
            let dest = format_endpoint_host(dest_host);
            format!("{bind}:{port} -> {dest}:{dest_port}")
        }
        ForwardSpec::Dynamic { bind_host, .. } => {
            let bind = bind_host
                .as_deref()
                .map(format_endpoint_host)
                .filter(|h| !h.is_empty())
                .unwrap_or_else(|| DEFAULT_BIND_HOST.to_string());
            format!("SOCKS5 {bind}:{port}")
        }
    }
}

pub fn summarize(info: &ForwardInfo) -> ForwardSummary {
    let kind = ForwardKind::from_spec(&info.spec);
    let state = DisplayState::from_forward_state(&info.state);
    let last_error = info
        .last_error
        .as_deref()
        .map(sanitize_error)
        .filter(|s| !s.is_empty());
    let action_label = if info.state == ForwardState::Active {
        "Stop"
    } else {
        "Remove"
    };
    ForwardSummary {
        id: info.id,
        kind,
        kind_badge: kind.badge(),
        endpoints: format_endpoints(&info.spec, info.bound_port),
        state,
        state_label: state.label(),
        bound_port: effective_port(&info.spec, info.bound_port),
        active_connections: info.active_connections,
        total_connections: info.total_connections,
        connections_text: format_connections(info.active_connections, info.total_connections),
        bytes_up: info.bytes_up,
        bytes_down: info.bytes_down,
        traffic_text: format_traffic(info.bytes_up, info.bytes_down),
        last_error,
        action_label,
    }
}

/// Where a live forward came from: the bookmark this tab was opened from lists it (it comes
/// back on every reconnect and every new tab), or it was added in this dialog and ends with the
/// connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForwardOrigin {
    Bookmark,
    SessionOnly,
}

impl ForwardOrigin {
    pub fn label(self) -> &'static str {
        match self {
            Self::Bookmark => "from bookmark",
            Self::SessionOnly => "this session only",
        }
    }
}

/// The origin of a live forward, given the forwards the bookmark lists (`saved`).
pub fn origin_of(spec: &ForwardSpec, saved: &[ForwardSpec]) -> ForwardOrigin {
    if saved.contains(spec) {
        ForwardOrigin::Bookmark
    } else {
        ForwardOrigin::SessionOnly
    }
}

/// The forwards of a connection that came from this session only: running (or stopped by the
/// connection's end) and listed neither by the bookmark at connect time nor by a later "Save to
/// bookmark" (`known`). One entry per spec. Failed forwards never ran, so nothing is lost.
pub fn session_only_specs(infos: &[ForwardInfo], known: &[ForwardSpec]) -> Vec<ForwardSpec> {
    let mut out: Vec<ForwardSpec> = Vec::new();
    for i in infos {
        if i.state == ForwardState::Failed || known.contains(&i.spec) || out.contains(&i.spec) {
            continue;
        }
        out.push(i.spec.clone());
    }
    out
}

/// The line the Reconnect question and the pane's notice use for one forward.
pub fn forward_line(spec: &ForwardSpec) -> String {
    format_endpoints(spec, 0)
}

/// The session-only forwards of `infos` judged against the bookmark as it is now (`current`, when
/// it could be read) and otherwise as it was at connect time: a forward added to the bookmark in
/// the editor while connected is not session-only, one removed there is.
pub fn session_only_against(
    infos: &[ForwardInfo],
    current: Option<&[ForwardSpec]>,
    connect_time: &[ForwardSpec],
) -> Vec<ForwardSpec> {
    session_only_specs(infos, current.unwrap_or(connect_time))
}

/// What a pane remembers about forwards across reconnects: the forwards its last connection
/// carried when it ended with this pane the last one on it, until the next connection says which
/// of them did not come back.
#[derive(Default, Debug)]
pub struct ForwardMemory {
    lost: Vec<ForwardSpec>,
}

impl ForwardMemory {
    /// The connection ended with these forwards on it (and nobody else using it).
    pub fn record_lost(&mut self, lost: Vec<ForwardSpec>) {
        for s in lost {
            if !self.lost.contains(&s) {
                self.lost.push(s);
            }
        }
    }

    /// A connection came up with `restored` (what the bookmark lists now, read again for this
    /// attempt): the note for the forwards of the last one that are not among them (said once).
    pub fn on_connected(&mut self, restored: &[ForwardSpec]) -> Option<String> {
        let mut lost = std::mem::take(&mut self.lost);
        lost.retain(|s| !restored.contains(s));
        lost_note(&lost)
    }

    /// The pane is closed, or aimed at another host: nothing to say later.
    pub fn forget(&mut self) {
        self.lost.clear();
    }
}

/// "These port forwards were not restored: ..." (at most a few named).
pub fn lost_note(lost: &[ForwardSpec]) -> Option<String> {
    if lost.is_empty() {
        return None;
    }
    let mut list = lost
        .iter()
        .take(3)
        .map(forward_line)
        .collect::<Vec<_>>()
        .join(", ");
    if lost.len() > 3 {
        list.push_str(&format!(" and {} more", lost.len() - 3));
    }
    Some(format!(
        "Port forwards that ran on the previous connection were not restored: {list}. Add them again in Port forwards (Save to bookmark keeps them)."
    ))
}

/// The stored form of a live forward (no name: the dialog has none).
pub fn stored_forward(spec: &ForwardSpec) -> nekoterm_store::model::PortForward {
    use nekoterm_store::model::PortForward;
    match spec.clone() {
        ForwardSpec::Local {
            bind_host,
            bind_port,
            dest_host,
            dest_port,
        } => PortForward::Local {
            name: String::new(),
            bind_host,
            bind_port,
            dest_host,
            dest_port,
        },
        ForwardSpec::Remote {
            bind_host,
            bind_port,
            dest_host,
            dest_port,
        } => PortForward::Remote {
            name: String::new(),
            bind_host,
            bind_port,
            dest_host,
            dest_port,
        },
        ForwardSpec::Dynamic {
            bind_host,
            bind_port,
        } => PortForward::Dynamic {
            name: String::new(),
            bind_host,
            bind_port,
        },
    }
}

/// The live-forward form of a stored forward (the name is dropped: the dialog has none).
pub fn spec_of_stored(f: &nekoterm_store::model::PortForward) -> ForwardSpec {
    use nekoterm_store::model::PortForward;
    match f.clone() {
        PortForward::Local {
            bind_host,
            bind_port,
            dest_host,
            dest_port,
            ..
        } => ForwardSpec::Local {
            bind_host,
            bind_port,
            dest_host,
            dest_port,
        },
        PortForward::Remote {
            bind_host,
            bind_port,
            dest_host,
            dest_port,
            ..
        } => ForwardSpec::Remote {
            bind_host,
            bind_port,
            dest_host,
            dest_port,
        },
        PortForward::Dynamic {
            bind_host,
            bind_port,
            ..
        } => ForwardSpec::Dynamic {
            bind_host,
            bind_port,
        },
    }
}

/// The forwards a bookmark lists, as live specs. Empty for a bookmark that is not SSH.
pub fn saved_specs(b: &nekoterm_store::model::Bookmark) -> Vec<ForwardSpec> {
    match &b.session {
        nekoterm_store::model::Session::Ssh(s) => s.forwards.iter().map(spec_of_stored).collect(),
        _ => Vec::new(),
    }
}

/// `b` with `spec` added to its SSH forwards (unchanged when it already lists it). `Err` when `b`
/// is not an SSH bookmark.
pub fn with_forward_saved(
    b: &nekoterm_store::model::Bookmark,
    spec: &ForwardSpec,
) -> Result<nekoterm_store::model::Bookmark, String> {
    use nekoterm_store::model::Session;
    let mut out = b.clone();
    let Session::Ssh(ssh) = &mut out.session else {
        return Err("This bookmark is not an SSH bookmark.".into());
    };
    // Compared without the name: a forward the editor named is still the same forward.
    let listed = ssh.forwards.iter().any(|f| spec_of_stored(f) == *spec);
    if !listed {
        ssh.forwards.push(stored_forward(spec));
    }
    Ok(out)
}

/// Chip label and attention state (`true` when any forward failed) for a running SSH pane.
pub fn chip_label(infos: &[ForwardInfo]) -> Option<(String, bool)> {
    if infos.is_empty() {
        return None;
    }
    let attention = infos.iter().any(|i| i.state == ForwardState::Failed);
    Some((format!("Tunnels ({})", infos.len()), attention))
}

// ---------------------------------------------------------------- validation & parsing

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddForwardForm {
    pub kind: ForwardKind,
    pub bind_host: String,
    pub bind_port: String,
    pub dest_host: String,
    pub dest_port: String,
}

impl Default for AddForwardForm {
    fn default() -> Self {
        Self {
            kind: ForwardKind::Local,
            bind_host: DEFAULT_BIND_HOST.to_string(),
            bind_port: String::new(),
            dest_host: String::new(),
            dest_port: String::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedForward {
    pub spec: ForwardSpec,
    pub non_loopback_warning: Option<String>,
}

fn has_unsafe_chars(s: &str) -> bool {
    s.chars()
        .any(|c| c.is_control() || crate::ui::display::is_hidden_format_char(c))
}

fn strip_ipv6_brackets(s: &str) -> Option<&str> {
    s.strip_prefix('[')
        .and_then(|r| r.strip_suffix(']'))
        .filter(|inner| inner.parse::<std::net::Ipv6Addr>().is_ok())
}

fn validate_bind_host(raw: &str) -> Result<Option<String>, String> {
    if has_unsafe_chars(raw) {
        return Err("Bind address contains control or invisible characters.".into());
    }
    let b = raw.trim();
    if b.is_empty() {
        return Ok(None);
    }
    if b.chars().any(char::is_whitespace) {
        return Err("Bind address cannot contain spaces.".into());
    }
    if b == "*" {
        return Ok(Some("*".into()));
    }
    if let Some(ipv6) = strip_ipv6_brackets(b) {
        if let Ok(ip) = ipv6.parse::<IpAddr>() {
            return Ok(Some(ip.to_string()));
        }
        return Ok(Some(ipv6.to_string()));
    }
    if !valid_host(b) {
        return Err("Not a valid bind address.".into());
    }
    if let Ok(ip) = b.parse::<IpAddr>() {
        return Ok(Some(ip.to_string()));
    }
    Ok(Some(b.to_string()))
}

fn validate_target_host(raw: &str) -> Result<String, String> {
    if has_unsafe_chars(raw) {
        return Err("Target host contains control or invisible characters.".into());
    }
    let h = raw.trim();
    if h.is_empty() {
        return Err("Target host is required.".into());
    }
    if h.chars().any(char::is_whitespace) {
        return Err("Target host cannot contain spaces.".into());
    }
    if let Some(ipv6) = strip_ipv6_brackets(h) {
        return Ok(ipv6.to_string());
    }
    if !valid_host(h) {
        return Err("Not a valid target host.".into());
    }
    Ok(h.to_string())
}

fn validate_port(raw: &str, allow_zero: bool, label: &str, err_msg: &str) -> Result<u16, String> {
    if has_unsafe_chars(raw) {
        return Err(format!("{label} contains invalid characters."));
    }
    let t = raw.trim();
    if t.is_empty() {
        return Err(err_msg.to_string());
    }
    if !t.bytes().all(|b| b.is_ascii_digit()) {
        return Err(err_msg.to_string());
    }
    let port = t.parse::<u16>().map_err(|_| err_msg.to_string())?;
    if !allow_zero && port == 0 {
        return Err(err_msg.to_string());
    }
    Ok(port)
}

/// True when `bind_host` names a loopback interface (or is empty, which binds loopback only).
pub fn is_loopback_bind(bind_host: &str) -> bool {
    let b = bind_host.trim();
    if b.is_empty() || b.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let normalized = strip_ipv6_brackets(b).unwrap_or(b);
    normalized
        .parse::<IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

/// Warning shown when a valid bind address exposes the tunnel beyond loopback.
pub fn bind_host_warning(bind_host: &str) -> Option<String> {
    let b = bind_host.trim();
    if b.is_empty() {
        return None;
    }
    match validate_bind_host(b) {
        Ok(Some(host)) if !is_loopback_bind(&host) => Some(format!(
            "{host} is not loopback: other machines on the network can reach this forward."
        )),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedAddForm {
    pub validated: ValidatedForward,
    pub used_shorthand: bool,
}

fn shorthand_prefix_kind(raw_bind_host: &str) -> Option<ForwardKind> {
    let t = raw_bind_host.trim_start();
    if t.starts_with("-L") {
        Some(ForwardKind::Local)
    } else if t.starts_with("-R") {
        Some(ForwardKind::Remote)
    } else if t.starts_with("-D") {
        Some(ForwardKind::Dynamic)
    } else {
        None
    }
}

fn shorthand_kind(form: &AddForwardForm) -> Option<ForwardKind> {
    let targets_empty = !form.kind.uses_target()
        || (form.dest_host.trim().is_empty() && form.dest_port.trim().is_empty());
    if form.bind_port.trim().is_empty() && targets_empty {
        shorthand_prefix_kind(&form.bind_host)
    } else {
        None
    }
}

/// Resolve the Add forward form, supporting OpenSSH `-L`/`-R`/`-D` shorthand in `bind_host` when
/// the remaining active fields are empty and the shorthand flag matches `form.kind`.
pub fn resolve_add_form(form: &AddForwardForm) -> Result<ResolvedAddForm, String> {
    if let Some(flag_kind) = shorthand_kind(form) {
        if flag_kind != form.kind {
            return Err(format!(
                "Switch the forward type to {} or remove the -{} prefix.",
                flag_kind.label(),
                flag_kind.badge()
            ));
        }
        let validated = parse_forward_spec(&form.bind_host)?;
        return Ok(ResolvedAddForm {
            validated,
            used_shorthand: true,
        });
    }
    let validated = validate_add_form(form)?;
    Ok(ResolvedAddForm {
        validated,
        used_shorthand: false,
    })
}

/// Non-loopback warning for the Add forward form, handling both field-based inputs and
/// OpenSSH `-L`/`-R`/`-D` shorthand specs.
pub fn form_bind_warning(form: &AddForwardForm) -> Option<String> {
    if shorthand_kind(form).is_some() {
        resolve_add_form(form)
            .ok()
            .and_then(|r| r.validated.non_loopback_warning)
    } else {
        bind_host_warning(&form.bind_host)
    }
}

/// Validate the Add forward form fields and convert them into a [`ForwardSpec`].
pub fn validate_add_form(form: &AddForwardForm) -> Result<ValidatedForward, String> {
    let bind_host = validate_bind_host(&form.bind_host)?;
    let bind_port = validate_port(
        &form.bind_port,
        true,
        "Bind port",
        "Bind port must be 0 to 65535 (0 picks an ephemeral port).",
    )?;
    let non_loopback_warning = bind_host_warning(&form.bind_host);

    let spec = match form.kind {
        ForwardKind::Local => {
            let dest_host = validate_target_host(&form.dest_host)?;
            let dest_port = validate_port(
                &form.dest_port,
                false,
                "Target port",
                "Target port must be 1 to 65535.",
            )?;
            ForwardSpec::Local {
                bind_host,
                bind_port,
                dest_host,
                dest_port,
            }
        }
        ForwardKind::Remote => {
            let dest_host = validate_target_host(&form.dest_host)?;
            let dest_port = validate_port(
                &form.dest_port,
                false,
                "Target port",
                "Target port must be 1 to 65535.",
            )?;
            ForwardSpec::Remote {
                bind_host,
                bind_port,
                dest_host,
                dest_port,
            }
        }
        ForwardKind::Dynamic => ForwardSpec::Dynamic {
            bind_host,
            bind_port,
        },
    };
    Ok(ValidatedForward {
        spec,
        non_loopback_warning,
    })
}

/// Split `[bind_host]:rest` or `token:rest` while keeping IPv6 `[...]` intact.
fn split_colon_tokens(s: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_brackets = false;
    for c in s.chars() {
        match c {
            '[' => {
                if in_brackets {
                    return Err("Unbalanced '[' in forward specification.".into());
                }
                in_brackets = true;
                cur.push(c);
            }
            ']' => {
                if !in_brackets {
                    return Err("Unbalanced ']' in forward specification.".into());
                }
                in_brackets = false;
                cur.push(c);
            }
            ':' if !in_brackets => {
                tokens.push(std::mem::take(&mut cur));
            }
            _ => cur.push(c),
        }
    }
    if in_brackets {
        return Err("Unclosed '[' in forward specification.".into());
    }
    tokens.push(cur);
    Ok(tokens)
}

/// Parse an OpenSSH-style forward flag (`-L [bind:]port:host:hostport`, `-R ...`, `-D [bind:]port`).
pub fn parse_forward_spec(input: &str) -> Result<ValidatedForward, String> {
    if has_unsafe_chars(input) {
        return Err("Forward specification contains control or invisible characters.".into());
    }
    let t = input.trim();
    if t.is_empty() {
        return Err("Forward specification is empty.".into());
    }
    let (kind, rest) = if let Some(r) = t.strip_prefix("-L") {
        (ForwardKind::Local, r.trim())
    } else if let Some(r) = t.strip_prefix("-R") {
        (ForwardKind::Remote, r.trim())
    } else if let Some(r) = t.strip_prefix("-D") {
        (ForwardKind::Dynamic, r.trim())
    } else {
        return Err("Forward specification must start with -L, -R, or -D.".into());
    };
    if rest.is_empty() {
        return Err("Missing port in forward specification.".into());
    }
    let parts = split_colon_tokens(rest)?;
    let form = match (kind, parts.as_slice()) {
        (ForwardKind::Dynamic, [bind_port]) => AddForwardForm {
            kind,
            bind_host: DEFAULT_BIND_HOST.into(),
            bind_port: bind_port.clone(),
            dest_host: String::new(),
            dest_port: String::new(),
        },
        (ForwardKind::Dynamic, [bind_host, bind_port]) => AddForwardForm {
            kind,
            bind_host: bind_host.clone(),
            bind_port: bind_port.clone(),
            dest_host: String::new(),
            dest_port: String::new(),
        },
        (ForwardKind::Local | ForwardKind::Remote, [bind_port, dest_host, dest_port]) => {
            AddForwardForm {
                kind,
                bind_host: DEFAULT_BIND_HOST.into(),
                bind_port: bind_port.clone(),
                dest_host: dest_host.clone(),
                dest_port: dest_port.clone(),
            }
        }
        (
            ForwardKind::Local | ForwardKind::Remote,
            [bind_host, bind_port, dest_host, dest_port],
        ) => AddForwardForm {
            kind,
            bind_host: bind_host.clone(),
            bind_port: bind_port.clone(),
            dest_host: dest_host.clone(),
            dest_port: dest_port.clone(),
        },
        (ForwardKind::Dynamic, _) => {
            return Err("Dynamic forward must be `[bind_host:]port`.".into());
        }
        _ => {
            return Err("Forward must be `[bind_host:]bind_port:target_host:target_port`.".into());
        }
    };
    validate_add_form(&form)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec_info(spec: ForwardSpec, state: ForwardState) -> ForwardInfo {
        ForwardInfo {
            id: 1,
            spec,
            bound_port: 0,
            state,
            active_connections: 0,
            total_connections: 0,
            bytes_up: 0,
            bytes_down: 0,
            last_error: None,
        }
    }

    #[test]
    fn session_only_forwards_are_the_ones_nothing_saved_lists() {
        let a = ForwardSpec::Local {
            bind_host: None,
            bind_port: 8080,
            dest_host: "db".into(),
            dest_port: 5432,
        };
        let b = ForwardSpec::Dynamic {
            bind_host: None,
            bind_port: 1080,
        };
        let c = ForwardSpec::Dynamic {
            bind_host: None,
            bind_port: 1081,
        };
        let infos = vec![
            spec_info(a.clone(), ForwardState::Active),
            spec_info(b.clone(), ForwardState::Stopped),
            spec_info(c.clone(), ForwardState::Failed),
            spec_info(b.clone(), ForwardState::Active),
        ];
        // The bookmark lists `a`; `c` never ran; `b` is one entry however often it is listed.
        assert_eq!(
            session_only_specs(&infos, std::slice::from_ref(&a)),
            vec![b.clone()]
        );
        // Saved to the bookmark since: no longer session-only.
        assert!(session_only_specs(&infos, &[a, b]).is_empty());
    }

    #[test]
    fn the_lost_forwards_are_noted_once_by_the_next_connection() {
        let a = ForwardSpec::Local {
            bind_host: None,
            bind_port: 8080,
            dest_host: "db".into(),
            dest_port: 5432,
        };
        let b = ForwardSpec::Dynamic {
            bind_host: None,
            bind_port: 1080,
        };
        let mut m = ForwardMemory::default();
        assert_eq!(m.on_connected(&[]), None);
        m.record_lost(vec![a.clone(), b.clone()]);
        m.record_lost(vec![a.clone()]);
        // The bookmark (read again for this attempt) lists `b`: it comes back, `a` does not.
        let note = m.on_connected(std::slice::from_ref(&b)).expect("noted");
        assert!(note.contains("127.0.0.1:8080 -> db:5432"), "{note}");
        assert!(note.contains("not restored"), "{note}");
        assert_eq!(note.matches("db:5432").count(), 1, "{note}");
        assert!(!note.contains("SOCKS5"), "{note}");
        // Said once: the connection after that has nothing to add.
        assert_eq!(m.on_connected(&[]), None);
        // Aimed at another host (Edit and retry) or closed: nothing is said later.
        m.record_lost(vec![a]);
        m.forget();
        assert_eq!(m.on_connected(&[]), None);
    }

    /// A forward added to the bookmark while connected is not session-only; one removed from it
    /// is; without a readable bookmark the connect-time list stands.
    #[test]
    fn session_only_is_judged_against_the_bookmark_as_it_is_now() {
        let a = ForwardSpec::Local {
            bind_host: None,
            bind_port: 8080,
            dest_host: "db".into(),
            dest_port: 5432,
        };
        let b = ForwardSpec::Dynamic {
            bind_host: None,
            bind_port: 1080,
        };
        let infos = vec![
            spec_info(a.clone(), ForwardState::Active),
            spec_info(b.clone(), ForwardState::Active),
        ];
        // At connect time the bookmark listed `a`. In the editor `b` was added and `a` removed.
        let connect_time = [a.clone()];
        let now = [b.clone()];
        assert_eq!(
            session_only_against(&infos, Some(&now), &connect_time),
            vec![a.clone()]
        );
        assert_eq!(session_only_against(&infos, None, &connect_time), vec![b]);
    }
    #[test]
    fn a_live_forward_is_from_the_bookmark_only_when_the_bookmark_lists_it() {
        let a = ForwardSpec::Local {
            bind_host: None,
            bind_port: 8080,
            dest_host: "db".into(),
            dest_port: 5432,
        };
        let b = ForwardSpec::Dynamic {
            bind_host: None,
            bind_port: 1080,
        };
        assert_eq!(
            origin_of(&a, std::slice::from_ref(&a)),
            ForwardOrigin::Bookmark
        );
        assert_eq!(
            origin_of(&b, std::slice::from_ref(&a)),
            ForwardOrigin::SessionOnly
        );
        assert_eq!(origin_of(&b, &[]), ForwardOrigin::SessionOnly);
        assert_eq!(ForwardOrigin::Bookmark.label(), "from bookmark");
        assert_eq!(ForwardOrigin::SessionOnly.label(), "this session only");
    }

    #[test]
    fn a_named_stored_forward_counts_as_already_saved() {
        use nekoterm_store::model::{Bookmark, PortForward, Session, SshSession};
        let spec = ForwardSpec::Dynamic {
            bind_host: None,
            bind_port: 1080,
        };
        let mut ssh = SshSession::default();
        ssh.forwards.push(PortForward::Dynamic {
            name: "proxy".into(),
            bind_host: None,
            bind_port: 1080,
        });
        let b = Bookmark::new("s", Session::Ssh(ssh));
        let out = with_forward_saved(&b, &spec).expect("ssh");
        let Session::Ssh(s) = &out.session else {
            panic!("ssh");
        };
        assert_eq!(s.forwards.len(), 1);
        assert_eq!(saved_specs(&out), vec![spec]);
    }

    #[test]
    fn saving_a_live_forward_adds_it_once_to_an_ssh_bookmark() {
        use nekoterm_store::model::{Bookmark, LocalSession, Session, SshSession};
        let spec = ForwardSpec::Remote {
            bind_host: None,
            bind_port: 9000,
            dest_host: "127.0.0.1".into(),
            dest_port: 22,
        };
        let b = Bookmark::new("s", Session::Ssh(SshSession::default()));
        let once = with_forward_saved(&b, &spec).expect("ssh");
        let twice = with_forward_saved(&once, &spec).expect("ssh");
        let Session::Ssh(s) = &twice.session else {
            panic!("ssh");
        };
        assert_eq!(s.forwards.len(), 1);
        assert_eq!(s.forwards[0], stored_forward(&spec));
        let local = Bookmark::new("l", Session::Local(LocalSession::default()));
        assert!(with_forward_saved(&local, &spec).is_err());
    }

    fn info(
        id: ForwardId,
        spec: ForwardSpec,
        bound_port: u16,
        state: ForwardState,
        last_error: Option<&str>,
    ) -> ForwardInfo {
        ForwardInfo {
            id,
            spec,
            bound_port,
            state,
            active_connections: 2,
            total_connections: 7,
            bytes_up: 1536,
            bytes_down: 5 * 1024 * 1024,
            last_error: last_error.map(str::to_string),
        }
    }

    #[test]
    fn byte_formatting_uses_iec_units() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(1536), "1.5 KiB");
        assert_eq!(format_bytes(12 * 1024), "12 KiB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MiB");
        assert_eq!(format_bytes(3 * 1024 * 1024 * 1024), "3.0 GiB");
    }

    #[test]
    fn summarize_formats_local_remote_and_dynamic_forwards() {
        let local = summarize(&info(
            1,
            ForwardSpec::Local {
                bind_host: None,
                bind_port: 8080,
                dest_host: "db".into(),
                dest_port: 5432,
            },
            8080,
            ForwardState::Active,
            None,
        ));
        assert_eq!(local.kind_badge, "L");
        assert_eq!(local.endpoints, "127.0.0.1:8080 -> db:5432");
        assert_eq!(local.state, DisplayState::Active);
        assert_eq!(local.state_label, "Active");
        assert_eq!(local.connections_text, "2 active / 7 total");
        assert_eq!(
            local.traffic_text,
            "\u{2191} 1.5 KiB \u{00b7} \u{2193} 5.0 MiB"
        );
        assert_eq!(local.action_label, "Stop");

        let remote = summarize(&info(
            2,
            ForwardSpec::Remote {
                bind_host: None,
                bind_port: 8443,
                dest_host: "127.0.0.1".into(),
                dest_port: 3000,
            },
            8443,
            ForwardState::Stopped,
            None,
        ));
        assert_eq!(remote.kind_badge, "R");
        assert_eq!(remote.endpoints, "remote:8443 -> 127.0.0.1:3000");
        assert_eq!(remote.state, DisplayState::Stopped);
        assert_eq!(remote.state_label, "Stopped");
        assert_eq!(remote.action_label, "Remove");

        let dynamic = summarize(&info(
            3,
            ForwardSpec::Dynamic {
                bind_host: None,
                bind_port: 0,
            },
            41234,
            ForwardState::Active,
            None,
        ));
        assert_eq!(dynamic.kind_badge, "D");
        assert_eq!(dynamic.endpoints, "SOCKS5 127.0.0.1:41234");
        assert_eq!(dynamic.bound_port, 41234);
    }

    #[test]
    fn summarize_sanitizes_server_supplied_errors_and_host_names() {
        let f = summarize(&info(
            1,
            ForwardSpec::Local {
                bind_host: Some("127.0.0.1".into()),
                bind_port: 8080,
                dest_host: "db\u{202E}evil\n.internal".into(),
                dest_port: 5432,
            },
            0,
            ForwardState::Failed,
            Some("cannot listen\x1b[31m\n\u{202E}on port"),
        ));
        assert_eq!(f.state, DisplayState::Failed);
        assert_eq!(f.action_label, "Remove");
        assert_eq!(f.endpoints, "127.0.0.1:8080 -> dbevil .internal:5432");
        assert_eq!(f.last_error.as_deref(), Some("cannot listen[31m on port"));
    }

    #[test]
    fn chip_label_tracks_count_and_failures() {
        assert_eq!(chip_label(&[]), None);
        let ok = info(
            1,
            ForwardSpec::Dynamic {
                bind_host: None,
                bind_port: 1080,
            },
            1080,
            ForwardState::Active,
            None,
        );
        assert_eq!(
            chip_label(std::slice::from_ref(&ok)),
            Some(("Tunnels (1)".to_string(), false))
        );
        let bad = info(
            2,
            ForwardSpec::Dynamic {
                bind_host: None,
                bind_port: 1081,
            },
            0,
            ForwardState::Failed,
            Some("address in use"),
        );
        assert_eq!(
            chip_label(&[ok, bad]),
            Some(("Tunnels (2)".to_string(), true))
        );
    }

    #[test]
    fn validation_defaults_loopback_and_warns_on_non_loopback() {
        let ok = validate_add_form(&AddForwardForm {
            kind: ForwardKind::Local,
            bind_host: String::new(),
            bind_port: "8080".into(),
            dest_host: "db".into(),
            dest_port: "5432".into(),
        })
        .expect("empty bind host is loopback");
        assert_eq!(
            ok.spec,
            ForwardSpec::Local {
                bind_host: None,
                bind_port: 8080,
                dest_host: "db".into(),
                dest_port: 5432,
            }
        );
        assert_eq!(ok.non_loopback_warning, None);

        for loopback in ["127.0.0.1", "localhost", "LOCALHOST", "::1", "[::1]"] {
            let v = validate_add_form(&AddForwardForm {
                kind: ForwardKind::Dynamic,
                bind_host: loopback.into(),
                bind_port: "0".into(),
                dest_host: String::new(),
                dest_port: String::new(),
            })
            .expect(loopback);
            assert_eq!(v.non_loopback_warning, None, "{loopback}");
        }

        for public in ["0.0.0.0", "*", "::", "[::]", "192.168.1.50"] {
            let v = validate_add_form(&AddForwardForm {
                kind: ForwardKind::Local,
                bind_host: public.into(),
                bind_port: "8080".into(),
                dest_host: "127.0.0.1".into(),
                dest_port: "80".into(),
            })
            .expect(public);
            assert!(
                v.non_loopback_warning
                    .as_deref()
                    .is_some_and(|w| w.contains("not loopback")),
                "{public}"
            );
        }
    }

    #[test]
    fn validation_rejects_bad_ports_hosts_and_control_chars() {
        let base = AddForwardForm {
            kind: ForwardKind::Local,
            bind_host: "127.0.0.1".into(),
            bind_port: "8080".into(),
            dest_host: "db.internal".into(),
            dest_port: "5432".into(),
        };

        // Bad bind ports
        for p in ["", "abc", "65536", "+80", "-1", "80\n"] {
            let mut f = base.clone();
            f.bind_port = p.into();
            assert!(validate_add_form(&f).is_err(), "bind_port={p:?}");
        }

        // Port 0 is allowed for bind_port (ephemeral) but never for target dest_port.
        let mut f = base.clone();
        f.bind_port = "0".into();
        assert!(validate_add_form(&f).is_ok());
        f.dest_port = "0".into();
        assert!(validate_add_form(&f).is_err());

        // Bad target ports
        for p in ["", "0", "65536", "abc", "443\x07"] {
            let mut f = base.clone();
            f.dest_port = p.into();
            assert!(validate_add_form(&f).is_err(), "dest_port={p:?}");
        }

        // Bad target hosts
        for h in ["", "   ", "db host", "db\nhost", "db\x07", "-evil", "a;id"] {
            let mut f = base.clone();
            f.dest_host = h.into();
            assert!(validate_add_form(&f).is_err(), "dest_host={h:?}");
        }

        // Bad bind hosts
        for h in ["bad host", "127.0.0.1\n", "127.0.0.1\x1b", "-bad", "a;b"] {
            let mut f = base.clone();
            f.bind_host = h.into();
            assert!(validate_add_form(&f).is_err(), "bind_host={h:?}");
        }
    }

    #[test]
    fn parse_forward_spec_handles_ssh_flags() {
        let l = parse_forward_spec("-L 8080:db:5432").expect("local");
        assert_eq!(
            l.spec,
            ForwardSpec::Local {
                bind_host: Some("127.0.0.1".into()),
                bind_port: 8080,
                dest_host: "db".into(),
                dest_port: 5432,
            }
        );
        assert_eq!(l.non_loopback_warning, None);

        let r = parse_forward_spec("-R 0.0.0.0:8443:127.0.0.1:3000").expect("remote");
        assert_eq!(
            r.spec,
            ForwardSpec::Remote {
                bind_host: Some("0.0.0.0".into()),
                bind_port: 8443,
                dest_host: "127.0.0.1".into(),
                dest_port: 3000,
            }
        );
        assert!(r.non_loopback_warning.is_some());

        let d = parse_forward_spec("-D [::1]:1080").expect("dynamic v6");
        assert_eq!(
            d.spec,
            ForwardSpec::Dynamic {
                bind_host: Some("::1".into()),
                bind_port: 1080,
            }
        );
        assert_eq!(d.non_loopback_warning, None);

        assert!(parse_forward_spec("").is_err());
        assert!(parse_forward_spec("-X 1080").is_err());
        assert!(parse_forward_spec("-L 8080:db:0").is_err());
    }

    #[test]
    fn ssh_forward_backend_reports_disconnected_when_dropped_or_inactive() {
        let active = Arc::new(AtomicBool::new(true));
        let backend = SshForwardBackend::new(Weak::new(), active.clone(), "tester@db");
        assert_eq!(backend.label(), "tester@db");
        assert!(!backend.is_connected());
        assert!(backend.forwards().is_empty());
        assert!(
            futures::executor::block_on(backend.add_forward(ForwardSpec::Dynamic {
                bind_host: None,
                bind_port: 1080,
            }))
            .is_err()
        );
        active.store(false, Ordering::SeqCst);
        assert!(!backend.is_connected());
        assert!(futures::executor::block_on(backend.remove_forward(1)).is_err());
    }

    #[test]
    fn canonicalizes_ipv6_bind_literals() {
        assert_eq!(
            validate_bind_host("0:0:0:0:0:0:0:0").expect("valid any"),
            Some("::".into())
        );
        assert!(
            bind_host_warning("0:0:0:0:0:0:0:0")
                .as_deref()
                .is_some_and(|w| w.contains("::") && w.contains("not loopback"))
        );

        assert_eq!(
            validate_bind_host("0:0:0:0:0:0:0:1").expect("valid loopback"),
            Some("::1".into())
        );
        assert_eq!(bind_host_warning("0:0:0:0:0:0:0:1"), None);

        assert_eq!(
            validate_bind_host("[0:0:0:0:0:0:0:0]").expect("bracketed any"),
            Some("::".into())
        );
    }

    #[test]
    fn shorthand_form_warns_ignores_hidden_dynamic_targets_and_rejects_mismatched_kind() {
        // 1. Shorthand non-loopback specs always surface warning in form_bind_warning & resolve_add_form.
        for (kind, spec) in [
            (ForwardKind::Local, "-L 0.0.0.0:8080:db:5432"),
            (ForwardKind::Remote, "-R *:8443:127.0.0.1:3000"),
            (ForwardKind::Dynamic, "-D [::]:1080"),
        ] {
            let form = AddForwardForm {
                kind,
                bind_host: spec.into(),
                bind_port: String::new(),
                dest_host: String::new(),
                dest_port: String::new(),
            };
            let warn = form_bind_warning(&form);
            assert!(
                warn.as_deref().is_some_and(|w| w.contains("not loopback")),
                "missing warning for {spec}: {warn:?}"
            );
            let resolved = resolve_add_form(&form).expect(spec);
            assert!(resolved.used_shorthand);
            assert!(resolved.validated.non_loopback_warning.is_some());
        }

        // 2. Hidden stale target fields in Dynamic mode never break -D shorthand.
        let dynamic_with_stale_target = AddForwardForm {
            kind: ForwardKind::Dynamic,
            bind_host: "-D 1080".into(),
            bind_port: String::new(),
            dest_host: "db.internal".into(),
            dest_port: "5432".into(),
        };
        let resolved = resolve_add_form(&dynamic_with_stale_target).expect("-D 1080 with stale");
        assert!(resolved.used_shorthand);
        assert_eq!(
            resolved.validated.spec,
            ForwardSpec::Dynamic {
                bind_host: Some("127.0.0.1".into()),
                bind_port: 1080,
            }
        );

        // 3. Mode mismatch returns a clear error instead of silently ignoring form.kind.
        let mismatch = AddForwardForm {
            kind: ForwardKind::Remote,
            bind_host: "-L 8080:db:5432".into(),
            bind_port: String::new(),
            dest_host: String::new(),
            dest_port: String::new(),
        };
        let err = resolve_add_form(&mismatch).expect_err("mode mismatch must fail");
        assert!(err.contains("Local (-L)"), "unexpected error: {err}");
        assert!(err.contains("-L"), "unexpected error: {err}");
        assert_eq!(form_bind_warning(&mismatch), None);
    }

    #[tokio::test]
    async fn bounded_forward_ops_time_out_and_roll_back_when_active_flips() {
        // Timeout on stalled add_forward.
        let active = Arc::new(AtomicBool::new(true));
        let err = run_add_bounded(
            &active,
            Duration::from_millis(20),
            futures::future::pending::<Result<ForwardId, String>>(),
            |_| async { Ok::<(), String>(()) },
            futures::future::pending::<String>,
        )
        .await
        .expect_err("must time out");
        assert!(err.contains("Timed out"), "{err}");

        // Timeout on stalled remove_forward.
        let err = run_remove_bounded(
            Duration::from_millis(20),
            futures::future::pending::<Result<(), String>>(),
            futures::future::pending::<String>(),
        )
        .await
        .expect_err("remove must time out");
        assert!(err.contains("Timed out"), "{err}");

        // Connection loss immediately aborts stalled add_forward without waiting for timeout.
        let err = run_add_bounded(
            &active,
            Duration::from_secs(15),
            futures::future::pending::<Result<ForwardId, String>>(),
            |_| async { Ok::<(), String>(()) },
            || async { "connection lost".to_string() },
        )
        .await
        .expect_err("must abort on connection loss");
        assert_eq!(err, "connection lost");

        // Flipping active to false during in-flight add_forward rolls back via remove_forward.
        let rolled_back = Arc::new(std::sync::Mutex::new(Vec::new()));
        let rb = rolled_back.clone();
        let active_clone = active.clone();
        let (tx, rx) = futures::channel::oneshot::channel::<Result<ForwardId, String>>();
        let task = tokio::spawn(async move {
            run_add_bounded(
                &active_clone,
                Duration::from_secs(5),
                async move { rx.await.unwrap_or(Err("cancelled".into())) },
                move |id| {
                    let rb = rb.clone();
                    async move {
                        rb.lock().unwrap().push(id);
                        Ok::<(), String>(())
                    }
                },
                futures::future::pending::<String>,
            )
            .await
        });
        tokio::task::yield_now().await;
        active.store(false, Ordering::SeqCst);
        let _ = tx.send(Ok(42));
        let err = task
            .await
            .expect("task joined")
            .expect_err("inactive must fail");
        assert_eq!(err, "The SSH connection has closed.");
        assert_eq!(*rolled_back.lock().unwrap(), vec![42]);
    }
}
