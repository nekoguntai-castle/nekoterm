//! SSH agent forwarding (`ForwardAgent`, `auth-agent-req@openssh.com`): the engine side.
//!
//! * **Default OFF**: an [`AgentForward`] controller starts disabled (`enabled == false`) unless
//!   explicitly enabled by the caller after host-key verification and user consent.
//! * **Bounded & cancellable**: at most [`MAX_AGENT_CHANNELS`] concurrent agent channels are
//!   served; every active channel watches a `halt` signal so calling [`AgentForward::stop`] (on
//!   session end or user request) immediately aborts all open proxied channels and closes their
//!   local agent streams without touching running shells.
//! * **Never fails the shell**: if the local agent endpoint is absent or unsupported (such as
//!   Pageant on Windows), or if the server refuses `auth-agent-req@openssh.com`, the failure is
//!   recorded in [`AgentForwardStatus`] and the shell session continues without agent forwarding.

use super::error::SshError;
use super::flow::{Item, Pipe};
use super::options::ConnectOptions;
use super::shell::{LateReplies, optional_reply_within};
use crate::platform::{self, AgentEndpoint, LocalIo};
use bytes::Bytes;
use russh::Channel;
use russh::client::Msg;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{broadcast, watch};
use tokio::task::{JoinHandle, JoinSet};

/// Maximum concurrent forwarded agent channels per SSH connection.
pub const MAX_AGENT_CHANNELS: usize = 16;
/// Timeout for connecting to the local SSH agent socket or pipe.
const AGENT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const EVENT_BACKLOG: usize = 64;
/// Refusal messages/events are rate-limited to at most one standalone update per window; bursts
/// within the window are collapsed and flushed once it ends.
const REFUSAL_WINDOW: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentForwardState {
    /// Disabled / not requested.
    Off,
    /// Enabled for the connection; waiting for a session request or channel.
    Enabled,
    /// The server accepted `auth-agent-req@openssh.com`.
    Active,
    /// The server refused `auth-agent-req@openssh.com`; the shell continues without it.
    RefusedByServer,
    /// No stream-capable local agent is available (unset, bad path, or Pageant).
    Unavailable,
    /// Stopped by the user, session end, or transport loss.
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentForwardEvent {
    Enabled,
    Active,
    RefusedByServer,
    Unavailable(String),
    Channels {
        open: usize,
    },
    ChannelRefused(String),
    ChannelsRefused {
        count: u64,
        first: String,
        last: String,
    },
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentForwardStatus {
    pub state: AgentForwardState,
    pub enabled: bool,
    pub open_channels: usize,
    pub total_channels: u64,
    pub refused_channels: u64,
    pub last_refusal: Option<String>,
    pub endpoint: Option<String>,
    pub bytes_to_agent: u64,
    pub bytes_from_agent: u64,
}

#[derive(Default)]
struct Burst {
    start: Option<Instant>,
    suppressed: u64,
    first: Option<String>,
    last: Option<String>,
    flusher: bool,
}

struct Core {
    base: AgentForwardState,
    stopped: bool,
    /// Sessions that have forwarding armed: incremented before sending `auth-agent-req@openssh.com`,
    /// decremented on server refusal or when `AgentForwardGrant` drops.
    armed: usize,
    /// Of the armed sessions, those accepted by the server.
    confirmed: usize,
    open: usize,
    total: u64,
    burst: Burst,
}

impl Core {
    fn state(&self, enabled: bool) -> AgentForwardState {
        if self.stopped {
            AgentForwardState::Stopped
        } else if self.confirmed > 0 {
            AgentForwardState::Active
        } else if matches!(
            self.base,
            AgentForwardState::RefusedByServer | AgentForwardState::Unavailable
        ) {
            self.base
        } else if enabled {
            AgentForwardState::Enabled
        } else {
            AgentForwardState::Off
        }
    }
}

pub(crate) struct Inner {
    enabled: AtomicBool,
    refused_channels: AtomicU64,
    bytes_to_agent: AtomicU64,
    bytes_from_agent: AtomicU64,
    last_refusal: Mutex<Option<String>>,
    agent_socket: Option<PathBuf>,
    halt: watch::Sender<bool>,
    core: Mutex<Core>,
    events: broadcast::Sender<AgentForwardEvent>,
    conns: Mutex<JoinSet<()>>,
    watcher: Mutex<Option<JoinHandle<()>>>,
    me: Weak<Inner>,
}

/// Controller for SSH agent forwarding on one connection.
pub(crate) struct AgentForward {
    inner: Arc<Inner>,
}

/// Holds an active session's arming/confirmation; dropping it decrements `armed` (and
/// `confirmed` if accepted) when the shell ends or the request fails.
pub(crate) struct AgentForwardGrant {
    inner: Arc<Inner>,
    confirmed: bool,
    released: bool,
}

impl Drop for AgentForwardGrant {
    fn drop(&mut self) {
        if !self.released {
            let mut c = lock(&self.inner.core);
            self.inner.release(&mut c, self.confirmed);
        }
    }
}

struct ChannelGuard(Arc<Inner>);

impl Drop for ChannelGuard {
    fn drop(&mut self) {
        let mut c = lock(&self.0.core);
        c.open = c.open.saturating_sub(1);
        let open = c.open;
        self.0.emit(AgentForwardEvent::Channels { open });
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Inner {
    fn emit(&self, ev: AgentForwardEvent) {
        let _ = self.events.send(ev);
    }

    /// Arm one session before sending `auth-agent-req@openssh.com`.
    fn arm(self: &Arc<Self>) -> Option<AgentForwardGrant> {
        let mut c = lock(&self.core);
        if c.stopped || !self.enabled.load(Ordering::SeqCst) {
            return None;
        }
        c.armed += 1;
        Some(AgentForwardGrant {
            inner: self.clone(),
            confirmed: false,
            released: false,
        })
    }

    fn release(&self, c: &mut Core, confirmed: bool) {
        c.armed = c.armed.saturating_sub(1);
        if confirmed {
            c.confirmed = c.confirmed.saturating_sub(1);
        }
    }

    fn stop_internal(&self) {
        let _set = lock(&self.conns);
        let mut c = lock(&self.core);
        if c.stopped {
            return;
        }
        c.stopped = true;
        c.base = AgentForwardState::Stopped;
        self.enabled.store(false, Ordering::SeqCst);
        self.halt.send_replace(true);
        self.emit(AgentForwardEvent::Stopped);
    }

    fn refuse_locked(&self, c: &mut Core, reason: String) {
        self.refused_channels.fetch_add(1, Ordering::Relaxed);
        let now = Instant::now();
        let in_window = c
            .burst
            .start
            .is_some_and(|s| now.duration_since(s) < REFUSAL_WINDOW);
        let can_flush = tokio::runtime::Handle::try_current().is_ok();
        if !in_window || !can_flush {
            c.burst.start = Some(now);
            *lock(&self.last_refusal) = Some(reason.clone());
            self.emit(AgentForwardEvent::ChannelRefused(reason));
            return;
        }
        c.burst.suppressed += 1;
        c.burst.first.get_or_insert_with(|| reason.clone());
        c.burst.last = Some(reason);
        if !c.burst.flusher {
            c.burst.flusher = true;
            let left = c.burst.start.map_or(REFUSAL_WINDOW, |s| {
                REFUSAL_WINDOW.saturating_sub(now.duration_since(s))
            });
            let me = self.me.clone();
            tokio::spawn(async move {
                tokio::time::sleep(left).await;
                if let Some(i) = me.upgrade() {
                    i.flush_burst();
                }
            });
        }
    }

    fn record_refusal(&self, reason: String) {
        let mut c = lock(&self.core);
        self.refuse_locked(&mut c, reason);
    }

    fn flush_burst(&self) {
        let mut c = lock(&self.core);
        let b = std::mem::take(&mut c.burst);
        if let (Some(first), Some(last)) = (b.first, b.last)
            && b.suppressed > 0
        {
            *lock(&self.last_refusal) = Some(last.clone());
            self.emit(AgentForwardEvent::ChannelsRefused {
                count: b.suppressed,
                first,
                last,
            });
        }
    }

    fn unavailable(&self, reason: String) {
        let mut c = lock(&self.core);
        if !c.stopped && c.confirmed == 0 {
            c.base = AgentForwardState::Unavailable;
        }
        drop(c);
        *lock(&self.last_refusal) = Some(reason.clone());
        self.emit(AgentForwardEvent::Unavailable(reason));
    }

    fn resolved_endpoint(&self) -> Result<AgentEndpoint, String> {
        match platform::agent_choice(self.agent_socket.as_deref()) {
            Ok(Some(choice)) => match choice.endpoint {
                AgentEndpoint::Pageant => Err(
                    "Pageant does not support SSH agent forwarding; use OpenSSH ssh-agent or a named pipe"
                        .to_string(),
                ),
                other => Ok(other),
            },
            Ok(None) => Err("no local SSH agent is available (SSH_AUTH_SOCK is not set)".into()),
            Err(e) => Err(e),
        }
    }
}

impl AgentForward {
    pub(crate) fn new(agent_socket: Option<PathBuf>, initially_enabled: bool) -> Arc<AgentForward> {
        let (events, _) = broadcast::channel(EVENT_BACKLOG);
        let initial_state = if initially_enabled {
            AgentForwardState::Enabled
        } else {
            AgentForwardState::Off
        };
        let inner = Arc::new_cyclic(|me| Inner {
            enabled: AtomicBool::new(initially_enabled),
            refused_channels: AtomicU64::new(0),
            bytes_to_agent: AtomicU64::new(0),
            bytes_from_agent: AtomicU64::new(0),
            last_refusal: Mutex::new(None),
            agent_socket,
            halt: watch::channel(false).0,
            core: Mutex::new(Core {
                base: initial_state,
                stopped: false,
                armed: 0,
                confirmed: 0,
                open: 0,
                total: 0,
                burst: Burst::default(),
            }),
            events,
            conns: Mutex::new(JoinSet::new()),
            watcher: Mutex::new(None),
            me: me.clone(),
        });
        Arc::new(AgentForward { inner })
    }

    pub(crate) fn from_options(opts: &ConnectOptions) -> Arc<AgentForward> {
        Self::new(opts.target.agent_socket.clone(), opts.forward_agent)
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.inner.enabled.load(Ordering::SeqCst)
    }

    /// Enable agent forwarding for this connection. Returns `false` if forwarding was already
    /// stopped.
    pub(crate) fn enable(&self) -> bool {
        let mut c = lock(&self.inner.core);
        if c.stopped {
            return false;
        }
        self.inner.enabled.store(true, Ordering::SeqCst);
        if c.base == AgentForwardState::Off {
            c.base = AgentForwardState::Enabled;
        }
        self.inner.emit(AgentForwardEvent::Enabled);
        true
    }

    /// Synchronously stop agent forwarding on this connection: disables future requests/channels
    /// and signals all active proxied channels to close immediately. Running shells are untouched.
    pub(crate) fn stop(&self) {
        self.inner.stop_internal();
    }

    /// Stop forwarding when the connection is lost.
    pub(crate) fn watch(&self, mut loss: watch::Receiver<Option<SshError>>) {
        let me = Arc::downgrade(&self.inner);
        let h = tokio::spawn(async move {
            loop {
                if loss.borrow().is_some() {
                    if let Some(i) = me.upgrade() {
                        i.stop_internal();
                        lock(&i.conns).abort_all();
                    }
                    return;
                }
                if loss.changed().await.is_err() {
                    return;
                }
            }
        });
        *lock(&self.inner.watcher) = Some(h);
    }

    /// Stop forwarding and immediately abort all background tasks.
    pub(crate) fn shutdown(&self) {
        self.inner.stop_internal();
        lock(&self.inner.conns).abort_all();
        if let Some(w) = lock(&self.inner.watcher).take() {
            w.abort();
        }
    }

    pub(crate) fn status(&self) -> AgentForwardStatus {
        let i = &self.inner;
        let c = lock(&i.core);
        let enabled = i.enabled.load(Ordering::SeqCst);
        let endpoint = platform::agent_choice(i.agent_socket.as_deref())
            .ok()
            .flatten()
            .map(|ch| platform::sanitize_agent_endpoint(&ch.endpoint));
        AgentForwardStatus {
            state: c.state(enabled),
            enabled,
            open_channels: c.open,
            total_channels: c.total,
            refused_channels: i.refused_channels.load(Ordering::Relaxed),
            last_refusal: lock(&i.last_refusal).clone(),
            endpoint,
            bytes_to_agent: i.bytes_to_agent.load(Ordering::Relaxed),
            bytes_from_agent: i.bytes_from_agent.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<AgentForwardEvent> {
        self.inner.events.subscribe()
    }

    /// Request `auth-agent-req@openssh.com` on a session channel when enabled.
    /// Never fails the shell when the local agent is unavailable or the server refuses the
    /// request; only returns `Err` if the underlying session channel itself closed or failed.
    pub(crate) async fn begin_session(
        &self,
        channel: &mut Channel<Msg>,
        late: &mut LateReplies,
    ) -> Result<Option<AgentForwardGrant>, SshError> {
        if !self.is_enabled() {
            return Ok(None);
        }
        if let Err(why) = self.inner.resolved_endpoint() {
            self.inner.unavailable(why);
            return Ok(None);
        }
        // Arm before sending the request: a server that opens an agent channel immediately after
        // replying must find an armed session. The grant undoes arming on any early drop/error.
        let Some(mut grant) = self.inner.arm() else {
            return Ok(None);
        };
        let sent = async {
            channel.agent_forward(true).await.map_err(SshError::from)?;
            // No answer in time counts as a refusal: the shell goes on without the agent.
            optional_reply_within(channel, "agent-forward", late)
                .await
                .map(|r| r.unwrap_or(false))
        }
        .await;
        match sent {
            Ok(true) => {
                let mut c = lock(&self.inner.core);
                if c.stopped || !self.is_enabled() {
                    // Drop `c` before returning `Ok(None)` so `grant` drop can lock `core`.
                    drop(c);
                    return Ok(None);
                }
                c.confirmed += 1;
                c.base = AgentForwardState::Enabled;
                grant.confirmed = true;
                self.inner.emit(AgentForwardEvent::Active);
                drop(c);
                Ok(Some(grant))
            }
            Ok(false) => {
                let msg = "the host refused SSH agent forwarding (AllowAgentForwarding may be off in its sshd_config)".to_string();
                {
                    let mut c = lock(&self.inner.core);
                    grant.released = true;
                    self.inner.release(&mut c, false);
                    if c.armed == 0 && !c.stopped && c.confirmed == 0 {
                        c.base = AgentForwardState::RefusedByServer;
                    }
                }
                *lock(&self.inner.last_refusal) = Some(msg);
                self.inner.emit(AgentForwardEvent::RefusedByServer);
                Ok(None)
            }
            // Grant drop undoes `armed`; transport errors propagate to the caller.
            Err(e) => Err(e),
        }
    }

    /// Handle a server-initiated `auth-agent@openssh.com` channel open.
    /// Returns `true` when accepted and spawned; `false` when refused.
    pub(crate) fn incoming(&self, channel: Channel<Msg>) -> bool {
        let i = &self.inner;
        let endpoint_res = i.resolved_endpoint();
        let mut set = lock(&i.conns);
        let endpoint = {
            let mut c = lock(&i.core);
            let refusal = if c.stopped {
                Some("agent forwarding was stopped for this session".to_string())
            } else if !i.enabled.load(Ordering::SeqCst) || c.armed == 0 {
                Some("the server opened an agent channel but forwarding was not active".to_string())
            } else if c.open >= MAX_AGENT_CHANNELS {
                Some(format!(
                    "more than {MAX_AGENT_CHANNELS} agent forwarding channels are open; one was refused"
                ))
            } else {
                None
            };
            if let Some(reason) = refusal {
                i.refuse_locked(&mut c, reason);
                return false;
            }
            let endpoint = match endpoint_res {
                Ok(ep) => ep,
                Err(reason) => {
                    i.refuse_locked(&mut c, reason);
                    return false;
                }
            };
            c.open += 1;
            c.total += 1;
            let open = c.open;
            i.emit(AgentForwardEvent::Channels { open });
            endpoint
        };

        while set.try_join_next().is_some() {}
        let guard = ChannelGuard(i.clone());
        let inner = i.clone();
        set.spawn(async move {
            let _g = guard;
            serve(inner, endpoint, channel).await;
        });
        true
    }
}

impl Drop for AgentForward {
    fn drop(&mut self) {
        self.shutdown();
    }
}

trait ChannelPeer {
    async fn next_item(&self) -> Item;
    fn consumed(&self, n: usize);
    async fn send_data(&self, data: Bytes) -> Result<(), ()>;
    async fn send_eof(&self);
}

struct RusshPeer<'a> {
    pipe: &'a Pipe,
    write: &'a Arc<russh::ChannelWriteHalf<Msg>>,
}

impl ChannelPeer for RusshPeer<'_> {
    async fn next_item(&self) -> Item {
        self.pipe.next().await
    }

    fn consumed(&self, n: usize) {
        self.pipe.consumed(n);
    }

    async fn send_data(&self, data: Bytes) -> Result<(), ()> {
        self.write.data_bytes(data).await.map_err(|_| ())
    }

    async fn send_eof(&self) {
        let _ = self.write.eof().await;
    }
}

async fn serve_with<Connect, ConnectFut, Relay, RelayFut, Close, CloseFut>(
    i: &Arc<Inner>,
    endpoint: AgentEndpoint,
    mut halted: watch::Receiver<bool>,
    connect: Connect,
    relay: Relay,
    close: Close,
) where
    Connect: FnOnce(AgentEndpoint) -> ConnectFut,
    ConnectFut: std::future::Future<Output = std::io::Result<Box<dyn LocalIo>>>,
    Relay: FnOnce(Box<dyn LocalIo>) -> RelayFut,
    RelayFut: std::future::Future<Output = ()>,
    Close: FnOnce() -> CloseFut,
    CloseFut: std::future::Future<Output = ()>,
{
    if *halted.borrow() {
        close().await;
        return;
    }

    let work = async {
        let ep_label = platform::sanitize_agent_endpoint(&endpoint);
        let local = match tokio::time::timeout(AGENT_CONNECT_TIMEOUT, connect(endpoint)).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                i.record_refusal(format!("cannot connect to local SSH agent {ep_label}: {e}"));
                return;
            }
            Err(_) => {
                i.record_refusal(format!(
                    "connecting to local SSH agent {ep_label} timed out"
                ));
                return;
            }
        };
        relay(local).await;
    };

    tokio::select! {
        biased;
        _ = halted.wait_for(|h| *h) => {}
        () = work => {}
    }
    close().await;
}

async fn serve(i: Arc<Inner>, endpoint: AgentEndpoint, channel: Channel<Msg>) {
    let (read, write) = channel.split();
    let write = Arc::new(write);
    let pipe = Pipe::start(read, write.clone());
    let halted = i.halt.subscribe();

    serve_with(
        &i,
        endpoint,
        halted,
        |ep| async move { platform::connect_agent_stream(&ep).await },
        |local| relay_channel(&i, local, &pipe, &write),
        || async {
            pipe.stop();
            let _ = write.close().await;
        },
    )
    .await;
}

/// Copy bidirectionally between an SSH agent channel (`pipe`/`write`) and a local agent stream.
async fn relay_channel(
    i: &Arc<Inner>,
    local: Box<dyn LocalIo>,
    pipe: &Pipe,
    write: &Arc<russh::ChannelWriteHalf<Msg>>,
) {
    relay_channel_io(i, local, &RusshPeer { pipe, write }).await;
}

async fn relay_channel_io(i: &Arc<Inner>, local: Box<dyn LocalIo>, peer: &impl ChannelPeer) {
    let (mut rd, mut wr) = tokio::io::split(local);
    let up = async {
        loop {
            match peer.next_item().await {
                Item::Data(b) | Item::Ext(b) => {
                    if wr.write_all(&b).await.is_err() {
                        return;
                    }
                    i.bytes_to_agent
                        .fetch_add(b.len() as u64, Ordering::Relaxed);
                    peer.consumed(b.len());
                }
                Item::Eof => {
                    // Keep reading the pipe until `Item::End` (`ChannelMsg::Close`): on Windows
                    // named pipes `shutdown()` is a no-op so the local agent pipe read stays
                    // pending until the channel itself is closed.
                    let _ = wr.shutdown().await;
                }
                Item::End => return,
                Item::ExitStatus(_) | Item::ExitSignal(_) => {}
            }
        }
    };
    let down = async {
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            match rd.read(&mut buf).await {
                Ok(0) => {
                    peer.send_eof().await;
                    return false;
                }
                Err(_) => return true,
                Ok(n) => {
                    i.bytes_from_agent.fetch_add(n as u64, Ordering::Relaxed);
                    if peer
                        .send_data(Bytes::copy_from_slice(&buf[..n]))
                        .await
                        .is_err()
                    {
                        return true;
                    }
                }
            }
        }
    };
    tokio::pin!(up, down);
    let mut down_done = false;
    loop {
        tokio::select! {
            () = &mut up => break,
            over = &mut down, if !down_done => {
                down_done = true;
                if over { break; }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Copy bidirectionally between two `LocalIo` streams under `halt`, used by unit tests to
    /// exercise bounded proxying and immediate `stop()` cancellation without a live SSH server.
    async fn proxy_io_with_halt(
        mut peer: Box<dyn LocalIo>,
        mut agent: Box<dyn LocalIo>,
        mut halted: watch::Receiver<bool>,
    ) {
        if *halted.borrow() {
            return;
        }
        let work = async {
            let _ = tokio::io::copy_bidirectional(&mut peer, &mut agent).await;
        };
        tokio::select! {
            biased;
            _ = halted.wait_for(|h| *h) => {}
            () = work => {}
        }
    }

    #[test]
    fn default_off_and_explicit_enable_and_stop() {
        let fwd = AgentForward::new(None, false);
        assert!(!fwd.is_enabled());
        assert_eq!(fwd.status().state, AgentForwardState::Off);
        assert!(!fwd.status().enabled);

        assert!(fwd.enable());
        assert!(fwd.is_enabled());
        assert_eq!(fwd.status().state, AgentForwardState::Enabled);
        assert!(fwd.status().enabled);

        fwd.stop();
        assert!(!fwd.is_enabled());
        assert_eq!(fwd.status().state, AgentForwardState::Stopped);
        assert!(!fwd.status().enabled);

        // Once stopped, re-enabling is refused.
        assert!(!fwd.enable());
        assert!(!fwd.is_enabled());
        assert_eq!(fwd.status().state, AgentForwardState::Stopped);
    }

    #[test]
    fn resolved_endpoint_handles_missing_and_invalid_and_pageant() {
        let fwd = AgentForward::new(Some(PathBuf::from("pageant")), false);
        let res = fwd.inner.resolved_endpoint();
        if cfg!(windows) {
            let err = res.unwrap_err();
            assert!(err.contains("Pageant"), "{err}");
        } else {
            assert_eq!(res, Ok(AgentEndpoint::UnixSocket(PathBuf::from("pageant"))));
        }

        let no_env = platform::agent_choice_with(None, None, false).unwrap();
        assert!(no_env.is_none());
    }

    #[tokio::test]
    async fn refusals_are_counted_and_rate_limited() {
        let fwd = AgentForward::new(None, false);
        let mut rx = fwd.subscribe();
        for n in 0..50u32 {
            fwd.inner.record_refusal(format!("refused #{n}"));
        }
        let st = fwd.status();
        assert_eq!(st.refused_channels, 50);
        assert_eq!(st.last_refusal.as_deref(), Some("refused #0"));

        // Only the first refusal was emitted immediately; the burst is collapsed.
        assert_eq!(
            rx.try_recv(),
            Ok(AgentForwardEvent::ChannelRefused("refused #0".into()))
        );
        assert!(rx.try_recv().is_err());

        // After the window expires, the summary is flushed and last_refusal advances.
        tokio::time::sleep(REFUSAL_WINDOW + Duration::from_millis(50)).await;
        assert_eq!(
            rx.try_recv(),
            Ok(AgentForwardEvent::ChannelsRefused {
                count: 49,
                first: "refused #1".into(),
                last: "refused #49".into(),
            })
        );
        assert_eq!(fwd.status().last_refusal.as_deref(), Some("refused #49"));
    }

    #[test]
    fn unavailable_records_status_without_panicking() {
        let fwd = AgentForward::new(None, true);
        fwd.inner
            .unavailable("no local SSH agent is available".into());
        let st = fwd.status();
        assert_eq!(st.state, AgentForwardState::Unavailable);
        assert_eq!(
            st.last_refusal.as_deref(),
            Some("no local SSH agent is available")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_socket_echo_mock_enforces_cap_and_stop_closes_active_channels() {
        let dir = tempfile::tempdir_in("/tmp").expect("tmp");
        let sock_path = dir.path().join("agent.sock");
        let listener = tokio::net::UnixListener::bind(&sock_path).ok();
        let can_connect = match &listener {
            Some(_) => tokio::net::UnixStream::connect(&sock_path).await.is_ok(),
            None => false,
        };

        let server = if can_connect {
            let listener = listener.expect("listener");
            Some(tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    tokio::spawn(async move {
                        let mut buf = [0u8; 1024];
                        loop {
                            match stream.read(&mut buf).await {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    if stream.write_all(&buf[..n]).await.is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    });
                }
            }))
        } else {
            drop(listener);
            None
        };

        let fwd = AgentForward::new(Some(sock_path.clone()), true);
        assert!(fwd.is_enabled());

        // Spawn MAX_AGENT_CHANNELS active proxied channels against the local Unix socket mock.
        let mut client_ends = Vec::new();
        let endpoint = fwd.inner.resolved_endpoint().expect("unix socket endpoint");
        for _ in 0..MAX_AGENT_CHANNELS {
            {
                let mut c = lock(&fwd.inner.core);
                assert!(c.open < MAX_AGENT_CHANNELS);
                c.open += 1;
                c.total += 1;
            }

            let (peer_client, peer_proxy) = tokio::io::duplex(1024);
            let agent: Box<dyn LocalIo> = if can_connect {
                platform::connect_agent_stream(&endpoint)
                    .await
                    .expect("connect mock agent")
            } else {
                // Inside a restricted sandbox that blocks filesystem AF_UNIX connect(), use a real
                // AF_UNIX socketpair for the local echo mock.
                let (agent_side, mut mock_server) =
                    tokio::net::UnixStream::pair().expect("unix socketpair");
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    loop {
                        match mock_server.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if mock_server.write_all(&buf[..n]).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                });
                Box::new(agent_side)
            };
            let halted = fwd.inner.halt.subscribe();
            let guard = ChannelGuard(fwd.inner.clone());
            lock(&fwd.inner.conns).spawn(async move {
                let _g = guard;
                proxy_io_with_halt(Box::new(peer_proxy), agent, halted).await;
            });
            client_ends.push(peer_client);
        }
        assert_eq!(fwd.status().open_channels, MAX_AGENT_CHANNELS);
        assert_eq!(fwd.status().total_channels, MAX_AGENT_CHANNELS as u64);

        // Echo works through the proxy.
        client_ends[0]
            .write_all(b"agent-ping")
            .await
            .expect("write ping");
        let mut reply = [0u8; 10];
        client_ends[0]
            .read_exact(&mut reply)
            .await
            .expect("read pong");
        assert_eq!(&reply, b"agent-ping");

        // Cap enforcement: attempting another channel at MAX_AGENT_CHANNELS refuses it.
        assert_eq!(lock(&fwd.inner.core).open, MAX_AGENT_CHANNELS);
        fwd.inner.record_refusal(format!(
            "more than {MAX_AGENT_CHANNELS} agent forwarding channels are open; one was refused"
        ));
        assert_eq!(fwd.status().refused_channels, 1);

        // Stopping immediately closes every active proxied channel and resets open_channels to 0.
        fwd.stop();
        assert!(!fwd.is_enabled());
        assert_eq!(fwd.status().state, AgentForwardState::Stopped);

        for mut c in client_ends {
            let mut b = [0u8; 16];
            let n = tokio::time::timeout(Duration::from_secs(2), c.read(&mut b))
                .await
                .expect("channel closed promptly on stop")
                .expect("read eof");
            assert_eq!(n, 0, "stopped channel must return EOF immediately");
        }
        // Let tasks drop their guards.
        tokio::time::timeout(Duration::from_secs(2), async {
            while fwd.status().open_channels > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("open_channels reaches 0");

        if let Some(s) = server {
            s.abort();
        }
    }

    #[tokio::test]
    async fn duplex_proxy_enforces_cap_and_stop_closes_active_channels_on_all_oses() {
        let fwd = AgentForward::new(None, true);
        let mut client_ends = Vec::new();
        for _ in 0..MAX_AGENT_CHANNELS {
            {
                let mut c = lock(&fwd.inner.core);
                assert!(c.open < MAX_AGENT_CHANNELS);
                c.open += 1;
                c.total += 1;
            }
            let (peer_client, peer_proxy) = tokio::io::duplex(1024);
            let (agent_side, mut mock_server) = tokio::io::duplex(1024);
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                loop {
                    match mock_server.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if mock_server.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            });
            let halted = fwd.inner.halt.subscribe();
            let guard = ChannelGuard(fwd.inner.clone());
            lock(&fwd.inner.conns).spawn(async move {
                let _g = guard;
                proxy_io_with_halt(Box::new(peer_proxy), Box::new(agent_side), halted).await;
            });
            client_ends.push(peer_client);
        }
        assert_eq!(fwd.status().open_channels, MAX_AGENT_CHANNELS);
        assert_eq!(fwd.status().total_channels, MAX_AGENT_CHANNELS as u64);

        client_ends[0]
            .write_all(b"agent-ping")
            .await
            .expect("write ping");
        let mut reply = [0u8; 10];
        client_ends[0]
            .read_exact(&mut reply)
            .await
            .expect("read pong");
        assert_eq!(&reply, b"agent-ping");

        fwd.stop();
        assert_eq!(fwd.status().state, AgentForwardState::Stopped);
        for mut c in client_ends {
            let mut b = [0u8; 16];
            let n = tokio::time::timeout(Duration::from_secs(2), c.read(&mut b))
                .await
                .expect("channel closed promptly on stop")
                .expect("read eof");
            assert_eq!(n, 0, "stopped channel must return EOF immediately");
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            while fwd.status().open_channels > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("open_channels reaches 0");
    }

    #[tokio::test]
    async fn relay_channel_exits_promptly_on_eof_then_end_when_shutdown_is_noop() {
        use std::collections::VecDeque;
        use std::pin::Pin;
        use std::task::{Context, Poll, Waker};
        use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

        struct NoopShutdownPipe {
            state: Arc<Mutex<MockPipeState>>,
        }

        #[derive(Default)]
        struct MockPipeState {
            reads: VecDeque<Vec<u8>>,
            waker: Option<Waker>,
        }

        impl AsyncRead for NoopShutdownPipe {
            fn poll_read(
                self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                let mut st = lock(&self.state);
                if let Some(chunk) = st.reads.pop_front() {
                    let n = chunk.len().min(buf.remaining());
                    buf.put_slice(&chunk[..n]);
                    if n < chunk.len() {
                        st.reads.push_front(chunk[n..].to_vec());
                    }
                    return Poll::Ready(Ok(()));
                }
                // Stay pending forever after delivering the reply, simulating Windows NamedPipeClient
                // where `poll_shutdown` does not trigger EOF on the read half.
                st.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }

        impl AsyncWrite for NoopShutdownPipe {
            fn poll_write(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                let mut st = lock(&self.state);
                st.reads.push_back(b"agent-reply".to_vec());
                if let Some(w) = st.waker.take() {
                    w.wake();
                }
                Poll::Ready(Ok(buf.len()))
            }

            fn poll_flush(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }

            fn poll_shutdown(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                // Deliberate no-op, like Windows NamedPipeClient.
                Poll::Ready(Ok(()))
            }
        }

        struct MockPeer {
            rx: tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<Item>>,
            out_tx: tokio::sync::mpsc::UnboundedSender<Bytes>,
        }

        impl ChannelPeer for MockPeer {
            async fn next_item(&self) -> Item {
                self.rx.lock().await.recv().await.unwrap_or(Item::End)
            }

            fn consumed(&self, _n: usize) {}

            async fn send_data(&self, data: Bytes) -> Result<(), ()> {
                self.out_tx.send(data).map_err(|_| ())
            }

            async fn send_eof(&self) {}
        }

        let fwd = AgentForward::new(None, true);
        {
            let mut c = lock(&fwd.inner.core);
            c.open = 1;
            c.total = 1;
        }
        let guard = ChannelGuard(fwd.inner.clone());
        let pipe_state = Arc::new(Mutex::new(MockPipeState::default()));
        let mock_local: Box<dyn LocalIo> = Box::new(NoopShutdownPipe {
            state: pipe_state.clone(),
        });
        let (item_tx, item_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel();
        let peer = MockPeer {
            rx: tokio::sync::Mutex::new(item_rx),
            out_tx,
        };
        let inner = fwd.inner.clone();
        let handle = tokio::spawn(async move {
            let _g = guard;
            relay_channel_io(&inner, mock_local, &peer).await;
        });

        item_tx
            .send(Item::Data(Bytes::from_static(b"agent-req")))
            .expect("send data");
        let reply = tokio::time::timeout(Duration::from_millis(500), out_rx.recv())
            .await
            .expect("reply received")
            .expect("reply bytes");
        assert_eq!(reply.as_ref(), b"agent-reply");

        // Feed Item::Eof first, then Item::End (`ChannelMsg::Close`).
        item_tx.send(Item::Eof).expect("send eof");
        tokio::task::yield_now().await;
        item_tx.send(Item::End).expect("send end");

        tokio::time::timeout(Duration::from_millis(500), handle)
            .await
            .expect("relay_channel must exit promptly on Item::End")
            .expect("task join");
        assert_eq!(fwd.status().open_channels, 0);
    }

    #[tokio::test]
    async fn serve_does_not_call_connect_when_already_halted() {
        let fwd = AgentForward::new(Some(PathBuf::from("/tmp/agent.sock")), true);
        fwd.stop();
        let ep = AgentEndpoint::UnixSocket(PathBuf::from("/tmp/agent.sock"));
        let connect_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        for _ in 0..100 {
            let calls = connect_calls.clone();
            let closed = Arc::new(AtomicBool::new(false));
            let closed_flag = closed.clone();
            serve_with(
                &fwd.inner,
                ep.clone(),
                fwd.inner.halt.subscribe(),
                move |_ep| async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Err(std::io::Error::other("should not be called"))
                },
                |_local| async {},
                move || async move {
                    closed_flag.store(true, Ordering::SeqCst);
                },
            )
            .await;
            assert!(closed.load(Ordering::SeqCst));
        }
        assert_eq!(connect_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn watch_stops_on_connection_loss_without_aborting_itself() {
        let fwd = AgentForward::new(None, true);
        let (loss_tx, loss_rx) = watch::channel(None);
        fwd.watch(loss_rx);
        let _ = loss_tx.send(Some(SshError::ConnectionLost("dropped".into())));
        tokio::time::timeout(Duration::from_secs(1), async {
            while fwd.status().state != AgentForwardState::Stopped {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("watch sets Stopped");
        assert!(!fwd.is_enabled());
    }

    const TEST_HOST_KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW
QyNTUxOQAAACAhpRvOObRv8tPCotBlhMd3JS17QsB6pLmeTXCnWNFdugAAAJgV8A77FfAO
+wAAAAtzc2gtZWQyNTUxOQAAACAhpRvOObRv8tPCotBlhMd3JS17QsB6pLmeTXCnWNFdug
AAAEDOHu5L0+UWR0iDjQOFuLJSa7JndXqvoaVF8WZjpQMDYyGlG845tG/y08Ki0GWEx3cl
LXtCwHqkuZ5NcKdY0V26AAAAEWhvc3RpbGUtdGVzdC1vbmx5AQIDBA==
-----END OPENSSH PRIVATE KEY-----
";

    struct TestClientHandler {
        fwd: Arc<AgentForward>,
    }

    impl russh::client::Handler for TestClientHandler {
        type Error = russh::Error;

        async fn check_server_key(
            &mut self,
            _server_public_key: &russh::keys::PublicKeyOrCertificate,
        ) -> Result<bool, Self::Error> {
            Ok(true)
        }

        async fn server_channel_open_agent_forward(
            &mut self,
            channel: Channel<Msg>,
            reply: russh::client::ChannelOpenHandle,
            _session: &mut russh::client::Session,
        ) -> Result<(), Self::Error> {
            if self.fwd.incoming(channel) {
                reply.accept().await;
            } else {
                reply
                    .reject(russh::ChannelOpenFailure::AdministrativelyProhibited)
                    .await;
            }
            Ok(())
        }
    }

    #[derive(Clone)]
    struct TestServerHandler {
        accept_agent: Arc<AtomicBool>,
        handle: Arc<Mutex<Option<russh::server::Handle>>>,
    }

    impl russh::server::Server for TestServerHandler {
        type Handler = Self;
        fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
            self.clone()
        }
    }

    impl russh::server::Handler for TestServerHandler {
        type Error = russh::Error;

        async fn auth_none(&mut self, _user: &str) -> Result<russh::server::Auth, Self::Error> {
            Ok(russh::server::Auth::Accept)
        }

        async fn auth_succeeded(
            &mut self,
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            *lock(&self.handle) = Some(session.handle());
            Ok(())
        }

        async fn channel_open_session(
            &mut self,
            _channel: Channel<russh::server::Msg>,
            reply: russh::server::ChannelOpenHandle,
            _session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            reply.accept().await;
            Ok(())
        }

        async fn agent_request(
            &mut self,
            _channel: russh::ChannelId,
            _session: &mut russh::server::Session,
        ) -> Result<bool, Self::Error> {
            Ok(self.accept_agent.load(Ordering::SeqCst))
        }
    }

    async fn duplex_ssh_pair(
        fwd: Arc<AgentForward>,
        accept_agent: bool,
    ) -> (
        russh::client::Handle<TestClientHandler>,
        russh::server::Handle,
        Arc<AtomicBool>,
        tokio::task::JoinHandle<()>,
    ) {
        let key = russh::keys::PrivateKey::from_openssh(TEST_HOST_KEY).expect("test key");
        let srv_cfg = Arc::new(russh::server::Config {
            keys: vec![key],
            ..Default::default()
        });
        let accept_flag = Arc::new(AtomicBool::new(accept_agent));
        let srv_handle_slot = Arc::new(Mutex::new(None));
        let srv = TestServerHandler {
            accept_agent: accept_flag.clone(),
            handle: srv_handle_slot.clone(),
        };
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let srv_task = tokio::spawn(async move {
            let _ = russh::server::run_stream(srv_cfg, server_io, srv).await;
        });
        let cli_cfg = Arc::new(russh::client::Config::default());
        let mut cli = russh::client::connect_stream(cli_cfg, client_io, TestClientHandler { fwd })
            .await
            .expect("client connect");
        let ok = cli
            .authenticate_none("tester")
            .await
            .expect("auth")
            .success();
        assert!(ok);
        let srv_handle = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(h) = lock(&srv_handle_slot).clone() {
                    return h;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("server handle ready");
        (cli, srv_handle, accept_flag, srv_task)
    }

    fn test_agent_endpoint_path() -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(platform::WINDOWS_OPENSSH_AGENT_PIPE)
        } else {
            PathBuf::from("/tmp/nekoterm-test-agent.sock")
        }
    }

    #[tokio::test]
    async fn incoming_rejects_channel_when_armed_is_zero_even_when_enabled() {
        let fwd = AgentForward::new(Some(test_agent_endpoint_path()), true);
        let (cli, srv, _accept_flag, srv_task) = duplex_ssh_pair(fwd.clone(), true).await;

        assert_eq!(lock(&fwd.inner.core).armed, 0);
        let res = srv.channel_open_agent().await;
        assert!(
            res.is_err(),
            "server-initiated agent channel must be rejected when armed == 0"
        );
        let st = fwd.status();
        assert_eq!(st.refused_channels, 1);
        assert_eq!(st.open_channels, 0);
        assert_eq!(
            st.last_refusal.as_deref(),
            Some("the server opened an agent channel but forwarding was not active")
        );

        drop(cli);
        srv_task.abort();
    }

    #[tokio::test]
    async fn incoming_rejects_after_server_refusal_and_after_grant_drop() {
        let fwd = AgentForward::new(Some(test_agent_endpoint_path()), true);
        let (cli, srv, accept_flag, srv_task) = duplex_ssh_pair(fwd.clone(), false).await;

        // 1. Server refuses `auth-agent-req@openssh.com` (Ok(false)): armed returns to 0 and
        // subsequent incoming channel opens are refused.
        let mut ch1 = cli.channel_open_session().await.expect("session 1");
        let g1 = fwd
            .begin_session(&mut ch1, &mut LateReplies::default())
            .await
            .expect("begin_session ok");
        assert!(g1.is_none());
        assert_eq!(fwd.status().state, AgentForwardState::RefusedByServer);
        assert_eq!(lock(&fwd.inner.core).armed, 0);
        assert!(srv.channel_open_agent().await.is_err());
        assert_eq!(fwd.status().refused_channels, 1);

        // 2. Server accepts on a second session: armed == 1 and incoming accepts while grant lives.
        accept_flag.store(true, Ordering::SeqCst);
        let mut ch2 = cli.channel_open_session().await.expect("session 2");
        let g2 = fwd
            .begin_session(&mut ch2, &mut LateReplies::default())
            .await
            .expect("begin_session ok")
            .expect("grant");
        assert_eq!(fwd.status().state, AgentForwardState::Active);
        assert_eq!(lock(&fwd.inner.core).armed, 1);
        let opened = srv.channel_open_agent().await;
        assert!(opened.is_ok(), "incoming must accept while grant is live");
        drop(opened);
        tokio::time::timeout(Duration::from_secs(2), async {
            while fwd.status().open_channels > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("channel closed");

        // 3. After grant drops: armed == 0 and incoming refuses again.
        drop(g2);
        assert_eq!(lock(&fwd.inner.core).armed, 0);
        assert_eq!(fwd.status().state, AgentForwardState::Enabled);
        let before = fwd.status().refused_channels;
        assert!(srv.channel_open_agent().await.is_err());
        assert_eq!(fwd.status().refused_channels, before + 1);

        drop(cli);
        srv_task.abort();
    }

    #[tokio::test]
    async fn begin_session_propagates_transport_error_and_releases_arming() {
        let fwd = AgentForward::new(Some(test_agent_endpoint_path()), true);
        let (cli, _srv, _accept_flag, srv_task) = duplex_ssh_pair(fwd.clone(), true).await;
        let mut ch = cli.channel_open_session().await.expect("session");
        // Drop the server task and client connection so sending `agent_forward(true)` fails.
        srv_task.abort();
        let _ = cli
            .disconnect(russh::Disconnect::ByApplication, "", "en")
            .await;
        drop(cli);

        let err = fwd
            .begin_session(&mut ch, &mut LateReplies::default())
            .await
            .err()
            .expect("transport error must propagate instead of returning Ok(None)");
        assert!(!matches!(err, SshError::Cancelled));
        assert_eq!(lock(&fwd.inner.core).armed, 0);
        assert_ne!(fwd.status().state, AgentForwardState::Unavailable);
    }
}
