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
//! * All the counters and the state live in one structure under one lock (`Core`), and the state
//!   is *derived* from them (`Core::state`), never assigned by whoever happens to run last. Events
//!   that report a counter are sent while that lock is held, so a subscriber sees them in the
//!   order the changes were made.

pub(crate) mod security;
pub(crate) mod setup;
pub(crate) mod xauth;

use super::error::SshError;
use super::flow::{Item, Pipe};
use super::options::ConnectOptions;
use super::prompter::Untrusted;
use super::shell::{LateReplies, optional_reply_within};
use crate::platform::{self, LocalIo};
use bytes::Bytes;
use russh::Channel;
use russh::client::Msg;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{broadcast, watch};
use tokio::task::JoinSet;
use zeroize::Zeroizing;

/// X11 channels open at once per connection; the next one is refused. Each is also bounded by the
/// channel window (4 MiB), so memory is bounded by this times that.
pub const MAX_X11_CHANNELS: usize = 64;
/// A client must send its whole connection setup within this long of the channel opening. A real
/// client sends it in its first write (measured: well under 100 ms even through a slow link), so
/// this is short: a channel that has not authenticated yet holds one of the
/// [`MAX_X11_CHANNELS`] slots.
pub const X11_SETUP_TIMEOUT: Duration = Duration::from_secs(3);
/// Connecting to the local X server, talking to it for the SECURITY request, reading the
/// authority file.
const LOCAL_TIMEOUT: Duration = Duration::from_secs(5);
/// OpenSSH's default for untrusted forwarding: 20 minutes.
const DEFAULT_UNTRUSTED_TIMEOUT: Duration = Duration::from_secs(20 * 60);
const EVENT_BACKLOG: usize = 64;
/// Refusals are reported one by one at most this often; the rest of a burst is summed up.
const REFUSAL_WINDOW: Duration = Duration::from_secs(1);

/// Where X11 forwarding stands on this connection. Derived from the sessions that have it and
/// the windows that are open; see `Core::state`.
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
    /// It could not be started on this side (no display, bad display name, no restricted
    /// authorization, the X server that made it went away); see `last_refusal`.
    Unavailable,
    /// The sessions that had it have ended and no window is left.
    Ended,
    /// The sessions that had it have ended, but `open_windows` X connections are still open. They
    /// work until their programs close them.
    EndedWindowsOpen,
    /// The connection is gone.
    Stopped,
    /// The user stopped forwarding for this connection ([`X11Forwarder::halt`]): open X
    /// connections were closed and new ones are refused. The shells run on.
    Halted,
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
    /// the text says why and how to opt out. This session goes on without forwarding.
    RestrictedUnavailable(String),
    /// The connection to the local X server that made the restricted authorization was lost (the
    /// X server was probably restarted), so the authorization is gone. New X clients on the
    /// remote side are refused until the next shell or command session makes a new one.
    RestrictedLost(String),
    /// Forwarding was stopped on purpose ([`X11Forwarder::halt`]); the channel was refused.
    Halted,
    /// No display to forward: `$DISPLAY` is not set and none was configured.
    NoDisplay,
    /// The display name is not valid.
    BadDisplay(String),
    /// The display names a TCP host that is not this machine. The X connection setup carries the
    /// cookie in plaintext, so this is refused unless `ConnectOptions::allow_remote_display`.
    RemoteDisplay(String),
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
            X11Refusal::RestrictedLost(m) => f.write_str(m),
            X11Refusal::Halted => f.write_str("X11 forwarding was stopped for this session"),
            X11Refusal::NoDisplay => {
                f.write_str("no local display to forward (DISPLAY is not set)")
            }
            X11Refusal::BadDisplay(m) => write!(f, "invalid display: {m}"),
            X11Refusal::RemoteDisplay(h) => write!(
                f,
                "the display is on another machine ({h}); the X cookie would cross the network \
                 in plaintext, so forwarding to it is off unless the display is allowed to be remote"
            ),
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
    /// Forwarding could not be started here, or stopped working (no display, restricted mode
    /// unavailable, the restricted authorization lost, ...). The session continues without it.
    Unavailable(X11Refusal),
    /// The number of X connections open now changed. Roughly one per application, so a UI can
    /// say "N windows open" (an application with several windows is one). The value is read in
    /// the same step as the change and events are sent in that order, so it never goes backwards
    /// relative to the real count.
    Windows { open: usize },
    /// An X11 channel was refused or closed before use. At most one of these per second is sent
    /// as it happens; further refusals in the same second are summed up in `ChannelsRefused`.
    ChannelRefused(X11Refusal),
    /// `count` more channels were refused in the second after the last `ChannelRefused` (a burst);
    /// `first` and `last` are the reasons of the first and the last of them.
    ChannelsRefused {
        count: u64,
        first: X11Refusal,
        last: X11Refusal,
    },
    /// The sessions that had forwarding have all ended (sent once each time the last one ends).
    /// Windows may still be open; see [`X11State::EndedWindowsOpen`].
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

/// A burst of refusals being summed up (see [`REFUSAL_WINDOW`]).
#[derive(Default)]
struct Burst {
    /// When the current window of one second began; `None` when no window is running.
    start: Option<Instant>,
    suppressed: u64,
    first: Option<X11Refusal>,
    last: Option<X11Refusal>,
    flusher: bool,
}

/// Everything that decides the state, under one lock.
struct Core {
    /// What the state is when no session is armed: `NotRequested`, `RefusedByServer`,
    /// `Unavailable` or `Ended`.
    base: X11State,
    stopped: bool,
    /// The user stopped forwarding: every later channel is refused, no later session requests it.
    halted: bool,
    /// A session has started (or tried to start) forwarding: the mode can no longer change.
    begun: bool,
    /// The restricted authorization is gone (its X connection died).
    degraded: bool,
    last: Option<X11Refusal>,
    /// Sessions that have forwarding on: counted from sending the request, undone on refusal.
    armed: usize,
    /// Of those, the ones the server accepted.
    confirmed: usize,
    /// A confirmed session has existed since the state was last "ended".
    ended_pending: bool,
    open: usize,
    total: u64,
    /// When the server accepted the first request; `ForwardX11Timeout` counts from here.
    started: Option<Instant>,
    burst: Burst,
}

impl Core {
    fn state(&self) -> X11State {
        if self.stopped {
            X11State::Stopped
        } else if self.halted {
            X11State::Halted
        } else if self.degraded {
            X11State::Unavailable
        } else if self.confirmed > 0 {
            X11State::Active
        } else if self.armed > 0 {
            X11State::Requested
        } else if self.base == X11State::Ended && self.open > 0 {
            X11State::EndedWindowsOpen
        } else {
            self.base
        }
    }
}

struct Inner {
    /// Settable until the first session begins ([`X11Forwarder::set_trusted`]).
    trusted: AtomicBool,
    /// `ForwardX11Timeout` as configured (`Some(0)` = never); `None` = the mode's default.
    configured_timeout: Option<u64>,
    timeout: Mutex<Option<Duration>>,
    /// Set by `halt`; every serving task watches it.
    halt: watch::Sender<bool>,
    display_name: Option<String>,
    xauthority: Option<PathBuf>,
    allow_remote: bool,
    /// The fake cookie as bytes and as the hex text sent in the request. Never leaves this module.
    fake: Zeroizing<Vec<u8>>,
    fake_hex: Zeroizing<String>,
    refused: AtomicU64,
    up: AtomicU64,
    down: AtomicU64,
    core: Mutex<Core>,
    display: Mutex<Option<xauth::Display>>,
    /// The addresses of a TCP display's host, resolved once: the cookie is chosen for them and
    /// the connection goes to them, so a name that changes its answer cannot split the two.
    ips: tokio::sync::OnceCell<Vec<IpAddr>>,
    /// Makes one restricted authorization at a time. Held across I/O, every part of which has a
    /// timeout; `restricted` itself is only ever locked for an instant.
    generating: tokio::sync::Mutex<()>,
    /// The restricted cookie (untrusted mode), made once per connection to the X server.
    restricted: Mutex<Option<Restricted>>,
    next_generation: AtomicU64,
    events: broadcast::Sender<X11Event>,
    conns: Mutex<JoinSet<()>>,
    watcher: Mutex<Option<tokio::task::JoinHandle<()>>>,
    me: Weak<Inner>,
}

/// A restricted authorization. The X server revokes it when its time runs out unused or when
/// every connection that holds it is gone (measured with Xvfb: it stays valid for as long as a
/// client that connected with it, or the generating connection, is connected). The generating
/// connection is held open for as long as forwarding lives, and a task watches its read side:
/// end of file means the X server went away, and the authorization with it.
struct Restricted {
    generation: u64,
    cookie: Zeroizing<Vec<u8>>,
    _generator: tokio::io::WriteHalf<Box<dyn LocalIo>>,
    monitor: tokio::task::JoinHandle<()>,
}

impl Drop for Restricted {
    fn drop(&mut self) {
        self.monitor.abort();
    }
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
    confirmed: bool,
    released: bool,
}

impl Drop for X11Grant {
    fn drop(&mut self) {
        if !self.released {
            let mut c = lock(&self.inner.core);
            self.inner.release(&mut c, self.confirmed);
        }
    }
}

/// One X connection that counts as open; dropping it takes it back.
struct WindowGuard(Arc<Inner>);

impl Drop for WindowGuard {
    fn drop(&mut self) {
        let mut c = lock(&self.0.core);
        c.open = c.open.saturating_sub(1);
        let open = c.open;
        self.0.emit(X11Event::Windows { open });
    }
}

/// The local display forwarding would use when the options name none: `$DISPLAY` (Windows:
/// `localhost:0` when unset). `None`: there is nothing to forward to (no `DISPLAY`, for instance a
/// Wayland session without Xwayland). Whether an X server answers there is not checked.
pub fn local_display() -> Option<String> {
    platform::default_x11_display()
}

fn timeout_for(configured: Option<u64>, trusted: bool) -> Option<Duration> {
    match configured {
        Some(0) => None,
        Some(s) => Some(Duration::from_secs(s)),
        None if trusted => None,
        None => Some(DEFAULT_UNTRUSTED_TIMEOUT),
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
    /// Count one more session as forwarding (the request is about to go out). `None`: the user
    /// stopped forwarding while the checks before this ran (they await: the display, the local
    /// X server, the restricted authorization), so this session goes on without it. The halt
    /// flag is read under the same lock that counts, so a stop either comes first (nothing is
    /// armed) or finds the session armed and closes what it opens. An authorization that the
    /// checks made after the stop is dropped here: it would otherwise be held open for nothing.
    fn arm(self: &Arc<Self>) -> Option<X11Grant> {
        let mut c = lock(&self.core);
        if c.halted || c.stopped {
            drop(c);
            *lock(&self.restricted) = None;
            return None;
        }
        c.armed += 1;
        self.emit(X11Event::Requested);
        Some(X11Grant {
            inner: self.clone(),
            confirmed: false,
            released: false,
        })
    }

    fn emit(&self, e: X11Event) {
        let _ = self.events.send(e);
    }

    fn expired_in(&self, c: &Core) -> bool {
        match (*lock(&self.timeout), c.started) {
            (Some(t), Some(at)) => at.elapsed() >= t,
            _ => false,
        }
    }

    fn expired(&self) -> bool {
        self.expired_in(&lock(&self.core))
    }

    /// A session has gone (`confirmed`: it had been accepted by the server). When the last one
    /// goes and any had been accepted, the state becomes "ended" and that is reported, once.
    fn release(&self, c: &mut Core, confirmed: bool) {
        c.armed = c.armed.saturating_sub(1);
        if confirmed {
            c.confirmed = c.confirmed.saturating_sub(1);
        }
        if c.armed == 0 && c.ended_pending {
            c.ended_pending = false;
            if !c.stopped {
                c.base = X11State::Ended;
                self.emit(X11Event::Ended);
            }
        }
    }

    /// Forwarding cannot be had for this session (it goes on without).
    fn unavailable(&self, r: X11Refusal) {
        let mut c = lock(&self.core);
        if !c.stopped {
            c.base = X11State::Unavailable;
        }
        c.last = Some(r.clone());
        self.emit(X11Event::Unavailable(r));
    }

    /// Count and report a refused channel, with the lock held. Reports at most one refusal per
    /// [`REFUSAL_WINDOW`] on its own; the rest of a burst is summed up when the window ends.
    fn refuse_locked(&self, c: &mut Core, r: X11Refusal) {
        self.refused.fetch_add(1, Ordering::Relaxed);
        c.last = Some(r.clone());
        let now = Instant::now();
        let in_window = c
            .burst
            .start
            .is_some_and(|s| now.duration_since(s) < REFUSAL_WINDOW);
        let can_flush = tokio::runtime::Handle::try_current().is_ok();
        if !in_window || !can_flush {
            c.burst.start = Some(now);
            self.emit(X11Event::ChannelRefused(r));
            return;
        }
        c.burst.suppressed += 1;
        c.burst.first.get_or_insert_with(|| r.clone());
        c.burst.last = Some(r);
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

    fn flush_burst(&self) {
        let mut c = lock(&self.core);
        let b = std::mem::take(&mut c.burst);
        if let (Some(first), Some(last)) = (b.first, b.last)
            && b.suppressed > 0
        {
            self.emit(X11Event::ChannelsRefused {
                count: b.suppressed,
                first,
                last,
            });
        }
    }

    /// A channel that was accepted (and counted as a window) turned out not to be one: it is
    /// refused, and no longer counted in `total_windows`.
    fn reject_accepted(&self, r: X11Refusal) {
        let mut c = lock(&self.core);
        c.total = c.total.saturating_sub(1);
        self.refuse_locked(&mut c, r);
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

    /// The addresses of a TCP display's host, resolved once. `localhost` is always 127.0.0.1
    /// (never asked of the resolver).
    async fn tcp_ips(&self, host: &str) -> Result<Vec<IpAddr>, X11Refusal> {
        self.ips
            .get_or_try_init(|| async {
                if let Ok(ip) = host.parse::<IpAddr>() {
                    return Ok(vec![ip]);
                }
                if host.eq_ignore_ascii_case("localhost") {
                    return Ok(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
                }
                // A failed lookup is not remembered: the next channel tries again.
                match tokio::time::timeout(LOCAL_TIMEOUT, tokio::net::lookup_host((host, 0))).await
                {
                    Ok(Ok(it)) => {
                        let v: Vec<IpAddr> = it.map(|a| a.ip()).collect();
                        if v.is_empty() {
                            Err(X11Refusal::NoLocalServer(format!("{host} has no address")))
                        } else {
                            Ok(v)
                        }
                    }
                    Ok(Err(e)) => Err(X11Refusal::NoLocalServer(format!(
                        "cannot resolve {host}: {e}"
                    ))),
                    Err(_) => Err(X11Refusal::NoLocalServer(format!(
                        "resolving {host} timed out"
                    ))),
                }
            })
            .await
            .cloned()
    }

    /// Refuse a display on another machine (unless allowed), judged on the addresses that will
    /// be connected to.
    async fn check_display(&self, d: &xauth::Display) -> Result<(), X11Refusal> {
        if let xauth::Where::Tcp(host) = &d.at {
            let ips = self.tcp_ips(host).await?;
            if !self.allow_remote && ips.iter().any(|ip| !ip.is_loopback()) {
                return Err(X11Refusal::RemoteDisplay(host.clone()));
            }
        }
        Ok(())
    }

    async fn target(&self, d: &xauth::Display) -> Result<xauth::Target, X11Refusal> {
        let kind = match &d.at {
            xauth::Where::Tcp(host) => {
                self.check_display(d).await?;
                xauth::TargetKind::Tcp {
                    host: host.clone(),
                    ips: self.tcp_ips(host).await?,
                }
            }
            _ => xauth::TargetKind::Local,
        };
        Ok(xauth::Target {
            number: d.number,
            hostname: platform::hostname(),
            kind,
        })
    }

    /// The user's real cookie for `d`, read from the authority file now. `Ok(None)`: there is none.
    /// The read is bounded in size (a regular file of at most 1 MiB) and in time; nothing is
    /// locked meanwhile.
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
        let target = self.target(d).await?;
        let read =
            tokio::task::spawn_blocking(move || -> std::io::Result<Option<Zeroizing<Vec<u8>>>> {
                let Some(buf) = platform::read_small_file(&path, xauth::MAX_FILE)? else {
                    return Ok(None);
                };
                let parsed = xauth::parse_xauthority(&buf);
                if let Some(c) = xauth::find_cookie(&parsed.entries, &target) {
                    return Ok(Some(c));
                }
                match parsed.error {
                    Some(e) => Err(std::io::Error::other(format!("the file is damaged ({e})"))),
                    None => Ok(None),
                }
            });
        let read = tokio::time::timeout(LOCAL_TIMEOUT, read)
            .await
            .map_err(|_| X11Refusal::AuthFile("reading it timed out".into()))?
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
                    // The addresses the cookie was chosen for, not a second lookup of the name.
                    let ips = self
                        .tcp_ips(host)
                        .await
                        .map_err(|e| std::io::Error::other(e.to_string()))?;
                    let mut last = std::io::Error::other("no address");
                    for ip in ips {
                        // Windows: a loopback X server must belong to this user.
                        match platform::connect_x11_tcp(ip, port).await {
                            Ok(s) => return Ok(Box::new(s) as Box<dyn LocalIo>),
                            Err(e) => last = e,
                        }
                    }
                    Err(last)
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

    /// Make the restricted cookie, unless a valid one exists. Errors say plainly why untrusted
    /// forwarding cannot be had; none of them leads to trusted forwarding.
    async fn ensure_restricted(&self, d: &xauth::Display) -> Result<(), X11Refusal> {
        let _one_at_a_time = self.generating.lock().await;
        if lock(&self.restricted).is_some() {
            return Ok(());
        }
        let fail = |why: String| {
            X11Refusal::RestrictedUnavailable(format!(
                "cannot make a restricted (untrusted) authorization: {why}. \
                 Forwarding was not started for this session; use trusted forwarding \
                 (ForwardX11Trusted yes, `ssh -Y`) only if you accept that remote programs get \
                 full access to your X server"
            ))
        };
        let real = self.real_cookie(d).await?;
        let mut s = self
            .connect_local(d)
            .await
            .map_err(|e| X11Refusal::NoLocalServer(e.to_string()))?;
        let secs =
            (*lock(&self.timeout)).map_or(0, |t| u32::try_from(t.as_secs()).unwrap_or(u32::MAX));
        let cookie = tokio::time::timeout(
            LOCAL_TIMEOUT,
            security::generate_untrusted(&mut s, real.as_deref().map(Vec::as_slice), secs),
        )
        .await
        .map_err(|_| fail("the X server did not answer".into()))?
        .map_err(|e| fail(e.to_string()))?;
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        let (mut rd, wr) = tokio::io::split(s);
        let me = self.me.clone();
        // Check `stopped`/`halted`, clear `degraded`, and install `Restricted` + spawn `monitor`
        // atomically (lock order `core -> restricted`, matching `watch`/`shutdown`/`halt`).
        // Holding `restricted` across `tokio::spawn(monitor)` guarantees `generator_lost` sees
        // `Some(generation)` even if the X server closes the connection immediately.
        let mut c = lock(&self.core);
        if c.halted || c.stopped {
            return Err(X11Refusal::Halted);
        }
        c.degraded = false;
        let mut slot = lock(&self.restricted);
        // The generating connection sends nothing after the reply; its end means the X server
        // closed it (restart, or it dropped us), and the authorization is gone with it.
        let monitor = tokio::spawn(async move {
            let mut buf = [0u8; 512];
            loop {
                match rd.read(&mut buf).await {
                    Ok(n) if n > 0 => {}
                    _ => break,
                }
            }
            if let Some(i) = me.upgrade() {
                i.generator_lost(generation);
            }
        });
        *slot = Some(Restricted {
            generation,
            cookie,
            _generator: wr,
            monitor,
        });
        Ok(())
    }

    /// The connection that made restricted authorization `generation` ended.
    fn generator_lost(&self, generation: u64) {
        // Lock order `core -> restricted` matches `ensure_restricted`, `watch`, and `shutdown`.
        let mut c = lock(&self.core);
        if c.stopped || c.halted {
            return;
        }
        let mut slot = lock(&self.restricted);
        if slot.as_ref().map(|r| r.generation) != Some(generation) {
            return;
        }
        *slot = None;
        let r = X11Refusal::RestrictedLost(
            "the connection to the X server that made the restricted authorization was lost \
             (was it restarted?); X clients are refused until the next shell makes a new one"
                .into(),
        );
        c.degraded = true;
        c.last = Some(r.clone());
        self.emit(X11Event::Unavailable(r));
    }

    /// Record server acceptance of `x11-req`, unless forwarding was halted or stopped while waiting.
    fn confirm_session(&self, grant: &mut X11Grant) -> bool {
        let mut c = lock(&self.core);
        if c.halted || c.stopped {
            grant.released = true;
            self.release(&mut c, false);
            return false;
        }
        c.confirmed += 1;
        grant.confirmed = true;
        c.ended_pending = true;
        // The clock starts now, when the server accepted, not when we began asking.
        c.started.get_or_insert_with(Instant::now);
        self.emit(X11Event::Active);
        true
    }

    /// The authorization to put in a channel's setup: the restricted cookie, or the user's own.
    async fn auth_for_channel(
        &self,
        d: &xauth::Display,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, X11Refusal> {
        if self.trusted.load(Ordering::SeqCst) {
            return self.real_cookie(d).await;
        }
        match lock(&self.restricted).as_ref().map(|r| r.cookie.clone()) {
            Some(c) => Ok(Some(c)),
            None => Err(X11Refusal::RestrictedLost(
                "there is no valid restricted authorization (the X server that made it went away)"
                    .into(),
            )),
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
        let timeout = timeout_for(opts.forward_x11_timeout_secs, opts.forward_x11_trusted);
        let (events, _) = broadcast::channel(EVENT_BACKLOG);
        let inner = Arc::new_cyclic(|me| Inner {
            trusted: AtomicBool::new(opts.forward_x11_trusted),
            configured_timeout: opts.forward_x11_timeout_secs,
            timeout: Mutex::new(timeout),
            halt: watch::channel(false).0,
            display_name: opts.x11_display.clone().filter(|d| !d.is_empty()),
            xauthority: opts.x11_xauthority.clone(),
            allow_remote: opts.allow_remote_display,
            fake,
            fake_hex,
            refused: AtomicU64::new(0),
            up: AtomicU64::new(0),
            down: AtomicU64::new(0),
            core: Mutex::new(Core {
                base: X11State::NotRequested,
                stopped: false,
                halted: false,
                begun: false,
                degraded: false,
                last: None,
                armed: 0,
                confirmed: 0,
                ended_pending: false,
                open: 0,
                total: 0,
                started: None,
                burst: Burst::default(),
            }),
            display: Mutex::new(None),
            ips: tokio::sync::OnceCell::new(),
            generating: tokio::sync::Mutex::new(()),
            restricted: Mutex::new(None),
            next_generation: AtomicU64::new(0),
            events,
            conns: Mutex::new(JoinSet::new()),
            watcher: Mutex::new(None),
            me: me.clone(),
        });
        Ok(Some(Arc::new(X11Forwarder { inner })))
    }

    /// Stop everything when the connection is lost.
    pub(crate) fn watch(&self, mut loss: watch::Receiver<Option<SshError>>) {
        let me = Arc::downgrade(&self.inner);
        let h = tokio::spawn(async move {
            loop {
                if loss.borrow().is_some() {
                    if let Some(i) = me.upgrade() {
                        // Lock order `conns -> core -> restricted` matches `incoming()` and
                        // `ensure_restricted()` so no task can spawn after `abort_all()` and no
                        // `Restricted` socket can be installed after `stopped = true`.
                        let mut conns = lock(&i.conns);
                        let mut c = lock(&i.core);
                        let was_stopped = c.stopped;
                        c.stopped = true;
                        c.ended_pending = false;
                        conns.abort_all();
                        if !was_stopped && !c.halted {
                            i.emit(X11Event::Ended);
                        }
                        *lock(&i.restricted) = None;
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
        if let Some(w) = lock(&self.inner.watcher).take() {
            w.abort();
        }
        let mut conns = lock(&self.inner.conns);
        let mut c = lock(&self.inner.core);
        let emit_ended = !c.stopped && !c.halted && c.ended_pending;
        c.stopped = true;
        c.ended_pending = false;
        conns.abort_all();
        if emit_ended {
            self.inner.emit(X11Event::Ended);
        }
        *lock(&self.inner.restricted) = None;
    }

    /// Stop forwarding on this connection: open X connections are closed, later ones refused, and
    /// no later session requests forwarding. Shells are not touched. Cannot be undone.
    pub(crate) fn halt(&self) {
        let i = &self.inner;
        {
            let mut c = lock(&i.core);
            c.halted = true;
            c.degraded = false;
        }
        // Dropping the restricted authorization closes its generating connection.
        *lock(&i.restricted) = None;
        // Every serving task closes its channel; ones spawned later see the flag at once.
        i.halt.send_replace(true);
        i.emit(X11Event::Ended);
    }

    /// Choose trusted or restricted forwarding. Allowed only before any session has begun
    /// forwarding; `false` when it is too late (nothing changed).
    pub(crate) fn set_trusted(&self, trusted: bool) -> bool {
        let i = &self.inner;
        let c = lock(&i.core);
        if c.begun {
            return false;
        }
        i.trusted.store(trusted, Ordering::SeqCst);
        *lock(&i.timeout) = timeout_for(i.configured_timeout, trusted);
        drop(c);
        true
    }

    pub(crate) fn status(&self) -> X11Status {
        let i = &self.inner;
        let c = lock(&i.core);
        X11Status {
            state: c.state(),
            open_windows: c.open,
            total_windows: c.total,
            refused_channels: i.refused.load(Ordering::Relaxed),
            last_refusal: c.last.clone(),
            bytes_to_server: i.up.load(Ordering::Relaxed),
            bytes_from_server: i.down.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<X11Event> {
        self.inner.events.subscribe()
    }

    /// Send the `x11-req` on a session channel (before its shell or command). `Ok(None)`: this
    /// session goes on without forwarding (the reason is in the status and events: no display,
    /// restricted mode not available, a local X server problem, the server's refusal); `Err`:
    /// the request could not be exchanged at all (the session channel is broken). Restricted mode
    /// that cannot be set up never falls back to trusted behaviour.
    pub(crate) async fn begin_session(
        &self,
        channel: &mut Channel<Msg>,
        late: &mut LateReplies,
    ) -> Result<Option<X11Grant>, SshError> {
        let i = &self.inner;
        {
            let mut c = lock(&i.core);
            if c.halted || c.stopped {
                // Stopped on purpose: this session goes on without forwarding.
                return Ok(None);
            }
            c.begun = true;
        }
        let display = match i.display() {
            Ok(d) => d,
            Err(r) => {
                i.unavailable(r);
                return Ok(None);
            }
        };
        if let Err(r) = i.check_display(&display).await {
            i.unavailable(r);
            return Ok(None);
        }
        if i.expired() {
            i.unavailable(X11Refusal::Expired);
            return Ok(None);
        }
        if !i.trusted.load(Ordering::SeqCst)
            && let Err(r) = i.ensure_restricted(&display).await
        {
            i.unavailable(r);
            return Ok(None);
        }
        // Armed before the request goes out: a server that opens a channel right after
        // answering must find forwarding on. The grant undoes it on every way out but success.
        let Some(mut grant) = i.arm() else {
            return Ok(None);
        };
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
            // No answer in time counts as a refusal: the shell goes on without X11.
            optional_reply_within(channel, "x11", late)
                .await
                .map(|r| r.unwrap_or(false))
        }
        .await;
        match sent {
            Ok(true) => {
                if i.confirm_session(&mut grant) {
                    Ok(Some(grant))
                } else {
                    Ok(None)
                }
            }
            Ok(false) => {
                {
                    let mut c = lock(&i.core);
                    grant.released = true;
                    i.release(&mut c, false);
                    // Another session may have it on; only when none does is it "refused".
                    if c.armed == 0 && c.base != X11State::Ended && !c.stopped {
                        c.base = X11State::RefusedByServer;
                    }
                    i.emit(X11Event::RefusedByServer);
                }
                Ok(None)
            }
            // The grant's drop undoes the arming; the session fails as a whole.
            Err(e) => Err(e),
        }
    }

    /// The server opened an X11 channel. `true`: accept it (a task now serves it); `false`: reject.
    pub(crate) fn incoming(&self, channel: Channel<Msg>) -> bool {
        let i = &self.inner;
        // The task set is locked before the state is judged and stays locked until the channel
        // is in it. `halt` sets the flag first; every serving task watches the halt signal and
        // closes its channel, and a task spawned after the signal sees it at once. A channel
        // that arrives after the flag is refused here; one that arrived before it is already
        // serving and gets the signal. None is left open either way.
        let mut set = lock(&i.conns);
        {
            let mut c = lock(&i.core);
            let refusal = if c.halted || c.stopped {
                Some(X11Refusal::Halted)
            } else if c.armed == 0 {
                Some(X11Refusal::NotRequested)
            } else if i.expired_in(&c) {
                Some(X11Refusal::Expired)
            } else if c.open >= MAX_X11_CHANNELS {
                Some(X11Refusal::TooManyChannels)
            } else {
                None
            };
            if let Some(r) = refusal {
                i.refuse_locked(&mut c, r);
                return false;
            }
            c.open += 1;
            c.total += 1;
            let open = c.open;
            i.emit(X11Event::Windows { open });
        }
        let guard = WindowGuard(i.clone());
        let inner = i.clone();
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
    i.check_display(&display).await?;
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
    let mut halted = i.halt.subscribe();
    let work = async {
        match open_local(&i, &pipe).await {
            Ok((local, had_cookie)) => relay(&i, local, had_cookie, &pipe, &write).await,
            Err(r) => i.reject_accepted(r),
        }
    };
    // A stop ends the work wherever it is (dropping it closes the local side) and the channel is
    // closed properly, so the remote program sees its connection end.
    tokio::select! {
        () = work => {}
        _ = halted.wait_for(|h| *h) => {}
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
                            i.reject_accepted(X11Refusal::LocalServerDenied {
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
        assert_eq!(*lock(&f.inner.timeout), Some(Duration::from_secs(1200)));
        // Changing the mode before any session begins changes the default timeout with it.
        assert!(f.set_trusted(true));
        assert_eq!(*lock(&f.inner.timeout), None);
        assert!(f.set_trusted(false));
        assert_eq!(*lock(&f.inner.timeout), Some(Duration::from_secs(1200)));
        o.forward_x11_trusted = true;
        let f = X11Forwarder::from_options(&o).expect("ok").expect("on");
        assert_eq!(*lock(&f.inner.timeout), None);
        o.forward_x11_timeout_secs = Some(60);
        let f = X11Forwarder::from_options(&o).expect("ok").expect("on");
        assert_eq!(*lock(&f.inner.timeout), Some(Duration::from_secs(60)));
        o.forward_x11_trusted = false;
        o.forward_x11_timeout_secs = Some(0);
        let f = X11Forwarder::from_options(&o).expect("ok").expect("on");
        assert_eq!(*lock(&f.inner.timeout), None);
        o.forward_x11 = false;
        assert!(X11Forwarder::from_options(&o).expect("ok").is_none());
    }

    #[tokio::test]
    async fn a_stop_during_the_checks_is_not_overtaken_by_arming() {
        let f = forwarder();
        let i = &f.inner;
        // Not stopped: a session is armed, as before.
        let grant = i.arm().expect("armed");
        assert_eq!(lock(&i.core).armed, 1);
        drop(grant);
        assert_eq!(lock(&i.core).armed, 0);
        // Stopped while the checks ran, and the checks then made an authorization: arming
        // refuses, drops it, and nothing is counted.
        f.halt();
        let (a, _b) = tokio::io::duplex(64);
        let (_rd, wr) = tokio::io::split(Box::new(a) as Box<dyn LocalIo>);
        *lock(&i.restricted) = Some(Restricted {
            generation: 1,
            cookie: Zeroizing::new(vec![1; 16]),
            _generator: wr,
            monitor: tokio::spawn(async {}),
        });
        assert!(i.arm().is_none());
        assert!(
            lock(&i.restricted).is_none(),
            "the authorization was dropped"
        );
        assert_eq!(lock(&i.core).armed, 0);
        assert_eq!(f.status().state, X11State::Halted);
    }

    fn forwarder() -> Arc<X11Forwarder> {
        let mut o = ConnectOptions::new("h", 22, "u");
        o.forward_x11 = true;
        X11Forwarder::from_options(&o).expect("ok").expect("on")
    }

    /// A session that the server accepted, without a network.
    fn confirmed_session(f: &X11Forwarder) -> X11Grant {
        let i = &f.inner;
        let mut c = lock(&i.core);
        c.armed += 1;
        c.confirmed += 1;
        c.ended_pending = true;
        X11Grant {
            inner: i.clone(),
            confirmed: true,
            released: false,
        }
    }

    #[test]
    fn the_state_comes_from_the_sessions_and_failures_do_not_overwrite_it() {
        let f = forwarder();
        let i = &f.inner;
        let mut rx = f.subscribe();
        assert_eq!(f.status().state, X11State::NotRequested);
        let g = confirmed_session(&f);
        assert_eq!(f.status().state, X11State::Active);
        // A later session that could not get forwarding (expired, no restricted authorization,
        // a local X server problem) says so but does not take Active away from the first.
        for r in [
            X11Refusal::Expired,
            X11Refusal::RestrictedUnavailable("x".into()),
            X11Refusal::NoLocalServer("x".into()),
        ] {
            i.unavailable(r.clone());
            let st = f.status();
            assert_eq!(st.state, X11State::Active, "{r:?}");
            assert_eq!(st.last_refusal, Some(r));
        }
        // A window is open when the session ends: "ended, windows open", then "ended".
        lock(&i.core).open = 1;
        drop(g);
        assert_eq!(f.status().state, X11State::EndedWindowsOpen);
        lock(&i.core).open = 0;
        assert_eq!(f.status().state, X11State::Ended);
        // `Ended` was sent once, however the last session's end followed the failures.
        let mut ended = 0;
        while let Ok(e) = rx.try_recv() {
            if e == X11Event::Ended {
                ended += 1;
            }
        }
        assert_eq!(ended, 1);
    }

    #[test]
    fn ended_follows_the_last_armed_session_even_when_it_was_not_the_confirmed_one() {
        // The accepted session ends while another is still waiting for the server; the waiting
        // one is then refused. The state must still end up "ended", with the event.
        let f = forwarder();
        let i = &f.inner;
        let mut rx = f.subscribe();
        let a = confirmed_session(&f);
        let b = {
            lock(&i.core).armed += 1;
            X11Grant {
                inner: i.clone(),
                confirmed: false,
                released: false,
            }
        };
        drop(a);
        assert_eq!(f.status().state, X11State::Requested);
        drop(b);
        assert_eq!(f.status().state, X11State::Ended);
        assert_eq!(rx.try_recv(), Ok(X11Event::Ended));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_lost_connection_is_final() {
        let f = forwarder();
        let g = confirmed_session(&f);
        lock(&f.inner.core).stopped = true;
        drop(g);
        assert_eq!(f.status().state, X11State::Stopped);
        f.inner.unavailable(X11Refusal::NoDisplay);
        assert_eq!(f.status().state, X11State::Stopped);
    }

    #[tokio::test]
    async fn localhost_is_127_0_0_1_and_is_resolved_once() {
        let f = forwarder();
        let a = f.inner.tcp_ips("LocalHost").await.expect("ips");
        assert_eq!(a, vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
        // The answer is kept: a different name asked later gets the same addresses, so the
        // cookie and the connection cannot be given different ones.
        let b = f.inner.tcp_ips("192.0.2.9").await.expect("ips");
        assert_eq!(a, b);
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

    #[test]
    fn shutdown_emits_ended_once_when_confirmed_session_is_active() {
        let f = forwarder();
        let mut rx = f.subscribe();
        let g = confirmed_session(&f);
        // Polite disconnect calls shutdown() while the session grant is still alive.
        f.shutdown();
        f.shutdown();
        drop(g);
        let mut ended = 0;
        while let Ok(e) = rx.try_recv() {
            if e == X11Event::Ended {
                ended += 1;
            }
        }
        assert_eq!(ended, 1, "shutdown must emit X11Event::Ended exactly once");
        assert_eq!(f.status().state, X11State::Stopped);

        // When the session already ended forwarding cleanly, shutdown must not emit a duplicate.
        let f2 = forwarder();
        let mut rx2 = f2.subscribe();
        let g2 = confirmed_session(&f2);
        drop(g2);
        f2.shutdown();
        let mut ended2 = 0;
        while let Ok(e) = rx2.try_recv() {
            if e == X11Event::Ended {
                ended2 += 1;
            }
        }
        assert_eq!(ended2, 1, "shutdown after clean end must not double-emit");
    }

    #[tokio::test]
    async fn stale_generator_lost_does_not_poison_new_generation_or_emit_when_halted() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let f = forwarder();
            let i = &f.inner;
            let mut rx = f.subscribe();
            let (a, _b) = tokio::io::duplex(64);
            let (_rd, wr) = tokio::io::split(Box::new(a) as Box<dyn LocalIo>);
            *lock(&i.restricted) = Some(Restricted {
                generation: 2,
                cookie: Zeroizing::new(vec![2; 16]),
                _generator: wr,
                monitor: tokio::spawn(async {}),
            });

            // Stale generation 1 must be ignored without clearing generation 2 or setting degraded.
            i.generator_lost(1);
            assert!(lock(&i.restricted).is_some());
            assert!(!lock(&i.core).degraded);
            assert!(rx.try_recv().is_err());

            // Matching generation 2 transitions to degraded and emits Unavailable.
            i.generator_lost(2);
            assert!(lock(&i.restricted).is_none());
            assert!(lock(&i.core).degraded);
            assert!(matches!(rx.try_recv(), Ok(X11Event::Unavailable(_))));

            // Halted forwarder ignores generator_lost even if a slot existed.
            f.halt();
            while rx.try_recv().is_ok() {}
            let (a2, _b2) = tokio::io::duplex(64);
            let (_rd2, wr2) = tokio::io::split(Box::new(a2) as Box<dyn LocalIo>);
            *lock(&i.restricted) = Some(Restricted {
                generation: 3,
                cookie: Zeroizing::new(vec![3; 16]),
                _generator: wr2,
                monitor: tokio::spawn(async {}),
            });
            i.generator_lost(3);
            assert!(lock(&i.restricted).is_some());
            assert!(rx.try_recv().is_err());
        })
        .await
        .expect("timed out");
    }

    #[test]
    fn confirm_session_after_halt_or_stop_returns_false_and_does_not_emit_active() {
        let f = forwarder();
        let i = &f.inner;
        let mut rx = f.subscribe();
        let mut grant = i.arm().expect("armed");
        assert!(matches!(rx.try_recv(), Ok(X11Event::Requested)));

        f.halt();
        assert!(matches!(rx.try_recv(), Ok(X11Event::Ended)));

        assert!(!i.confirm_session(&mut grant));
        assert_eq!(lock(&i.core).confirmed, 0);
        assert_eq!(lock(&i.core).armed, 0);
        assert!(grant.released);
        assert!(rx.try_recv().is_err());
        drop(grant);
        assert_eq!(f.status().state, X11State::Halted);

        let f2 = forwarder();
        let i2 = &f2.inner;
        let mut rx2 = f2.subscribe();
        let mut grant2 = i2.arm().expect("armed");
        assert!(matches!(rx2.try_recv(), Ok(X11Event::Requested)));
        f2.shutdown();
        assert!(!i2.confirm_session(&mut grant2));
        assert_eq!(lock(&i2.core).confirmed, 0);
        assert_eq!(lock(&i2.core).armed, 0);
        assert!(rx2.try_recv().is_err());
    }
}
