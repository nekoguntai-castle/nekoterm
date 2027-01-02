//! Bounded non-interactive SSH `exec` channel runner.
//!
//! Runs a single command on a fresh session channel (without a PTY) with:
//! * A wall-clock timeout (default [`DEFAULT_EXEC_TIMEOUT`] = 30 s, hard cap [`MAX_EXEC_TIMEOUT`] = 300 s).
//! * A shared stdout + stderr byte cap (default [`DEFAULT_EXEC_MAX_BYTES`] = 64 KiB, hard cap
//!   [`MAX_EXEC_MAX_BYTES`] = 256 KiB). Once the cap is reached, additional bytes are discarded
//!   without unbounded allocation while window credit continues to be returned off the read path
//!   so a noisy finite command still drains to its exit status.
//! * Cooperative cancellation via an [`AtomicBool`], checked at a short polling interval so client
//!   disconnects or the Kill Switch close the SSH channel immediately.

use super::SshConnection;
use super::error::SshError;
use super::flow::sig_name;
use russh::client::Msg;
use russh::{Channel, ChannelMsg};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use zeroize::Zeroizing;

/// Default wall-clock timeout for a single `exec` command (30 seconds).
pub const DEFAULT_EXEC_TIMEOUT: Duration = Duration::from_secs(30);
/// Hard maximum wall-clock timeout for a single `exec` command (300 seconds).
pub const MAX_EXEC_TIMEOUT: Duration = Duration::from_secs(300);
/// Default total stdout + stderr byte budget (64 KiB).
pub const DEFAULT_EXEC_MAX_BYTES: usize = 64 * 1024;
/// Hard maximum total stdout + stderr byte budget (256 KiB).
pub const MAX_EXEC_MAX_BYTES: usize = 256 * 1024;

const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(50);
const CREDIT_STEP: u32 = 64 * 1024;
const CLOSE_GRACE: Duration = Duration::from_millis(500);

/// Bounds for [`super::SessionChannel::run_exec`] and [`super::SshConnection::exec_command`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecOptions {
    pub timeout: Duration,
    pub max_bytes: usize,
}

impl Default for ExecOptions {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_EXEC_TIMEOUT,
            max_bytes: DEFAULT_EXEC_MAX_BYTES,
        }
    }
}

impl ExecOptions {
    /// Clamp options to safe hard limits (`1 ms..=300 s`, `1..=256 KiB`).
    pub fn normalized(self) -> Self {
        Self {
            timeout: self
                .timeout
                .clamp(Duration::from_millis(1), MAX_EXEC_TIMEOUT),
            max_bytes: self.max_bytes.clamp(1, MAX_EXEC_MAX_BYTES),
        }
    }
}

/// Captured output and termination metadata from a bounded SSH `exec` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecOutput {
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub timed_out: bool,
    pub cancelled: bool,
    pub duration_ms: u64,
    /// The session ended under the channel: the server never closed it.
    pub session_ended: bool,
}

impl ExecOutput {
    pub(crate) fn cancelled(duration_ms: u64) -> Self {
        Self {
            exit_code: None,
            signal: None,
            stdout: Vec::new(),
            stderr: Vec::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            timed_out: false,
            cancelled: true,
            duration_ms,
            session_ended: false,
        }
    }

    pub(crate) fn timed_out(duration_ms: u64) -> Self {
        Self {
            exit_code: None,
            signal: None,
            stdout: Vec::new(),
            stderr: Vec::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            timed_out: true,
            cancelled: false,
            duration_ms,
            session_ended: false,
        }
    }
}

/// The most a command with a secret in its output may print.
const SECRET_MAX_BYTES: usize = 16 * 1024;

/// What [`SshConnection::exec_secret`] returns: the output of a command that prints a secret. The buffers are wiped
/// when dropped, and `Debug` shows their lengths only.
pub struct SecretExecOutput {
    pub exit_code: Option<i32>,
    pub stdout: Zeroizing<Vec<u8>>,
    pub stderr: Zeroizing<Vec<u8>>,
    pub timed_out: bool,
    pub cancelled: bool,
}

impl std::fmt::Debug for SecretExecOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretExecOutput")
            .field("exit_code", &self.exit_code)
            .field("stdout_len", &self.stdout.len())
            .field("stderr_len", &self.stderr.len())
            .field("timed_out", &self.timed_out)
            .field("cancelled", &self.cancelled)
            .finish()
    }
}

impl SshConnection {
    /// [`exec_command`](Self::exec_command) for a command whose output holds a secret (a session key). The output is
    /// collected in buffers that never move, so no copy of it is left behind when they grow, and are wiped on drop.
    /// Copies inside the SSH library itself are outside our reach. A lost connection before the command ended is
    /// not reported apart: the caller sees no exit status.
    pub async fn exec_secret(
        &self,
        command: &str,
        timeout: Duration,
        cancel: Arc<AtomicBool>,
    ) -> Result<SecretExecOutput, SshError> {
        let opts = ExecOptions {
            timeout,
            max_bytes: SECRET_MAX_BYTES,
        }
        .normalized();
        let started = Instant::now();
        let deadline = tokio::time::Instant::now() + opts.timeout;
        let ch = match await_bounded(self.session_channel(), deadline, &cancel).await {
            Bounded::Done(r) => r?,
            Bounded::TimedOut => return Err(SshError::Timeout { stage: "command" }),
            Bounded::Cancelled => return Err(SshError::Cancelled),
        };
        let mut collector = ExecCollector::new_secret(opts.max_bytes);
        collector.stdout.reserve_exact(opts.max_bytes);
        collector.stderr.reserve_exact(opts.max_bytes);
        let sent = AtomicBool::new(false);
        let out = run_collecting(
            ch, None, command, cancel, started, deadline, &sent, collector,
        )
        .await?;
        Ok(SecretExecOutput {
            exit_code: out.exit_code,
            stdout: Zeroizing::new(out.stdout),
            stderr: Zeroizing::new(out.stderr),
            timed_out: out.timed_out,
            cancelled: out.cancelled,
        })
    }
}

pub(crate) enum Bounded<T> {
    Done(T),
    TimedOut,
    Cancelled,
}

/// Race a future against the shared wall-clock `deadline` and cooperative `cancel` flag.
pub(crate) async fn await_bounded<F: std::future::Future>(
    fut: F,
    deadline: tokio::time::Instant,
    cancel: &AtomicBool,
) -> Bounded<F::Output> {
    if cancel.load(Ordering::Acquire) {
        return Bounded::Cancelled;
    }
    let sleep = tokio::time::sleep_until(deadline);
    tokio::pin!(sleep);
    tokio::pin!(fut);
    let mut cancel_tick = tokio::time::interval(CANCEL_POLL_INTERVAL);
    cancel_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            () = &mut sleep => return Bounded::TimedOut,
            _ = cancel_tick.tick() => {
                if cancel.load(Ordering::Acquire) {
                    return Bounded::Cancelled;
                }
            }
            out = &mut fut => return Bounded::Done(out),
        }
    }
}

/// Pure bounded accumulator enforcing a shared `stdout + stderr` byte cap.
#[derive(Debug)]
pub(crate) struct ExecCollector {
    session_ended: bool,
    budget: usize,
    used: usize,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stdout_truncated: bool,
    stderr_truncated: bool,
    exit_code: Option<i32>,
    signal: Option<String>,
    zeroize_on_drop: bool,
}

impl Drop for ExecCollector {
    fn drop(&mut self) {
        if self.zeroize_on_drop {
            use zeroize::Zeroize;
            self.stdout.zeroize();
            self.stderr.zeroize();
        }
    }
}

impl ExecCollector {
    pub(crate) fn new(max_bytes: usize) -> Self {
        Self {
            budget: max_bytes.min(MAX_EXEC_MAX_BYTES),
            used: 0,
            stdout: Vec::new(),
            stderr: Vec::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            exit_code: None,
            signal: None,
            session_ended: false,
            zeroize_on_drop: false,
        }
    }

    pub(crate) fn new_secret(max_bytes: usize) -> Self {
        let mut c = Self::new(max_bytes);
        c.zeroize_on_drop = true;
        c
    }

    pub(crate) fn push_stdout(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let rem = self.budget.saturating_sub(self.used);
        if data.len() <= rem {
            self.stdout.extend_from_slice(data);
            self.used += data.len();
        } else {
            if rem > 0 {
                self.stdout.extend_from_slice(&data[..rem]);
                self.used += rem;
            }
            self.stdout_truncated = true;
        }
    }

    pub(crate) fn push_stderr(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let rem = self.budget.saturating_sub(self.used);
        if data.len() <= rem {
            self.stderr.extend_from_slice(data);
            self.used += data.len();
        } else {
            if rem > 0 {
                self.stderr.extend_from_slice(&data[..rem]);
                self.used += rem;
            }
            self.stderr_truncated = true;
        }
    }

    pub(crate) fn record_exit_status(&mut self, code: u32) {
        if self.exit_code.is_none() {
            self.exit_code = Some(code as i32);
        }
    }

    pub(crate) fn record_exit_signal(&mut self, signal: String) {
        if self.signal.is_none() {
            self.signal = Some(signal);
        }
    }

    fn has_any_output_or_status(&self) -> bool {
        !self.stdout.is_empty()
            || !self.stderr.is_empty()
            || self.stdout_truncated
            || self.stderr_truncated
            || self.exit_code.is_some()
            || self.signal.is_some()
    }

    pub(crate) fn into_output(
        mut self,
        timed_out: bool,
        cancelled: bool,
        duration_ms: u64,
    ) -> ExecOutput {
        ExecOutput {
            exit_code: self.exit_code,
            signal: self.signal.take(),
            stdout: std::mem::take(&mut self.stdout),
            stderr: std::mem::take(&mut self.stderr),
            stdout_truncated: self.stdout_truncated,
            stderr_truncated: self.stderr_truncated,
            timed_out,
            cancelled,
            duration_ms,
            session_ended: self.session_ended,
        }
    }
}

pub(crate) fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

pub(crate) async fn run_on_channel(
    channel: Channel<Msg>,
    keep: Option<Arc<dyn std::any::Any + Send + Sync>>,
    command: &str,
    opts: ExecOptions,
    cancel: Arc<AtomicBool>,
) -> Result<ExecOutput, SshError> {
    let opts = opts.normalized();
    let started = Instant::now();
    let deadline = tokio::time::Instant::now() + opts.timeout;
    let sent = AtomicBool::new(false);
    run_on_channel_with_deadline(
        channel, keep, command, opts, cancel, started, deadline, &sent,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_on_channel_with_deadline(
    channel: Channel<Msg>,
    keep: Option<Arc<dyn std::any::Any + Send + Sync>>,
    command: &str,
    opts: ExecOptions,
    cancel: Arc<AtomicBool>,
    started: Instant,
    deadline: tokio::time::Instant,
    // Set as the exec request goes out: from then on the server may be running the command.
    sent: &AtomicBool,
) -> Result<ExecOutput, SshError> {
    let collector = ExecCollector::new(opts.normalized().max_bytes);
    run_collecting(
        channel, keep, command, cancel, started, deadline, sent, collector,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_collecting(
    channel: Channel<Msg>,
    keep: Option<Arc<dyn std::any::Any + Send + Sync>>,
    command: &str,
    cancel: Arc<AtomicBool>,
    started: Instant,
    deadline: tokio::time::Instant,
    sent: &AtomicBool,
    mut collector: ExecCollector,
) -> Result<ExecOutput, SshError> {
    let _keep = keep;

    if cancel.load(Ordering::Acquire) {
        let _ = tokio::time::timeout(CLOSE_GRACE, channel.close()).await;
        return Ok(ExecOutput::cancelled(elapsed_ms(started)));
    }

    sent.store(true, Ordering::Release);
    match await_bounded(
        channel.exec(true, command.as_bytes().to_vec()),
        deadline,
        &cancel,
    )
    .await
    {
        Bounded::Done(res) => res.map_err(SshError::from)?,
        Bounded::TimedOut => {
            let _ = tokio::time::timeout(CLOSE_GRACE, channel.close()).await;
            return Ok(ExecOutput::timed_out(elapsed_ms(started)));
        }
        Bounded::Cancelled => {
            let _ = tokio::time::timeout(CLOSE_GRACE, channel.close()).await;
            return Ok(ExecOutput::cancelled(elapsed_ms(started)));
        }
    }

    let (mut read, write) = channel.split();
    let owed = Arc::new(AtomicU32::new(0));
    let close_req = Arc::new(AtomicBool::new(false));
    let wake = Arc::new(Notify::new());

    // Return window credit and issue channel close from a dedicated task so awaiting russh's
    // outgoing command queue can never stall the channel reader (see `flow.rs`).
    let credit_owed = owed.clone();
    let credit_close = close_req.clone();
    let credit_wake = wake.clone();
    let credit_task = tokio::spawn(async move {
        loop {
            credit_wake.notified().await;
            if credit_close.load(Ordering::Acquire) {
                let _ = write.close().await;
                return;
            }
            let n = credit_owed.swap(0, Ordering::AcqRel);
            if n > 0 {
                let _ = write.window_consumed(n).await;
            }
        }
    });
    let credit_abort = credit_task.abort_handle();

    let mut exec_confirmed = false;
    let mut uncredited: u32 = 0;
    let mut timed_out = false;
    let mut cancelled = false;
    let mut exec_refused: Option<SshError> = None;

    let sleep = tokio::time::sleep_until(deadline);
    tokio::pin!(sleep);
    let mut cancel_tick = tokio::time::interval(CANCEL_POLL_INTERVAL);
    cancel_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            biased;
            () = &mut sleep => {
                timed_out = true;
                break;
            }
            _ = cancel_tick.tick() => {
                if cancel.load(Ordering::Acquire) {
                    cancelled = true;
                    break;
                }
            }
            msg = read.wait() => {
                match msg {
                    Some(ChannelMsg::Success) => {
                        exec_confirmed = true;
                    }
                    Some(ChannelMsg::Failure) if !exec_confirmed => {
                        // Refused: it never ran.
                        sent.store(false, Ordering::Release);
                        exec_refused = Some(SshError::Channel(
                            "server refused the exec request".into(),
                        ));
                        break;
                    }
                    Some(ChannelMsg::Data { data }) => {
                        collector.push_stdout(&data);
                        uncredited = uncredited.saturating_add(
                            u32::try_from(data.len()).unwrap_or(u32::MAX),
                        );
                        if uncredited >= CREDIT_STEP {
                            owed.fetch_add(uncredited, Ordering::AcqRel);
                            uncredited = 0;
                            wake.notify_one();
                        }
                    }
                    Some(ChannelMsg::ExtendedData { ext: 1, data }) => {
                        collector.push_stderr(&data);
                        uncredited = uncredited.saturating_add(
                            u32::try_from(data.len()).unwrap_or(u32::MAX),
                        );
                        if uncredited >= CREDIT_STEP {
                            owed.fetch_add(uncredited, Ordering::AcqRel);
                            uncredited = 0;
                            wake.notify_one();
                        }
                    }
                    Some(ChannelMsg::ExtendedData { data, .. }) => {
                        uncredited = uncredited.saturating_add(
                            u32::try_from(data.len()).unwrap_or(u32::MAX),
                        );
                        if uncredited >= CREDIT_STEP {
                            owed.fetch_add(uncredited, Ordering::AcqRel);
                            uncredited = 0;
                            wake.notify_one();
                        }
                    }
                    Some(ChannelMsg::ExitStatus { exit_status }) => {
                        collector.record_exit_status(exit_status);
                    }
                    Some(ChannelMsg::ExitSignal { signal_name, .. }) => {
                        collector.record_exit_signal(sig_name(&signal_name));
                    }
                    Some(ChannelMsg::Eof) => {}
                    end @ (Some(ChannelMsg::Close) | None) => {
                        collector.session_ended = end.is_none();
                        if !exec_confirmed && !collector.has_any_output_or_status() {
                            exec_refused = Some(SshError::Channel(
                                "channel closed during exec request".into(),
                            ));
                        }
                        break;
                    }
                    Some(_) => {}
                }
            }
        }
    }

    close_req.store(true, Ordering::Release);
    wake.notify_one();
    if tokio::time::timeout(CLOSE_GRACE, credit_task)
        .await
        .is_err()
    {
        credit_abort.abort();
    }

    if let Some(err) = exec_refused {
        return Err(err);
    }

    Ok(collector.into_output(timed_out, cancelled, elapsed_ms(started)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::{ConnectOptions, DenyPrompter, SshConnection, StrictHostKeyChecking};
    use russh::keys::PrivateKey;
    use russh::server::{self, Auth, Server as _, Session};
    use russh::{Channel as ServerChannel, ChannelId};
    use tokio::net::TcpListener;

    const TEST_HOST_KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW
QyNTUxOQAAACAhpRvOObRv8tPCotBlhMd3JS17QsB6pLmeTXCnWNFdugAAAJgV8A77FfAO
+wAAAAtzc2gtZWQyNTUxOQAAACAhpRvOObRv8tPCotBlhMd3JS17QsB6pLmeTXCnWNFdug
AAAEDOHu5L0+UWR0iDjQOFuLJSa7JndXqvoaVF8WZjpQMDYyGlG845tG/y08Ki0GWEx3cl
LXtCwHqkuZ5NcKdY0V26AAAAEWhvc3RpbGUtdGVzdC1vbmx5AQIDBA==
-----END OPENSSH PRIVATE KEY-----
";

    #[test]
    fn options_normalize_clamps_timeout_and_max_bytes() {
        let low = ExecOptions {
            timeout: Duration::ZERO,
            max_bytes: 0,
        }
        .normalized();
        assert_eq!(low.timeout, Duration::from_millis(1));
        assert_eq!(low.max_bytes, 1);

        let high = ExecOptions {
            timeout: Duration::from_secs(9999),
            max_bytes: 10 * 1024 * 1024,
        }
        .normalized();
        assert_eq!(high.timeout, MAX_EXEC_TIMEOUT);
        assert_eq!(high.max_bytes, MAX_EXEC_MAX_BYTES);

        let def = ExecOptions::default();
        assert_eq!(def.timeout, Duration::from_secs(30));
        assert_eq!(def.max_bytes, 64 * 1024);
    }

    #[test]
    fn collector_enforces_shared_stdout_and_stderr_byte_budget() {
        let mut c = ExecCollector::new(10);
        c.push_stdout(b"hello");
        c.push_stderr(b"12345");
        assert!(!c.stdout_truncated);
        assert!(!c.stderr_truncated);

        // Shared budget is exhausted; subsequent writes to either stream set their truncation flag.
        c.push_stdout(b"extra");
        c.push_stderr(b"more");
        c.record_exit_status(7);
        c.record_exit_status(99); // first exit status wins
        let out = c.into_output(false, false, 12);
        assert_eq!(out.stdout, b"hello");
        assert_eq!(out.stderr, b"12345");
        assert!(out.stdout_truncated);
        assert!(out.stderr_truncated);
        assert_eq!(out.exit_code, Some(7));
        assert_eq!(out.signal, None);
        assert!(!out.timed_out);
        assert!(!out.cancelled);
        assert_eq!(out.duration_ms, 12);
    }

    #[test]
    fn collector_truncates_partial_chunk_at_exact_budget_boundary() {
        let mut c = ExecCollector::new(8);
        c.push_stdout(b"abc");
        c.push_stderr(b"123456789");
        let out = c.into_output(false, false, 5);
        assert_eq!(out.stdout, b"abc");
        assert_eq!(out.stderr, b"12345");
        assert!(!out.stdout_truncated);
        assert!(out.stderr_truncated);
        assert_eq!(out.stdout.len() + out.stderr.len(), 8);
    }

    #[derive(Clone)]
    struct ExecTestSrv {
        closed_notify: Arc<Notify>,
        stall_channel_open: Arc<AtomicBool>,
    }

    impl server::Server for ExecTestSrv {
        type Handler = ExecTestSrv;
        fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
            self.clone()
        }
    }

    impl server::Handler for ExecTestSrv {
        type Error = russh::Error;

        async fn auth_none(&mut self, _user: &str) -> Result<Auth, Self::Error> {
            Ok(Auth::Accept)
        }

        async fn channel_open_session(
            &mut self,
            _channel: ServerChannel<server::Msg>,
            reply: server::ChannelOpenHandle,
            _session: &mut Session,
        ) -> Result<(), Self::Error> {
            if self.stall_channel_open.load(Ordering::Acquire) {
                // Intentionally hold the open reply to verify timeout/cancel bounds on open.
                std::mem::forget(reply);
                return Ok(());
            }
            reply.accept().await;
            Ok(())
        }

        async fn channel_close(
            &mut self,
            _channel: ChannelId,
            _session: &mut Session,
        ) -> Result<(), Self::Error> {
            self.closed_notify.notify_waiters();
            Ok(())
        }

        async fn exec_request(
            &mut self,
            channel: ChannelId,
            data: &[u8],
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            let cmd = String::from_utf8_lossy(data);
            match cmd.as_ref() {
                "ok" => {
                    session.channel_success(channel)?;
                    session.data(channel, b"stdout-line\n".as_slice())?;
                    session.extended_data(channel, 1, b"stderr-line\n".as_slice())?;
                    session.exit_status_request(channel, 42)?;
                    session.eof(channel)?;
                    session.close(channel)?;
                }
                "flood" => {
                    session.channel_success(channel)?;
                    let chunk = vec![b'A'; 4096];
                    for _ in 0..8 {
                        session.data(channel, chunk.clone())?;
                    }
                    session.extended_data(channel, 1, b"err".as_slice())?;
                    session.exit_status_request(channel, 0)?;
                    session.eof(channel)?;
                    session.close(channel)?;
                }
                "hang" => {
                    session.channel_success(channel)?;
                    session.data(channel, b"started".as_slice())?;
                    // Leave channel open to test timeout / cancellation.
                }
                "silent_exec" => {
                    // Never send channel_success or channel_failure: tests timeout/cancel when
                    // server never replies to exec_request.
                }
                "refuse" => {
                    session.channel_failure(channel)?;
                }
                _ => {
                    session.channel_success(channel)?;
                    session.exit_status_request(channel, 0)?;
                    session.eof(channel)?;
                    session.close(channel)?;
                }
            }
            Ok(())
        }
    }

    async fn start_test_conn(
        stall_channel_open: bool,
    ) -> (Arc<SshConnection>, Arc<Notify>, Arc<AtomicBool>) {
        let closed_notify = Arc::new(Notify::new());
        let stall_flag = Arc::new(AtomicBool::new(stall_channel_open));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let key = PrivateKey::from_openssh(TEST_HOST_KEY).expect("key");
        let cfg = Arc::new(server::Config {
            keys: vec![key],
            auth_rejection_time: Duration::from_millis(10),
            auth_rejection_time_initial: Some(Duration::ZERO),
            ..Default::default()
        });
        let srv = ExecTestSrv {
            closed_notify: closed_notify.clone(),
            stall_channel_open: stall_flag.clone(),
        };
        tokio::spawn(async move {
            let mut srv = srv;
            if let Ok((sock, addr)) = listener.accept().await {
                let _ = server::run_stream(cfg, sock, srv.new_client(Some(addr))).await;
            }
        });

        let tmp = tempfile::tempdir().expect("tempdir");
        let mut opts = ConnectOptions::new("127.0.0.1", port, "tester");
        opts.target.auth = vec![super::super::AuthMethod::Password];
        opts.target.identities_only = true;
        opts.target.agent_socket = Some("/nonexistent/agent.sock".into());
        opts.known_hosts = Some(tmp.path().join("known_hosts"));
        opts.strict_host_key_checking = StrictHostKeyChecking::No;
        opts.connect_timeout_secs = 5;
        let conn = SshConnection::connect(&opts, Arc::new(DenyPrompter))
            .await
            .expect("connect");
        (Arc::new(conn), closed_notify, stall_flag)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ssh_exec_captures_stdout_stderr_exit_code_truncation_timeout_and_cancel() {
        let (conn, closed_notify, _stall) = start_test_conn(false).await;

        // 1. Normal stdout + stderr + exit code.
        let out = conn
            .exec_command(
                "ok",
                ExecOptions::default(),
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .expect("ok exec");
        assert_eq!(out.exit_code, Some(42));
        assert_eq!(out.stdout, b"stdout-line\n");
        assert_eq!(out.stderr, b"stderr-line\n");
        assert!(!out.stdout_truncated);
        assert!(!out.stderr_truncated);
        assert!(!out.timed_out);
        assert!(!out.cancelled);

        // 2. Output exceeding max_bytes truncates cleanly and still captures exit_code.
        let flood = conn
            .exec_command(
                "flood",
                ExecOptions {
                    timeout: Duration::from_secs(5),
                    max_bytes: 1024,
                },
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .expect("flood exec");
        assert_eq!(flood.stdout.len(), 1024);
        assert!(flood.stderr.is_empty());
        assert!(flood.stdout_truncated);
        assert!(flood.stderr_truncated);
        assert_eq!(flood.exit_code, Some(0));

        // 3. Timeout aborts hung command and closes channel.
        let to = conn
            .exec_command(
                "hang",
                ExecOptions {
                    timeout: Duration::from_millis(120),
                    max_bytes: 4096,
                },
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .expect("timeout exec");
        assert!(to.timed_out);
        assert!(!to.cancelled);
        assert_eq!(to.stdout, b"started");

        // 4. Cooperative cancel stops hung command promptly and closes channel.
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_trip = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            cancel_trip.store(true, Ordering::Release);
        });
        let cancelled = conn
            .exec_command(
                "hang",
                ExecOptions {
                    timeout: Duration::from_secs(10),
                    max_bytes: 4096,
                },
                cancel,
            )
            .await
            .expect("cancel exec");
        assert!(cancelled.cancelled);
        assert!(!cancelled.timed_out);
        let _ = tokio::time::timeout(Duration::from_millis(500), closed_notify.notified()).await;

        // 5. Server refusal surfaces SshError::Channel.
        let err = conn
            .exec_command(
                "refuse",
                ExecOptions::default(),
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .expect_err("refused exec must error");
        assert!(matches!(err, SshError::Channel(_)), "got {err:?}");
        conn.disconnect().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ssh_exec_bounds_silent_exec_and_stalled_channel_open_by_timeout_and_cancel() {
        // 1. Server accepts channel open but never replies to exec_request.
        let (conn, _, _) = start_test_conn(false).await;
        let t0 = Instant::now();
        let to = conn
            .exec_command(
                "silent_exec",
                ExecOptions {
                    timeout: Duration::from_millis(120),
                    max_bytes: 4096,
                },
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .expect("silent exec timeout");
        assert!(to.timed_out);
        assert!(!to.cancelled);
        assert!(
            t0.elapsed() < Duration::from_secs(3),
            "silent exec timeout took {:?}",
            t0.elapsed()
        );

        let cancel = Arc::new(AtomicBool::new(false));
        let trip = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(70)).await;
            trip.store(true, Ordering::Release);
        });
        let t1 = Instant::now();
        let cancelled = conn
            .exec_command(
                "silent_exec",
                ExecOptions {
                    timeout: Duration::from_secs(10),
                    max_bytes: 4096,
                },
                cancel,
            )
            .await
            .expect("silent exec cancel");
        assert!(cancelled.cancelled);
        assert!(!cancelled.timed_out);
        assert!(
            t1.elapsed() < Duration::from_secs(3),
            "silent exec cancel took {:?}",
            t1.elapsed()
        );
        conn.disconnect().await;

        // 2. Server stalls channel_open_session indefinitely: both timeout and cancel bound it.
        let (conn2, _, _) = start_test_conn(true).await;
        let t2 = Instant::now();
        let to2 = conn2
            .exec_command(
                "ok",
                ExecOptions {
                    timeout: Duration::from_millis(120),
                    max_bytes: 4096,
                },
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .expect("stalled open timeout");
        assert!(to2.timed_out);
        assert!(!to2.cancelled);
        assert!(
            t2.elapsed() < Duration::from_secs(3),
            "stalled open timeout took {:?}",
            t2.elapsed()
        );

        let cancel2 = Arc::new(AtomicBool::new(false));
        let trip2 = cancel2.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(70)).await;
            trip2.store(true, Ordering::Release);
        });
        let t3 = Instant::now();
        let cancelled2 = conn2
            .exec_command(
                "ok",
                ExecOptions {
                    timeout: Duration::from_secs(10),
                    max_bytes: 4096,
                },
                cancel2,
            )
            .await
            .expect("stalled open cancel");
        assert!(cancelled2.cancelled);
        assert!(!cancelled2.timed_out);
        assert!(
            t3.elapsed() < Duration::from_secs(3),
            "stalled open cancel took {:?}",
            t3.elapsed()
        );
        conn2.disconnect().await;
    }
}
