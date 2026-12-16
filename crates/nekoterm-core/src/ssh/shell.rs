//! An interactive shell (or startup command) on a session channel.
//!
//! Same shape as the local PTY [`crate::Session`]: a handle with a bounded
//! input queue, `resize` and `close`, plus a bounded receiver of events.
//!
//! Backpressure is per channel and real (see [`super::flow`]): output is queued by a
//! drain task, and window is handed back to the server only when a frame has been
//! delivered to the events receiver. A consumer that stops reading therefore stops this
//! shell's remote sender after the 4 MiB window, and nothing else on the connection:
//! other shells, forwards, keystrokes and keepalives keep working. Input, resize and
//! close use their own queues and are never behind output.

use super::agent_forward::AgentForward;
use super::error::SshError;
use super::flow::{Item, Pipe};
use super::x11::X11Forwarder;
use bytes::Bytes;
use russh::client::Msg;
use russh::{Channel, ChannelMsg};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{Notify, mpsc, watch};

/// Output frames buffered between the SSH reader and the consumer.
const OUT_CHANNEL: usize = 8;
const IN_CHANNEL: usize = 256;

/// Why a shell ended. Every shell produces exactly one of these, as its last event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellEnd {
    /// The remote command exited with this status.
    Exited(i32),
    /// The remote process was killed by this signal (`TERM`, `KILL`, ...). Never reported as a code.
    Signaled(String),
    /// The server closed the channel without sending an exit status.
    ClosedByRemote,
    /// We closed it (`close()` or dropping the session) and the close was sent.
    ClosedLocally,
    /// The connection went away before the remote side said it was done.
    Lost(SshError),
}

impl ShellEnd {
    /// A clean exit (status 0) or a close we asked for: the tab may close by itself.
    pub fn is_clean(&self) -> bool {
        matches!(self, ShellEnd::Exited(0) | ShellEnd::ClosedLocally)
    }
}

impl std::fmt::Display for ShellEnd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ShellEnd::Exited(c) => write!(f, "remote shell exited with status {c}"),
            ShellEnd::Signaled(s) => write!(f, "remote process killed by signal {s}"),
            ShellEnd::ClosedByRemote => write!(f, "closed by the remote side"),
            ShellEnd::ClosedLocally => write!(f, "closed"),
            ShellEnd::Lost(e) => write!(f, "{e}"),
        }
    }
}

#[derive(Debug)]
pub enum ShellEvent {
    /// Terminal output, in order.
    Data(Bytes),
    /// Terminal event: the shell is over, and why. Nothing follows it.
    End(ShellEnd),
    /// The server did not accept these bookmark environment variables (sent as the shell opened;
    /// the first event when there is one). Names only: they come from the user's own bookmark.
    EnvRefused(Vec<String>),
}

#[derive(Debug, Clone)]
pub struct ShellOptions {
    /// Request a PTY. Without one (`false`) the output is the raw byte stream.
    pub pty: bool,
    pub term: String,
    pub cols: u16,
    pub rows: u16,
    pub env: Vec<(String, String)>,
    /// Run this instead of the login shell.
    pub command: Option<String>,
}

impl Default for ShellOptions {
    fn default() -> Self {
        ShellOptions {
            pty: true,
            term: "xterm-256color".into(),
            cols: 80,
            rows: 24,
            env: Vec::new(),
            command: None,
        }
    }
}

enum Ctl {
    Resize(u16, u16),
    Close,
}

#[derive(Default)]
struct KeepSlot {
    ended: bool,
    owner: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

fn lock_keep(m: &Mutex<KeepSlot>) -> std::sync::MutexGuard<'_, KeepSlot> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The write side of a running shell. Dropping it closes the channel (and
/// releases the connection when it was the last user of it).
pub struct ShellSession {
    _keep: Arc<Mutex<KeepSlot>>,
    /// Bounded input queue; `send().await` from async code, `blocking_send` from threads.
    pub input_tx: mpsc::Sender<Bytes>,
    ctl: mpsc::UnboundedSender<Ctl>,
}

impl ShellSession {
    /// Queue input without waiting. Returns false when the queue is full or the shell is gone.
    pub fn try_write(&self, data: Bytes) -> bool {
        self.input_tx.try_send(data).is_ok()
    }

    pub async fn write(&self, data: Bytes) -> bool {
        self.input_tx.send(data).await.is_ok()
    }

    /// Send a window-change request. Never blocks.
    pub fn resize(&self, cols: u16, rows: u16) {
        let _ = self.ctl.send(Ctl::Resize(cols, rows));
    }

    /// Close the channel (the remote shell gets SIGHUP). Safe to call repeatedly. The request
    /// goes through its own queue, so it is processed even while input is blocked on a full
    /// remote window.
    pub fn close(&self) {
        let _ = self.ctl.send(Ctl::Close);
    }

    /// Keep `owner` (typically an `Arc<SshConnection>` or a `SharedSshLease`) alive while this shell lives.
    pub fn with_owner(self, owner: Arc<dyn std::any::Any + Send + Sync>) -> ShellSession {
        {
            let mut slot = lock_keep(&self._keep);
            if !slot.ended {
                slot.owner = Some(owner);
            }
        }
        self
    }

    #[cfg(test)]
    pub(crate) fn dummy_for_test(input_tx: mpsc::Sender<Bytes>) -> ShellSession {
        let (ctl, _rx) = mpsc::unbounded_channel();
        ShellSession {
            _keep: Arc::new(Mutex::new(KeepSlot::default())),
            input_tx,
            ctl,
        }
    }
}

impl Drop for ShellSession {
    fn drop(&mut self) {
        self.close();
        let owner = {
            let mut slot = lock_keep(&self._keep);
            slot.ended = true;
            slot.owner.take()
        };
        drop(owner);
    }
}

/// Replies still owed to requests on one channel that timed out. A reply has no id: the next
/// answer read would be taken for the next request's. So each timed-out request is counted, and
/// that many answers are read and dropped before the next one is believed.
#[derive(Default)]
pub(crate) struct LateReplies(usize);

/// Wait for the answer to a request: `Ok(Some(true))` success, `Ok(Some(false))` the server
/// refused it, an error when the channel went away first, and `Ok(None)` when the server did not
/// answer in time (and `late`
/// then owes that answer). For the optional requests (X11, agent forwarding) that a refusal does
/// not fail the shell: a silence is treated as a refusal there.
pub(crate) async fn request_reply_within(
    ch: &mut Channel<Msg>,
    what: &str,
    late: &mut LateReplies,
) -> Result<Option<bool>, SshError> {
    let owed = &mut late.0;
    let wait = async {
        loop {
            match ch.wait().await {
                Some(ChannelMsg::Success | ChannelMsg::Failure) if *owed > 0 => *owed -= 1,
                Some(ChannelMsg::Success) => return Ok(true),
                Some(ChannelMsg::Failure) => return Ok(false),
                Some(ChannelMsg::Close) | None => {
                    return Err(SshError::Channel(format!(
                        "channel closed during {what} request"
                    )));
                }
                Some(_) => {}
            }
        }
    };
    // A server that never answers must not hold the caller (and its channel) until a keepalive
    // kills the whole connection, which never happens with keepalives off.
    let answered = tokio::time::timeout(REQUEST_REPLY_TIMEOUT, wait).await;
    match answered {
        Ok(r) => r.map(Some),
        Err(_) => {
            late.0 += 1;
            Ok(None)
        }
    }
}

/// How long the server may take to answer a channel open (session, direct-tcpip). Short under
/// test so the timeout path can run.
pub(crate) const CHANNEL_OPEN_TIMEOUT: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(1500)
} else {
    std::time::Duration::from_secs(30)
};

/// How long after the timeout a channel open that finally succeeds is still closed again.
const LATE_OPEN_GRACE: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_secs(3)
} else {
    std::time::Duration::from_secs(120)
};

/// Run a channel open with a limit: `None` when the server did not answer in time. The open is
/// not cancelled by the timeout (a request that was sent cannot be taken back, and the server
/// may open the channel after all). The whole life of the open is in one spawned task, which
/// ends by itself after [`CHANNEL_OPEN_TIMEOUT`] + [`LATE_OPEN_GRACE`] whatever the caller does:
/// if the channel arrives and nobody waits for it any more (the caller timed out, or was dropped
/// because its tab or task went away) the task closes it, so the server is not left holding an
/// open channel and the connection handle is not held for ever.
pub(crate) async fn open_bounded<F>(open: F) -> Option<Result<Channel<Msg>, russh::Error>>
where
    F: std::future::Future<Output = Result<Channel<Msg>, russh::Error>> + Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        if let Ok(r) = tokio::time::timeout(CHANNEL_OPEN_TIMEOUT + LATE_OPEN_GRACE, open).await
            && let Err(Ok(ch)) = tx.send(r)
        {
            let _ = ch.close().await;
        }
    });
    match tokio::time::timeout(CHANNEL_OPEN_TIMEOUT, rx).await {
        Ok(Ok(r)) => Some(r),
        // The task ended without an answer (panic, or runtime shutdown): the connection is going.
        Ok(Err(_)) => Some(Err(russh::Error::SendError)),
        Err(_) => None,
    }
}

/// How long the server may take to answer a channel request (pty, shell, exec, x11, agent
/// forwarding). Short under test so the timeout path can run.
pub(crate) const REQUEST_REPLY_TIMEOUT: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(1500)
} else {
    std::time::Duration::from_secs(30)
};

pub(crate) async fn expect_reply(ch: &mut Channel<Msg>, what: &str) -> Result<(), SshError> {
    expect_reply_after(ch, what, &mut LateReplies::default()).await
}

/// [`expect_reply`] on a channel that may still owe answers to earlier timed-out requests.
async fn expect_reply_after(
    ch: &mut Channel<Msg>,
    what: &str,
    late: &mut LateReplies,
) -> Result<(), SshError> {
    let answer = request_reply_within(ch, what, late).await?;
    if answer.ok_or_else(|| {
        SshError::Channel(format!(
            "no answer to the {what} request within {REQUEST_REPLY_TIMEOUT:?}"
        ))
    })? {
        Ok(())
    } else {
        Err(SshError::Channel(format!(
            "server refused the {what} request"
        )))
    }
}

pub(crate) async fn start(
    mut channel: Channel<Msg>,
    opts: &ShellOptions,
    loss: watch::Receiver<Option<SshError>>,
    torn_down: Arc<AtomicBool>,
    x11: Option<&X11Forwarder>,
    agent_forward: Option<&AgentForward>,
) -> Result<(ShellSession, mpsc::Receiver<ShellEvent>), SshError> {
    // Any failure of the requests (refusal, silence, lost connection) closes the channel: a
    // channel dropped without a close stays open on the server.
    let (x11_grant, agent_grant, env_refused) =
        match setup_requests(&mut channel, opts, x11, agent_forward).await {
            Ok(g) => g,
            Err(e) => {
                let _ = channel.close().await;
                return Err(e);
            }
        };
    start_io(
        channel,
        loss,
        torn_down,
        x11_grant,
        agent_grant,
        env_refused,
    )
}

type Grants = (
    Option<super::x11::X11Grant>,
    Option<super::agent_forward::AgentForwardGrant>,
    Vec<String>,
);

/// The notice for bookmark environment variables the server did not accept (sshd takes only the
/// names its `AcceptEnv` lists). `None` when every one was accepted.
pub fn env_refused_text(names: &[String]) -> Option<String> {
    const SHOWN: usize = 5;
    if names.is_empty() {
        return None;
    }
    let mut list = names
        .iter()
        .take(SHOWN)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    if names.len() > SHOWN {
        list.push_str(&format!(" and {} more", names.len() - SHOWN));
    }
    let (noun, pronoun) = if names.len() == 1 {
        ("variable", "it")
    } else {
        ("variables", "them")
    };
    Some(format!(
        "The server did not accept the environment {noun} {list}. It only takes names its AcceptEnv allows; the shell runs without {pronoun}."
    ))
}

/// pty, X11, agent forwarding, environment and the shell or command request, each answered.
async fn setup_requests(
    channel: &mut Channel<Msg>,
    opts: &ShellOptions,
    x11: Option<&X11Forwarder>,
    agent_forward: Option<&AgentForward>,
) -> Result<Grants, SshError> {
    use russh::Pty;
    let mut late = LateReplies::default();
    if opts.pty {
        channel
            .request_pty(
                true,
                &opts.term,
                u32::from(opts.cols),
                u32::from(opts.rows),
                0,
                0,
                &[(Pty::IUTF8, 1)],
            )
            .await
            .map_err(SshError::from)?;
        expect_reply_after(channel, "pty", &mut late).await?;
    }
    // X11 forwarding is requested after the pty and before the shell or command, as OpenSSH does.
    // A refusal by the server is a notice (events and status), not an error.
    let x11_grant = match x11 {
        Some(f) => f.begin_session(channel, &mut late).await?,
        None => None,
    };
    // Agent forwarding is requested only when explicitly enabled for the connection; a refusal or
    // unavailable local agent records a notice and never fails the shell.
    let agent_grant = match agent_forward {
        Some(f) => f.begin_session(channel, &mut late).await?,
        None => None,
    };
    // Servers refuse most variables, which is no error for the shell but the user should hear of
    // it: each request asks for an answer, and the names that were not accepted are reported.
    let mut env_refused = Vec::new();
    for (k, v) in &opts.env {
        channel
            .set_env(true, k.clone(), v.clone())
            .await
            .map_err(SshError::from)?;
    }
    let mut unasked = opts.env.len();
    for (k, _) in &opts.env {
        unasked -= 1;
        match request_reply_within(channel, "env", &mut late).await? {
            Some(true) => {}
            Some(false) => env_refused.push(k.clone()),
            None => {
                // No answer in time: this one and every later one are reported, and their
                // answers (if they come) are read and dropped before the next request's.
                env_refused.push(k.clone());
                late.0 += unasked;
                env_refused.extend(
                    opts.env
                        .iter()
                        .skip(opts.env.len() - unasked)
                        .map(|(k, _)| k.clone()),
                );
                break;
            }
        }
    }
    match &opts.command {
        Some(cmd) => channel
            .exec(true, cmd.clone().into_bytes())
            .await
            .map_err(SshError::from)?,
        None => channel.request_shell(true).await.map_err(SshError::from)?,
    }
    expect_reply_after(
        channel,
        if opts.command.is_some() {
            "exec"
        } else {
            "shell"
        },
        &mut late,
    )
    .await?;
    Ok((x11_grant, agent_grant, env_refused))
}

fn start_io(
    channel: Channel<Msg>,
    loss: watch::Receiver<Option<SshError>>,
    torn_down: Arc<AtomicBool>,
    x11_grant: Option<super::x11::X11Grant>,
    agent_grant: Option<super::agent_forward::AgentForwardGrant>,
    env_refused: Vec<String>,
) -> Result<(ShellSession, mpsc::Receiver<ShellEvent>), SshError> {
    let (out_tx, out_rx) = mpsc::channel(OUT_CHANNEL);
    let (input_tx, mut input_rx) = mpsc::channel::<Bytes>(IN_CHANNEL);
    let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel::<Ctl>();
    let (read, write) = channel.split();
    let write = Arc::new(write);
    let pipe = Arc::new(Pipe::start(read, write.clone()));
    // Set by the writer when local close begins, so a racing peer EOF is still "closed by us".
    let closed_by_us = Arc::new(AtomicBool::new(false));
    let closed_flag = closed_by_us.clone();
    let local_close = Arc::new(Notify::new());
    let (local_close_w, pipe_w) = (local_close.clone(), pipe.clone());
    let keep = Arc::new(Mutex::new(KeepSlot::default()));
    let keep_r = keep.clone();

    // Writer: input, resize, close. Separate from the reader so a stalled consumer never
    // blocks keystrokes or resizes, and watching the control queue *while* a write waits for
    // remote window, so a close is never stuck behind input the server is not accepting.
    tokio::spawn(async move {
        let mut closing = false;
        'outer: loop {
            tokio::select! {
                biased;
                c = ctl_rx.recv() => match c {
                    Some(Ctl::Resize(c, r)) => { let _ = write.window_change(u32::from(c), u32::from(r), 0, 0).await; }
                    Some(Ctl::Close) | None => { closing = true; break; }
                },
                d = input_rx.recv() => match d {
                    Some(d) => {
                        let send = write.data_bytes(d);
                        tokio::pin!(send);
                        loop {
                            tokio::select! {
                                r = &mut send => {
                                    if r.is_err() { break 'outer; }
                                    break;
                                }
                                c = ctl_rx.recv() => match c {
                                    Some(Ctl::Resize(c, r)) => { let _ = write.window_change(u32::from(c), u32::from(r), 0, 0).await; }
                                    Some(Ctl::Close) | None => { closing = true; break 'outer; }
                                },
                            }
                        }
                    }
                    None => { let _ = write.eof().await; break; }
                },
            }
        }
        if closing {
            // Mark local close *before* awaiting `write.close()` so a fast peer EOF triggered by
            // `SSH_MSG_CHANNEL_CLOSE` cannot race ahead of the store and misclassify as remote.
            closed_by_us.store(true, Ordering::SeqCst);
            let _ = write.close().await;
            pipe_w.stop();
            local_close_w.notify_one();
        }
    });

    tokio::spawn(async move {
        // Forwarding stays on for as long as this session does.
        let _x11 = x11_grant;
        let _agent = agent_grant;
        if !env_refused.is_empty() {
            let _ = out_tx.send(ShellEvent::EnvRefused(env_refused)).await;
        }
        let mut code: Option<i32> = None;
        let mut signal: Option<String> = None;
        let mut consumer_gone = false;
        loop {
            // After we close the channel ourselves russh never delivers the peer's close, so stop waiting.
            let item = tokio::select! {
                i = pipe.next() => i,
                () = local_close.notified() => Item::End,
            };
            match item {
                Item::Data(data) | Item::Ext(data) => {
                    let n = data.len();
                    tokio::select! {
                        r = out_tx.send(ShellEvent::Data(data)) => {
                            if r.is_err() {
                                consumer_gone = true;
                                break;
                            }
                            // Delivered to the consumer: only now does the server get its window back.
                            pipe.consumed(n);
                        }
                        () = local_close.notified() => break,
                    }
                }
                Item::ExitStatus(s) => code = Some(i32::try_from(s).unwrap_or(i32::MAX)),
                Item::ExitSignal(s) => signal = Some(s),
                Item::Eof => {}
                Item::End => break,
            }
        }
        if consumer_gone {
            let owner = {
                let mut slot = lock_keep(&keep_r);
                slot.ended = true;
                slot.owner.take()
            };
            drop(owner);
            return;
        }
        let facts = EndFacts {
            signal,
            code,
            closed_locally: closed_flag.load(Ordering::SeqCst),
            torn_down_locally: torn_down.load(Ordering::SeqCst),
            peer_closed: pipe.peer_closed(),
        };
        let end = match classify_end(facts) {
            Verdict::Known(end) => end,
            Verdict::TransportEnded => {
                // The channel ended with no exit status and no close from either side: russh dropped
                // it with its connection. That is a lost link whether or not the connection-level
                // signal has arrived yet; the wait below is only for the error text it carries.
                let mut loss = loss;
                let detail = tokio::time::timeout(LOSS_DETAIL_WAIT, async {
                    loop {
                        if let Some(e) = loss.borrow().clone() {
                            return Some(e);
                        }
                        if loss.changed().await.is_err() {
                            return loss.borrow().clone();
                        }
                    }
                })
                .await
                .ok()
                .flatten();
                ShellEnd::Lost(detail.unwrap_or_else(unreported_loss))
            }
        };
        // The shell is over: it no longer holds the connection, whether X11 forwarding was armed
        // on it or not, so `lease_count()` drops as soon as it exits. A shell that ended with X11
        // armed used to keep its lease until the tab closed, so a "session ended" tab held the
        // transport (and its tunnels and X11 windows) open. When this was the last lease the
        // connection disconnects, which closes the X11 channels; otherwise the caller's end
        // handler stops forwarding on the still-live connection (`x11_halt()`).
        drop(_x11);
        drop(_agent);
        let owner = {
            let mut slot = lock_keep(&keep_r);
            slot.ended = true;
            slot.owner.take()
        };
        drop(owner);
        let _ = out_tx.send(ShellEvent::End(end)).await;
    });

    Ok((
        ShellSession {
            _keep: keep,
            input_tx,
            ctl: ctl_tx,
        },
        out_rx,
    ))
}

/// What is known, as facts, when a shell's channel has ended.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct EndFacts {
    /// The remote process was killed by this signal.
    pub signal: Option<String>,
    /// The remote command's exit status.
    pub code: Option<i32>,
    /// We began closing the channel (`close()` or dropping the session).
    pub closed_locally: bool,
    /// The connection under the channel was taken down on purpose by this side (`disconnect`: pool
    /// eviction, close-all, a last lease ending). No peer close arrives then either.
    pub torn_down_locally: bool,
    /// The server sent an explicit channel close message.
    pub peer_closed: bool,
}

/// The outcome of [`classify_end`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// The end is decided by what was observed.
    Known(ShellEnd),
    /// The channel ended with no exit status, no close from either side: its transport went away.
    TransportEnded,
}

/// Decide how a shell ended from tracked facts only, in this order: a signal, an exit status, our
/// own close, the server's close message. A channel that ended with none of these lost its transport.
pub(crate) fn classify_end(f: EndFacts) -> Verdict {
    if let Some(s) = f.signal {
        return Verdict::Known(ShellEnd::Signaled(s));
    }
    if let Some(c) = f.code {
        return Verdict::Known(ShellEnd::Exited(c));
    }
    if f.closed_locally || f.torn_down_locally {
        return Verdict::Known(ShellEnd::ClosedLocally);
    }
    if f.peer_closed {
        return Verdict::Known(ShellEnd::ClosedByRemote);
    }
    Verdict::TransportEnded
}

/// How long a lost transport is given to report its error text. Only the wording waits for this;
/// the shell is already known to be lost, so a missing text never turns it into a clean close.
const LOSS_DETAIL_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

/// The error for a lost link whose cause was not reported in time.
fn unreported_loss() -> SshError {
    SshError::ConnectionLost("the connection ended without the server closing the session".into())
}

#[cfg(test)]
mod tests {
    #[test]
    fn refused_environment_variables_are_named_in_one_notice() {
        use super::env_refused_text;
        assert_eq!(env_refused_text(&[]), None);
        let one = env_refused_text(&["EDITOR".to_string()]).expect("notice");
        assert!(
            one.contains("variable EDITOR.") && one.contains("AcceptEnv"),
            "{one}"
        );
        assert!(one.ends_with("without it."), "{one}");
        let names: Vec<String> = (1..=7).map(|i| format!("V{i}")).collect();
        let many = env_refused_text(&names).expect("notice");
        assert!(
            many.contains("variables V1, V2, V3, V4, V5 and 2 more."),
            "{many}"
        );
        assert!(
            !many.contains("V6") && many.ends_with("without them."),
            "{many}"
        );
    }
    use super::*;

    #[test]
    fn a_signal_wins_over_an_exit_status_and_closes() {
        let f = EndFacts {
            signal: Some("KILL".into()),
            code: Some(1),
            closed_locally: true,
            torn_down_locally: false,
            peer_closed: true,
        };
        assert_eq!(
            classify_end(f),
            Verdict::Known(ShellEnd::Signaled("KILL".into()))
        );
    }

    #[test]
    fn an_exit_status_wins_over_closes() {
        let f = EndFacts {
            code: Some(3),
            closed_locally: true,
            peer_closed: true,
            ..EndFacts::default()
        };
        assert_eq!(classify_end(f), Verdict::Known(ShellEnd::Exited(3)));
    }

    #[test]
    fn our_own_close_is_closed_locally_even_if_the_peer_close_raced_in() {
        let f = EndFacts {
            closed_locally: true,
            peer_closed: true,
            ..EndFacts::default()
        };
        assert_eq!(classify_end(f), Verdict::Known(ShellEnd::ClosedLocally));
    }

    #[test]
    fn a_connection_we_tore_down_ourselves_is_never_lost() {
        let f = EndFacts {
            torn_down_locally: true,
            ..EndFacts::default()
        };
        assert_eq!(classify_end(f), Verdict::Known(ShellEnd::ClosedLocally));
    }

    #[test]
    fn a_close_message_from_the_server_is_closed_by_remote() {
        let f = EndFacts {
            peer_closed: true,
            ..EndFacts::default()
        };
        assert_eq!(classify_end(f), Verdict::Known(ShellEnd::ClosedByRemote));
    }

    #[test]
    fn a_channel_that_ended_with_no_status_and_no_close_lost_its_transport() {
        assert_eq!(classify_end(EndFacts::default()), Verdict::TransportEnded);
    }
}
