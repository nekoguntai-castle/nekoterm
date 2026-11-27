//! X11 forwarding (`ssh -X` / `-Y`): the engine side.
//!
//! * [`X11Forwarder`] lives for one connection (created when `ConnectOptions::forward_x11` is
//!   set). Every shell or exec session asks it to send the `x11-req` request
//!   ([`begin_session`](X11Forwarder::begin_session)); the server then opens an `x11` channel for
//!   each X client that connects to its display, and the handler passes those to
//!   [`incoming`](X11Forwarder::incoming).
//! * The server is only ever given a *fake* cookie. The first bytes on every channel are the X
//!   connection setup ([`setup`]): it must present the fake cookie (constant-time compare) or the
//!   channel is closed before anything is sent to the local X server. The real cookie is read
//!   from the X authority file per channel ([`xauth`]) or, in untrusted mode, is the restricted
//!   one made with the SECURITY extension at the start ([`security`]); it is substituted into the
//!   setup, kept only in zeroed memory and never logged.
//! * Relaying has the same flow control as the other forwards: window goes back to the server
//!   only after the bytes were written to the local X server, and the local server is read only
//!   while the server's window has room.
//! * What happens is reported twice: [`X11Status`] (poll it) and [`X11Event`] (subscribe), so a
//!   UI can show "requested", "refused by the server", "N windows open" and "refused: no local X
//!   server".

pub(crate) mod security;
pub(crate) mod setup;
pub(crate) mod xauth;

use super::error::SshError;
use super::flow::{Item, Pipe};
use super::options::ConnectOptions;
use super::prompter::Untrusted;
use super::shell::request_reply;
use crate::platform::{self, LocalIo};
use bytes::Bytes;
use russh::Channel;
use russh::client::Msg;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{broadcast, watch};
use tokio::task::JoinSet;
use zeroize::Zeroizing;

/// X11 channels open at once per connection; the next one is refused. Each is also bounded by the
/// channel window (4 MiB), so memory is bounded by this times that.
pub const MAX_X11_CHANNELS: usize = 64;
/// A client must send its whole connection setup within this long of the channel opening.
pub const X11_SETUP_TIMEOUT: Duration = Duration::from_secs(10);
/// Connecting to the local X server, and talking to it for the SECURITY request.
const LOCAL_TIMEOUT: Duration = Duration::from_secs(5);
/// OpenSSH's default for untrusted forwarding: 20 minutes.
const DEFAULT_UNTRUSTED_TIMEOUT: Duration = Duration::from_secs(20 * 60);
const EVENT_BACKLOG: usize = 64;

/// Where X11 forwarding stands on this connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum X11State {
    /// No session has asked for it yet.
    NotRequested,
    /// The request is on its way to the server.
    Requested,
    /// The server agreed; X clients on the remote host can open windows here.
    Active,
    /// The server said no (`X11Forwarding no`, or no `xauth` on its side, ...). Sessions run on.
    RefusedByServer,
    /// It could not be started on this side (no display, bad display name); see `last_refusal`.
    Unavailable,
    /// The sessions that had it have ended.
    Ended,
    /// The connection is gone.
    Stopped,
}

/// Why an X11 channel, or forwarding itself, was refused on this side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum X11Refusal {
    /// The server opened an X11 channel although no session had requested forwarding.
    NotRequested,
    TooManyChannels,
    /// `ForwardX11Timeout` has passed.
    Expired,
    /// The client presented a cookie other than the fake one handed to the server.
    WrongCookie,
    /// The client used no cookie, or an authorization protocol other than `MIT-MAGIC-COOKIE-1`.
    WrongProtocol,
    /// The first bytes were not a well-formed connection setup (or were too large).
    MalformedSetup(String),
    /// The client did not finish its setup in [`X11_SETUP_TIMEOUT`].
    SetupTimeout,
    /// There is no X server to connect to (text from the local OS).
    NoLocalServer(String),
    /// The X authority file could not be used (text from the local OS).
    AuthFile(String),
    /// The local X server rejected the connection; `reason` is its text (untrusted).
    LocalServerDenied {
        had_cookie: bool,
        reason: Untrusted,
    },
    /// Restricted (untrusted) forwarding was asked for and the local X server cannot provide it;
    /// the text says why and how to opt out. The session is not started.
    RestrictedUnavailable(String),
    /// No display to forward: `$DISPLAY` is not set and none was configured.
    NoDisplay,
    /// The display name is not valid.
    BadDisplay(String),
}

impl std::fmt::Display for X11Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            X11Refusal::NotRequested => {
                f.write_str("the server opened an X11 channel but forwarding was not requested")
            }
            X11Refusal::TooManyChannels => write!(
                f,
                "more than {MAX_X11_CHANNELS} X11 channels are open; one was refused"
            ),
            X11Refusal::Expired => f.write_str("X11 forwarding timed out (ForwardX11Timeout)"),
            X11Refusal::WrongCookie => {
                f.write_str("an X11 client presented the wrong authentication cookie")
            }
            X11Refusal::WrongProtocol => {
                f.write_str("an X11 client did not present a MIT-MAGIC-COOKIE-1 cookie")
            }
            X11Refusal::MalformedSetup(m) => write!(f, "malformed X11 connection setup: {m}"),
            X11Refusal::SetupTimeout => f.write_str("an X11 client did not send its setup in time"),
            X11Refusal::NoLocalServer(m) => write!(f, "no local X server: {m}"),
            X11Refusal::AuthFile(m) => write!(f, "cannot use the X authority file: {m}"),
            X11Refusal::LocalServerDenied { had_cookie, reason } => write!(
                f,
                "the local X server refused the connection{} (the server says: {})",
                if *had_cookie {
                    ""
                } else {
                    "; no cookie was found in the X authority file"
                },
                reason.as_str()
            ),
            X11Refusal::RestrictedUnavailable(m) => f.write_str(m),
            X11Refusal::NoDisplay => {
                f.write_str("no local display to forward (DISPLAY is not set)")
            }
            X11Refusal::BadDisplay(m) => write!(f, "invalid display: {m}"),
        }
    }
}

/// Something a UI may want to show. Delivered over a bounded broadcast channel: a subscriber that
/// falls behind loses the oldest events (it should then look at [`X11Status`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum X11Event {
    /// A session sent the `x11-req` request.
    Requested,
    /// The server accepted it.
    Active,
    /// The server refused it. The session continues without forwarding.
    RefusedByServer,
    /// Forwarding could not be started here (no display, restricted mode unavailable, ...).
    Unavailable(X11Refusal),
    /// The number of X connections open now changed. Roughly one per application, so a UI can
    /// say "N windows open" (an application with several windows is one).
    Windows { open: usize },
    /// An X11 channel was refused or closed before use.
    ChannelRefused(X11Refusal),
    /// The sessions that had forwarding have all ended.
    Ended,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct X11Status {
    pub state: X11State,
    pub open_windows: usize,
    pub total_windows: u64,
    pub refused_channels: u64,
    pub last_refusal: Option<X11Refusal>,
    /// Bytes relayed toward the local X server and back.
    pub bytes_to_server: u64,
    pub bytes_from_server: u64,
}

struct Inner {
    trusted: bool,
    timeout: Option<Duration>,
    display_name: Option<String>,
    xauthority: Option<PathBuf>,
    /// The fake cookie as bytes and as the hex text sent in the request. Never leaves this module.
    fake: Zeroizing<Vec<u8>>,
    fake_hex: Zeroizing<String>,
    /// Sessions that requested forwarding (counted from sending the request; undone on refusal).
    armed: AtomicUsize,
    open: AtomicUsize,
    total: AtomicU64,
    refused: AtomicU64,
    up: AtomicU64,
    down: AtomicU64,
    state: Mutex<(X11State, Option<X11Refusal>)>,
    /// When forwarding started; `timeout` counts from here.
    started: Mutex<Option<Instant>>,
    display: Mutex<Option<xauth::Display>>,
    ips: tokio::sync::OnceCell<Vec<IpAddr>>,
    /// The restricted cookie (untrusted mode), made once per connection.
    restricted: tokio::sync::Mutex<Option<Restricted>>,
    events: broadcast::Sender<X11Event>,
    conns: Mutex<JoinSet<()>>,
    watcher: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

/// A restricted authorization. The X server revokes it when the connection that generated it
/// closes (measured with Xvfb: a client that connects after that is told "Invalid
/// MIT-MAGIC-COOKIE-1 key"), so that connection is held open for as long as forwarding lives,
/// and closing it at the end is also what revokes the cookie.
struct Restricted {
    cookie: Zeroizing<Vec<u8>>,
    _generator: Box<dyn LocalIo>,
}

/// X11 forwarding on one connection.
pub(crate) struct X11Forwarder {
    inner: Arc<Inner>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A session that has forwarding on; dropping it (the session ended) takes it back.
pub(crate) struct X11Grant {
    inner: Arc<Inner>,
}

impl Drop for X11Grant {
    fn drop(&mut self) {
        if self.inner.armed.fetch_sub(1, Ordering::SeqCst) == 1 {
            let mut st = lock(&self.inner.state);
            if st.0 == X11State::Active {
                st.0 = X11State::Ended;
                drop(st);
                let _ = self.inner.events.send(X11Event::Ended);
            }
        }
    }
}

struct WindowGuard(Arc<Inner>);

impl WindowGuard {
    fn new(inner: &Arc<Inner>) -> WindowGuard {
        inner.total.fetch_add(1, Ordering::Relaxed);
        let open = inner.open.load(Ordering::SeqCst);
        let _ = inner.events.send(X11Event::Windows { open });
        WindowGuard(inner.clone())
    }
}

impl Drop for WindowGuard {
    fn drop(&mut self) {
        let open = self.0.open.fetch_sub(1, Ordering::SeqCst) - 1;
        let _ = self.0.events.send(X11Event::Windows { open });
    }
}

fn hex(bytes: &[u8]) -> Zeroizing<String> {
    const D: &[u8; 16] = b"0123456789abcdef";
    let mut s = Zeroizing::new(String::with_capacity(bytes.len() * 2));
    for b in bytes {
        s.push(char::from(D[usize::from(b >> 4)]));
        s.push(char::from(D[usize::from(b & 15)]));
    }
    s
}

impl Inner {
    fn set_state(&self, s: X11State) {
        let mut st = lock(&self.state);
        // A lost connection is final.
        if st.0 != X11State::Stopped {
            st.0 = s;
        }
    }

    fn refuse_channel(&self, r: X11Refusal) {
        self.refused.fetch_add(1, Ordering::Relaxed);
        lock(&self.state).1 = Some(r.clone());
        let _ = self.events.send(X11Event::ChannelRefused(r));
    }

    fn expired(&self) -> bool {
        match (self.timeout, *lock(&self.started)) {
            (Some(t), Some(at)) => at.elapsed() >= t,
            _ => false,
        }
    }

    fn display(&self) -> Result<xauth::Display, X11Refusal> {
        if let Some(d) = lock(&self.display).clone() {
            return Ok(d);
        }
        let name = self
            .display_name
            .clone()
            .or_else(platform::default_x11_display)
            .ok_or(X11Refusal::NoDisplay)?;
        let d = xauth::parse_display(&name).map_err(|e| X11Refusal::BadDisplay(e.to_string()))?;
        *lock(&self.display) = Some(d.clone());
        Ok(d)
    }

    async fn target(&self, d: &xauth::Display) -> xauth::Target {
        let kind = match &d.at {
            xauth::Where::Tcp(host) => {
                let ips = self
                    .ips
                    .get_or_try_init(|| async {
                        if let Ok(ip) = host.parse::<IpAddr>() {
                            return Ok(vec![ip]);
                        }
                        // A failed lookup is not remembered: the next channel tries again.
                        match tokio::time::timeout(
                            LOCAL_TIMEOUT,
                            tokio::net::lookup_host((host.as_str(), 0)),
                        )
                        .await
                        {
                            Ok(Ok(it)) => Ok(it.map(|a| a.ip()).collect()),
                            _ => Err(()),
                        }
                    })
                    .await
                    .cloned()
                    .unwrap_or_default();
                xauth::TargetKind::Tcp {
                    host: host.clone(),
                    ips,
                }
            }
            _ => xauth::TargetKind::Local,
        };
        xauth::Target {
            number: d.number,
            hostname: platform::hostname(),
            kind,
        }
    }

    /// The user's real cookie for `d`, read from the authority file now. `Ok(None)`: there is none.
    async fn real_cookie(
        &self,
        d: &xauth::Display,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, X11Refusal> {
        let Some(path) = self
            .xauthority
            .clone()
            .or_else(platform::default_xauthority)
        else {
            return Ok(None);
        };
        let target = self.target(d).await;
        let read =
            tokio::task::spawn_blocking(move || -> std::io::Result<Option<Zeroizing<Vec<u8>>>> {
                use std::io::Read;
                let f = match std::fs::File::open(&path) {
                    Ok(f) => f,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                    Err(e) => return Err(e),
                };
                let mut buf = Zeroizing::new(Vec::new());
                f.take(xauth::MAX_FILE + 1).read_to_end(&mut buf)?;
                if buf.len() as u64 > xauth::MAX_FILE {
                    return Err(std::io::Error::other("the file is larger than 1 MiB"));
                }
                let parsed = xauth::parse_xauthority(&buf);
                if let Some(c) = xauth::find_cookie(&parsed.entries, &target) {
                    return Ok(Some(c));
                }
                match parsed.error {
                    Some(e) => Err(std::io::Error::other(format!("the file is damaged ({e})"))),
                    None => Ok(None),
                }
            })
            .await
            .map_err(|e| X11Refusal::AuthFile(e.to_string()))?;
        read.map_err(|e| X11Refusal::AuthFile(e.to_string()))
    }

    async fn connect_local(&self, d: &xauth::Display) -> std::io::Result<Box<dyn LocalIo>> {
        let fut = async {
            match &d.at {
                xauth::Where::Local => platform::connect_local_x11(d.number).await,
                xauth::Where::Socket(p) => platform::connect_x11_socket(p).await,
                xauth::Where::Tcp(host) => {
                    let port = u16::try_from(6000 + d.number)
                        .map_err(|_| std::io::Error::other("display number out of range"))?;
                    let s = tokio::net::TcpStream::connect((host.as_str(), port)).await?;
                    let _ = s.set_nodelay(true);
                    Ok(Box::new(s) as Box<dyn LocalIo>)
                }
            }
        };
        match tokio::time::timeout(LOCAL_TIMEOUT, fut).await {
            Ok(r) => r,
            Err(_) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "connecting to the X server timed out",
            )),
        }
    }

    /// Make the restricted cookie (once). Errors say plainly why untrusted forwarding cannot be had.
    async fn ensure_restricted(&self, d: &xauth::Display) -> Result<(), SshError> {
        let mut slot = self.restricted.lock().await;
        if slot.is_some() {
            return Ok(());
        }
        let fail = |why: String| {
            SshError::Forward(format!(
                "X11 forwarding: cannot make a restricted (untrusted) authorization: {why}. \
                 Forwarding was not started; use trusted forwarding (ForwardX11Trusted yes, \
                 `ssh -Y`) only if you accept that remote programs get full access to your X server"
            ))
        };
        let real = self.real_cookie(d).await.map_err(|e| fail(e.to_string()))?;
        let mut s = self
            .connect_local(d)
            .await
            .map_err(|e| fail(format!("no local X server: {e}")))?;
        let secs = self
            .timeout
            .map_or(0, |t| u32::try_from(t.as_secs()).unwrap_or(u32::MAX));
        let cookie = tokio::time::timeout(
            LOCAL_TIMEOUT,
            security::generate_untrusted(&mut s, real.as_deref().map(Vec::as_slice), secs),
        )
        .await
        .map_err(|_| fail("the X server did not answer".into()))?
        .map_err(|e| fail(e.to_string()))?;
        *slot = Some(Restricted {
            cookie,
            _generator: s,
        });
        Ok(())
    }

    /// The authorization to put in a channel's setup: the restricted cookie, or the user's own.
    async fn auth_for_channel(
        &self,
        d: &xauth::Display,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, X11Refusal> {
        if self.trusted {
            return self.real_cookie(d).await;
        }
        match self
            .restricted
            .lock()
            .await
            .as_ref()
            .map(|r| r.cookie.clone())
        {
            Some(c) => Ok(Some(c)),
            // Cannot happen: a session only arms after the restricted cookie exists.
            None => Err(X11Refusal::AuthFile("no restricted authorization".into())),
        }
    }
}

impl X11Forwarder {
    pub(crate) fn from_options(
        opts: &ConnectOptions,
    ) -> Result<Option<Arc<X11Forwarder>>, SshError> {
        if !opts.forward_x11 {
            return Ok(None);
        }
        let mut fake = Zeroizing::new(vec![0u8; 16]);
        getrandom::fill(&mut fake).map_err(|e| {
            SshError::Config(format!("X11 forwarding: no random numbers available: {e}"))
        })?;
        let fake_hex = hex(&fake);
        let timeout = match opts.forward_x11_timeout_secs {
            Some(0) => None,
            Some(s) => Some(Duration::from_secs(s)),
            None if opts.forward_x11_trusted => None,
            None => Some(DEFAULT_UNTRUSTED_TIMEOUT),
        };
        let (events, _) = broadcast::channel(EVENT_BACKLOG);
        Ok(Some(Arc::new(X11Forwarder {
            inner: Arc::new(Inner {
                trusted: opts.forward_x11_trusted,
                timeout,
                display_name: opts.x11_display.clone().filter(|d| !d.is_empty()),
                xauthority: opts.x11_xauthority.clone(),
                fake,
                fake_hex,
                armed: AtomicUsize::new(0),
                open: AtomicUsize::new(0),
                total: AtomicU64::new(0),
                refused: AtomicU64::new(0),
                up: AtomicU64::new(0),
                down: AtomicU64::new(0),
                state: Mutex::new((X11State::NotRequested, None)),
                started: Mutex::new(None),
                display: Mutex::new(None),
                ips: tokio::sync::OnceCell::new(),
                restricted: tokio::sync::Mutex::new(None),
                events,
                conns: Mutex::new(JoinSet::new()),
                watcher: Mutex::new(None),
            }),
        })))
    }

    /// Stop everything when the connection is lost.
    pub(crate) fn watch(&self, mut loss: watch::Receiver<Option<SshError>>) {
        let me = Arc::downgrade(&self.inner);
        let h = tokio::spawn(async move {
            loop {
                if loss.borrow().is_some() {
                    if let Some(i) = me.upgrade() {
                        lock(&i.conns).abort_all();
                        lock(&i.state).0 = X11State::Stopped;
                        let _ = i.events.send(X11Event::Ended);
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

    pub(crate) fn shutdown(&self) {
        lock(&self.inner.conns).abort_all();
        if let Some(w) = lock(&self.inner.watcher).take() {
            w.abort();
        }
    }

    pub(crate) fn status(&self) -> X11Status {
        let i = &self.inner;
        let (state, last) = lock(&i.state).clone();
        X11Status {
            state,
            open_windows: i.open.load(Ordering::SeqCst),
            total_windows: i.total.load(Ordering::Relaxed),
            refused_channels: i.refused.load(Ordering::Relaxed),
            last_refusal: last,
            bytes_to_server: i.up.load(Ordering::Relaxed),
            bytes_from_server: i.down.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<X11Event> {
        self.inner.events.subscribe()
    }

    /// Send the `x11-req` on a session channel (before its shell or command). `Ok(None)`: this
    /// session goes on without forwarding (the reason is in the status and events); `Err`: the
    /// session must not start (restricted mode was asked for and cannot be provided).
    pub(crate) async fn begin_session(
        &self,
        channel: &mut Channel<Msg>,
    ) -> Result<Option<X11Grant>, SshError> {
        let i = &self.inner;
        let display = match i.display() {
            Ok(d) => d,
            Err(r) => {
                i.set_state(X11State::Unavailable);
                lock(&i.state).1 = Some(r.clone());
                let _ = i.events.send(X11Event::Unavailable(r));
                return Ok(None);
            }
        };
        if i.expired() {
            i.set_state(X11State::Unavailable);
            lock(&i.state).1 = Some(X11Refusal::Expired);
            let _ = i.events.send(X11Event::Unavailable(X11Refusal::Expired));
            return Ok(None);
        }
        if !i.trusted
            && let Err(e) = i.ensure_restricted(&display).await
        {
            i.set_state(X11State::Unavailable);
            let r = X11Refusal::RestrictedUnavailable(e.to_string());
            lock(&i.state).1 = Some(r.clone());
            let _ = i.events.send(X11Event::Unavailable(r));
            return Err(e);
        }
        lock(&i.started).get_or_insert_with(Instant::now);
        // Armed before the request goes out: a server that opens a channel right after
        // answering must find forwarding on. The grant undoes it on every way out but success.
        let before = lock(&i.state).0;
        let others_active = i.armed.fetch_add(1, Ordering::SeqCst) > 0;
        let grant = X11Grant { inner: i.clone() };
        if !others_active {
            i.set_state(X11State::Requested);
        }
        let _ = i.events.send(X11Event::Requested);
        let sent = async {
            channel
                .request_x11(
                    true,
                    false,
                    "MIT-MAGIC-COOKIE-1",
                    i.fake_hex.as_str(),
                    display.screen,
                )
                .await
                .map_err(SshError::from)?;
            request_reply(channel, "x11").await
        }
        .await;
        match sent {
            Ok(true) => {
                i.set_state(X11State::Active);
                let _ = i.events.send(X11Event::Active);
                Ok(Some(grant))
            }
            Ok(false) => {
                drop(grant);
                // Another session may have it on; only when none does is it "refused".
                if i.armed.load(Ordering::SeqCst) == 0 {
                    i.set_state(X11State::RefusedByServer);
                }
                let _ = i.events.send(X11Event::RefusedByServer);
                Ok(None)
            }
            Err(e) => {
                drop(grant);
                // The session fails as a whole; do not leave the state at "requested".
                if i.armed.load(Ordering::SeqCst) == 0 {
                    i.set_state(before);
                }
                Err(e)
            }
        }
    }

    /// The server opened an X11 channel. `true`: accept it (a task now serves it); `false`: reject.
    pub(crate) fn incoming(&self, channel: Channel<Msg>) -> bool {
        let i = &self.inner;
        if i.armed.load(Ordering::SeqCst) == 0 {
            i.refuse_channel(X11Refusal::NotRequested);
            return false;
        }
        if i.expired() {
            i.refuse_channel(X11Refusal::Expired);
            return false;
        }
        if i.open.fetch_add(1, Ordering::SeqCst) >= MAX_X11_CHANNELS {
            i.open.fetch_sub(1, Ordering::SeqCst);
            i.refuse_channel(X11Refusal::TooManyChannels);
            return false;
        }
        let guard = WindowGuard::new(i);
        let inner = i.clone();
        let mut set = lock(&i.conns);
        while set.try_join_next().is_some() {}
        set.spawn(async move {
            let _g = guard;
            serve(inner, channel).await;
        });
        true
    }
}

impl Drop for X11Forwarder {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Read the client's setup from the channel, with limits and a deadline. Returns the parsed setup
/// and the bytes read (the setup is a prefix of them).
async fn read_setup(pipe: &Pipe) -> Result<(setup::Setup, Zeroizing<Vec<u8>>), X11Refusal> {
    let mut buf = Zeroizing::new(Vec::with_capacity(64));
    let work = async {
        loop {
            match setup::parse(&buf) {
                Ok(Some(s)) => return Ok(s),
                Ok(None) => {}
                Err(e) => return Err(X11Refusal::MalformedSetup(e.to_string())),
            }
            match pipe.next().await {
                Item::Data(b) | Item::Ext(b) => {
                    buf.extend_from_slice(&b);
                    pipe.consumed(b.len());
                    // A setup is complete or hopeless well before this much has arrived.
                    if buf.len() > setup::MAX_SETUP + 64 * 1024 {
                        return Err(X11Refusal::MalformedSetup("too much data".into()));
                    }
                }
                Item::Eof | Item::End => {
                    return Err(X11Refusal::MalformedSetup(
                        "the client closed before finishing its setup".into(),
                    ));
                }
                Item::ExitStatus(_) | Item::ExitSignal(_) => {}
            }
        }
    };
    match tokio::time::timeout(X11_SETUP_TIMEOUT, work).await {
        Ok(Ok(s)) => Ok((s, buf)),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(X11Refusal::SetupTimeout),
    }
}

/// Everything up to and including sending the rewritten setup. Order matters: the cookie is
/// checked before the local X server is contacted, so a wrong cookie costs the server nothing.
async fn open_local(i: &Arc<Inner>, pipe: &Pipe) -> Result<(Box<dyn LocalIo>, bool), X11Refusal> {
    let (parsed, buf) = read_setup(pipe).await?;
    match setup::check(&parsed, &i.fake) {
        setup::Verdict::Accept => {}
        setup::Verdict::WrongProtocol => return Err(X11Refusal::WrongProtocol),
        setup::Verdict::WrongCookie => return Err(X11Refusal::WrongCookie),
    }
    if i.expired() {
        return Err(X11Refusal::Expired);
    }
    let display = i.display()?;
    let real = i.auth_for_channel(&display).await?;
    let mut local = i
        .connect_local(&display)
        .await
        .map_err(|e| X11Refusal::NoLocalServer(e.to_string()))?;
    let had_cookie = real.is_some();
    let out = match &real {
        Some(c) => setup::rewrite(&parsed, setup::COOKIE_PROTOCOL, c),
        None => setup::rewrite(&parsed, b"", b""),
    };
    drop(real);
    local
        .write_all(&out)
        .await
        .map_err(|e| X11Refusal::NoLocalServer(e.to_string()))?;
    drop(out);
    // Anything the client sent after its setup (it normally waits for the reply).
    if buf.len() > parsed.len {
        local
            .write_all(&buf[parsed.len..])
            .await
            .map_err(|e| X11Refusal::NoLocalServer(e.to_string()))?;
        i.up.fetch_add((buf.len() - parsed.len) as u64, Ordering::Relaxed);
    }
    Ok((local, had_cookie))
}

async fn serve(i: Arc<Inner>, channel: Channel<Msg>) {
    let (read, write) = channel.split();
    let write = Arc::new(write);
    let pipe = Pipe::start(read, write.clone());
    match open_local(&i, &pipe).await {
        Ok((local, had_cookie)) => relay(&i, local, had_cookie, &pipe, &write).await,
        Err(r) => i.refuse_channel(r),
    }
    pipe.stop();
    let _ = write.close().await;
}

/// Copy both ways with backpressure. Channel to local: window returns to the server only after
/// the local write completed. Local to channel: the next read waits for server window.
async fn relay(
    i: &Arc<Inner>,
    local: Box<dyn LocalIo>,
    had_cookie: bool,
    pipe: &Pipe,
    write: &Arc<russh::ChannelWriteHalf<Msg>>,
) {
    let (mut rd, mut wr) = tokio::io::split(local);
    let up = async {
        loop {
            match pipe.next().await {
                Item::Data(b) | Item::Ext(b) => {
                    if wr.write_all(&b).await.is_err() {
                        return;
                    }
                    i.up.fetch_add(b.len() as u64, Ordering::Relaxed);
                    pipe.consumed(b.len());
                }
                Item::Eof => {
                    // The client is done sending; the X server sees the end of its input and closes,
                    // which ends the relay from the other side.
                    let _ = wr.shutdown().await;
                }
                Item::End => return,
                Item::ExitStatus(_) | Item::ExitSignal(_) => {}
            }
        }
    };
    let down = async {
        let mut buf = vec![0u8; 32 * 1024];
        let mut first = true;
        loop {
            match rd.read(&mut buf).await {
                Ok(0) | Err(_) => {
                    let _ = write.eof().await;
                    return;
                }
                Ok(n) => {
                    if first {
                        first = false;
                        // Status 0 is "failed", followed by the reason text.
                        if buf[0] == 0 {
                            let n_reason = usize::from(buf.get(1).copied().unwrap_or(0));
                            let text = buf
                                .get(8..8 + n_reason.min(n.saturating_sub(8)))
                                .unwrap_or(&[]);
                            i.refuse_channel(X11Refusal::LocalServerDenied {
                                had_cookie,
                                reason: Untrusted::line(&String::from_utf8_lossy(text), 200),
                            });
                        }
                    }
                    i.down.fetch_add(n as u64, Ordering::Relaxed);
                    if write
                        .data_bytes(Bytes::copy_from_slice(&buf[..n]))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            }
        }
    };
    tokio::pin!(up, down);
    // Either side ending ends the connection: an X connection is not half-closable in practice.
    tokio::select! {
        () = &mut up => {}
        () = &mut down => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_is_lowercase_and_padded() {
        assert_eq!(hex(&[0, 1, 0xab, 0xff]).as_str(), "0001abff");
        assert_eq!(hex(&[]).as_str(), "");
    }

    #[test]
    fn refusals_read_well_and_do_not_leak() {
        let r = X11Refusal::LocalServerDenied {
            had_cookie: false,
            reason: Untrusted::line("Authorization required\x1b[0m", 200),
        };
        let t = r.to_string();
        assert!(t.contains("no cookie was found"));
        assert!(!t.contains('\u{1b}'));
        assert!(
            X11Refusal::NoLocalServer("refused".into())
                .to_string()
                .contains("no local X server")
        );
    }

    #[test]
    fn timeout_defaults_follow_openssh() {
        let mut o = ConnectOptions::new("h", 22, "u");
        o.forward_x11 = true;
        let f = X11Forwarder::from_options(&o).expect("ok").expect("on");
        assert_eq!(f.inner.timeout, Some(Duration::from_secs(1200)));
        o.forward_x11_trusted = true;
        let f = X11Forwarder::from_options(&o).expect("ok").expect("on");
        assert_eq!(f.inner.timeout, None);
        o.forward_x11_timeout_secs = Some(60);
        let f = X11Forwarder::from_options(&o).expect("ok").expect("on");
        assert_eq!(f.inner.timeout, Some(Duration::from_secs(60)));
        o.forward_x11_trusted = false;
        o.forward_x11_timeout_secs = Some(0);
        let f = X11Forwarder::from_options(&o).expect("ok").expect("on");
        assert_eq!(f.inner.timeout, None);
        o.forward_x11 = false;
        assert!(X11Forwarder::from_options(&o).expect("ok").is_none());
    }

    #[test]
    fn each_forwarder_gets_its_own_fake_cookie() {
        let mut o = ConnectOptions::new("h", 22, "u");
        o.forward_x11 = true;
        let a = X11Forwarder::from_options(&o).expect("ok").expect("on");
        let b = X11Forwarder::from_options(&o).expect("ok").expect("on");
        assert_eq!(a.inner.fake.len(), 16);
        assert_eq!(a.inner.fake_hex.len(), 32);
        assert_ne!(*a.inner.fake, *b.inner.fake);
    }
}
