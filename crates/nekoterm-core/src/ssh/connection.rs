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
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, watch};

/// An authenticated SSH connection. Cheap to share by reference; open as many
/// shells, channels and forwards on it as needed.
pub struct SshConnection {
    handle: Arc<Handle<ClientHandler>>,
    /// Earlier hops of a jump chain; they carry the transport of this connection.
    _hops: Vec<Handle<ClientHandler>>,
    loss: watch::Receiver<Option<SshError>>,
    forwards: Arc<ForwardRegistry>,
    x11: Option<Arc<X11Forwarder>>,
    agent_forward: Arc<AgentForward>,
    defaults: ShellOptions,
    /// `host:port` of the server (the host key was verified under this name).
    peer: String,
    /// Authenticated username on the target hop (after any `ask_user` prompt).
    user: String,
    /// The SHA-256 fingerprint of the host key the server presented and we accepted.
    host_key: Option<String>,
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
                    o.stream
                }
            };
            let (key_host, key_port) = match &ep.host_key_alias {
                Some(a) => (a.clone(), 22),
                None => (ep.host.clone(), ep.port),
            };
            let known = known_hosts::known_algorithms(&known_path, &key_host, key_port);
            let seen_key = Arc::new(Mutex::new(None));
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
                session_trust: opts.session_trust.clone(),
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
                    handle,
                    _hops: handles,
                    loss: loss_rx,
                    forwards,
                    peer: format!("{}:{}", ep.host, ep.port),
                    user: ep.user.clone(),
                    host_key: seen_key
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone(),
                    x11,
                    agent_forward,
                    defaults: ShellOptions {
                        pty: true,
                        term: opts.term.clone(),
                        cols: opts.cols,
                        rows: opts.rows,
                        env: opts.env.clone(),
                        command: opts.startup_command.clone(),
                    },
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

    /// Defaults for [`SshConnection::open_shell`] taken from the connect options.
    pub fn shell_defaults(&self) -> ShellOptions {
        self.defaults.clone()
    }

    /// Open a shell channel (a second, third, ... one on the same connection is fine).
    pub async fn open_shell(
        &self,
        opts: &ShellOptions,
    ) -> Result<(ShellSession, mpsc::Receiver<ShellEvent>), SshError> {
        let ch = self
            .handle
            .channel_open_session()
            .await
            .map_err(SshError::from)?;
        shell::start(
            ch,
            opts,
            self.loss.clone(),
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
        let ch = self
            .handle
            .channel_open_session()
            .await
            .map_err(SshError::from)?;
        Ok(SessionChannel::new(ch, None))
    }

    /// Like [`open_session_channel`](Self::open_session_channel), but the channel (and the stream
    /// made from it) keeps the connection alive, as `open_shell_owned` does for shells.
    pub async fn open_session_channel_owned(self: &Arc<Self>) -> Result<SessionChannel, SshError> {
        let ch = self
            .handle
            .channel_open_session()
            .await
            .map_err(SshError::from)?;
        Ok(SessionChannel::new(ch, Some(self.clone())))
    }

    /// A TCP connection to `host:port` made by the server (direct-tcpip), as a byte stream.
    pub async fn open_direct_tcpip(&self, host: &str, port: u16) -> Result<ChannelIo, SshError> {
        let ch = self
            .handle
            .channel_open_direct_tcpip(host.to_string(), u32::from(port), "127.0.0.1", 0)
            .await
            .map_err(SshError::from)?;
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
    pub fn enable_agent_forward(&self) -> bool {
        self.agent_forward.enable()
    }

    /// Stop SSH agent forwarding on this connection: closes open forwarded agent channels and
    /// refuses any future requests. Running shells stay open.
    pub fn stop_agent_forward(&self) {
        self.agent_forward.stop();
    }

    /// Subscribe to transport loss notifications without holding an `Arc<SshConnection>`.
    pub(crate) fn subscribe_loss(&self) -> watch::Receiver<Option<SshError>> {
        self.loss.clone()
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

    /// Send an SSH keepalive now; an error means the connection is dead.
    pub async fn ping(&self) -> Result<(), SshError> {
        self.handle
            .send_keepalive(false)
            .await
            .map_err(SshError::from)
    }

    /// Disconnect politely and stop all forwards.
    pub async fn disconnect(&self) {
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
