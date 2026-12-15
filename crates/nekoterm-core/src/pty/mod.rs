//! Local pty sessions. The public types ([`State`], [`Event`], [`SpawnOptions`],
//! [`Session`]) and the lifecycle contract are the same on every platform;
//! one backend module per OS implements them:
//!
//! * `unix.rs` (+ `unix_spawn.rs`): `openpty`, `fork`/`exec`, `poll(2)`, pidfd.
//! * `windows.rs` (+ `win_cmdline.rs`): ConPTY (`CreatePseudoConsole`).
//!
//! Lifecycle: one explicit [`State`] guarded by one mutex. `Running` becomes
//! `Closing` when somebody asks us to close (explicit `kill()`, `Drop`, or the
//! event receiver going away), and finally one of `Exited`, `Signaled`,
//! `Terminated`, `Closed` (we closed it), `Failed` (the reader could not
//! continue). Exactly one backend thread reaps / waits for the child and sends
//! exactly one [`Event::Exit`] carrying the final state, after all output.
//! The output channel is bounded ([`OUT_CHANNEL`] frames): a consumer that stops
//! reading stops the reader, which is the backpressure. Output coalescing
//! (`coalesce.rs`) is shared.
//!
//! # Exit status mapping
//!
//! * Unix: normal exit -> `Exited(status)`, death by signal -> `Signaled(sig)`.
//! * Windows: there are no signals, so `Signaled` is never produced. An exit
//!   code that is an NTSTATUS error (`0xC0000000..=0xCFFFFFFF`, for example
//!   `0xC000013A` STATUS_CONTROL_C_EXIT, `0xC0000005` access violation, as
//!   returned for a process killed by an unhandled exception or by Ctrl+C
//!   without a handler) -> `Terminated(code)`. Every other code ->
//!   `Exited(code as i32)` (so `exit(-1)` is `Exited(-1)`).
//!   Closing the session ourselves is always `Closed`, whatever the code.

use bytes::Bytes;
use std::time::Duration;
use tokio::sync::mpsc;

pub(crate) mod coalesce;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
mod unix_spawn;

// The bounded start-directory and PATH checks and their bookkeeping. Compiled everywhere so tests run on every
// target; the spawn paths and the app use them at run time.
pub(crate) mod dir_check;
pub use dir_check::{CwdFallback, DirCheck, answer_within, is_dir_bounded, stuck_checks_full};
#[cfg(unix)]
pub use unix::Session;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{ConptySource, Session, conpty_source};

// The Windows lifecycle engine (state machine, threads, close sequence) without the Win32
// calls. Compiled everywhere so its tests run on Linux against a fake console and process.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) mod win_pump;

// Pure Windows command-line / environment construction. Compiled everywhere so
// its tests run on Linux; only the Windows backend uses it at run time.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) mod win_cmdline;

// PE header `Machine` reader for the sideload architecture check. Compiled everywhere so its
// tests run on Linux; only the Windows backend uses it at run time.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) mod pe_machine;

/// How long a child may take to die after the polite close request (SIGHUP on
/// Unix, closing the pseudoconsole on Windows) before it is killed outright.
pub const CLOSE_GRACE: Duration = Duration::from_secs(2);
/// Capacity of the pty->consumer frame channel. Bounded: this is the backpressure.
pub(crate) const OUT_CHANNEL: usize = 8;
pub(crate) const IN_CHANNEL: usize = 256;

/// The size a backend is given: at least one column and one row. A transient zero-size
/// layout (a window being created or minimised) must not fail a spawn or a resize on one
/// OS and not the other, so both backends clamp through this one function.
pub(crate) fn clamp_size(cols: u16, rows: u16) -> (u16, u16) {
    (cols.max(1), rows.max(1))
}

/// Where a session is in its life. `Running` and `Closing` are transient; the
/// rest are final and exactly one of them is delivered in [`Event::Exit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Running,
    /// Closing was requested (kill, drop, or the receiver went away); the child is not reaped yet.
    Closing,
    /// The child exited with this status.
    Exited(i32),
    /// Unix only: the child was killed by this signal. Never reported as an exit code.
    Signaled(i32),
    /// Windows only: the process ended with an NTSTATUS error code (`0xC...`),
    /// i.e. it crashed or was terminated abnormally. Never produced on Unix.
    Terminated(u32),
    /// We closed it (kill / drop / receiver gone) and it has been reaped.
    Closed,
    /// The session broke (reader failure, lost exit status); the text says why.
    Failed(String),
}

impl State {
    pub fn is_final(&self) -> bool {
        !matches!(self, State::Running | State::Closing)
    }

    /// Exit code, only for a normal exit.
    pub fn code(&self) -> Option<i32> {
        match self {
            State::Exited(c) => Some(*c),
            _ => None,
        }
    }

    /// Signal number, only for a signal death (Unix).
    pub fn signal(&self) -> Option<i32> {
        match self {
            State::Signaled(s) => Some(*s),
            _ => None,
        }
    }

    /// Map a Windows process exit code to a final state (see the module docs).
    /// Pure, so it is tested on every platform.
    pub fn from_windows_exit_code(code: u32) -> State {
        if (code & 0xF000_0000) == 0xC000_0000 {
            State::Terminated(code)
        } else {
            State::Exited(code as i32)
        }
    }
}

pub enum Event {
    Data(Bytes),
    /// The last event of every session; its state is final. Nothing follows.
    Exit(State),
}

impl Event {
    pub(crate) fn into_session_event(self) -> crate::stream::SessionEvent {
        match self {
            Event::Data(b) => crate::stream::SessionEvent::Data(b),
            Event::Exit(s) => crate::stream::SessionEvent::End(s.into()),
        }
    }
}

/// Internal event target shared by the PTY backends so `stream::spawn_pty` can emit
/// `SessionEvent` directly without an intermediate `pty-events` forwarding thread.
#[derive(Clone)]
pub(crate) enum EventSink {
    Pty(mpsc::Sender<Event>),
    Stream(mpsc::Sender<crate::stream::SessionEvent>),
}

pub(crate) enum EventPermit<'a> {
    Pty(mpsc::Permit<'a, Event>),
    Stream(mpsc::Permit<'a, crate::stream::SessionEvent>),
}

impl EventPermit<'_> {
    pub(crate) fn send(self, ev: Event) {
        match self {
            EventPermit::Pty(p) => p.send(ev),
            EventPermit::Stream(p) => p.send(ev.into_session_event()),
        }
    }
}

pub(crate) enum TrySendEventError {
    Full(Event),
    Closed,
}

impl EventSink {
    pub(crate) fn try_send(&self, ev: Event) -> Result<(), TrySendEventError> {
        match self {
            EventSink::Pty(tx) => match tx.try_reserve() {
                Ok(permit) => {
                    permit.send(ev);
                    Ok(())
                }
                Err(mpsc::error::TrySendError::Full(())) => Err(TrySendEventError::Full(ev)),
                Err(mpsc::error::TrySendError::Closed(())) => Err(TrySendEventError::Closed),
            },
            EventSink::Stream(tx) => match tx.try_reserve() {
                Ok(permit) => {
                    permit.send(ev.into_session_event());
                    Ok(())
                }
                Err(mpsc::error::TrySendError::Full(())) => Err(TrySendEventError::Full(ev)),
                Err(mpsc::error::TrySendError::Closed(())) => Err(TrySendEventError::Closed),
            },
        }
    }

    pub(crate) async fn reserve(&self) -> Result<EventPermit<'_>, ()> {
        match self {
            EventSink::Pty(tx) => tx.reserve().await.map(EventPermit::Pty).map_err(|_| ()),
            EventSink::Stream(tx) => tx.reserve().await.map(EventPermit::Stream).map_err(|_| ()),
        }
    }

    pub(crate) async fn closed(&self) {
        match self {
            EventSink::Pty(tx) => tx.closed().await,
            EventSink::Stream(tx) => tx.closed().await,
        }
    }
}

/// A stream session's first event says the start folder was not used (a pty-event session has no
/// such event; it reads [`CwdFallback`] from the session). Called before the first byte is
/// read, on a channel nothing has been sent on yet.
#[cfg_attr(not(any(unix, windows)), allow(dead_code))]
pub(crate) fn announce_cwd_fallback(out: &EventSink, fallback: Option<&CwdFallback>) {
    let (EventSink::Stream(tx), Some(fb)) = (out, fallback) else {
        return;
    };
    let _ = tx.try_send(crate::stream::SessionEvent::Notice(crate::stream::Notice {
        kind: crate::stream::NoticeKind::StartFolderUnavailable,
        text: fb.notice_text(),
    }));
}

/// Options for `Session::spawn_with`.
#[derive(Debug, Clone, Copy, Default)]
pub struct SpawnOptions {
    /// Unix: do not use pidfd even if the kernel has it: check the child with a 100 ms waitpid tick.
    /// Ignored on Windows.
    pub poll_fallback: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_sizes_are_clamped_to_one() {
        assert_eq!(clamp_size(0, 0), (1, 1));
        assert_eq!(clamp_size(0, 24), (1, 24));
        assert_eq!(clamp_size(80, 0), (80, 1));
        assert_eq!(clamp_size(80, 24), (80, 24));
        assert_eq!(clamp_size(u16::MAX, u16::MAX), (u16::MAX, u16::MAX));
    }

    #[test]
    fn windows_exit_codes_map_to_states() {
        assert_eq!(State::from_windows_exit_code(0), State::Exited(0));
        assert_eq!(State::from_windows_exit_code(7), State::Exited(7));
        assert_eq!(
            State::from_windows_exit_code(0xFFFF_FFFF),
            State::Exited(-1)
        );
        assert_eq!(
            State::from_windows_exit_code(0xC000_013A),
            State::Terminated(0xC000_013A)
        );
        assert_eq!(
            State::from_windows_exit_code(0xC000_0005),
            State::Terminated(0xC000_0005)
        );
        assert_eq!(
            State::from_windows_exit_code(0x4000_0000),
            State::Exited(0x4000_0000)
        );
    }
}
