//! Establishing connections (jump chain, proxy, handshake, auth) and using them.

use super::agent_forward::{AgentForward, AgentForwardEvent, AgentForwardStatus};
use super::algorithms;
use super::auth::{self, AuthCtx};
use super::channel::SessionChannel;
use super::error::SshError;
use super::flow::{ChannelIo, WINDOW};
use super::forward::{ForwardId, ForwardInfo, ForwardRegistry};
use super::handler::{ClientHandler, Deadline, HandlerError, LossSignal};
use super::known_hosts;
use super::names;
use super::options::{ConnectOptions, Endpoint, ForwardSpec};
use super::prompter::{Hop, Progress, Prompter, UserRequest, user_answer};
use super::shell::{self, ShellEvent, ShellOptions, ShellSession};
use super::transport::{self, BoxStream};
use super::util::expand_tilde;
use super::x11::{X11Event, X11Forwarder, X11Status};
use russh::client::{self, Handle};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, watch};

/// How many panes of an application (a tab's shell, a split, a Files view, a docked browser) are
/// on one connection right now. Pool leases and `Arc` counts include forwards, SFTP clients, X11
/// and agent channels and pool tasks, so they cannot answer "is this pane the last one using the
/// connection?"; this counts only what a pane takes with [`SshConnection::hold_for_pane`] and
/// gives back by dropping the [`PaneHold`].
#[derive(Debug, Clone, Default)]
pub struct PaneHolders(Arc<std::sync::atomic::AtomicUsize>);

impl PaneHolders {
    /// One more pane is on the connection until the returned guard drops.
    pub fn hold(&self) -> PaneHold {
        self.0.fetch_add(1, Ordering::AcqRel);
        PaneHold(self.0.clone())
    }

    pub fn count(&self) -> usize {
        self.0.load(Ordering::Acquire)
    }
}

/// A pane's claim on a connection (see [`PaneHolders`]); released on drop.
#[derive(Debug)]
pub struct PaneHold(Arc<std::sync::atomic::AtomicUsize>);

impl PaneHold {
    /// No other pane holds the connection: letting go of it ends its tunnels' last user.
    pub fn is_last(&self) -> bool {
        self.0.load(Ordering::Acquire) <= 1
    }
}

impl Drop for PaneHold {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

static NEXT_CONN_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// An authenticated SSH connection. Cheap to share by reference; open as many
/// shells, channels and forwards on it as needed.
pub struct SshConnection {
    /// Process-unique, never reused (unlike an address): see `SshConnection::id`.
    id: u64,
    /// Panes of the application on this connection (see `PaneHolders`).
    pane_holders: PaneHolders,
    handle: Arc<Handle<ClientHandler>>,
    /// Earlier hops of a jump chain; they carry the transport of this connection.
    _hops: Vec<Handle<ClientHandler>>,
    loss: watch::Receiver<Option<SshError>>,
    /// This side took the connection down on purpose (`disconnect`). A shell that ends because of
    /// it is a local close, never a lost link: no peer close arrives and no loss is signalled.
    torn_down: Arc<AtomicBool>,
    forwards: Arc<ForwardRegistry>,
    x11: Option<Arc<X11Forwarder>>,
    agent_forward: Arc<AgentForward>,
    defaults: ShellOptions,
    /// `host:port` of the server (the host key was verified under this name).
    peer: String,
    /// The address the TCP connection went to; `None` through a proxy, a jump host or a stream.
    peer_ip: Option<std::net::IpAddr>,
    /// Authenticated username on the target hop (after any `ask_user` prompt).
    user: String,
    /// The SHA-256 fingerprint of the host key the server presented and we accepted.
    host_key: Option<String>,
    /// That key was already in `known_hosts` for the host when this connection was made.
    host_key_known: bool,
    /// Set once the connection is registered in the share pool. A pooled connection is shared with
    /// tabs that did not ask for forwarding, so it takes no forwarding grant after connecting.
    pooled: AtomicBool,
    /// The app has said this connection will carry the agent (the grant itself comes later, after
    /// the user answers).
    forwarding_reserved: AtomicBool,
}

fn default_known_hosts_path() -> PathBuf {
    crate::platform::default_known_hosts()
}

/// known_hosts file for one hop: its own, else the connection-wide one, else the default.
fn known_hosts_path(opts: &ConnectOptions, ep: &Endpoint) -> PathBuf {
    match ep.known_hosts.as_ref().or(opts.known_hosts.as_ref()) {
        Some(p) => expand_tilde(&p.to_string_lossy()),
        None => default_known_hosts_path(),
    }
}

fn client_config(opts: &ConnectOptions, known: &[russh::keys::Algorithm]) -> Arc<client::Config> {
    Arc::new(client::Config {
        window_size: WINDOW,
        maximum_packet_size: 32768,
        // Per-channel flow control is ours (see `flow`): the window is refilled when a
        // consumer takes data, never on arrival.
        manual_window_adjust: true,
        preferred: algorithms::preferred(opts.legacy_algorithms, known),
        keepalive_interval: opts
            .keepalive_interval_secs
            .filter(|s| *s > 0)
            .map(Duration::from_secs),
        keepalive_max: opts.keepalive_max.max(1) as usize,
        inactivity_timeout: None,
        ..client::Config::default()
    })
}

/// Syntax check of every endpoint, whatever produced the options (CLI, config, bookmarks).
fn validate(opts: &ConnectOptions) -> Result<(), SshError> {
    for ep in opts.jumps.iter().chain(std::iter::once(&opts.target)) {
        names::check_host(&ep.host)?;
        names::check_user(&ep.user)?;
        if let Some(a) = &ep.host_key_alias {
            names::check_host(a)?;
        }
    }
    Ok(())
}

impl SshConnection {
    /// Connect through the jump chain (if any), verify host keys and authenticate.
    ///
    /// Every hop is verified against known_hosts (with its own file, policy and alias when the
    /// endpoint sets them) *before* any credential is offered to it.
    pub async fn connect(
        opts: &ConnectOptions,
        prompter: Arc<dyn Prompter>,
    ) -> Result<SshConnection, SshError> {
        if opts.target.host.is_empty() {
            return Err(SshError::Config("no host given".into()));
        }
        validate(opts)?;
        let timeout = Duration::from_secs(opts.connect_timeout_secs.max(1));
        let (loss_sig, loss_rx) = LossSignal::new();
        let forwards = ForwardRegistry::new();
        let x11 = X11Forwarder::from_options(opts)?;
        let agent_forward = AgentForward::from_options(opts);

        let hops: Vec<&Endpoint> = opts
            .jumps
            .iter()
            .chain(std::iter::once(&opts.target))
            .collect();
        let total = hops.len();
        let mut handles: Vec<Handle<ClientHandler>> = Vec::new();
        let mut stream: Option<BoxStream> = None;

        for (i, ep) in hops.iter().enumerate() {
            let is_last = i + 1 == total;
            let wrap = |e: SshError| -> SshError {
                if is_last {
                    e
                } else {
                    SshError::Jump {
                        hop: i,
                        host: ep.host.clone(),
                        source: Box::new(e),
                    }
                }
            };
            let known_path = known_hosts_path(opts, ep);
            let hop = Hop {
                host: ep.host.clone(),
                port: ep.port,
                user: ep.user.clone(),
                index: i,
                total,
            };
            prompter.progress(Progress::Connecting {
                host: ep.host.clone(),
                port: ep.port,
                hop: i,
                hops: total,
            });
            let deadline = Deadline::new(timeout);
            let mut proxy_stderr = None;
            let mut peer_ip = None;
            let transport: BoxStream = match stream.take() {
                Some(s) => s,
                None => {
                    let o = deadline
                        .run(
                            "connecting",
                            transport::open(
                                opts.proxy.as_ref(),
                                &prompter,
                                &deadline,
                                &ep.host,
                                ep.port,
                                &ep.user,
                            ),
                        )
                        .await
                        .and_then(|r| r)
                        .map_err(wrap)?;
                    proxy_stderr = o.stderr;
                    peer_ip = o.peer_ip;
                    o.stream
                }
            };
            let (key_host, key_port) = match &ep.host_key_alias {
                Some(a) => (a.clone(), 22),
                None => (ep.host.clone(), ep.port),
            };
            let known = known_hosts::known_algorithms(&known_path, &key_host, key_port);
            let seen_key = Arc::new(Mutex::new(None));
            let seen_known = Arc::new(AtomicBool::new(false));
            let handler = ClientHandler {
                prompter: prompter.clone(),
                hop: hop.clone(),
                key_host,
                key_port,
                known_hosts: known_path,
                policy: ep
                    .strict_host_key_checking
                    .unwrap_or(opts.strict_host_key_checking),
                hash_known_hosts: ep.hash_known_hosts.unwrap_or(opts.hash_known_hosts),
                deadline: deadline.clone(),
                loss: loss_sig.clone(),
                forwards: is_last.then(|| forwards.clone()),
                x11: if is_last { x11.clone() } else { None },
                agent_forward: is_last.then(|| agent_forward.clone()),
                banner_bytes: 0,
                banners: 0,
                seen_key: seen_key.clone(),
                seen_known: seen_known.clone(),
                auto_added: super::handler::AutoAddedKeys::process(),
                session_trust: opts.session_trust.clone(),
                proxy: proxy_stderr.clone(),
            };
            prompter.progress(Progress::Handshake {
                host: ep.host.clone(),
            });
            let shaken = deadline
                .run(
                    "SSH handshake",
                    client::connect_stream(client_config(opts, &known), transport, handler),
                )
                .await
                .map_err(wrap)?;
            let mut handle = match shaken {
                Ok(h) => h,
                Err(e) => {
                    let e: SshError = (e as HandlerError).into();
                    // The proxy's last words may still be in flight (see `ProxyDiag::explain`).
                    let note = match &proxy_stderr {
                        Some(d) => d.explain().await,
                        None => None,
                    };
                    return Err(wrap(match (e, note) {
                        (
                            SshError::ConnectionLost(m) | SshError::Protocol(m) | SshError::Io(m),
                            Some(t),
                        ) => SshError::Proxy(format!("{m}; {t}")),
                        (e, _) => e,
                    }));
                }
            };
            // The host key is verified; before any credential is offered, a user name nobody supplied
            // is asked for (never guessed).
            let asked_ep;
            let mut hop = hop;
            let ep: &Endpoint = if ep.ask_user {
                let typed = prompter
                    .user_name(UserRequest {
                        hop: hop.clone(),
                        suggestion: ep.user.clone(),
                    })
                    .await
                    .ok_or(SshError::Cancelled)
                    .map_err(wrap)?;
                let name = user_answer(&typed, &ep.user)
                    .map_err(|m| wrap(SshError::Config(m.to_string())))?;
                hop.user = name.clone();
                asked_ep = Endpoint {
                    user: name,
                    ask_user: false,
                    ..(*ep).clone()
                };
                &asked_ep
            } else {
                ep
            };
            let ctx = AuthCtx {
                ep,
                prompter: prompter.as_ref(),
                net_timeout: timeout,
                hop,
                legacy: opts.legacy_algorithms,
                loss: loss_rx.clone(),
                server_ended: loss_sig.server_ended_flag(),
            };
            auth::authenticate(&mut handle, &ctx).await.map_err(wrap)?;
            if is_last {
                let handle = Arc::new(handle);
                forwards.watch(loss_rx.clone());
                if let Some(x) = &x11 {
                    x.watch(loss_rx.clone());
                }
                agent_forward.watch(loss_rx.clone());
                let conn = SshConnection {
                    id: NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed),
                    pane_holders: PaneHolders::default(),
                    handle,
                    _hops: handles,
                    loss: loss_rx,
                    torn_down: Arc::new(AtomicBool::new(false)),
                    forwards,
                    peer: format!("{}:{}", ep.host, ep.port),
                    peer_ip,
                    user: ep.user.clone(),
                    host_key: seen_key
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone(),
                    x11,
                    host_key_known: seen_known.load(Ordering::Relaxed),
                    agent_forward,
                    defaults: ShellOptions {
                        pty: true,
                        term: opts.term.clone(),
                        cols: opts.cols,
                        rows: opts.rows,
                        env: opts.env.clone(),
                        command: opts.startup_command.clone(),
                    },
                    pooled: AtomicBool::new(false),
                    forwarding_reserved: AtomicBool::new(false),
                };
                prompter.progress(Progress::Connected);
                for spec in &opts.forwards {
                    if let Err(e) = conn.add_forward(spec.clone()).await {
                        conn.forwards.record_failure(spec.clone(), &e);
                    }
                }
                return Ok(conn);
            }
            // Tunnel to the next hop through this one.
            let next = hops[i + 1];
            let ch = Deadline::new(timeout)
                .run(
                    "opening jump tunnel",
                    handle.channel_open_direct_tcpip(
                        next.host.clone(),
                        u32::from(next.port),
                        "127.0.0.1",
                        0,
                    ),
                )
                .await
                .map_err(wrap)?
                .map_err(|e| wrap(e.into()))?;
            let (read, write) = ch.split();
            stream = Some(Box::new(ChannelIo::new(read, write, None)));
            handles.push(handle);
        }
        Err(SshError::Config("empty connection chain".into()))
    }

    /// `host:port` this connection was made to.
    /// The server's address, when this side opened the TCP connection to it.
    pub fn peer_ip(&self) -> Option<std::net::IpAddr> {
        self.peer_ip
    }

    pub fn peer(&self) -> &str {
        &self.peer
    }

    /// Authenticated user name on the target hop.
    pub fn user(&self) -> &str {
        &self.user
    }

    /// The fingerprint (`SHA256:...`) of the host key the server presented, which was accepted
    /// (known, or confirmed by the user). Part of the identity of an SFTP session, so a
    /// partial file is only continued against the same server key.
    /// It is the final hop's key, never a jump host's; a remembered "trusted X11" answer is bound
    /// to it.
    pub fn host_key_fingerprint(&self) -> Option<&str> {
        self.host_key.as_deref()
    }

    /// Whether the presented host key was already trusted (in `known_hosts`) before this
    /// connection, as opposed to accepted by the user or the policy just now.
    pub fn host_key_was_known(&self) -> bool {
        self.host_key_known
    }

    /// Defaults for [`SshConnection::open_shell`] taken from the connect options.
    pub fn shell_defaults(&self) -> ShellOptions {
        self.defaults.clone()
    }

    /// A new session channel, with a limit on how long the server may take to open it.
    pub(super) async fn session_channel(
        &self,
    ) -> Result<russh::Channel<russh::client::Msg>, SshError> {
        let handle = self.handle.clone();
        match shell::open_bounded(async move { handle.channel_open_session().await }).await {
            Some(r) => r.map_err(SshError::from),
            None => Err(SshError::Channel(format!(
                "no answer to the channel open within {:?}",
                shell::CHANNEL_OPEN_TIMEOUT
            ))),
        }
    }

    /// Open a shell channel (a second, third, ... one on the same connection is fine).
    pub async fn open_shell(
        &self,
        opts: &ShellOptions,
    ) -> Result<(ShellSession, mpsc::Receiver<ShellEvent>), SshError> {
        let ch = self.session_channel().await?;
        shell::start(
            ch,
            opts,
            self.loss.clone(),
            self.torn_down.clone(),
            self.x11.as_deref(),
            Some(&self.agent_forward),
        )
        .await
    }

    /// Like [`open_shell`](Self::open_shell), but the shell keeps the connection alive: it is
    /// released when the last shell/owner is dropped.
    pub async fn open_shell_owned(
        self: &Arc<Self>,
        opts: &ShellOptions,
    ) -> Result<(ShellSession, mpsc::Receiver<ShellEvent>), SshError> {
        let (s, rx) = self.open_shell(opts).await?;
        Ok((s.with_owner(self.clone()), rx))
    }

    /// A session channel for subsystems such as SFTP. It does not keep the connection alive;
    /// see [`open_session_channel_owned`](Self::open_session_channel_owned).
    pub async fn open_session_channel(&self) -> Result<SessionChannel, SshError> {
        let ch = self.session_channel().await?;
        Ok(SessionChannel::new(ch, None))
    }

    /// Like [`open_session_channel`](Self::open_session_channel), but the channel (and the stream
    /// made from it) keeps the connection alive, as `open_shell_owned` does for shells.
    pub async fn open_session_channel_owned(self: &Arc<Self>) -> Result<SessionChannel, SshError> {
        let ch = self.session_channel().await?;
        Ok(SessionChannel::new(ch, Some(self.clone())))
    }

    /// Run a single non-interactive command on a fresh session channel with bounded stdout+stderr
    /// capture, wall-clock timeout, and cooperative cancellation.
    pub async fn exec_command(
        self: &Arc<Self>,
        command: &str,
        opts: super::exec::ExecOptions,
        cancel: Arc<AtomicBool>,
    ) -> Result<super::exec::ExecOutput, SshError> {
        let sent = AtomicBool::new(false);
        match self
            .exec_command_tracked(command, opts, cancel, &sent)
            .await?
        {
            (_, Some(loss)) => Err(loss),
            (out, None) => Ok(out),
        }
    }

    /// [`exec_command`](Self::exec_command) that also says whether the command went out
    /// (`sent`), and that keeps what had arrived when the connection was lost before an exit
    /// status: the output and the loss.
    pub(crate) async fn exec_command_tracked(
        self: &Arc<Self>,
        command: &str,
        opts: super::exec::ExecOptions,
        cancel: Arc<AtomicBool>,
        sent: &AtomicBool,
    ) -> Result<(super::exec::ExecOutput, Option<SshError>), SshError> {
        let opts = opts.normalized();
        let started = std::time::Instant::now();
        if cancel.load(Ordering::Acquire) {
            return Ok((super::exec::ExecOutput::cancelled(0), None));
        }
        let deadline = tokio::time::Instant::now() + opts.timeout;
        let ch =
            match super::exec::await_bounded(self.open_session_channel_owned(), deadline, &cancel)
                .await
            {
                super::exec::Bounded::Done(res) => res?,
                super::exec::Bounded::TimedOut => {
                    let ms = super::exec::elapsed_ms(started);
                    return Ok((super::exec::ExecOutput::timed_out(ms), None));
                }
                super::exec::Bounded::Cancelled => {
                    let ms = super::exec::elapsed_ms(started);
                    return Ok((super::exec::ExecOutput::cancelled(ms), None));
                }
            };
        let out = ch
            .run_exec_until(command, opts, cancel, started, deadline, sent)
            .await?;
        let lost =
            !out.timed_out && !out.cancelled && out.exit_code.is_none() && out.signal.is_none();
        let loss = if lost { self.loss() } else { None };
        Ok((out, loss))
    }

    /// A TCP connection to `host:port` made by the server (direct-tcpip), as a byte stream.
    pub async fn open_direct_tcpip(&self, host: &str, port: u16) -> Result<ChannelIo, SshError> {
        let handle = self.handle.clone();
        let host = host.to_string();
        let ch = match shell::open_bounded(async move {
            handle
                .channel_open_direct_tcpip(host, u32::from(port), "127.0.0.1", 0)
                .await
        })
        .await
        {
            Some(r) => r.map_err(SshError::from)?,
            None => {
                return Err(SshError::Channel(format!(
                    "no answer to the channel open within {:?}",
                    shell::CHANNEL_OPEN_TIMEOUT
                )));
            }
        };
        let (read, write) = ch.split();
        Ok(ChannelIo::new(read, write, None))
    }

    pub async fn add_forward(&self, spec: ForwardSpec) -> Result<ForwardId, SshError> {
        self.forwards.add(&self.handle, spec).await
    }

    pub async fn remove_forward(&self, id: ForwardId) -> Result<(), SshError> {
        self.forwards.remove(&self.handle, id).await
    }

    pub fn forwards(&self) -> Vec<ForwardInfo> {
        self.forwards.list()
    }

    /// Stop all live port forwards on this connection: local/dynamic listeners are closed,
    /// active forwarded connections are aborted, incoming remote channels are refused, active
    /// forwards transition to [`ForwardState::Stopped`](super::ForwardState::Stopped), and any
    /// active remote forwards are cancelled on the server in the background.
    pub fn stop_forwards(&self) {
        let remotes = self.forwards.shutdown_with_remotes();
        if remotes.is_empty() || self.is_closed() {
            return;
        }
        let handle = self.handle.clone();
        let mut loss = self.loss.clone();
        let cancel = async move {
            let work = async {
                for (address, port) in remotes {
                    let _ = handle.cancel_tcpip_forward(address, u32::from(port)).await;
                }
            };
            tokio::select! {
                _ = tokio::time::timeout(Duration::from_secs(5), work) => {}
                _ = loss.wait_for(|l| l.is_some()) => {}
            }
        };
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(cancel);
        } else {
            let _ = super::runtime::spawn(cancel);
        }
    }

    /// X11 forwarding state; `None` when `ConnectOptions::forward_x11` is off.
    pub fn x11_status(&self) -> Option<X11Status> {
        self.x11.as_ref().map(|x| x.status())
    }

    /// Subscribe to X11 forwarding events (requested, refused by the server, windows open,
    /// refusals); `None` when `forward_x11` is off. Subscribe before opening the first shell to
    /// see the request itself.
    pub fn x11_events(&self) -> Option<tokio::sync::broadcast::Receiver<X11Event>> {
        self.x11.as_ref().map(|x| x.subscribe())
    }

    /// Choose trusted (`true`) or restricted forwarding for this connection. Possible only before
    /// the first shell or command session has asked for forwarding (the app decides after the host
    /// key is known and before it opens the shell). `false`: too late, or forwarding is off.
    pub fn x11_set_trusted(&self, trusted: bool) -> bool {
        if trusted && self.is_pooled() {
            // Trust is a grant of the whole connection; a shared one never takes it.
            return false;
        }
        self.x11.as_ref().is_some_and(|x| x.set_trusted(trusted))
    }

    /// Stop X11 forwarding on this connection: the open X connections are closed, new ones are
    /// refused (`X11Refusal::Halted`) and later sessions do not request it. Shells keep running.
    /// Cannot be undone for this connection. A channel the server opens at the same moment is
    /// either refused or closed, never left open.
    pub fn x11_halt(&self) {
        if let Some(x) = &self.x11 {
            x.halt();
        }
    }

    /// SSH agent forwarding status on this connection.
    pub fn agent_forward_status(&self) -> AgentForwardStatus {
        self.agent_forward.status()
    }

    /// Subscribe to SSH agent forwarding events (enabled, active, refused, channel changes).
    pub fn agent_forward_events(&self) -> tokio::sync::broadcast::Receiver<AgentForwardEvent> {
        self.agent_forward.subscribe()
    }

    /// Explicitly enable SSH agent forwarding for this connection (after host-key verification
    /// and user consent). Returns `false` if forwarding was already stopped.
    ///
    /// Also `false` for a connection the pool shares between tabs: enabling the agent there would
    /// hand it to tabs that never asked for it. A tab that wants the agent connects on its own.
    pub fn enable_agent_forward(&self) -> bool {
        if self.is_pooled() {
            return false;
        }
        self.agent_forward.enable()
    }

    /// Stop SSH agent forwarding on this connection: closes open forwarded agent channels and
    /// refuses any future requests. Running shells stay open.
    pub fn stop_agent_forward(&self) {
        self.agent_forward.stop();
    }

    /// The pool registered this connection for other tabs to share. From then on it takes no
    /// forwarding grant: the grant would reach tabs that never asked for it.
    pub(crate) fn mark_pooled(&self) {
        self.pooled.store(true, Ordering::SeqCst);
    }

    /// Say that this connection is, or is about to be, granted agent forwarding, so that
    /// [`carries_forwarding`](Self::carries_forwarding) already tells borrowers.
    pub fn reserve_forwarding(&self) {
        self.forwarding_reserved.store(true, Ordering::SeqCst);
    }

    /// Does this connection carry, or is it set up to carry, X11 or agent forwarding? Whoever
    /// borrows it (a Files pane, say) holds a lease on a connection with a grant on it, and must
    /// not lend it to a plain split.
    pub fn carries_forwarding(&self) -> bool {
        self.x11.is_some()
            || self.agent_forward.is_enabled()
            || self.forwarding_reserved.load(Ordering::SeqCst)
    }

    fn is_pooled(&self) -> bool {
        self.pooled.load(Ordering::SeqCst)
    }

    /// Subscribe to transport loss notifications without holding an `Arc<SshConnection>`.
    pub(crate) fn subscribe_loss(&self) -> watch::Receiver<Option<SshError>> {
        self.loss.clone()
    }

    /// A pane of the application starts using this connection until the guard drops.
    pub fn hold_for_pane(&self) -> PaneHold {
        self.pane_holders.hold()
    }

    /// Identity of this transport for the life of the process: unique, nonzero, never reused.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// True once the transport is gone.
    pub fn is_closed(&self) -> bool {
        self.handle.is_closed() || self.loss.borrow().is_some()
    }

    /// Why the connection was lost, if it was.
    pub fn loss(&self) -> Option<SshError> {
        self.loss.borrow().clone()
    }

    /// Resolves when the connection is lost.
    pub async fn lost(&self) -> SshError {
        let mut rx = self.loss.clone();
        loop {
            if let Some(e) = rx.borrow().clone() {
                return e;
            }
            if rx.changed().await.is_err() {
                return rx
                    .borrow()
                    .clone()
                    .unwrap_or_else(|| SshError::ConnectionLost("connection closed".into()));
            }
        }
    }

    /// Send an SSH keepalive now (a global request that asks for no reply). An error means the
    /// request could not be queued because the connection is already gone. `Ok` proves nothing
    /// about the peer: a silent or half-dead peer still gives `Ok`. Dead peers are found by the
    /// keepalive settings of [`ConnectOptions`] (which count unanswered keepalives), not by this call.
    pub async fn ping(&self) -> Result<(), SshError> {
        self.handle
            .send_keepalive(false)
            .await
            .map_err(SshError::from)
    }

    /// Disconnect politely and stop all forwards.
    pub async fn disconnect(&self) {
        // First, so a shell that ends because of this is classed as our own close.
        self.torn_down.store(true, Ordering::SeqCst);
        self.forwards.shutdown();
        if let Some(x) = &self.x11 {
            x.shutdown();
        }
        self.agent_forward.shutdown();
        let _ = self
            .handle
            .disconnect(russh::Disconnect::ByApplication, "", "en")
            .await;
    }
}

impl Drop for SshConnection {
    fn drop(&mut self) {
        self.forwards.shutdown();
        if let Some(x) = &self.x11 {
            x.shutdown();
        }
        self.agent_forward.shutdown();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_last_pane_to_let_go_is_last_and_a_neighbour_is_not() {
        let h = PaneHolders::default();
        let a = h.hold();
        let b = h.hold();
        assert_eq!(h.count(), 2);
        assert!(!a.is_last() && !b.is_last(), "two panes: neither is last");
        drop(a);
        assert_eq!(h.count(), 1);
        assert!(b.is_last(), "the other one is the last now");
        drop(b);
        assert_eq!(h.count(), 0);
        // A pane that attaches again after everyone left is last again.
        assert!(h.hold().is_last());
    }

    #[test]
    fn holders_of_one_connection_are_counted_apart_from_another() {
        let (x, y) = (PaneHolders::default(), PaneHolders::default());
        let _a = x.hold();
        let b = y.hold();
        assert!(b.is_last());
        assert_eq!(x.count(), 1);
    }

    use super::*;
    use crate::ssh::{DenyPrompter, ForwardState, StrictHostKeyChecking};
    use russh::keys::PrivateKey;
    use russh::server::{self, Auth, Server as _, Session};
    use std::borrow::Cow;
    use tokio::net::{TcpListener, TcpStream};

    const TEST_HOST_KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW
QyNTUxOQAAACAhpRvOObRv8tPCotBlhMd3JS17QsB6pLmeTXCnWNFdugAAAJgV8A77FfAO
+wAAAAtzc2gtZWQyNTUxOQAAACAhpRvOObRv8tPCotBlhMd3JS17QsB6pLmeTXCnWNFdug
AAAEDOHu5L0+UWR0iDjQOFuLJSa7JndXqvoaVF8WZjpQMDYyGlG845tG/y08Ki0GWEx3cl
LXtCwHqkuZ5NcKdY0V26AAAAEWhvc3RpbGUtdGVzdC1vbmx5AQIDBA==
-----END OPENSSH PRIVATE KEY-----
";

    #[derive(Default)]
    struct ServerState {
        handle: Mutex<Option<server::Handle>>,
        cancelled: Mutex<Vec<(String, u32)>>,
    }

    #[derive(Clone)]
    struct TestSrv {
        state: Arc<ServerState>,
    }

    impl server::Server for TestSrv {
        type Handler = TestSrv;
        fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
            self.clone()
        }
    }

    impl server::Handler for TestSrv {
        type Error = russh::Error;

        async fn auth_none(&mut self, _user: &str) -> Result<Auth, Self::Error> {
            Ok(Auth::Accept)
        }

        async fn tcpip_forward(
            &mut self,
            address: &str,
            port: &mut u32,
            session: &mut Session,
        ) -> Result<bool, Self::Error> {
            let _ = address;
            if *port == 0 {
                *port = 9511;
            }
            *self
                .state
                .handle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(session.handle());
            Ok(true)
        }

        async fn cancel_tcpip_forward(
            &mut self,
            address: &str,
            port: u32,
            _session: &mut Session,
        ) -> Result<bool, Self::Error> {
            self.state
                .cancelled
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((address.to_string(), port));
            Ok(true)
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stop_forwards_stops_listeners_and_refuses_remote_even_while_arc_is_held() {
        let state = Arc::new(ServerState::default());
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let key = PrivateKey::from_openssh(TEST_HOST_KEY).expect("key");
        let cfg = Arc::new(server::Config {
            keys: vec![key],
            auth_rejection_time: Duration::from_millis(10),
            auth_rejection_time_initial: Some(Duration::ZERO),
            ..Default::default()
        });
        let srv_state = state.clone();
        let srv_task = tokio::spawn(async move {
            let mut srv = TestSrv { state: srv_state };
            if let Ok((stream, addr)) = listener.accept().await {
                let handler = srv.new_client(Some(addr));
                let _ = server::run_stream(cfg, stream, handler).await;
            }
        });

        let tmp = tempfile::tempdir().expect("tempdir");
        let mut opts = ConnectOptions::new("127.0.0.1", port, "tester");
        opts.target.auth = vec![super::super::AuthMethod::Password];
        opts.target.identities_only = true;
        opts.target.agent_socket = Some("/nonexistent/agent.sock".into());
        opts.known_hosts = Some(tmp.path().join("known_hosts"));
        opts.strict_host_key_checking = StrictHostKeyChecking::No;
        opts.connect_timeout_secs = 5;

        let conn = Arc::new(
            SshConnection::connect(&opts, Arc::new(DenyPrompter))
                .await
                .expect("connect"),
        );
        // Simulate an ended shell/terminal still holding an extra Arc<SshConnection>.
        let kept = conn.clone();

        let local_id = conn
            .add_forward(ForwardSpec::Local {
                bind_host: None,
                bind_port: 0,
                dest_host: "127.0.0.1".into(),
                dest_port: 1,
            })
            .await
            .expect("add local");
        let remote_id = conn
            .add_forward(ForwardSpec::Remote {
                bind_host: None,
                bind_port: 9510,
                dest_host: "127.0.0.1".into(),
                dest_port: 1,
            })
            .await
            .expect("add remote");
        let local_port = conn
            .forwards()
            .into_iter()
            .find(|f| f.id == local_id)
            .expect("local forward")
            .bound_port;
        assert!(TcpStream::connect(("127.0.0.1", local_port)).await.is_ok());

        conn.stop_forwards();
        drop(conn);
        tokio::time::sleep(Duration::from_millis(80)).await;

        let list = kept.forwards();
        assert_eq!(list.len(), 2);
        for f in &list {
            assert_eq!(f.state, ForwardState::Stopped, "expected stopped: {f:?}");
        }
        assert!(list.iter().any(|f| f.id == remote_id));
        assert!(
            TcpStream::connect(("127.0.0.1", local_port)).await.is_err(),
            "local listener must stop when stop_forwards runs"
        );
        let srv_handle = state
            .handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .expect("server handle");
        assert!(
            srv_handle
                .channel_open_forwarded_tcpip(
                    Cow::Borrowed("localhost"),
                    9510,
                    Cow::Borrowed("127.0.0.1"),
                    12345,
                )
                .await
                .is_err(),
            "incoming -R channel must be refused after stop_forwards"
        );
        let cancelled = state
            .cancelled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert!(
            cancelled.contains(&("localhost".to_string(), 9510)),
            "expected remote forward cancel on server: {cancelled:?}"
        );
        assert!(
            kept.add_forward(ForwardSpec::Dynamic {
                bind_host: None,
                bind_port: 0,
            })
            .await
            .is_err(),
            "new forwards must be refused once stop_forwards has run"
        );

        drop(kept);
        srv_task.abort();
    }

    /// A server that accepts the login but is slow or silent in the ways the tests need. Every
    /// field is a switch; the default is the fully silent server (no pty answer, direct-tcpip
    /// opens held unanswered). It counts the channels the client closed.
    #[derive(Clone, Default)]
    struct SilentSrv {
        held: Arc<Mutex<Vec<server::ChannelOpenHandle>>>,
        closed: Arc<std::sync::atomic::AtomicUsize>,
        /// Keep the session channel open pending instead of accepting it.
        hold_session: bool,
        /// Answer the pty request with success (otherwise: never).
        answer_pty: bool,
        /// Answer the shell request with success.
        answer_shell: bool,
        /// Answer the shell request with failure.
        refuse_shell: bool,
        /// Wait this long before judging an agent-forward request (it then succeeds).
        agent_delay: Duration,
        /// Written to the shell right after its request is accepted.
        banner: &'static [u8],
        /// Written as extended data (stderr) right after the banner.
        banner_err: &'static [u8],
    }

    impl server::Server for SilentSrv {
        type Handler = SilentSrv;
        fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
            self.clone()
        }
    }

    impl server::Handler for SilentSrv {
        type Error = russh::Error;

        async fn auth_none(&mut self, _user: &str) -> Result<Auth, Self::Error> {
            Ok(Auth::Accept)
        }

        async fn channel_open_session(
            &mut self,
            _channel: russh::Channel<server::Msg>,
            reply: server::ChannelOpenHandle,
            _session: &mut Session,
        ) -> Result<(), Self::Error> {
            if self.hold_session {
                self.held
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(reply);
            } else {
                reply.accept().await;
            }
            Ok(())
        }

        async fn pty_request(
            &mut self,
            channel: russh::ChannelId,
            _term: &str,
            _col: u32,
            _row: u32,
            _pw: u32,
            _ph: u32,
            _modes: &[(russh::Pty, u32)],
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            if self.answer_pty {
                session.channel_success(channel)?;
            }
            Ok(())
        }

        async fn shell_request(
            &mut self,
            channel: russh::ChannelId,
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            if self.answer_shell {
                session.channel_success(channel)?;
                if !self.banner.is_empty() {
                    session.data(channel, bytes::Bytes::from_static(self.banner))?;
                }
                if !self.banner_err.is_empty() {
                    session.extended_data(
                        channel,
                        1,
                        bytes::Bytes::from_static(self.banner_err),
                    )?;
                }
            } else if self.refuse_shell {
                session.channel_failure(channel)?;
            }
            Ok(())
        }

        async fn agent_request(
            &mut self,
            _channel: russh::ChannelId,
            _session: &mut Session,
        ) -> Result<bool, Self::Error> {
            tokio::time::sleep(self.agent_delay).await;
            Ok(true)
        }

        async fn channel_close(
            &mut self,
            _channel: russh::ChannelId,
            _session: &mut Session,
        ) -> Result<(), Self::Error> {
            self.closed
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }

        async fn channel_open_direct_tcpip(
            &mut self,
            _channel: russh::Channel<server::Msg>,
            _host: &str,
            _port: u32,
            _orig: &str,
            _orig_port: u32,
            reply: server::ChannelOpenHandle,
            _session: &mut Session,
        ) -> Result<(), Self::Error> {
            self.held
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(reply);
            Ok(())
        }
    }

    async fn connect_to(
        srv: SilentSrv,
        agent: bool,
    ) -> (SshConnection, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let key = PrivateKey::from_openssh(TEST_HOST_KEY).expect("key");
        let cfg = Arc::new(server::Config {
            keys: vec![key],
            auth_rejection_time: Duration::from_millis(10),
            auth_rejection_time_initial: Some(Duration::ZERO),
            ..Default::default()
        });
        let srv_task = tokio::spawn(async move {
            let mut srv = srv;
            if let Ok((stream, addr)) = listener.accept().await {
                let handler = server::Server::new_client(&mut srv, Some(addr));
                let _ = server::run_stream(cfg, stream, handler).await;
            }
        });
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut opts = ConnectOptions::new("127.0.0.1", port, "tester");
        opts.target.auth = vec![super::super::AuthMethod::Password];
        opts.target.identities_only = true;
        opts.target.agent_socket = Some(if agent {
            // Resolves on every platform; nothing is ever connected to it.
            if cfg!(windows) {
                r"\\.\pipe\nekoterm-test-agent".into()
            } else {
                "/nonexistent/agent.sock".into()
            }
        } else {
            "/nonexistent/agent.sock".into()
        });
        opts.forward_agent = agent;
        opts.known_hosts = Some(tmp.path().join("known_hosts"));
        opts.strict_host_key_checking = StrictHostKeyChecking::No;
        opts.connect_timeout_secs = 5;
        let conn = SshConnection::connect(&opts, Arc::new(DenyPrompter))
            .await
            .expect("connect");
        (conn, srv_task)
    }

    /// Wait (bounded) until the server has seen `n` channel closes.
    async fn closes_seen(closed: &Arc<std::sync::atomic::AtomicUsize>, n: usize) -> bool {
        for _ in 0..100 {
            if closed.load(std::sync::atomic::Ordering::SeqCst) >= n {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_pty_request_the_server_never_answers_times_out_and_closes_the_channel() {
        let srv = SilentSrv::default();
        let closed = srv.closed.clone();
        let (conn, srv_task) = connect_to(srv, false).await;
        let r = tokio::time::timeout(
            Duration::from_secs(20),
            conn.open_shell(&ShellOptions::default()),
        )
        .await
        .expect("the pty request must give up by itself");
        let err = r.err().expect("no shell without an answer");
        assert!(
            err.to_string().contains("pty"),
            "the error names the request: {err}"
        );
        assert!(
            closes_seen(&closed, 1).await,
            "the channel of the failed shell is closed, not left open on the server"
        );
        srv_task.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_shell_request_the_server_never_answers_closes_the_channel() {
        // No pty (so nothing to answer there); the shell request itself stays unanswered.
        let srv = SilentSrv {
            answer_shell: false,
            ..SilentSrv::default()
        };
        let closed = srv.closed.clone();
        let (conn, srv_task) = connect_to(srv, false).await;
        let opts = ShellOptions {
            pty: false,
            ..ShellOptions::default()
        };
        let r = tokio::time::timeout(Duration::from_secs(20), conn.open_shell(&opts))
            .await
            .expect("the shell request must give up by itself");
        assert!(r.is_err());
        assert!(closes_seen(&closed, 1).await, "the channel is closed");
        srv_task.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_channel_open_the_server_never_answers_times_out() {
        let srv = SilentSrv {
            hold_session: true,
            ..SilentSrv::default()
        };
        let (conn, srv_task) = connect_to(srv, false).await;
        let r = tokio::time::timeout(
            Duration::from_secs(20),
            conn.open_shell(&ShellOptions::default()),
        )
        .await
        .expect("the session open must give up by itself");
        let err = r.err().expect("no shell without a channel");
        assert!(err.to_string().contains("no answer"), "{err}");
        srv_task.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_agent_forward_request_that_gets_no_answer_does_not_fail_the_shell() {
        let srv = SilentSrv {
            answer_pty: true,
            answer_shell: true,
            // Slower than the request timeout of the tests, faster than a second shell timeout.
            agent_delay: Duration::from_millis(2200),
            ..SilentSrv::default()
        };
        let (conn, srv_task) = connect_to(srv, true).await;
        let r = tokio::time::timeout(
            Duration::from_secs(20),
            conn.open_shell(&ShellOptions::default()),
        )
        .await
        .expect("the shell opens or fails by itself");
        assert!(
            r.is_ok(),
            "an unanswered agent-forward request is a refusal, not a failure: {:?}",
            r.err()
        );
        assert_eq!(
            conn.agent_forward_status().state,
            crate::ssh::AgentForwardState::RefusedByServer
        );
        srv_task.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_forwarded_connection_whose_channel_open_is_never_answered_is_closed() {
        use tokio::io::AsyncReadExt;
        let srv = SilentSrv::default();
        let (held, closed) = (srv.held.clone(), srv.closed.clone());
        let (conn, srv_task) = connect_to(srv, false).await;
        let id = conn
            .add_forward(ForwardSpec::Local {
                bind_host: None,
                bind_port: 0,
                dest_host: "127.0.0.1".into(),
                dest_port: 1,
            })
            .await
            .expect("add local");
        let port = conn
            .forwards()
            .into_iter()
            .find(|f| f.id == id)
            .expect("forward")
            .bound_port;
        let mut c = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect");
        let mut buf = [0u8; 8];
        // The client sees the connection closed once the open gave up.
        let n = tokio::time::timeout(Duration::from_secs(20), c.read(&mut buf))
            .await
            .expect("the channel open must give up by itself")
            .unwrap_or(0);
        assert_eq!(n, 0);
        let info = conn
            .forwards()
            .into_iter()
            .find(|f| f.id == id)
            .expect("forward");
        assert_eq!(info.active_connections, 0, "the slot is free again");
        assert!(
            info.last_error
                .as_deref()
                .is_some_and(|e| e.contains("no answer")),
            "{info:?}"
        );
        // The server answers after all: the channel it then opens must be closed by the client.
        let late = held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop()
            .expect("the held open");
        late.accept().await;
        assert!(
            closes_seen(&closed, 1).await,
            "a channel that opened after the timeout is closed, not leaked"
        );
        srv_task.abort();
    }

    /// The caller gives up (a cancelled tab, an aborted task) while the open is pending, and the
    /// server answers afterwards: the channel it then opens is closed, not leaked.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_dropped_open_that_the_server_answers_later_is_still_closed() {
        let srv = SilentSrv {
            hold_session: true,
            ..SilentSrv::default()
        };
        let (held, closed) = (srv.held.clone(), srv.closed.clone());
        let (conn, srv_task) = connect_to(srv, false).await;
        let dropped = tokio::time::timeout(
            Duration::from_millis(300),
            conn.open_shell(&ShellOptions::default()),
        )
        .await;
        assert!(dropped.is_err(), "the open was still pending when dropped");
        let late = held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop()
            .expect("the held open");
        late.accept().await;
        assert!(
            closes_seen(&closed, 1).await,
            "a channel nobody waits for any more is closed"
        );
        srv_task.abort();
    }

    /// A dropped caller must not leave the open running for ever holding the connection handle.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_dropped_open_that_is_never_answered_gives_up_by_itself() {
        let srv = SilentSrv {
            hold_session: true,
            ..SilentSrv::default()
        };
        let (conn, srv_task) = connect_to(srv, false).await;
        let base = Arc::strong_count(&conn.handle);
        let dropped = tokio::time::timeout(
            Duration::from_millis(300),
            conn.open_shell(&ShellOptions::default()),
        )
        .await;
        assert!(dropped.is_err());
        let mut gone = false;
        // The bound is the open timeout plus the grace for a late answer (1.5 s + 3 s in tests).
        for _ in 0..120 {
            if Arc::strong_count(&conn.handle) == base {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(gone, "the open task still holds the connection handle");
        srv_task.abort();
    }

    /// An optional request (agent forwarding) times out and is answered with success later;
    /// then the shell request is refused. The late success is not the shell's answer.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_late_reply_to_an_agent_request_is_not_taken_for_the_shell_answer() {
        let srv = SilentSrv {
            answer_pty: true,
            refuse_shell: true,
            agent_delay: Duration::from_millis(2200),
            ..SilentSrv::default()
        };
        let (conn, srv_task) = connect_to(srv, true).await;
        let r = tokio::time::timeout(
            Duration::from_secs(20),
            conn.open_shell(&ShellOptions::default()),
        )
        .await
        .expect("the shell opens or fails by itself");
        let err = r
            .err()
            .expect("a refused shell must fail, not look accepted");
        assert!(err.to_string().contains("refused"), "{err}");
        srv_task.abort();
    }

    /// The shell writes its banner right after its request is accepted, while the client still
    /// holds a success that might be an optional request's late answer. The banner is not lost:
    /// the terminal does not start blank.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_banner_sent_right_after_the_shell_is_accepted_is_not_lost() {
        let srv = SilentSrv {
            answer_shell: true,
            banner: b"Welcome\r\n$ ",
            banner_err: b"warning: x",
            ..SilentSrv::default()
        };
        let (conn, srv_task) = connect_to(srv, false).await;
        let mut ch = conn.session_channel().await.expect("channel");
        // An optional request that nobody answered in time, as with a server that ignores the
        // reply flag: its answer is not coming, so the shell's own success is read as "either".
        let mut late = shell::LateReplies::default();
        late.timed_out(true);
        ch.request_shell(true).await.expect("send");
        let r = shell::request_reply_within(&mut ch, "shell", &mut late).await;
        assert!(matches!(r, Ok(Some(true))), "{r:?}");
        let held: Vec<(bool, Vec<u8>)> = late
            .take_held()
            .into_iter()
            .map(|(e, b)| (e, b.to_vec()))
            .collect();
        assert_eq!(
            held,
            vec![
                (false, b"Welcome\r\n$ ".to_vec()),
                (true, b"warning: x".to_vec())
            ],
            "stdout and stderr stay apart, in order"
        );
        srv_task.abort();
    }
}
