//! The one place a core `ByteSession` + `SessionEvent` stream becomes what the terminal view
//! drives (`session::Session` + `EventSource`). Local shells, SSH shells, telnet and serial sessions
//! all go through here, so a tab cannot tell them apart.
//!
//! Writes never block the UI thread. Local and SSH sessions go onto an unbounded hand-off and one
//! thread per session forwards them in order into the session's bounded input queue (which is where
//! backpressure from a slow device or a stalled socket applies). Telnet and serial write straight into
//! the engine's queue (see [`Adapter`]) so that typing and the login automation share one order.

use super::echo::LocalEcho;
use crate::session::{Connected, EventSource, Session, SessionEnd, SessionEvent, signal_name};
use bytes::Bytes;
use nekoterm_core::stream::{self, ByteSession, SessionState, Signal, StateChange};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{Receiver, UnboundedReceiver, UnboundedSender, unbounded_channel};

/// Which kind of session this is, for the few places where the wording of an end differs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flavour {
    Local,
    Ssh,
    Telnet,
    Serial,
}

/// What the terminal view drives: the input path plus the unified session.
///
/// Telnet and serial take **one ordered path** for everything written to the session: the app writes
/// straight into the engine's input queue (`try_write`, which never blocks), the same queue the login
/// automation's answers are injected into, so nothing can overtake anything else. When that path
/// cannot take input, the user is told (a notice in the tab's own bar), never silently dropped:
/// * still connecting: keys and paste are refused with a "connecting" notice, once per attempt;
/// * the queue is full (the peer is not draining): refused with a notice, at most every two seconds.
///
/// Local and SSH sessions keep their hand-off thread (their writers block, and their sessions are
/// `Running` from the start).
struct Adapter {
    byte: Arc<dyn ByteSession>,
    path: Path,
}

enum Path {
    /// Hand-off queue and one forwarding thread (local, SSH).
    Queued(Sender<Bytes>),
    /// Straight into the engine (telnet, serial).
    Direct(Direct),
}

struct Direct {
    /// Telnet: local echo state (shared with the event side, which feeds it the server's output).
    echo: Option<Arc<Mutex<LocalEcho>>>,
    /// Echo and notices for the parser thread, merged into the event stream by [`Events`].
    local: UnboundedSender<SessionEvent>,
    told: Arc<Told>,
}

/// Which refusals were already announced (so a held key does not produce a notice per repeat).
#[derive(Default)]
struct Told {
    connecting: AtomicBool,
    full_at: Mutex<Option<Instant>>,
}

pub const CONNECTING_NOTICE: &str =
    "Still connecting: keys and paste are ignored until the connection is up.";
pub const FULL_NOTICE: &str =
    "The connection is not accepting input right now: what you typed was not sent.";

impl Direct {
    /// Hand `data` to the engine. False when it was refused (and, for typed input, the user told).
    fn deliver(&self, byte: &Arc<dyn ByteSession>, data: &[u8], typed: bool) -> bool {
        match byte.state() {
            SessionState::Running => {
                if byte.try_write(Bytes::copy_from_slice(data)) {
                    return true;
                }
                if typed {
                    let mut at = self
                        .told
                        .full_at
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if at.is_none_or(|t| t.elapsed() > Duration::from_secs(2)) {
                        *at = Some(Instant::now());
                        let _ = self.local.send(SessionEvent::Notice(FULL_NOTICE.into()));
                    }
                }
                false
            }
            SessionState::Connecting => {
                if typed && !self.told.connecting.swap(true, Ordering::SeqCst) {
                    let _ = self
                        .local
                        .send(SessionEvent::Notice(CONNECTING_NOTICE.into()));
                }
                false
            }
            // Closing or over: the tab says so itself.
            _ => false,
        }
    }
}

impl Session for Adapter {
    fn write(&self, data: &[u8]) {
        match &self.path {
            Path::Queued(tx) => {
                let _ = tx.send(Bytes::copy_from_slice(data));
            }
            Path::Direct(d) => {
                d.deliver(&self.byte, data, false);
            }
        }
    }

    fn typed(&self, data: &[u8]) -> bool {
        let Path::Direct(d) = &self.path else {
            self.write(data);
            return true;
        };
        if !d.deliver(&self.byte, data, true) {
            return false;
        }
        if let Some(echo) = &d.echo {
            let t = lock(echo).typed(data);
            if !t.echo.is_empty() {
                let _ = d.local.send(SessionEvent::Echo(Bytes::from(t.echo)));
            }
            if let Some(n) = t.notice {
                let _ = d.local.send(SessionEvent::Notice(n));
            }
        }
        true
    }

    fn resize(&self, cols: u16, rows: u16) {
        let _ = self.byte.resize(cols, rows);
    }

    fn close(&self) {
        self.byte.close();
    }

    fn byte_session(&self) -> Option<Arc<dyn ByteSession>> {
        Some(self.byte.clone())
    }

    fn input_hidden(&self) -> Option<bool> {
        self.byte
            .downcast_ref::<stream::PtySession>()
            .and_then(|p| p.inner().input_hidden())
    }

    fn local_pid(&self) -> Option<u32> {
        let p = self.byte.downcast_ref::<stream::PtySession>()?.inner();
        (!p.state().is_final()).then(|| p.pid())
    }
}

impl Drop for Adapter {
    fn drop(&mut self) {
        self.byte.close();
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The session's events, plus what the app itself adds to the stream (local echo, notices about
/// refused input), in the order they happen.
struct Events {
    rx: Receiver<stream::SessionEvent>,
    flavour: Flavour,
    local_rx: UnboundedReceiver<SessionEvent>,
    local_open: bool,
    pending: VecDeque<SessionEvent>,
    echo: Option<Arc<Mutex<LocalEcho>>>,
    told: Arc<Told>,
}

struct Unpark(std::thread::Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

impl Events {
    /// A core event, mapped; the echo state and the "already told" flags follow it.
    fn take(&mut self, e: stream::SessionEvent) -> SessionEvent {
        match &e {
            stream::SessionEvent::Data(b) => {
                if let Some(echo) = &self.echo {
                    lock(echo).on_output(b);
                }
            }
            stream::SessionEvent::StateChanged(sc) => {
                if matches!(sc, StateChange::Connecting | StateChange::Connected) {
                    self.told.connecting.store(false, Ordering::SeqCst);
                }
                if let Some(echo) = &self.echo
                    && let Some(n) = lock(echo).on_state(sc)
                {
                    self.pending.push_back(SessionEvent::Notice(n));
                }
            }
            _ => {}
        }
        map_event(self.flavour, e)
    }
}

impl EventSource for Events {
    fn recv(&mut self) -> Option<SessionEvent> {
        if let Some(e) = self.pending.pop_front() {
            return Some(e);
        }
        let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
        let mut cx = Context::from_waker(&waker);
        loop {
            match self.rx.poll_recv(&mut cx) {
                Poll::Ready(Some(e)) => return Some(self.take(e)),
                Poll::Ready(None) => return None,
                Poll::Pending => {}
            }
            if self.local_open {
                match self.local_rx.poll_recv(&mut cx) {
                    Poll::Ready(Some(e)) => return Some(e),
                    Poll::Ready(None) => self.local_open = false,
                    Poll::Pending => {}
                }
            }
            std::thread::park();
        }
    }

    fn try_recv(&mut self) -> Option<SessionEvent> {
        if let Some(e) = self.pending.pop_front() {
            return Some(e);
        }
        if let Ok(e) = self.rx.try_recv() {
            return Some(self.take(e));
        }
        self.local_rx.try_recv().ok()
    }
}

/// Core event to app event. `Notice` text is generated by the core (never remote text); control
/// characters are removed anyway.
pub fn map_event(f: Flavour, e: stream::SessionEvent) -> SessionEvent {
    match e {
        stream::SessionEvent::Data(b) => SessionEvent::Output(b),
        stream::SessionEvent::Echo(b) => SessionEvent::Echo(b),
        stream::SessionEvent::Notice(n) => SessionEvent::Notice(n.text),
        stream::SessionEvent::StateChanged(s) => SessionEvent::State(s),
        stream::SessionEvent::End(end) => SessionEvent::End(map_end(f, end)),
        // `SessionEvent` is non-exhaustive: an event kind this build does not know says nothing.
        _ => SessionEvent::Notice(String::new()),
    }
}

/// Core end to app end. An SSH session that broke says "connection lost: ...", as before (the core's
/// text already starts that way for the SSH layer's own error).
pub fn map_end(f: Flavour, e: stream::SessionEnd) -> SessionEnd {
    match e {
        stream::SessionEnd::Exited(c) => SessionEnd::Exited(c),
        stream::SessionEnd::Signaled(Signal::Number(n)) => SessionEnd::Signaled(signal_name(n)),
        stream::SessionEnd::Signaled(Signal::Name(s)) => SessionEnd::Signaled(s),
        stream::SessionEnd::Terminated(c) => SessionEnd::Terminated(c),
        stream::SessionEnd::ClosedLocally => SessionEnd::ClosedLocally,
        stream::SessionEnd::ClosedByRemote => SessionEnd::ClosedByRemote,
        stream::SessionEnd::Failed(m) if f == Flavour::Ssh => SessionEnd::Lost(
            m.strip_prefix("connection lost: ")
                .unwrap_or(&m)
                .to_string(),
        ),
        stream::SessionEnd::Failed(m) => SessionEnd::Failed(m),
        stream::SessionEnd::Faulted { fault, why } => SessionEnd::Faulted { fault, why },
    }
}

/// Wrap a unified session for the terminal view.
pub fn connected(
    byte: Box<dyn ByteSession>,
    rx: Receiver<stream::SessionEvent>,
    flavour: Flavour,
) -> Result<Connected, String> {
    let byte: Arc<dyn ByteSession> = Arc::from(byte);
    let (local, local_rx) = unbounded_channel::<SessionEvent>();
    let told = Arc::new(Told::default());
    let echo = (flavour == Flavour::Telnet).then(|| Arc::new(Mutex::new(LocalEcho::default())));
    let path = match flavour {
        Flavour::Telnet | Flavour::Serial => Path::Direct(Direct {
            echo: echo.clone(),
            local,
            told: told.clone(),
        }),
        Flavour::Local | Flavour::Ssh => {
            let (input, input_rx) = channel::<Bytes>();
            let fwd = byte.clone();
            std::thread::Builder::new()
                .name("session-input".into())
                .spawn(move || {
                    while let Ok(b) = input_rx.recv() {
                        if !fwd.write_blocking(b) && fwd.state().is_final() {
                            break;
                        }
                    }
                })
                .map_err(|e| format!("could not start input thread: {e}"))?;
            Path::Queued(input)
        }
    };
    Ok(Connected {
        session: Arc::new(Adapter { byte, path }),
        events: Box::new(Events {
            rx,
            flavour,
            local_rx,
            local_open: true,
            pending: VecDeque::new(),
            echo,
            told,
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_core::stream::{Notice, NoticeKind};

    #[test]
    fn ends_keep_their_reason() {
        assert_eq!(
            map_end(Flavour::Local, stream::SessionEnd::Exited(127)),
            SessionEnd::Exited(127)
        );
        // Signal numbers are named only on Unix; Windows has no signals (the core never reports a
        // local signal death there), so `signal_name` keeps the number.
        let term = if cfg!(unix) { "TERM" } else { "15" };
        assert_eq!(
            map_end(
                Flavour::Local,
                stream::SessionEnd::Signaled(Signal::Number(15))
            ),
            SessionEnd::Signaled(term.into())
        );
        assert_eq!(
            map_end(
                Flavour::Local,
                stream::SessionEnd::Signaled(Signal::Number(40))
            ),
            SessionEnd::Signaled("40".into())
        );
        assert_eq!(
            map_end(
                Flavour::Ssh,
                stream::SessionEnd::Signaled(Signal::Name("KILL".into()))
            ),
            SessionEnd::Signaled("KILL".into())
        );
        assert_eq!(
            map_end(Flavour::Local, stream::SessionEnd::Terminated(0xC000_013A)),
            SessionEnd::Terminated(0xC000_013A)
        );
        assert_eq!(
            map_end(Flavour::Local, stream::SessionEnd::Failed("x".into())),
            SessionEnd::Failed("x".into())
        );
        assert_eq!(
            map_end(
                Flavour::Ssh,
                stream::SessionEnd::Failed("connection lost: early eof".into())
            ),
            SessionEnd::Lost("early eof".into())
        );
        assert_eq!(
            map_end(Flavour::Telnet, stream::SessionEnd::ClosedByRemote),
            SessionEnd::ClosedByRemote
        );
        assert!(map_end(Flavour::Ssh, stream::SessionEnd::Exited(0)).is_clean());
        assert!(map_end(Flavour::Local, stream::SessionEnd::ClosedLocally).is_clean());
        assert!(!map_end(Flavour::Ssh, stream::SessionEnd::Exited(1)).is_clean());
    }

    #[test]
    fn echo_and_notices_are_not_output() {
        let e = map_event(
            Flavour::Serial,
            stream::SessionEvent::Echo(Bytes::from_static(b"ls")),
        );
        assert_eq!(e, SessionEvent::Echo(Bytes::from_static(b"ls")));
        let n = map_event(
            Flavour::Serial,
            stream::SessionEvent::Notice(Notice {
                kind: NoticeKind::LinkDown,
                text: "link lost".into(),
            }),
        );
        assert_eq!(n, SessionEvent::Notice("link lost".into()));
    }
}

#[cfg(test)]
mod input_path_tests {
    use super::*;
    use nekoterm_core::stream::{BoxFuture, SessionKind};
    use nekoterm_core::telnet::Negotiated;
    use std::any::Any;

    /// A session that records what was written, in order, and can be made to refuse.
    struct Inner {
        state: Mutex<SessionState>,
        got: Mutex<Vec<u8>>,
        accept: AtomicBool,
    }

    struct Fake(Arc<Inner>);

    impl ByteSession for Fake {
        fn kind(&self) -> SessionKind {
            SessionKind::Telnet
        }
        fn state(&self) -> SessionState {
            lock(&self.0.state).clone()
        }
        fn try_write(&self, data: Bytes) -> bool {
            if !self.0.accept.load(Ordering::SeqCst) {
                return false;
            }
            lock(&self.0.got).extend_from_slice(&data);
            true
        }
        fn write<'a>(&'a self, data: Bytes) -> BoxFuture<'a, bool> {
            let ok = self.try_write(data);
            Box::pin(async move { ok })
        }
        fn write_blocking(&self, data: Bytes) -> bool {
            self.try_write(data)
        }
        fn resize(&self, _c: u16, _r: u16) -> std::io::Result<()> {
            Ok(())
        }
        fn close(&self) {}
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    struct Rig {
        inner: Arc<Inner>,
        c: Connected,
        core: tokio::sync::mpsc::Sender<stream::SessionEvent>,
    }

    fn rig(state: SessionState, flavour: Flavour) -> Rig {
        let inner = Arc::new(Inner {
            state: Mutex::new(state),
            got: Mutex::new(Vec::new()),
            accept: AtomicBool::new(true),
        });
        let (core, rx) = tokio::sync::mpsc::channel(16);
        let c = connected(Box::new(Fake(inner.clone())), rx, flavour).expect("adapter");
        Rig { inner, c, core }
    }

    impl Rig {
        fn drain(&mut self) -> Vec<SessionEvent> {
            let mut v = Vec::new();
            while let Some(e) = self.c.events.try_recv() {
                v.push(e);
            }
            v
        }
        fn core(&self, e: stream::SessionEvent) {
            self.core.try_send(e).expect("core channel");
        }
        fn got(&self) -> Vec<u8> {
            lock(&self.inner.got).clone()
        }
    }

    fn notices(v: &[SessionEvent]) -> Vec<&str> {
        v.iter()
            .filter_map(|e| match e {
                SessionEvent::Notice(n) => Some(n.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn typing_while_connecting_is_refused_visibly_once_and_works_after_connect() {
        let mut r = rig(SessionState::Connecting, Flavour::Telnet);
        r.c.session.typed(b"abc");
        r.c.session.typed(b"def");
        r.c.session.typed(b"pasted text");
        assert!(r.got().is_empty(), "nothing is queued behind the connect");
        let ev = r.drain();
        assert_eq!(
            notices(&ev),
            [CONNECTING_NOTICE],
            "one notice, not one per key"
        );
        assert!(!ev.iter().any(|e| matches!(e, SessionEvent::Echo(_))));
        // Connected: the engine says so, and the next keys are sent and drawn.
        *lock(&r.inner.state) = SessionState::Running;
        r.core(stream::SessionEvent::StateChanged(StateChange::Connected));
        r.drain();
        r.c.session.typed(b"x");
        assert_eq!(r.got(), b"x");
        assert!(
            r.drain()
                .iter()
                .any(|e| *e == SessionEvent::Echo(Bytes::from_static(b"x")))
        );
    }

    #[test]
    fn serial_is_refused_visibly_while_connecting_too() {
        let mut r = rig(SessionState::Connecting, Flavour::Serial);
        r.c.session.typed(b"a");
        assert!(r.got().is_empty());
        assert_eq!(notices(&r.drain()), [CONNECTING_NOTICE]);
    }

    #[test]
    fn a_full_queue_says_so_instead_of_dropping_silently() {
        let mut r = rig(SessionState::Running, Flavour::Serial);
        r.inner.accept.store(false, Ordering::SeqCst);
        r.c.session.typed(b"a");
        r.c.session.typed(b"b");
        assert!(r.got().is_empty());
        assert_eq!(notices(&r.drain()), [FULL_NOTICE], "once per burst");
    }

    #[test]
    fn everything_written_goes_to_the_engine_at_once_and_in_order() {
        // The login answer is injected into the engine's own queue; anything the app still held back
        // in a queue of its own could arrive after it. There is no such queue: every write is handed
        // to the engine before the call returns, in call order.
        let r = rig(SessionState::Running, Flavour::Telnet);
        r.c.session.typed(b"1");
        r.c.session.write(b"2");
        r.c.session.typed(b"3");
        r.c.session.write(b"4");
        assert_eq!(r.got(), b"1234");
    }

    #[test]
    fn local_echo_follows_what_the_server_negotiated() {
        let mut r = rig(SessionState::Running, Flavour::Telnet);
        r.c.session.typed(b"hi");
        assert!(
            r.drain()
                .contains(&SessionEvent::Echo(Bytes::from_static(b"hi")))
        );
        let neg = |remote| {
            stream::SessionEvent::StateChanged(StateChange::Negotiated(Negotiated {
                remote_echo: remote,
                binary_rx: false,
                binary_tx: false,
                naws: false,
                ttype: false,
                sga: false,
                negotiation_dropped: 0,
                negotiation_timeouts: 0,
            }))
        };
        r.core(neg(true));
        r.drain();
        r.c.session.typed(b"quiet");
        assert!(
            !r.drain().iter().any(|e| matches!(e, SessionEvent::Echo(_))),
            "the server echoes: nothing is drawn locally"
        );
        assert_eq!(r.got(), b"hiquiet", "and it all still reaches the server");
        r.core(neg(false));
        r.drain();
        r.c.session.typed(b"x");
        assert!(
            r.drain()
                .contains(&SessionEvent::Echo(Bytes::from_static(b"x")))
        );
    }

    #[test]
    fn a_password_prompt_without_server_echo_is_not_drawn_and_is_announced() {
        let mut r = rig(SessionState::Running, Flavour::Telnet);
        r.core(stream::SessionEvent::Data(Bytes::from_static(
            b"Password: ",
        )));
        r.drain();
        r.c.session.typed(b"hunter2");
        let ev = r.drain();
        assert!(
            !ev.iter().any(|e| matches!(e, SessionEvent::Echo(_))),
            "{ev:?}"
        );
        assert_eq!(notices(&ev), [super::super::echo::NOT_HIDING]);
        assert_eq!(
            r.got(),
            b"hunter2",
            "it is still sent: the user asked for it"
        );
    }

    #[test]
    fn the_login_answer_is_never_echoed_and_unhidden_sending_is_announced() {
        use nekoterm_core::telnet::LoginState;
        let mut r = rig(SessionState::Running, Flavour::Telnet);
        // The user-name step: nothing to warn about.
        r.core(stream::SessionEvent::Data(Bytes::from_static(b"login: ")));
        r.core(stream::SessionEvent::StateChanged(StateChange::Login(
            LoginState::Sending,
        )));
        assert!(notices(&r.drain()).is_empty());
        r.core(stream::SessionEvent::StateChanged(StateChange::Login(
            LoginState::Waiting,
        )));
        r.core(stream::SessionEvent::Data(Bytes::from_static(
            b"\r\nPassword: ",
        )));
        r.core(stream::SessionEvent::StateChanged(StateChange::Login(
            LoginState::Sending,
        )));
        let ev = r.drain();
        assert_eq!(notices(&ev), [super::super::echo::NOT_HIDING_LOGIN]);
        r.c.session.typed(b"typed meanwhile");
        assert!(!r.drain().iter().any(|e| matches!(e, SessionEvent::Echo(_))));
    }

    #[test]
    fn a_blocked_reader_wakes_for_engine_events_and_for_local_ones() {
        let mut r = rig(SessionState::Running, Flavour::Telnet);
        let core = r.core.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            core.try_send(stream::SessionEvent::Data(Bytes::from_static(b"out")))
                .expect("send");
        });
        assert_eq!(
            r.c.events.recv(),
            Some(SessionEvent::Output(Bytes::from_static(b"out")))
        );
        t.join().expect("thread");
        let session = r.c.session.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            session.typed(b"k");
        });
        assert_eq!(
            r.c.events.recv(),
            Some(SessionEvent::Echo(Bytes::from_static(b"k")))
        );
        t.join().expect("thread");
    }

    #[test]
    fn emulator_replies_and_mouse_reports_are_never_echoed() {
        let mut r = rig(SessionState::Running, Flavour::Telnet);
        r.c.session.write(b"\x1b[1;1R");
        assert_eq!(r.got(), b"\x1b[1;1R");
        assert!(r.drain().is_empty());
    }
}
