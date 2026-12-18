//! Port forwarding on a live connection: local (-L), remote (-R), dynamic (-D).
//!
//! One structure ([`ForwardRegistry`]) owns every forward: the entry, its state, the listener
//! tasks and the routing of server-initiated channels (remote forwards are found by listen
//! address *and* port in the same table that `forwards()` reports). The registry watches the
//! connection: when it is lost, listeners are closed, running connections are aborted and the
//! entries become [`ForwardState::Stopped`]. Dropping the connection aborts everything, so no
//! forward task can keep the SSH connection alive.

use super::error::SshError;
use super::flow::{Item, Pipe};
use super::handler::ClientHandler;
use super::options::ForwardSpec;
use bytes::BytesMut;
use russh::Channel;
use russh::client::{Handle, Msg};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};

pub type ForwardId = u64;

/// Concurrent connections per forward (local side) and server-opened channels per connection.
pub const MAX_FORWARD_CONNECTIONS: usize = 256;
pub const MAX_SERVER_OPENED_CHANNELS: usize = 64;
/// A SOCKS5 client must finish its handshake in this long.
const SOCKS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long connecting to the destination of a remote forward may take (the channel open itself
/// is bounded by `shell::open_bounded`). Without a limit an unanswered open or a destination
/// that drops packets holds one of the forward's connection slots until the connection dies,
/// which is never when keepalives are off.
const DEST_CONNECT_TIMEOUT: Duration = super::shell::CHANNEL_OPEN_TIMEOUT;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForwardState {
    Active,
    /// Could not be established; see `last_error`.
    Failed,
    /// Was active; the connection ended (or the forward was shut down) and the listener is closed.
    Stopped,
}

#[derive(Debug, Clone)]
pub struct ForwardInfo {
    pub id: ForwardId,
    /// The spec as requested.
    pub spec: ForwardSpec,
    /// The port actually bound (local side for -L/-D, server side for -R); differs when 0 was asked.
    pub bound_port: u16,
    pub state: ForwardState,
    pub active_connections: usize,
    pub total_connections: u64,
    /// Bytes from the local/remote client toward the destination.
    pub bytes_up: u64,
    pub bytes_down: u64,
    /// The most recent per-connection or setup error.
    pub last_error: Option<String>,
}

#[derive(Default)]
struct Stats {
    active: AtomicUsize,
    total: std::sync::atomic::AtomicU64,
    up: std::sync::atomic::AtomicU64,
    down: std::sync::atomic::AtomicU64,
    last_error: Mutex<Option<String>>,
}

impl Stats {
    fn fail(&self, msg: String) {
        if let Ok(mut e) = self.last_error.lock() {
            *e = Some(msg);
        }
    }
}

/// Where a remote forward listens on the server.
struct RemoteBind {
    /// The address we asked the server to listen on ("localhost", "", an address).
    address: String,
    /// The port the server listens on (as granted).
    port: u16,
    dest_host: String,
    dest_port: u16,
}

struct Entry {
    spec: ForwardSpec,
    bound_port: u16,
    state: ForwardState,
    stopping: bool,
    stats: Arc<Stats>,
    /// Local/dynamic: one accept task per listening address.
    tasks: Vec<JoinHandle<()>>,
    remote: Option<RemoteBind>,
}

/// A remote forward the server has granted and that nobody has registered yet. Dropped while still
/// armed (the caller gave up, or its future was dropped after the grant was sent), it cancels the
/// grant on the server, so a listener never stays bound with no entry and no way to remove it.
struct GrantedBind {
    h: Arc<Handle<ClientHandler>>,
    address: String,
    port: u32,
    armed: bool,
}

impl Drop for GrantedBind {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (h, address, port) = (self.h.clone(), self.address.clone(), self.port);
        rt.spawn(async move {
            let _ = tokio::time::timeout(
                Duration::from_secs(15),
                h.cancel_tcpip_forward(address, port),
            )
            .await;
        });
    }
}
struct PendingRemote {
    id: u64,
    address: String,
    port: u16,
    dest_host: String,
    dest_port: u16,
    stats: Arc<Stats>,
}

#[derive(Default)]
struct Inner {
    next: u64,
    stopped: bool,
    entries: HashMap<ForwardId, Entry>,
    /// In-flight remote forwards awaiting `tcpip_forward`: kept out of `entries` (so `list()` and
    /// `remove()` never observe unconfirmed entries) while reserving `bind_port != 0` against
    /// duplicate `add()` calls and routing early `forwarded-tcpip` channels immediately.
    pending_remotes: Vec<PendingRemote>,
}

#[derive(Default)]
pub struct ForwardRegistry {
    inner: Mutex<Inner>,
    /// Every per-connection task (accepted local connections and server-opened channels).
    conns: Mutex<JoinSet<()>>,
    server_opened: AtomicUsize,
    watcher: Mutex<Option<JoinHandle<()>>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct CountGuard(Arc<Stats>);
impl CountGuard {
    fn new(stats: &Arc<Stats>) -> CountGuard {
        stats.active.fetch_add(1, Ordering::Relaxed);
        stats.total.fetch_add(1, Ordering::Relaxed);
        CountGuard(stats.clone())
    }
}
impl Drop for CountGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Relaxed);
    }
}

struct SlotGuard(Arc<ForwardRegistry>);
impl Drop for SlotGuard {
    fn drop(&mut self) {
        self.0.server_opened.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Copy between a TCP stream and a channel until either side ends. A TCP peer that stops
/// reading stalls only this connection: the channel's window is not refilled until the bytes
/// are written to the socket.
async fn pump(tcp: TcpStream, channel: Channel<Msg>, stats: &Arc<Stats>) {
    let (read, write) = channel.split();
    let write = Arc::new(write);
    let pipe = Pipe::start(read, write.clone());
    let (mut rd, mut wr) = tcp.into_split();
    let note = |e: &std::io::Error| {
        if !matches!(
            e.kind(),
            std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe
        ) {
            stats.fail(format!("transfer: {e}"));
        }
    };
    let up = async {
        const ARENA: usize = 256 * 1024;
        const MIN_SPARE: usize = 32 * 1024;
        let mut arena = BytesMut::with_capacity(ARENA);
        loop {
            if arena.capacity() - arena.len() < MIN_SPARE {
                arena.reserve(ARENA);
            }
            match rd.read_buf(&mut arena).await {
                Ok(0) => {
                    let _ = write.eof().await;
                    return Ok(());
                }
                Ok(n) => {
                    stats.up.fetch_add(n as u64, Ordering::Relaxed);
                    let data = arena.split().freeze();
                    // Waits for remote window: a stalled remote stops us reading the socket.
                    if write.data_bytes(data).await.is_err() {
                        return Err(());
                    }
                }
                Err(e) => {
                    note(&e);
                    return Err(());
                }
            }
        }
    };
    // Returns true when the whole channel is over (not just the peer's output).
    let down = async {
        loop {
            match pipe.next().await {
                Item::Data(b) | Item::Ext(b) => {
                    if let Err(e) = wr.write_all(&b).await {
                        note(&e);
                        return true;
                    }
                    stats.down.fetch_add(b.len() as u64, Ordering::Relaxed);
                    pipe.consumed(b.len());
                }
                Item::Eof => {
                    // The peer is done sending: pass the half-close on to the local client.
                    let _ = wr.shutdown().await;
                    return false;
                }
                Item::End => {
                    let _ = wr.shutdown().await;
                    return true;
                }
                _ => {}
            }
        }
    };
    tokio::pin!(up, down);
    let (mut up_done, mut down_done) = (false, false);
    while !(up_done && down_done) {
        tokio::select! {
            r = &mut up, if !up_done => {
                up_done = true;
                if r.is_err() { break; }
            }
            over = &mut down, if !down_done => {
                down_done = true;
                if over { break; }
            }
        }
    }
    pipe.stop();
    let _ = write.close().await;
}

fn is_loopback_name(a: &str) -> bool {
    matches!(
        a.to_ascii_lowercase().as_str(),
        "localhost" | "127.0.0.1" | "::1" | "[::1]"
    )
}

fn is_wildcard_name(a: &str) -> bool {
    matches!(a, "" | "*" | "0.0.0.0" | "::" | "[::]")
}

/// Does the address the server reports for a forwarded connection belong to the listener we asked for?
fn same_listen_address(requested: &str, reported: &str) -> bool {
    requested.eq_ignore_ascii_case(reported)
        || (is_loopback_name(requested) && is_loopback_name(reported))
        || (is_wildcard_name(requested) && is_wildcard_name(reported))
}

impl ForwardRegistry {
    pub(crate) fn new() -> Arc<ForwardRegistry> {
        Arc::new(ForwardRegistry::default())
    }

    /// Follow the connection: when it is lost, stop everything.
    pub(crate) fn watch(self: &Arc<Self>, mut loss: watch::Receiver<Option<SshError>>) {
        let me = Arc::downgrade(self);
        let h = tokio::spawn(async move {
            loop {
                let lost = loss.borrow().clone();
                if let Some(e) = lost {
                    if let Some(r) = me.upgrade() {
                        r.stop_all(Some(&e));
                    }
                    return;
                }
                if loss.changed().await.is_err() {
                    return;
                }
            }
        });
        *lock(&self.watcher) = Some(h);
    }

    /// Close listeners, abort running connections, mark active forwards stopped, and return
    /// any remote forwards that were active so the caller can cancel them on the server.
    fn stop_all(&self, why: Option<&SshError>) -> Vec<(String, u16)> {
        let mut remotes = Vec::new();
        let mut g = lock(&self.inner);
        g.stopped = true;
        for e in g.entries.values_mut() {
            for t in e.tasks.drain(..) {
                t.abort();
            }
            if e.state == ForwardState::Active {
                if let Some(r) = &e.remote {
                    remotes.push((r.address.clone(), r.port));
                }
                e.state = ForwardState::Stopped;
                e.stopping = false;
                if let Some(w) = why {
                    e.stats.fail(w.to_string());
                }
            }
        }
        drop(g);
        lock(&self.conns).abort_all();
        remotes
    }

    /// The connection is going away (disconnect or drop).
    pub(crate) fn shutdown(&self) {
        let _ = self.shutdown_with_remotes();
    }

    /// Stop all forwards, abort the loss watcher, and return any active remote binds to cancel.
    pub(crate) fn shutdown_with_remotes(&self) -> Vec<(String, u16)> {
        let remotes = self.stop_all(None);
        if let Some(w) = lock(&self.watcher).take() {
            w.abort();
        }
        remotes
    }

    pub fn list(&self) -> Vec<ForwardInfo> {
        let mut v: Vec<ForwardInfo> = lock(&self.inner)
            .entries
            .iter()
            .map(|(id, e)| ForwardInfo {
                id: *id,
                spec: e.spec.clone(),
                bound_port: e.bound_port,
                state: e.state.clone(),
                active_connections: e.stats.active.load(Ordering::Relaxed),
                total_connections: e.stats.total.load(Ordering::Relaxed),
                bytes_up: e.stats.up.load(Ordering::Relaxed),
                bytes_down: e.stats.down.load(Ordering::Relaxed),
                last_error: lock(&e.stats.last_error).clone(),
            })
            .collect();
        v.sort_by_key(|i| i.id);
        v
    }

    fn insert(&self, e: Entry) -> ForwardId {
        let mut g = lock(&self.inner);
        g.next += 1;
        let id = g.next;
        g.entries.insert(id, e);
        id
    }

    /// Insert an active forward only while the registry is still open; aborts any tasks and
    /// returns `None` if `shutdown()` / connection loss already stopped the registry.
    fn insert_active(&self, e: Entry) -> Option<ForwardId> {
        let mut g = lock(&self.inner);
        if g.stopped {
            drop(g);
            for t in e.tasks {
                t.abort();
            }
            return None;
        }
        g.next += 1;
        let id = g.next;
        g.entries.insert(id, e);
        Some(id)
    }

    pub(crate) fn record_failure(&self, spec: ForwardSpec, err: &SshError) -> ForwardId {
        let stats = Arc::new(Stats::default());
        stats.fail(err.to_string());
        self.insert(Entry {
            spec,
            bound_port: 0,
            state: ForwardState::Failed,
            stopping: false,
            stats,
            tasks: Vec::new(),
            remote: None,
        })
    }

    fn spawn_conn(&self, fut: impl std::future::Future<Output = ()> + Send + 'static) {
        // Lock order `conns -> inner` (never inverted: `stop_all` releases `inner` before `conns`).
        let mut set = lock(&self.conns);
        if lock(&self.inner).stopped {
            return;
        }
        while set.try_join_next().is_some() {}
        set.spawn(fut);
    }

    /// Called by the handler when the server opens a forwarded-tcpip channel. The channel is
    /// accepted only when it matches a remote forward we requested (listen address and port) and
    /// fewer than [`MAX_SERVER_OPENED_CHANNELS`] are open; `false` means: reject it.
    pub(crate) fn incoming_remote(
        self: &Arc<Self>,
        address: &str,
        port: u32,
        channel: Channel<Msg>,
    ) -> bool {
        if port == 0 {
            return false;
        }
        let found = {
            let g = lock(&self.inner);
            if g.stopped {
                return false;
            }
            g.entries
                .values()
                .find_map(|e| {
                    let r = e.remote.as_ref()?;
                    (e.state == ForwardState::Active
                        && !e.stopping
                        && r.port != 0
                        && u32::from(r.port) == port
                        && same_listen_address(&r.address, address))
                    .then(|| (r.dest_host.clone(), r.dest_port, e.stats.clone()))
                })
                .or_else(|| {
                    g.pending_remotes.iter().find_map(|p| {
                        (p.port != 0
                            && u32::from(p.port) == port
                            && same_listen_address(&p.address, address))
                        .then(|| (p.dest_host.clone(), p.dest_port, p.stats.clone()))
                    })
                })
        };
        let Some((dest_host, dest_port, stats)) = found else {
            return false;
        };
        if self.server_opened.fetch_add(1, Ordering::SeqCst) >= MAX_SERVER_OPENED_CHANNELS {
            self.server_opened.fetch_sub(1, Ordering::SeqCst);
            stats.fail("too many channels opened by the server; one was refused".into());
            return false;
        }
        let slot = SlotGuard(self.clone());
        self.spawn_conn(async move {
            let _slot = slot;
            let _g = CountGuard::new(&stats);
            let connected = tokio::time::timeout(
                DEST_CONNECT_TIMEOUT,
                TcpStream::connect((dest_host.as_str(), dest_port)),
            )
            .await;
            match connected {
                Ok(Ok(tcp)) => {
                    let _ = tcp.set_nodelay(true);
                    pump(tcp, channel, &stats).await;
                }
                Ok(Err(e)) => {
                    stats.fail(format!("cannot connect to {dest_host}:{dest_port}: {e}"));
                    let _ = channel.close().await;
                }
                Err(_) => {
                    stats.fail(format!(
                        "no answer from {dest_host}:{dest_port} within {DEST_CONNECT_TIMEOUT:?}"
                    ));
                    let _ = channel.close().await;
                }
            }
        });
        true
    }

    pub async fn add(
        self: &Arc<Self>,
        handle: &Arc<Handle<ClientHandler>>,
        spec: ForwardSpec,
    ) -> Result<ForwardId, SshError> {
        if lock(&self.inner).stopped {
            return Err(SshError::Forward("port forwarding is stopped".into()));
        }
        match spec.clone() {
            ForwardSpec::Local {
                bind_host,
                bind_port,
                dest_host,
                dest_port,
            } => {
                self.add_listening(
                    handle,
                    spec,
                    bind_host.as_deref(),
                    bind_port,
                    Some((dest_host, dest_port)),
                )
                .await
            }
            ForwardSpec::Dynamic {
                bind_host,
                bind_port,
            } => {
                self.add_listening(handle, spec, bind_host.as_deref(), bind_port, None)
                    .await
            }
            ForwardSpec::Remote {
                bind_host,
                bind_port,
                dest_host,
                dest_port,
            } => {
                let address = match bind_host.as_deref() {
                    None => "localhost".to_string(),
                    Some("") => return Err(empty_bind()),
                    Some("*") => String::new(),
                    Some(a) => a.to_string(),
                };
                // Reserve in `pending_remotes` before awaiting `tcpip_forward` so concurrent
                // `add()` calls for the same port conflict atomically and early `forwarded-tcpip`
                // channels route immediately, while keeping unconfirmed forwards out of `entries`.
                let stats = Arc::new(Stats::default());
                let pending_id = {
                    let mut g = lock(&self.inner);
                    if g.stopped {
                        return Err(SshError::Forward("the SSH connection is closed".into()));
                    }
                    if bind_port != 0
                        && (g.entries.values().any(|e| {
                            e.state == ForwardState::Active
                                && e.remote.as_ref().is_some_and(|r| {
                                    r.port == bind_port && same_listen_address(&r.address, &address)
                                })
                        }) || g.pending_remotes.iter().any(|p| {
                            p.port == bind_port && same_listen_address(&p.address, &address)
                        }))
                    {
                        return Err(SshError::Forward(format!(
                            "{address}:{bind_port} is already forwarded on this connection"
                        )));
                    }
                    g.next += 1;
                    let id = g.next;
                    g.pending_remotes.push(PendingRemote {
                        id,
                        address: address.clone(),
                        port: bind_port,
                        dest_host: dest_host.clone(),
                        dest_port,
                        stats: stats.clone(),
                    });
                    id
                };
                // Drop guard removes the pending reservation if this future is cancelled mid-await.
                struct PendingGuard<'a> {
                    reg: &'a ForwardRegistry,
                    id: u64,
                    armed: bool,
                }
                impl Drop for PendingGuard<'_> {
                    fn drop(&mut self) {
                        if self.armed {
                            lock(&self.reg.inner)
                                .pending_remotes
                                .retain(|p| p.id != self.id);
                        }
                    }
                }
                let mut guard = PendingGuard {
                    reg: self,
                    id: pending_id,
                    armed: true,
                };
                // The request runs in a task of its own: a caller that stops waiting (the forwards
                // dialog gives up after a while) cannot take it back, and the server may still
                // grant it. A grant nobody waits for any more is cancelled, so it does not stay
                // bound on the server with no entry and no way to remove it.
                let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                {
                    let (h, address) = (handle.clone(), address.clone());
                    tokio::spawn(async move {
                        let r = h
                            .tcpip_forward(address.clone(), u32::from(bind_port))
                            .await
                            .map(|granted| GrantedBind {
                                h: h.clone(),
                                address,
                                port: if granted == 0 {
                                    u32::from(bind_port)
                                } else {
                                    granted
                                },
                                armed: true,
                            });
                        // A caller that is gone, or goes before it takes the grant, drops it
                        // here or with its future: either way the grant is cancelled.
                        let _ = reply_tx.send(r);
                    });
                }
                let mut grant = reply_rx
                    .await
                    .map_err(|_| SshError::ConnectionLost("disconnected".into()))?
                    .map_err(|e| match e {
                        russh::Error::RequestDenied => SshError::Forward(format!(
                            "the server refused to listen on {address}:{bind_port}"
                        )),
                        other => SshError::from(other),
                    })?;
                let port = u16::try_from(grant.port).unwrap_or(0);
                let inserted = {
                    let mut g = lock(&self.inner);
                    g.pending_remotes.retain(|p| p.id != pending_id);
                    guard.armed = false;
                    if g.stopped {
                        None
                    } else {
                        g.entries.insert(
                            pending_id,
                            Entry {
                                spec,
                                bound_port: port,
                                state: ForwardState::Active,
                                stopping: false,
                                stats,
                                tasks: Vec::new(),
                                remote: Some(RemoteBind {
                                    address: address.clone(),
                                    port,
                                    dest_host,
                                    dest_port,
                                }),
                            },
                        );
                        Some(pending_id)
                    }
                };
                match inserted {
                    Some(id) => {
                        grant.armed = false;
                        Ok(id)
                    }
                    None => {
                        grant.armed = false;
                        let _ = handle.cancel_tcpip_forward(address, u32::from(port)).await;
                        Err(SshError::Forward("the SSH connection is closed".into()))
                    }
                }
            }
        }
    }

    async fn add_listening(
        self: &Arc<Self>,
        handle: &Arc<Handle<ClientHandler>>,
        spec: ForwardSpec,
        bind_host: Option<&str>,
        bind_port: u16,
        dest: Option<(String, u16)>,
    ) -> Result<ForwardId, SshError> {
        if lock(&self.inner).stopped {
            return Err(SshError::Forward("the SSH connection is closed".into()));
        }
        let listeners = bind_all(bind_host, bind_port).await?;
        let bound = listeners
            .first()
            .and_then(|l| l.local_addr().ok())
            .map_or(0, |a| a.port());
        let stats = Arc::new(Stats::default());
        let tasks = listeners
            .into_iter()
            .map(|l| {
                tokio::spawn(accept_loop(
                    l,
                    self.clone(),
                    handle.clone(),
                    stats.clone(),
                    dest.clone(),
                ))
            })
            .collect();
        self.insert_active(Entry {
            spec,
            bound_port: bound,
            state: ForwardState::Active,
            stopping: false,
            stats,
            tasks,
            remote: None,
        })
        .ok_or_else(|| SshError::Forward("the SSH connection is closed".into()))
    }

    /// Stop a forward. Connections already running are left to finish.
    pub async fn remove(
        &self,
        handle: &Handle<ClientHandler>,
        id: ForwardId,
    ) -> Result<(), SshError> {
        self.remove_with(id, |address, port| async move {
            handle
                .cancel_tcpip_forward(address, u32::from(port))
                .await
                .map_err(SshError::from)
        })
        .await
    }

    async fn remove_with<F, Fut>(&self, id: ForwardId, cancel_remote: F) -> Result<(), SshError>
    where
        F: FnOnce(String, u16) -> Fut,
        Fut: std::future::Future<Output = Result<(), SshError>>,
    {
        enum Action {
            Removed(Vec<JoinHandle<()>>),
            CancelRemote {
                address: String,
                port: u16,
                stats: Arc<Stats>,
            },
        }
        let action = {
            let mut g = lock(&self.inner);
            let entry = g
                .entries
                .get_mut(&id)
                .ok_or_else(|| SshError::Forward(format!("no forward with id {id}")))?;
            if entry.state == ForwardState::Active
                && let Some(r) = &entry.remote
            {
                // Keep the `-R` entry in `entries` while cancelling on the server so failed or
                // timed-out RPCs keep the UI entry, port-conflict guard, and shutdown cleanup
                // intact while rejecting new incoming channels immediately.
                entry.stopping = true;
                Action::CancelRemote {
                    address: r.address.clone(),
                    port: r.port,
                    stats: entry.stats.clone(),
                }
            } else {
                let removed = g
                    .entries
                    .remove(&id)
                    .ok_or_else(|| SshError::Forward(format!("no forward with id {id}")))?;
                Action::Removed(removed.tasks)
            }
        };
        match action {
            Action::Removed(tasks) => {
                for t in tasks {
                    t.abort();
                }
                Ok(())
            }
            Action::CancelRemote {
                address,
                port,
                stats,
            } => match cancel_remote(address, port).await {
                Ok(()) => {
                    let removed = lock(&self.inner).entries.remove(&id);
                    if let Some(entry) = removed {
                        for t in entry.tasks {
                            t.abort();
                        }
                    }
                    Ok(())
                }
                Err(err) => {
                    stats.fail(err.to_string());
                    Err(err)
                }
            },
        }
    }
}

fn empty_bind() -> SshError {
    SshError::Forward(
        "empty bind address: use None for loopback only or \"*\" to listen on all interfaces"
            .into(),
    )
}

/// Listeners for a bind address. `None` is loopback (IPv4, plus IPv6 when available); `"*"` and
/// `"0.0.0.0"` all IPv4 interfaces (`"::"` all IPv6); a name is resolved and every address bound.
async fn bind_all(host: Option<&str>, port: u16) -> Result<Vec<TcpListener>, SshError> {
    let fail =
        |h: &str, e: std::io::Error| SshError::Forward(format!("cannot listen on {h}:{port}: {e}"));
    let addrs: Vec<SocketAddr> = match host {
        None => vec![
            SocketAddr::from(([127, 0, 0, 1], port)),
            SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port)),
        ],
        Some("") => return Err(empty_bind()),
        Some("*") | Some("0.0.0.0") => vec![SocketAddr::from(([0, 0, 0, 0], port))],
        Some("::") | Some("[::]") => vec![SocketAddr::from(([0u16; 8], port))],
        Some(h) if h.eq_ignore_ascii_case("localhost") => {
            vec![
                SocketAddr::from(([127, 0, 0, 1], port)),
                SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port)),
            ]
        }
        Some(h) => {
            let mut v: Vec<SocketAddr> = tokio::net::lookup_host((h, port))
                .await
                .map_err(|e| fail(h, e))?
                .collect();
            v.dedup();
            if v.is_empty() {
                return Err(SshError::Forward(format!(
                    "cannot resolve bind address {h}"
                )));
            }
            v
        }
    };
    let shown = host.unwrap_or("loopback");
    let mut out: Vec<TcpListener> = Vec::new();
    let mut port_used = port;
    for (i, mut a) in addrs.into_iter().enumerate() {
        if i > 0 {
            a.set_port(port_used);
        }
        match TcpListener::bind(a).await {
            Ok(l) => {
                if i == 0 || out.is_empty() {
                    port_used = l.local_addr().map_or(port, |x| x.port());
                }
                out.push(l);
            }
            // The first address must work; extra families (no IPv6 on this host) may not.
            Err(e) if i == 0 => return Err(fail(shown, e)),
            Err(_) => {}
        }
    }
    if out.is_empty() {
        return Err(SshError::Forward(format!(
            "cannot listen on {shown}:{port}"
        )));
    }
    Ok(out)
}

/// `dest = Some` is -L; `None` is -D (destination negotiated per connection by SOCKS5).
async fn accept_loop(
    listener: TcpListener,
    reg: Arc<ForwardRegistry>,
    handle: Arc<Handle<ClientHandler>>,
    stats: Arc<Stats>,
    dest: Option<(String, u16)>,
) {
    loop {
        let (tcp, peer) = match listener.accept().await {
            Ok(x) => x,
            Err(e) => {
                stats.fail(format!("accept: {e}"));
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        if stats.active.load(Ordering::Relaxed) >= MAX_FORWARD_CONNECTIONS {
            stats.fail(format!(
                "more than {MAX_FORWARD_CONNECTIONS} connections; one was refused"
            ));
            drop(tcp);
            continue;
        }
        let _ = tcp.set_nodelay(true);
        // Count the connection here, in the accept loop that checks the cap:
        // counting inside the spawned task let a burst of accepts all pass the
        // check before any task had run.
        let guard = CountGuard::new(&stats);
        let (handle, stats, dest) = (handle.clone(), stats.clone(), dest.clone());
        reg.spawn_conn(async move {
            let _g = guard;
            let mut tcp = tcp;
            let socks = dest.is_none();
            let (host, port) = match dest {
                Some(d) => d,
                None => match tokio::time::timeout(
                    SOCKS_HANDSHAKE_TIMEOUT,
                    socks5_server_handshake(&mut tcp),
                )
                .await
                {
                    Ok(Ok(d)) => d,
                    Ok(Err(e)) => {
                        stats.fail(format!("SOCKS5 handshake: {e}"));
                        return;
                    }
                    Err(_) => {
                        stats.fail("SOCKS5 handshake timed out".into());
                        return;
                    }
                },
            };
            let opened = super::shell::open_bounded({
                let (handle, host) = (handle.clone(), host.clone());
                async move {
                    handle
                        .channel_open_direct_tcpip(
                            host,
                            u32::from(port),
                            peer.ip().to_string(),
                            u32::from(peer.port()),
                        )
                        .await
                }
            })
            .await;
            match opened {
                None => {
                    stats.fail(format!(
                        "no answer from the server to the open for {host}:{port} within {:?}",
                        super::shell::CHANNEL_OPEN_TIMEOUT
                    ));
                    if socks {
                        // 4 = host unreachable
                        let _ = tcp.write_all(&[5, 4, 0, 1, 0, 0, 0, 0, 0, 0]).await;
                    }
                }
                Some(Ok(ch)) => {
                    if socks
                        && tcp
                            .write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
                            .await
                            .is_err()
                    {
                        return;
                    }
                    pump(tcp, ch, &stats).await;
                }
                Some(Err(e)) => {
                    stats.fail(format!("server refused {host}:{port}: {e}"));
                    if socks {
                        // 5 = connection refused
                        let _ = tcp.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]).await;
                    }
                }
            }
        });
    }
}

/// Minimal SOCKS5 server side: no authentication, CONNECT only.
async fn socks5_server_handshake(s: &mut TcpStream) -> std::io::Result<(String, u16)> {
    use std::io::{Error, ErrorKind};
    let bad = |m: &str| Error::new(ErrorKind::InvalidData, m.to_string());
    let mut head = [0u8; 2];
    s.read_exact(&mut head).await?;
    if head[0] != 5 {
        return Err(bad("not SOCKS5"));
    }
    let mut methods = vec![0u8; usize::from(head[1])];
    s.read_exact(&mut methods).await?;
    if !methods.contains(&0) {
        s.write_all(&[5, 0xff]).await?;
        return Err(bad("client offers no unauthenticated method"));
    }
    s.write_all(&[5, 0]).await?;
    let mut req = [0u8; 4];
    s.read_exact(&mut req).await?;
    if req[0] != 5 {
        return Err(bad("bad request version"));
    }
    if req[1] != 1 {
        s.write_all(&[5, 7, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
        return Err(bad("only CONNECT is supported"));
    }
    let host = match req[3] {
        1 => {
            let mut a = [0u8; 4];
            s.read_exact(&mut a).await?;
            std::net::Ipv4Addr::from(a).to_string()
        }
        4 => {
            let mut a = [0u8; 16];
            s.read_exact(&mut a).await?;
            std::net::Ipv6Addr::from(a).to_string()
        }
        3 => {
            let mut l = [0u8; 1];
            s.read_exact(&mut l).await?;
            let mut name = vec![0u8; usize::from(l[0])];
            s.read_exact(&mut name).await?;
            String::from_utf8(name).map_err(|_| bad("host name is not UTF-8"))?
        }
        _ => {
            s.write_all(&[5, 8, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
            return Err(bad("unsupported address type"));
        }
    };
    let mut p = [0u8; 2];
    s.read_exact(&mut p).await?;
    Ok((host, u16::from_be_bytes(p)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listen_address_matching() {
        assert!(same_listen_address("localhost", "localhost"));
        assert!(same_listen_address("localhost", "127.0.0.1"));
        assert!(same_listen_address("", "0.0.0.0"));
        assert!(same_listen_address("10.0.0.5", "10.0.0.5"));
        assert!(!same_listen_address("10.0.0.5", "10.0.0.6"));
        assert!(!same_listen_address("localhost", "10.0.0.5"));
        assert!(!same_listen_address("10.0.0.5", ""));
    }

    #[tokio::test]
    async fn bind_defaults_to_loopback_and_refuses_empty() {
        let l = bind_all(None, 0).await.expect("bind");
        assert!(
            l.iter()
                .all(|l| l.local_addr().is_ok_and(|a| a.ip().is_loopback()))
        );
        assert!(!l.is_empty());
        assert!(bind_all(Some(""), 0).await.is_err());
        let w = bind_all(Some("*"), 0).await.expect("wild");
        assert!(w[0].local_addr().expect("addr").ip().is_unspecified());
        // localhost binds every loopback family it can, on one port
        let lh = bind_all(Some("localhost"), 0).await.expect("localhost");
        let ports: Vec<u16> = lh
            .iter()
            .map(|l| l.local_addr().expect("a").port())
            .collect();
        assert!(ports.windows(2).all(|w| w[0] == w[1]));
    }

    #[test]
    fn shutdown_with_remotes_stops_entries_and_prevents_new_inserts() {
        let reg = ForwardRegistry::new();
        let id = reg
            .insert_active(Entry {
                spec: ForwardSpec::Remote {
                    bind_host: None,
                    bind_port: 9000,
                    dest_host: "127.0.0.1".into(),
                    dest_port: 80,
                },
                bound_port: 9000,
                state: ForwardState::Active,
                stopping: false,
                stats: Arc::new(Stats::default()),
                tasks: Vec::new(),
                remote: Some(RemoteBind {
                    address: "localhost".into(),
                    port: 9000,
                    dest_host: "127.0.0.1".into(),
                    dest_port: 80,
                }),
            })
            .expect("insert active remote");

        let remotes = reg.shutdown_with_remotes();
        assert_eq!(remotes, vec![("localhost".to_string(), 9000)]);
        assert!(reg.shutdown_with_remotes().is_empty());
        assert_eq!(reg.list()[0].id, id);
        assert_eq!(reg.list()[0].state, ForwardState::Stopped);
        assert!(
            reg.insert_active(Entry {
                spec: ForwardSpec::Dynamic {
                    bind_host: None,
                    bind_port: 1080,
                },
                bound_port: 1080,
                state: ForwardState::Active,
                stopping: false,
                stats: Arc::new(Stats::default()),
                tasks: Vec::new(),
                remote: None,
            })
            .is_none(),
            "insert_active must reject new entries after shutdown"
        );
    }

    fn insert_test_remote(reg: &ForwardRegistry, port: u16) -> ForwardId {
        reg.insert_active(Entry {
            spec: ForwardSpec::Remote {
                bind_host: None,
                bind_port: port,
                dest_host: "127.0.0.1".into(),
                dest_port: 80,
            },
            bound_port: port,
            state: ForwardState::Active,
            stopping: false,
            stats: Arc::new(Stats::default()),
            tasks: Vec::new(),
            remote: Some(RemoteBind {
                address: "localhost".into(),
                port,
                dest_host: "127.0.0.1".into(),
                dest_port: 80,
            }),
        })
        .expect("insert remote")
    }

    #[tokio::test]
    async fn remove_remote_keeps_entry_rejects_channels_and_preserves_shutdown_on_cancel_error() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let reg = ForwardRegistry::new();
            let id = insert_test_remote(&reg, 9001);

            let err = reg
                .remove_with(id, |_, _| async {
                    Err(SshError::Forward("cancel timed out".into()))
                })
                .await
                .expect_err("failed cancel must return error");
            assert!(err.to_string().contains("cancel timed out"));

            // Entry stays visible, active/stopping, with last_error recorded.
            let listed = reg.list();
            assert_eq!(listed.len(), 1);
            assert_eq!(listed[0].id, id);
            assert_eq!(listed[0].state, ForwardState::Active);
            assert!(
                listed[0]
                    .last_error
                    .as_deref()
                    .is_some_and(|e| e.contains("cancel timed out"))
            );

            // New incoming remote channels must be rejected once stopping is set.
            {
                let g = lock(&reg.inner);
                let e = g.entries.get(&id).expect("entry retained");
                assert!(e.stopping);
            }

            // shutdown_with_remotes still cancels the uncancelled remote bind.
            let remotes = reg.shutdown_with_remotes();
            assert_eq!(remotes, vec![("localhost".to_string(), 9001)]);
            assert_eq!(reg.list()[0].state, ForwardState::Stopped);
        })
        .await
        .expect("timed out");
    }

    #[tokio::test]
    async fn remove_remote_stays_present_while_inflight_and_erases_only_after_ok() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let reg = Arc::new(ForwardRegistry::new());
            let id = insert_test_remote(&reg, 9002);

            let (go_tx, go_rx) = tokio::sync::oneshot::channel::<Result<(), SshError>>();
            let reg2 = reg.clone();
            let task = tokio::spawn(async move {
                reg2.remove_with(id, move |_, _| async move { go_rx.await.unwrap() })
                    .await
            });

            tokio::time::sleep(Duration::from_millis(20)).await;
            assert_eq!(reg.list().len(), 1, "entry must remain while cancel awaits");
            assert!(
                lock(&reg.inner)
                    .entries
                    .get(&id)
                    .is_some_and(|e| e.stopping),
                "entry must be marked stopping while cancel awaits"
            );

            let _ = go_tx.send(Ok(()));
            task.await.unwrap().expect("cancel ok");
            assert!(
                reg.list().is_empty(),
                "entry removed only after cancel succeeds"
            );
        })
        .await
        .expect("timed out");
    }
}
