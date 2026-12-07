//! Telnet client sessions (RFC 854/855 and the options in [`machine`]), on blocking sockets and
//! plain threads: no async runtime is needed.
//!
//! ```ignore
//! let mut opts = TelnetOptions::new(80, 24);
//! opts.env.push(("USER".into(), "me".into()));
//! let (session, mut events) = TelnetSession::connect("host", 23, opts)?;   // returns at once
//! while let Some(ev) = events.blocking_recv() {
//!     // StateChanged(Connecting) .. StateChanged(Connected), Data, StateChanged(Negotiated), ..., End(why)
//! }
//! ```
//!
//! The session shape (output frames, bounded input, resize, lifecycle, exactly one final
//! event) is [`crate::stream::StreamSession`], which `TelnetSession` dereferences to; it also
//! implements [`crate::stream::ByteSession`], and `connect_telnet` in [`crate::stream`] returns
//! it boxed together with the unified event receiver.
//!
//! **Connecting never blocks the caller.** [`TelnetSession::connect`] returns a handle in the
//! `Connecting` state; name resolution and the TCP connect run on a helper thread. Success is
//! `StateChanged(Connected)`, failure is the final event, and `close()` (or dropping the
//! handle) during the connect ends the session at once with `ClosedLocally`. Input is refused
//! until it is connected.
//!
//! **State changes are events.** Every change in the negotiated options, including the server
//! taking over echo ([`Negotiated::remote_echo`]), is a `StateChanged(Negotiated(..))` event, so
//! a GUI that echoes locally can stop before the user types a password; login automation
//! progress is `StateChanged(Login(..))`.
//!
//! # Proxies
//!
//! `connect` makes a direct TCP connection. For SOCKS5 / HTTP CONNECT, the seams are
//! [`TelnetSession::connect_with`], which runs any connector (a closure doing the proxy
//! handshake and returning a plain `std::net::TcpStream`) inside the same cancellable
//! `Connecting` state, and [`TelnetSession::start`] for an already connected stream. The SSH
//! layer's async `socks5_connect` / `http_connect` are private to `src/ssh/` and not called here.

mod login;
mod machine;
mod parser;

pub use login::{LoginField, LoginScript, LoginState, LoginStep, Secret, SecretProvider};
pub use machine::{
    BinaryPolicy, MAX_ENV_LEN, NEG_PER_SEC, NEG_TIMEOUT, Negotiated, TxCr, valid_env,
};
pub use parser::{MAX_SB, SB_ABORT};

use crate::stream::{
    self, Backend, BoxFuture, ByteSession, Chunk, Encoder, Parts, Read, SessionEnd, SessionEvent,
    SessionKind, SessionState, Shared, Side, Source, StreamSession, WriteQueue,
};
use bytes::{Bytes, BytesMut};
use login::Login;
use machine::{Config, Core, Machine};
use std::any::Any;
use std::io::{self, Read as _};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::ops::Deref;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub struct TelnetOptions {
    pub cols: u16,
    pub rows: u16,
    /// Terminal type answered to TTYPE SEND (printable ASCII, at most 40 bytes).
    pub term: String,
    pub binary: BinaryPolicy,
    /// How Enter (CR) is sent outside binary mode.
    pub tx_cr: TxCr,
    /// Turn a bare LF from the server into CR LF (for servers that do not send CR).
    pub rx_lf_to_crlf: bool,
    /// Variables offered through NEW-ENVIRON. Only these are ever sent; the process
    /// environment is never read. Invalid entries (see [`valid_env`]) are dropped.
    pub env: Vec<(String, String)>,
    /// Overall limit for resolving and connecting.
    pub connect_timeout: Duration,
    /// TCP keepalive idle time; `None` disables it.
    pub keepalive: Option<Duration>,
    /// Optional prompt-driven login. The provider answers with the user name / password.
    pub login: Option<(LoginScript, SecretProvider)>,
}

impl TelnetOptions {
    pub fn new(cols: u16, rows: u16) -> TelnetOptions {
        TelnetOptions {
            cols,
            rows,
            term: "xterm-256color".into(),
            binary: BinaryPolicy::Accept,
            tx_cr: TxCr::CrNul,
            rx_lf_to_crlf: false,
            env: Vec::new(),
            connect_timeout: Duration::from_secs(15),
            keepalive: Some(Duration::from_secs(60)),
            login: None,
        }
    }
}

impl std::fmt::Debug for TelnetOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelnetOptions")
            .field("size", &(self.cols, self.rows))
            .field("term", &self.term)
            .field("binary", &self.binary)
            .field("env_vars", &self.env.len())
            .field("login", &self.login.is_some())
            .finish()
    }
}

fn check_host(host: &str) -> io::Result<()> {
    if host.is_empty() || host.len() > 253 || host.bytes().any(|b| b < 0x21 || b == 0x7f) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid host name",
        ));
    }
    Ok(())
}

/// Resolve and connect, blocking, with a time limit per address. (Resolution itself has no
/// limit of its own here: sessions bound the whole thing with `connect_timeout`.)
fn resolve_and_connect(host: &str, port: u16, timeout: Duration) -> io::Result<TcpStream> {
    check_host(host)?;
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(crate::stream::name_not_resolved)?
        .collect();
    let mut last = io::Error::new(
        io::ErrorKind::NotFound,
        "the name did not resolve to an address",
    );
    for a in addrs {
        match TcpStream::connect_timeout(&a, timeout) {
            Ok(s) => return Ok(s),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// Resolve and connect with an overall time limit (name resolution included: it runs on a
/// helper thread that is abandoned on timeout). Blocking: sessions do not use it, they use a
/// cancellable version of the same thing.
pub fn tcp_connect(host: &str, port: u16, timeout: Duration) -> io::Result<TcpStream> {
    check_host(host)?;
    let (tx, rx) = std::sync::mpsc::channel();
    let target = (host.to_string(), port);
    std::thread::Builder::new()
        .name("telnet-connect".into())
        .spawn(move || {
            let _ = tx.send(resolve_and_connect(&target.0, target.1, timeout));
        })?;
    match rx.recv_timeout(timeout) {
        Ok(r) => r,
        Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "connect timed out")),
    }
}

fn clean_term(t: &str) -> Vec<u8> {
    let v: Vec<u8> = t
        .bytes()
        .filter(|b| (0x21..0x7f).contains(b))
        .take(40)
        .collect();
    if v.is_empty() { b"xterm".to_vec() } else { v }
}

struct TelnetBackend {
    machine: Arc<Mutex<Machine>>,
    queue: Arc<WriteQueue>,
    /// Dropped (not just shut down) on the first wake, so the descriptor closes as soon as the
    /// reader and writer threads let go of theirs, even while the session handle lives on.
    sock: Arc<Mutex<Option<TcpStream>>>,
}

impl Backend for TelnetBackend {
    fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        // Build and queue under the machine lock: two resizes (or a resize and the reader's
        // replies) reach the wire in the order their sizes were set.
        let mut m = lock(&self.machine);
        m.core.set_size(cols, rows);
        let r = std::mem::take(&mut m.core.replies);
        if self.queue.push_ctl(&r) {
            Ok(())
        } else {
            Err(io::Error::other("the connection is not accepting data"))
        }
    }
    fn wake(&self) {
        if let Some(s) = lock(&self.sock).take() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }
}

struct TelnetEncoder(Arc<Mutex<Machine>>);

impl Encoder for TelnetEncoder {
    fn encode(&mut self, c: &Chunk, out: &mut Vec<u8>) {
        lock(&self.0).core.encode_tx(&c.data, out);
    }
    fn written(&mut self, c: &Chunk) {
        if c.tag != 0
            && let Some(l) = lock(&self.0).core.login.as_mut()
        {
            l.mark_written(c.tag);
        }
    }
}

struct TcpSource {
    sock: TcpStream,
    machine: Arc<Mutex<Machine>>,
    shared: Arc<Shared>,
    buf: Box<[u8]>,
    cur_timeout: Option<Duration>,
    /// Events owed from the moment of connecting, sent with the first step.
    initial: Vec<Side>,
}

impl TcpSource {
    /// With the machine lock held: queue what the last step produced, in the order it was built.
    fn after_step(&self, m: &mut Machine, side: &mut Vec<Side>) {
        let replies = std::mem::take(&mut m.core.replies);
        if m.core.overflow || !self.shared.queue.push_ctl(&replies) {
            if self.shared.life.is_live() {
                self.shared.fail(SessionEnd::Failed(
                    "the server sent more negotiation than the connection could carry".into(),
                ));
            }
            return;
        }
        for a in std::mem::take(&mut m.core.answers) {
            if !self.shared.inject(Bytes::from(a.bytes), a.tag)
                && let Some(l) = m.core.login.as_mut()
            {
                l.answer_lost();
            }
        }
        side.extend(m.changes().into_iter().map(Side::State));
    }
}

impl Source for TcpSource {
    fn read_into(
        &mut self,
        pending: &mut BytesMut,
        side: &mut Vec<Side>,
        timeout: Option<Duration>,
    ) -> io::Result<Read> {
        if !self.initial.is_empty() {
            // State changes the machine made on start (after `Connected`, which the engine sends).
            side.append(&mut self.initial);
            return Ok(Read::Timeout);
        }
        // Flush any writer-driven login state changes (e.g. `Sending -> Done`, or a buffered prompt
        // ready after `Sending -> Waiting`) and elapsed timers before setting a blocking socket timeout.
        let now = Instant::now();
        let mut timeout = timeout;
        {
            let mut m = lock(&self.machine);
            m.tick(now);
            self.after_step(&mut m, side);
            if !side.is_empty() || !self.shared.life.is_running() {
                return Ok(Read::Timeout);
            }
            let mut cap = |d: Duration| timeout = Some(timeout.map_or(d, |t| t.min(d)));
            if let Some(l) = m.core.login.as_ref() {
                if let Some(rem) = l.remaining(now) {
                    cap(rem.min(Duration::from_secs(1)));
                }
                if l.sending() {
                    cap(Duration::from_millis(50));
                }
            }
            if let Some(d) = m.core.next_deadline(now) {
                cap(d);
            }
        }
        let timeout = timeout.map(|t| t.max(Duration::from_millis(1)));
        if timeout != self.cur_timeout {
            self.sock.set_read_timeout(timeout)?;
            self.cur_timeout = timeout;
        }
        match self.sock.read(&mut self.buf) {
            Ok(0) => Ok(Read::Eof),
            Ok(n) => {
                let now = Instant::now();
                let mut m = lock(&self.machine);
                m.feed(&self.buf[..n], pending, now);
                self.after_step(&mut m, side);
                Ok(Read::Progress)
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                let mut m = lock(&self.machine);
                m.tick(Instant::now());
                self.after_step(&mut m, side);
                Ok(Read::Timeout)
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => Ok(Read::Timeout),
            Err(e) => Err(e),
        }
    }
}

/// What the connect step needs once it has a socket.
struct Launch {
    shared: Arc<Shared>,
    out_tx: mpsc::Sender<SessionEvent>,
    machine: Arc<Mutex<Machine>>,
    sock_slot: Arc<Mutex<Option<TcpStream>>>,
    keepalive: Option<Duration>,
}

impl Launch {
    /// Socket options, the offers, the writer thread; the session becomes `Running`. On error
    /// the session did not start and the error is how it ends.
    fn attach(&mut self, sock: TcpStream) -> Result<TcpSource, SessionEnd> {
        let _ = sock.set_nodelay(true);
        if let Some(t) = self.keepalive {
            let ka = socket2::TcpKeepalive::new()
                .with_time(t)
                .with_interval((t / 3).max(Duration::from_secs(1)));
            let _ = socket2::SockRef::from(&sock).set_tcp_keepalive(&ka);
        }
        let fail = |what: &str, e: io::Error| SessionEnd::faulted(what, &e);
        let read_half = sock
            .try_clone()
            .map_err(|e| fail("socket setup failed", e))?;
        let write_half = sock
            .try_clone()
            .map_err(|e| fail("socket setup failed", e))?;
        let mut m = lock(&self.machine);
        let now = Instant::now();
        m.core.start_at(now);
        if let Some(l) = m.core.login.as_mut() {
            l.reset_start(now);
        }
        let initial_bytes = std::mem::take(&mut m.core.replies);
        let initial_state: Vec<Side> = m.changes().into_iter().map(Side::State).collect();
        // The offers go first, before any resize or reply can be queued (both need the machine lock).
        self.shared.queue.push_ctl(&initial_bytes);
        drop(m);
        // The socket goes where `wake` finds it before the session is `Running`, so a close
        // that follows shuts it down.
        *lock(&self.sock_slot) = Some(sock);
        if !self.shared.life.opened() {
            return Err(SessionEnd::ClosedLocally);
        }
        stream::spawn_writer(
            self.shared.clone(),
            write_half,
            TelnetEncoder(self.machine.clone()),
        )
        .map_err(|e| fail("could not start the writer", e))?;
        Ok(TcpSource {
            sock: read_half,
            machine: self.machine.clone(),
            shared: self.shared.clone(),
            buf: vec![0u8; 64 * 1024].into_boxed_slice(),
            cur_timeout: None,
            initial: initial_state,
        })
    }

    fn run(mut self, sock: TcpStream) {
        match self.attach(sock) {
            Ok(src) => stream::run_reader(self.shared, self.out_tx, src),
            Err(end) => stream::finish_early(&self.shared, self.out_tx, end),
        }
    }
}

/// A telnet connection. Dereferences to [`StreamSession`] for input, resize and close.
pub struct TelnetSession {
    stream: StreamSession,
    machine: Arc<Mutex<Machine>>,
}

impl Deref for TelnetSession {
    type Target = StreamSession;
    fn deref(&self) -> &StreamSession {
        &self.stream
    }
}

/// Makes the TCP connection for [`TelnetSession::connect_with`]; runs on a helper thread.
pub type Connector = Box<dyn FnOnce() -> io::Result<TcpStream> + Send>;

impl TelnetSession {
    /// Connect to `host:port`. Returns at once; see the module docs. `Err` only when a thread
    /// could not be started.
    pub fn connect(
        host: &str,
        port: u16,
        opts: TelnetOptions,
    ) -> io::Result<(TelnetSession, mpsc::Receiver<SessionEvent>)> {
        let host = host.to_string();
        let timeout = opts.connect_timeout;
        Self::connect_with(
            opts,
            Box::new(move || resolve_and_connect(&host, port, timeout)),
        )
    }

    /// Like [`connect`](Self::connect), with your own way of getting a connected stream (a
    /// proxy handshake, for instance). The connector runs on a helper thread; closing the
    /// session or `opts.connect_timeout` passing ends the wait (the connector is abandoned and
    /// whatever it returns later is dropped).
    pub fn connect_with(
        opts: TelnetOptions,
        connector: Connector,
    ) -> io::Result<(TelnetSession, mpsc::Receiver<SessionEvent>)> {
        let timeout = opts.connect_timeout;
        let (session, launch, rx) = Self::build(opts);
        std::thread::Builder::new()
            .name("telnet-session".into())
            .spawn(move || {
                let shared = launch.shared.clone();
                shared.set_reader();
                let (rtx, rrx) = std::sync::mpsc::channel();
                let me = std::thread::current();
                let helper = std::thread::Builder::new()
                    .name("telnet-connect".into())
                    .spawn(move || {
                        let _ = rtx.send(connector());
                        me.unpark();
                    });
                if let Err(e) = helper {
                    return stream::finish_early(
                        &shared,
                        launch.out_tx,
                        SessionEnd::faulted("could not start the connection", &e),
                    );
                }
                let deadline = Instant::now() + timeout;
                let result = loop {
                    match rrx.try_recv() {
                        Ok(r) => break r,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            break Err(io::Error::other("the connection attempt died"));
                        }
                        Err(std::sync::mpsc::TryRecvError::Empty) => {}
                    }
                    if !shared.life.is_live() {
                        // Closed while connecting: whatever the helper gets later is dropped.
                        return stream::finish_early(
                            &shared,
                            launch.out_tx,
                            SessionEnd::ClosedLocally,
                        );
                    }
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break Err(io::Error::new(io::ErrorKind::TimedOut, "connect timed out"));
                    }
                    std::thread::park_timeout(left.min(Duration::from_millis(250)));
                };
                match result {
                    Ok(sock) => launch.run(sock),
                    Err(e) => stream::finish_early(
                        &shared,
                        launch.out_tx,
                        SessionEnd::faulted("connect failed", &e),
                    ),
                }
            })?;
        Ok((session, rx))
    }

    /// Start a session on an already connected stream (the proxy seam, see the module docs).
    /// The session is `Running` when this returns.
    pub fn start(
        sock: TcpStream,
        opts: TelnetOptions,
    ) -> io::Result<(TelnetSession, mpsc::Receiver<SessionEvent>)> {
        let (session, mut launch, rx) = Self::build(opts);
        let attached = launch.attach(sock);
        std::thread::Builder::new()
            .name("telnet-session".into())
            .spawn(move || match attached {
                Ok(src) => stream::run_reader(launch.shared, launch.out_tx, src),
                Err(end) => stream::finish_early(&launch.shared, launch.out_tx, end),
            })?;
        Ok((session, rx))
    }

    fn build(opts: TelnetOptions) -> (TelnetSession, Launch, mpsc::Receiver<SessionEvent>) {
        let env: Vec<(String, String)> = opts
            .env
            .into_iter()
            .filter(|(k, v)| valid_env(k, v))
            .take(32)
            .collect();
        let login = opts
            .login
            .map(|(script, prov)| Login::new(script, prov, Instant::now()));
        let cfg = Config {
            term: clean_term(&opts.term),
            binary: opts.binary,
            tx_cr: opts.tx_cr,
            env,
        };
        let core = Core::new(cfg, (opts.cols, opts.rows), login);
        let machine = Arc::new(Mutex::new(Machine::new(core, opts.rx_lf_to_crlf)));
        let sock_slot: Arc<Mutex<Option<TcpStream>>> = Arc::new(Mutex::new(None));
        let (m_backend, s_backend) = (machine.clone(), sock_slot.clone());
        let (stream, parts, rx) = stream::new_session(|queue| {
            Box::new(TelnetBackend {
                machine: m_backend,
                queue: queue.clone(),
                sock: s_backend,
            })
        });
        let Parts { shared, out_tx } = parts;
        let launch = Launch {
            shared,
            out_tx,
            machine: machine.clone(),
            sock_slot,
            keepalive: opts.keepalive,
        };
        (TelnetSession { stream, machine }, launch, rx)
    }

    /// What has been negotiated so far.
    pub fn negotiated(&self) -> Negotiated {
        lock(&self.machine).core.negotiated()
    }

    /// Where login automation is, if it was configured.
    pub fn login_state(&self) -> Option<LoginState> {
        lock(&self.machine).core.login_state()
    }
}

impl ByteSession for TelnetSession {
    fn kind(&self) -> SessionKind {
        SessionKind::Telnet
    }
    fn state(&self) -> SessionState {
        self.stream.state()
    }
    fn try_write(&self, data: Bytes) -> bool {
        self.stream.try_write(data)
    }
    fn try_send(&self, data: Bytes) -> Result<(), crate::stream::TryWriteError> {
        self.stream.try_send(data)
    }
    fn write<'a>(&'a self, data: Bytes) -> BoxFuture<'a, bool> {
        Box::pin(self.stream.write(data))
    }
    fn write_blocking(&self, data: Bytes) -> bool {
        self.stream.write_blocking(data)
    }
    fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        self.stream.resize(cols, rows)
    }
    fn close(&self) {
        self.stream.close();
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::StateChange;
    use std::io::Write as _;
    use std::net::TcpListener;

    fn silent_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).unwrap();
        let (server, _) = listener.accept().unwrap();
        (client, server)
    }

    #[test]
    fn silent_server_emits_login_done_when_writer_finishes_before_read_into() {
        let (client, mut server) = silent_pair();
        let mut opts = TelnetOptions::new(80, 24);
        let script = LoginScript {
            steps: vec![LoginStep {
                expect: vec!["login:".into()],
                field: LoginField::Username,
            }],
            timeout: Duration::from_secs(30),
            require_remote_echo: true,
        };
        opts.login = Some((
            script,
            Box::new(|f| match f {
                LoginField::Username => Some(Secret::new("alice")),
                _ => None,
            }),
        ));

        let (_session, mut launch, _rx) = TelnetSession::build(opts);
        let mut src = launch.attach(client).unwrap();

        let mut pending = BytesMut::new();
        let mut side = Vec::new();
        // Drain initial state changes.
        assert!(matches!(
            src.read_into(&mut pending, &mut side, None),
            Ok(Read::Timeout)
        ));
        side.clear();

        // Server sends prompt and then stays silent.
        server.write_all(b"login: ").unwrap();
        server.flush().unwrap();
        assert!(matches!(
            src.read_into(&mut pending, &mut side, Some(Duration::from_secs(2))),
            Ok(Read::Progress)
        ));
        assert!(
            side.iter()
                .any(|s| matches!(s, Side::State(StateChange::Login(LoginState::Sending))))
        );
        side.clear();

        // Drain what the client writer sends on the server socket so the writer finishes and
        // marks the final step `Done` BEFORE the reader enters the next `read_into`.
        let mut received = Vec::new();
        server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let t0 = Instant::now();
        while lock(&src.machine).core.login_state() != Some(LoginState::Done)
            || !received.windows(b"alice\r".len()).any(|w| w == b"alice\r")
        {
            assert!(
                t0.elapsed() < Duration::from_secs(5),
                "writer never finished login step"
            );
            let mut tmp = [0u8; 256];
            match server.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => received.extend_from_slice(&tmp[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                Err(e) => panic!("unexpected server read error: {e}"),
            }
        }
        assert!(received.windows(b"alice\r".len()).any(|w| w == b"alice\r"));

        // Enter `read_into` with `timeout = None` against a completely silent server.
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let mut pending = BytesMut::new();
            let mut side = Vec::new();
            let r = src.read_into(&mut pending, &mut side, None);
            let _ = tx.send((r, side));
        });

        let (res, side) = rx
            .recv_timeout(Duration::from_millis(500))
            .expect("read_into blocked indefinitely instead of emitting Login(Done)");
        assert!(matches!(res, Ok(Read::Timeout)));
        assert!(
            side.iter()
                .any(|s| matches!(s, Side::State(StateChange::Login(LoginState::Done)))),
            "expected Login(Done) state change"
        );
        drop(server);
        handle.join().unwrap();
    }

    #[test]
    fn silent_server_answers_buffered_prompt_when_writer_finishes_before_read_into() {
        let (client, server) = silent_pair();
        let mut opts = TelnetOptions::new(80, 24);
        let mut script = LoginScript::user_password();
        script.require_remote_echo = false;
        opts.login = Some((
            script,
            Box::new(|f| match f {
                LoginField::Username => Some(Secret::new("alice")),
                LoginField::Password => Some(Secret::new("secret")),
                LoginField::Other(_) => None,
            }),
        ));

        let (_session, launch, _rx) = TelnetSession::build(opts);
        // Build `TcpSource` without spawning the writer so we can deterministically step
        // `Sending -> Waiting` with a buffered `Password: ` prompt before `read_into`.
        assert!(launch.shared.life.opened());
        let now = Instant::now();
        {
            let mut m = lock(&launch.machine);
            m.core.start_at(now);
            let mut out = BytesMut::new();
            m.feed(b"login: ", &mut out, now);
        }
        let mut src = TcpSource {
            sock: client,
            machine: launch.machine.clone(),
            shared: launch.shared.clone(),
            buf: vec![0u8; 4096].into_boxed_slice(),
            cur_timeout: None,
            initial: Vec::new(),
        };
        let mut side = Vec::new();
        {
            let mut m = lock(&src.machine);
            src.after_step(&mut m, &mut side);
            assert_eq!(m.core.login_state(), Some(LoginState::Sending));
            // Next prompt arrives while step 1 is still `Sending`.
            let mut out = BytesMut::new();
            m.feed(b"Password: ", &mut out, now);
            src.after_step(&mut m, &mut side);
            // Writer finishes step 1 (`Sending -> Waiting`) before `read_into`.
            m.core.login.as_mut().unwrap().mark_written(1);
            assert_eq!(m.core.login_state(), Some(LoginState::Waiting));
        }
        side.clear();

        // Enter `read_into` against a silent server: must immediately resolve the buffered
        // password prompt and queue the password without waiting for the 1s login timer.
        let (tx, rx) = std::sync::mpsc::channel();
        let machine = src.machine.clone();
        let shared = src.shared.clone();
        let handle = std::thread::spawn(move || {
            let mut pending = BytesMut::new();
            let mut side = Vec::new();
            let r = src.read_into(&mut pending, &mut side, None);
            let _ = tx.send((r, side));
        });

        let t0 = Instant::now();
        let deadline = t0 + Duration::from_millis(300);
        while lock(&machine).core.login_state() != Some(LoginState::Sending)
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            lock(&machine).core.login_state(),
            Some(LoginState::Sending),
            "buffered password prompt was not resolved promptly"
        );
        // Unblock `sock.read` by shutting down server socket so the spawned thread exits cleanly.
        drop(server);
        shared.close();
        let _ = rx.recv_timeout(Duration::from_secs(2));
        handle.join().unwrap();
    }
}
