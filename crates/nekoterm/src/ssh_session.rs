//! SSH shells as GUI sessions: the same `Session` / `EventSource` pair the
//! local PTY uses, so the terminal view cannot tell them apart.

use crate::session::{Connected, EventSource, Session, SessionEnd, SessionEvent};
use bytes::Bytes;
use nekoterm_core::ssh::{ShellEnd, ShellEvent, ShellSession, SshConnection, runtime};
use std::sync::Arc;
use tokio::sync::mpsc;

/// Wraps a shell. Dropping it closes the channel and, when it was the last
/// user, the connection (the shell owns an `Arc<SshConnection>`).
pub struct SshSession {
    shell: ShellSession,
    /// Unbounded hand-off so `write` never blocks the UI thread; a task
    /// forwards in order into the shell's bounded queue.
    input: mpsc::UnboundedSender<Bytes>,
}

impl Session for SshSession {
    fn write(&self, data: &[u8]) {
        let _ = self.input.send(Bytes::copy_from_slice(data));
    }

    fn resize(&self, cols: u16, rows: u16) {
        self.shell.resize(cols, rows);
    }

    fn close(&self) {
        self.shell.close();
    }
}

struct SshEvents(mpsc::Receiver<ShellEvent>);

impl EventSource for SshEvents {
    fn recv(&mut self) -> Option<SessionEvent> {
        match self.0.blocking_recv()? {
            ShellEvent::Data(b) => Some(SessionEvent::Output(b)),
            ShellEvent::End(e) => Some(SessionEvent::End(map_end(e))),
        }
    }
}

pub fn map_end(e: ShellEnd) -> SessionEnd {
    match e {
        ShellEnd::Exited(c) => SessionEnd::Exited(c),
        ShellEnd::Signaled(s) => SessionEnd::Signaled(s),
        ShellEnd::ClosedByRemote => SessionEnd::ClosedByRemote,
        ShellEnd::ClosedLocally => SessionEnd::ClosedLocally,
        ShellEnd::Lost(nekoterm_core::ssh::SshError::ConnectionLost(m)) => SessionEnd::Lost(m),
        ShellEnd::Lost(e) => SessionEnd::Lost(e.to_string()),
    }
}

/// Open the login shell on an established connection.
pub async fn open(
    conn: &Arc<SshConnection>,
    cols: u16,
    rows: u16,
) -> Result<Connected, nekoterm_core::ssh::SshError> {
    let mut opts = conn.shell_defaults();
    opts.cols = cols;
    opts.rows = rows;
    let (shell, rx) = conn.open_shell_owned(&opts).await?;
    let (input, mut input_rx) = mpsc::unbounded_channel::<Bytes>();
    let tx = shell.input_tx.clone();
    runtime::spawn(async move {
        while let Some(b) = input_rx.recv().await {
            if tx.send(b).await.is_err() {
                break;
            }
        }
    })?;
    Ok(Connected {
        session: Arc::new(SshSession { shell, input }),
        events: Box::new(SshEvents(rx)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_core::ssh::SshError;

    #[test]
    fn ends_map_without_losing_the_reason() {
        assert_eq!(map_end(ShellEnd::Exited(3)), SessionEnd::Exited(3));
        assert_eq!(
            map_end(ShellEnd::Signaled("KILL".into())),
            SessionEnd::Signaled("KILL".into())
        );
        assert_eq!(
            map_end(ShellEnd::Lost(SshError::ConnectionLost("early eof".into()))),
            SessionEnd::Lost("early eof".into())
        );
        assert!(map_end(ShellEnd::Exited(0)).is_clean());
        assert!(map_end(ShellEnd::ClosedLocally).is_clean());
        for e in [
            ShellEnd::Exited(1),
            ShellEnd::Signaled("TERM".into()),
            ShellEnd::ClosedByRemote,
            ShellEnd::Lost(SshError::Cancelled),
        ] {
            assert!(!map_end(e).is_clean());
        }
    }
}
