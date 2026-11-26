//! The abstraction the terminal view talks to: bytes in, bytes out, resize,
//! exit. Local PTY shells implement it today; SSH, telnet and serial sessions
//! plug in by providing the same two traits.

use bytes::Bytes;
use nekoterm_core::{Event, SpawnSpec, State};
use std::sync::Arc;
use std::sync::mpsc::{Sender, channel};

/// Why a session ended. Every session reports exactly one of these, last.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEnd {
    /// The remote process exited with this status.
    Exited(i32),
    /// The remote process was killed by this signal (name or number). Unix only.
    Signaled(String),
    /// Windows: the process ended with an NTSTATUS error code (a crash, or Ctrl+C
    /// without a handler), shown in hex. Never produced on Unix.
    Terminated(u32),
    /// We closed it.
    ClosedLocally,
    /// The other side ended the session without giving a status.
    ClosedByRemote,
    /// The connection went away, or could not be made; the text says why.
    Lost(String),
    /// A local session broke (reader failure, lost exit status); the text says why.
    Failed(String),
}

impl SessionEnd {
    /// A normal end (status 0 or closed by us): the tab may close by itself.
    pub fn is_clean(&self) -> bool {
        matches!(self, SessionEnd::Exited(0) | SessionEnd::ClosedLocally)
    }

    /// One line for the status bar of a tab that stays open.
    pub fn describe(&self) -> String {
        match self {
            SessionEnd::Exited(c) => format!(
                "exited with status {}",
                nekoterm_core::stream::exit_status_text(*c)
            ),
            SessionEnd::Signaled(s) => format!("killed by signal {s}"),
            SessionEnd::Terminated(c) => format!("terminated abnormally ({})", ntstatus_text(*c)),
            SessionEnd::ClosedLocally => "closed".into(),
            SessionEnd::ClosedByRemote => "closed by the remote side".into(),
            SessionEnd::Lost(why) => format!("connection lost: {why}"),
            SessionEnd::Failed(why) => format!("session failed: {why}"),
        }
    }
}

/// A Windows NTSTATUS exit code as text: `0xC000013A (interrupted by Ctrl+C)`.
pub fn ntstatus_text(code: u32) -> String {
    let name = match code {
        0xC000_013A => Some("interrupted by Ctrl+C"),
        0xC000_0005 => Some("access violation"),
        0xC000_0142 => Some("DLL initialization failed"),
        0xC000_0135 => Some("DLL not found"),
        0xC000_00FD => Some("stack overflow"),
        0xC000_0409 => Some("fast fail / stack buffer overrun"),
        _ => None,
    };
    match name {
        Some(n) => format!("0x{code:08X}, {n}"),
        None => format!("0x{code:08X}"),
    }
}

/// What a session produces.
pub enum SessionEvent {
    /// Bytes from the remote side, in order.
    Output(Bytes),
    /// The session is over, and why. Nothing follows.
    End(SessionEnd),
}

/// The write side of a session. Must never block the caller (the UI thread).
pub trait Session: Send + Sync {
    /// Queue bytes for the remote side.
    fn write(&self, data: &[u8]);
    /// Tell the remote side the window size changed.
    fn resize(&self, cols: u16, rows: u16);
    /// Terminate the session. Safe to call more than once.
    fn close(&self);
}

/// The read side of a session. `recv` blocks until the next event and returns
/// `None` once the session is over. Reading it slowly applies backpressure to
/// the source.
pub trait EventSource: Send {
    fn recv(&mut self) -> Option<SessionEvent>;

    /// The next event if one is already waiting, without blocking. `None` means
    /// "nothing right now" (the next `recv` tells whether the session is over).
    /// Lets the parser batch several frames per lock acquisition; sources that
    /// cannot do this keep the default.
    fn try_recv(&mut self) -> Option<SessionEvent> {
        None
    }
}

/// A freshly started session.
pub struct Connected {
    pub session: Arc<dyn Session>,
    pub events: Box<dyn EventSource>,
}

/// A shell on a local PTY.
pub struct LocalSession {
    pty: nekoterm_core::Session,
    input: Sender<Bytes>,
}

impl LocalSession {
    /// Start the user's default shell.
    pub fn spawn(cols: u16, rows: u16) -> Result<Connected, String> {
        Self::spawn_spec(SpawnSpec::default_shell(cols, rows))
    }

    /// Start `spec` on a PTY.
    pub fn spawn_spec(spec: SpawnSpec) -> Result<Connected, String> {
        let shell = spec.exec.clone();
        let (pty, rx) = nekoterm_core::Session::spawn("tab", spec)
            .map_err(|e| format!("could not start {shell}: {e}"))?;
        // Unbounded hand-off so write() never blocks the UI thread; a
        // forwarder thread applies the PTY's bounded-queue backpressure.
        let (input, input_rx) = channel::<Bytes>();
        let fwd = pty.input_tx.clone();
        std::thread::Builder::new()
            .name("pty-input".into())
            .spawn(move || {
                while let Ok(b) = input_rx.recv() {
                    if fwd.blocking_send(b).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| format!("could not start input thread: {e}"))?;
        let session = Arc::new(LocalSession { pty, input });
        Ok(Connected {
            session,
            events: Box::new(LocalEvents(rx)),
        })
    }
}

impl Session for LocalSession {
    fn write(&self, data: &[u8]) {
        let _ = self.input.send(Bytes::copy_from_slice(data));
    }

    fn resize(&self, cols: u16, rows: u16) {
        let _ = self.pty.resize(cols, rows);
    }

    fn close(&self) {
        self.pty.kill();
    }
}

impl Drop for LocalSession {
    fn drop(&mut self) {
        self.pty.kill();
    }
}

struct LocalEvents(tokio::sync::mpsc::Receiver<Event>);

/// Name of a signal number for the status line ("TERM", "KILL", ...), the number when unknown.
/// Windows has no signals (the core never reports `State::Signaled` there), so only the number is shown.
#[cfg(not(unix))]
pub fn signal_name(n: i32) -> String {
    n.to_string()
}

/// Name of a signal number for the status line ("TERM", "KILL", ...), the number when unknown.
#[cfg(unix)]
pub fn signal_name(n: i32) -> String {
    let name = match n {
        libc::SIGHUP => "HUP",
        libc::SIGINT => "INT",
        libc::SIGQUIT => "QUIT",
        libc::SIGILL => "ILL",
        libc::SIGABRT => "ABRT",
        libc::SIGFPE => "FPE",
        libc::SIGKILL => "KILL",
        libc::SIGSEGV => "SEGV",
        libc::SIGPIPE => "PIPE",
        libc::SIGALRM => "ALRM",
        libc::SIGTERM => "TERM",
        libc::SIGBUS => "BUS",
        _ => return n.to_string(),
    };
    name.to_string()
}

/// How a local session's final state is shown to the rest of the app.
pub fn end_from_state(s: State) -> SessionEnd {
    match s {
        State::Exited(c) => SessionEnd::Exited(c),
        State::Signaled(sig) => SessionEnd::Signaled(signal_name(sig)),
        State::Terminated(code) => SessionEnd::Terminated(code),
        State::Closed => SessionEnd::ClosedLocally,
        State::Failed(why) => SessionEnd::Failed(why),
        // Not final: the core never sends these in an Exit event.
        State::Running | State::Closing => SessionEnd::ClosedByRemote,
    }
}

fn map_event(ev: Event) -> SessionEvent {
    match ev {
        Event::Data(b) => SessionEvent::Output(b),
        Event::Exit(s) => SessionEvent::End(end_from_state(s)),
    }
}

impl EventSource for LocalEvents {
    fn recv(&mut self) -> Option<SessionEvent> {
        self.0.blocking_recv().map(map_event)
    }

    fn try_recv(&mut self) -> Option<SessionEvent> {
        self.0.try_recv().ok().map(map_event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn run(script: &str) -> (String, SessionEnd) {
        let spec = SpawnSpec {
            exec: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            cwd: None,
            env: vec![("PATH".into(), "/usr/bin:/bin".into())],
            cols: 80,
            rows: 24,
        };
        let mut c = LocalSession::spawn_spec(spec).expect("spawn");
        let mut out = Vec::new();
        loop {
            match c.events.recv() {
                Some(SessionEvent::Output(b)) => out.extend_from_slice(&b),
                Some(SessionEvent::End(e)) => return (String::from_utf8_lossy(&out).into(), e),
                None => panic!("events ended without an End"),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_local_shell_reports_how_it_ended() {
        let (out, end) = run("echo hi; exit 0");
        assert!(out.contains("hi"));
        assert_eq!(end, SessionEnd::Exited(0));
        assert!(end.is_clean());
        // A shell that fails at startup: its message is in the output, the tab must stay.
        let (out, end) = run("echo boom >&2; exit 127");
        assert!(out.contains("boom"));
        assert_eq!(end, SessionEnd::Exited(127));
        assert!(!end.is_clean());
        // A signal death is a signal, not an exit code.
        let (_, end) = run("kill -TERM $$; sleep 5");
        assert_eq!(end, SessionEnd::Signaled("TERM".into()));
        assert!(!end.is_clean());
    }

    #[cfg(unix)]
    #[test]
    fn closing_a_local_session_ends_it_as_closed_by_us() {
        let spec = SpawnSpec {
            exec: "/bin/sh".into(),
            args: vec!["-c".into(), "exec sleep 30".into()],
            cwd: None,
            env: vec![("PATH".into(), "/usr/bin:/bin".into())],
            cols: 80,
            rows: 24,
        };
        let mut c = LocalSession::spawn_spec(spec).expect("spawn");
        c.session.close();
        loop {
            match c.events.recv() {
                Some(SessionEvent::Output(_)) => {}
                Some(SessionEvent::End(e)) => {
                    assert_eq!(e, SessionEnd::ClosedLocally);
                    assert!(e.is_clean(), "a close we asked for closes the tab");
                    return;
                }
                None => panic!("no End event after close()"),
            }
        }
    }

    #[test]
    fn local_end_states_keep_their_reason() {
        assert_eq!(end_from_state(State::Exited(0)), SessionEnd::Exited(0));
        assert_eq!(end_from_state(State::Exited(127)), SessionEnd::Exited(127));
        assert_eq!(
            end_from_state(State::Signaled(15)),
            SessionEnd::Signaled("TERM".into())
        );
        assert_eq!(
            end_from_state(State::Signaled(9)),
            SessionEnd::Signaled("KILL".into())
        );
        assert_eq!(
            end_from_state(State::Signaled(40)),
            SessionEnd::Signaled("40".into())
        );
        assert_eq!(
            end_from_state(State::Terminated(0xC000_013A)),
            SessionEnd::Terminated(0xC000_013A)
        );
        assert_eq!(end_from_state(State::Exited(-1)), SessionEnd::Exited(-1));
        assert_eq!(end_from_state(State::Closed), SessionEnd::ClosedLocally);
        assert_eq!(
            end_from_state(State::Failed("x".into())),
            SessionEnd::Failed("x".into())
        );
    }

    #[test]
    fn only_clean_ends_close_a_tab() {
        assert!(SessionEnd::Exited(0).is_clean());
        assert!(SessionEnd::ClosedLocally.is_clean());
        for e in [
            SessionEnd::Exited(1),
            SessionEnd::Signaled("TERM".into()),
            SessionEnd::Terminated(0xC000_013A),
            SessionEnd::ClosedByRemote,
            SessionEnd::Lost("x".into()),
            SessionEnd::Failed("x".into()),
        ] {
            assert!(!e.is_clean(), "{e:?}");
        }
    }

    #[test]
    fn status_lines_describe_the_end() {
        assert_eq!(SessionEnd::Exited(3).describe(), "exited with status 3");
        assert_eq!(
            SessionEnd::Signaled("SEGV".into()).describe(),
            "killed by signal SEGV"
        );
        assert_eq!(
            SessionEnd::Terminated(0xC000_013A).describe(),
            "terminated abnormally (0xC000013A, interrupted by Ctrl+C)"
        );
        assert_eq!(
            SessionEnd::Terminated(0xC123_4567).describe(),
            "terminated abnormally (0xC1234567)"
        );
    }
}
