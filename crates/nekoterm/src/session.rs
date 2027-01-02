//! The abstraction the terminal view talks to: bytes in, bytes out, resize,
//! exit. Local PTY shells implement it today; SSH, telnet and serial sessions
//! plug in by providing the same two traits.

use bytes::Bytes;
use nekoterm_core::SpawnSpec;
use nekoterm_core::stream::{ByteSession, StateChange};
use std::sync::Arc;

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
    /// A telnet or serial session could not start or broke, and the cause is known by kind (see
    /// `disconnect::Reason`); the text is the detail (untrusted).
    Faulted {
        fault: nekoterm_core::stream::Fault,
        why: String,
    },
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
            SessionEnd::Terminated(c) => format!(
                "terminated abnormally ({})",
                nekoterm_core::stream::ntstatus_text(*c)
            ),
            SessionEnd::ClosedLocally => "closed".into(),
            SessionEnd::ClosedByRemote => "closed by the remote side".into(),
            SessionEnd::Lost(why) => format!("connection lost: {why}"),
            SessionEnd::Failed(why) => format!("session failed: {why}"),
            SessionEnd::Faulted { why, .. } => format!("session failed: {why}"),
        }
    }
}

/// An event from the in-band file transfer driver (`nekoterm_core::inband`).
#[derive(Debug, Clone, PartialEq)]
pub enum InbandMsg {
    Transfer {
        id: nekoterm_core::inband::TransferId,
        event: nekoterm_core::inband::TransferEvent,
    },
    ControlIgnored(nekoterm_core::inband::ControlIgnored),
}

/// What a session produces.
#[derive(Debug, Clone, PartialEq)]
pub enum SessionEvent {
    /// Bytes from the remote side, in order.
    Output(Bytes),
    /// Local echo of what the user typed (serial with local echo): drawn, never logged as output.
    Echo(Bytes),
    /// A message from NekoTerm itself (a link lost, a device refused): drawn as NekoTerm's own line.
    Notice(String),
    /// The connection or what was negotiated over it changed.
    State(StateChange),
    /// An in-band transfer event or ignored control.
    Inband(InbandMsg),
    /// A `tmux -CC` control-mode adapter event (offer, wire bytes, dismiss, exit).
    Tmux(crate::tmux_ui::TmuxAdapterMsg),
    /// The session is over, and why. Nothing follows.
    End(SessionEnd),
}

/// The write side of a session. Must never block the caller (the UI thread).
pub trait Session: Send + Sync {
    /// Queue bytes for the remote side.
    fn write(&self, data: &[u8]);
    /// What the user typed (keys, text, paste): like `write`, and the session may echo it locally.
    /// Returns whether the input was accepted for sending (a session that is still connecting, or
    /// whose queue is full, refuses it); only accepted input may be logged.
    fn typed(&self, data: &[u8]) -> bool {
        self.write(data);
        true
    }
    /// Tell the remote side the window size changed.
    fn resize(&self, cols: u16, rows: u16);
    /// Terminate the session. Safe to call more than once.
    fn close(&self);
    /// The unified session behind this one (per-kind controls: serial lines, telnet state).
    fn byte_session(&self) -> Option<Arc<dyn ByteSession>> {
        None
    }
    /// Which transport this is (`None` for a session without a unified one, e.g. in tests).
    fn kind(&self) -> Option<nekoterm_core::stream::SessionKind> {
        self.byte_session().map(|b| b.kind())
    }
    /// A local PTY: does the terminal hide what is typed right now (echo off in line mode)?
    /// `None`: not a PTY, or not knowable on this platform. See `streams::gate`.
    fn input_hidden(&self) -> Option<bool> {
        None
    }
    /// A local PTY that is still running: the shell's process id. `None` for every other kind of
    /// session, and for a local one that has ended (its id may be somebody else's by now).
    fn local_pid(&self) -> Option<u32> {
        None
    }
    /// Controls for the attached in-band file transfer driver, if any.
    fn inband(&self) -> Option<nekoterm_core::inband::InbandControl> {
        None
    }
    /// Controls for the attached `tmux -CC` stream gate, if any.
    fn tmux(&self) -> Option<crate::tmux_ui::TmuxAdapterControl> {
        None
    }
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

/// A shell on a local PTY, through the unified session (`nekoterm_core::stream::spawn_pty`).
pub struct LocalSession;

impl LocalSession {
    /// Start the user's default shell with initial in-band detection and `tmux -CC` mode settings.
    pub fn spawn_with(
        cols: u16,
        rows: u16,
        detect_inband: bool,
        tmux_mode: crate::tmux_ui::TmuxCcMode,
    ) -> Result<Connected, String> {
        Self::spawn_spec_with(
            SpawnSpec::default_shell(cols, rows),
            detect_inband,
            tmux_mode,
        )
    }

    /// Start `spec` on a PTY. A shell that cannot start is an error here (the tab shows it), not a
    /// session that ends at once.
    pub fn spawn_spec(spec: SpawnSpec) -> Result<Connected, String> {
        Self::spawn_spec_with(spec, true, crate::tmux_ui::TmuxCcMode::Ask)
    }

    /// Start `spec` on a PTY with initial in-band detection and `tmux -CC` mode settings.
    pub fn spawn_spec_with(
        #[cfg_attr(not(test), allow(unused_mut))] mut spec: SpawnSpec,
        detect_inband: bool,
        tmux_mode: crate::tmux_ui::TmuxCcMode,
    ) -> Result<Connected, String> {
        #[cfg(test)]
        {
            // Shells opened by unit tests must never write to the developer's shell history file.
            spec.env.retain(|(k, _)| {
                !matches!(
                    k.to_str(),
                    Some("HISTFILE" | "HISTSIZE" | "SAVEHIST" | "fish_private_mode")
                )
            });
            spec.env.push(("HISTFILE".into(), "".into()));
            spec.env.push(("HISTSIZE".into(), "0".into()));
            spec.env.push(("SAVEHIST".into(), "0".into()));
            spec.env.push(("fish_private_mode".into(), "1".into()));
        }
        let shell = spec.exec.clone();
        let (byte, rx) = nekoterm_core::stream::spawn_pty("tab", spec);
        if let nekoterm_core::stream::SessionState::Ended(
            nekoterm_core::stream::SessionEnd::Failed(why),
        ) = byte.state()
        {
            return Err(format!("could not start {shell}: {why}"));
        }
        crate::streams::adapter::connected_with_options(
            byte,
            rx,
            crate::streams::adapter::Flavour::Local,
            detect_inband,
            tmux_mode,
        )
    }
}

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
                Some(_) => {}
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
                Some(
                    SessionEvent::Output(_)
                    | SessionEvent::Echo(_)
                    | SessionEvent::Notice(_)
                    | SessionEvent::State(_)
                    | SessionEvent::Inband(_)
                    | SessionEvent::Tmux(_),
                ) => {}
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

    #[cfg(unix)]
    #[test]
    fn test_shells_do_not_write_to_shell_history() {
        if !std::path::Path::new("/bin/bash").is_file() {
            return;
        }
        let home = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            home.path().join(".bashrc"),
            "HISTSIZE=1000\nHISTFILESIZE=2000\n",
        )
        .expect("write .bashrc");
        let spec = SpawnSpec {
            exec: "/bin/bash".into(),
            args: vec!["-i".into()],
            cwd: Some(home.path().to_path_buf()),
            env: vec![
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("HOME".into(), home.path().as_os_str().to_os_string()),
                ("TERM".into(), "xterm-256color".into()),
            ],
            cols: 80,
            rows: 24,
        };
        let mut c = LocalSession::spawn_spec(spec).expect("spawn bash");
        c.session.write(b"echo hi\nexit\n");
        while let Some(ev) = c.events.recv() {
            if matches!(ev, SessionEvent::End(_)) {
                break;
            }
        }
        assert!(
            !home.path().join(".bash_history").exists(),
            "unit tests must not write to .bash_history"
        );
    }
}
