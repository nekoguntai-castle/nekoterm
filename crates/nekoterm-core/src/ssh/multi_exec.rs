//! Headless multi-host SSH ad-hoc command execution engine (UI-free).
//!
//! Orchestrates non-interactive [`SshConnection::exec_command`] calls across a bounded set of
//! targets with:
//! * Bounded concurrency via [`tokio::sync::Semaphore`] (`1..=32`, default `8`).
//! * Hard target cap ([`MAX_TARGETS_PER_RUN`] = 128), command size cap
//!   ([`MAX_COMMAND_BYTES`] = 16 KiB), per-host wall-clock timeout (`1 ms..=300 s`, default `30 s`),
//!   and per-host shared stdout+stderr byte budget (`1..=256 KiB`, default `64 KiB`).
//! * Cooperative cancellation: both global ([`MultiExecCancel::cancel_all`]) and per-host
//!   ([`MultiExecCancel::cancel_host`]).
//! * Live progress streaming over an unbounded [`tokio::sync::mpsc::UnboundedSender`].
//! * Strict output sanitization via [`crate::stream::text::strip_ansi_and_sanitize`].
//! * Decoupled connector closure so production code can reuse [`crate::ssh::SshConnectionPool`]
//!   and strict `known_hosts` verification while unit tests run against in-process `russh::server`
//!   fixtures.

use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::{Notify, Semaphore, mpsc};

use super::connection::SshConnection;
use super::error::SshError;
use super::exec::{
    Bounded, DEFAULT_EXEC_MAX_BYTES, DEFAULT_EXEC_TIMEOUT, ExecOptions, MAX_EXEC_MAX_BYTES,
    MAX_EXEC_TIMEOUT, await_bounded, elapsed_ms,
};
use super::handler::{Asking, Deadline};
use super::pool::SharedSshLease;
use crate::stream::text::strip_ansi_and_sanitize;

/// Default concurrent host executions.
pub const DEFAULT_CONCURRENCY: usize = 8;
/// Minimum concurrent host executions.
pub const MIN_CONCURRENCY: usize = 1;
/// Maximum concurrent host executions.
pub const MAX_CONCURRENCY: usize = 32;
/// Hard cap on target hosts per multi-host run.
pub const MAX_TARGETS_PER_RUN: usize = 128;
/// Default per-host timeout (30 seconds).
pub const DEFAULT_TIMEOUT: Duration = DEFAULT_EXEC_TIMEOUT;
/// Maximum per-host timeout (300 seconds).
pub const MAX_TIMEOUT: Duration = MAX_EXEC_TIMEOUT;
/// Default per-host stdout+stderr byte budget (64 KiB).
pub const DEFAULT_MAX_BYTES_PER_HOST: usize = DEFAULT_EXEC_MAX_BYTES;
/// Maximum per-host stdout+stderr byte budget (256 KiB).
pub const MAX_BYTES_PER_HOST: usize = MAX_EXEC_MAX_BYTES;
/// Maximum command text length in bytes (16 KiB).
pub const MAX_COMMAND_BYTES: usize = 16 * 1024;

/// Validation error returned before any target starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MultiExecError {
    EmptyCommand,
    CommandTooLong { len: usize, max: usize },
    InvalidCommandControlChars,
    EmptyTargets,
    TooManyTargets { count: usize, max: usize },
}

impl fmt::Display for MultiExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyCommand => write!(f, "Command cannot be empty."),
            Self::CommandTooLong { len, max } => {
                write!(f, "Command is {len} bytes (maximum is {max} bytes).")
            }
            Self::InvalidCommandControlChars => write!(
                f,
                "Command contains disallowed control characters (only tabs and newlines are allowed)."
            ),
            Self::EmptyTargets => write!(f, "Select at least one host to run on."),
            Self::TooManyTargets { count, max } => {
                write!(f, "Selected {count} hosts (maximum is {max} per run).")
            }
        }
    }
}

impl std::error::Error for MultiExecError {}

/// Validate command text against length and control-character rules.
pub fn validate_command(command: &str) -> Result<(), MultiExecError> {
    if command.trim().is_empty() {
        return Err(MultiExecError::EmptyCommand);
    }
    if command.len() > MAX_COMMAND_BYTES {
        return Err(MultiExecError::CommandTooLong {
            len: command.len(),
            max: MAX_COMMAND_BYTES,
        });
    }
    if command
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
    {
        return Err(MultiExecError::InvalidCommandControlChars);
    }
    Ok(())
}

/// Execution parameters for [`run_multi_exec`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MultiExecOptions {
    pub concurrency: usize,
    pub timeout: Duration,
    pub max_bytes_per_host: usize,
}

impl Default for MultiExecOptions {
    fn default() -> Self {
        Self {
            concurrency: DEFAULT_CONCURRENCY,
            timeout: DEFAULT_TIMEOUT,
            max_bytes_per_host: DEFAULT_MAX_BYTES_PER_HOST,
        }
    }
}

impl MultiExecOptions {
    /// Clamp concurrency, timeout, and per-host byte budget to hard safe bounds.
    pub fn normalized(self) -> Self {
        let exec = ExecOptions {
            timeout: self.timeout,
            max_bytes: self.max_bytes_per_host,
        }
        .normalized();
        Self {
            concurrency: self.concurrency.clamp(MIN_CONCURRENCY, MAX_CONCURRENCY),
            timeout: exec.timeout,
            max_bytes_per_host: exec.max_bytes,
        }
    }
}

/// Metadata identifying one target host in a multi-host run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiExecTarget {
    pub host_id: String,
    pub label: String,
    pub destination: String,
    pub env_badge: Option<String>,
}

/// Connection lease returned by the caller's connector closure.
///
/// Dropping this handle releases a pooled [`SharedSshLease`] or direct [`SshConnection`].
pub enum MultiExecLease {
    Shared(SharedSshLease),
    Direct(Arc<SshConnection>),
}

impl MultiExecLease {
    pub fn connection(&self) -> &Arc<SshConnection> {
        match self {
            Self::Shared(lease) => lease.conn(),
            Self::Direct(conn) => conn,
        }
    }
}

/// Active phase of an in-flight target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostStage {
    Connecting,
    Executing,
}

/// Terminal or active status of a target in a multi-host run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostExecStatus {
    Queued,
    Connecting,
    Running,
    Succeeded,
    FailedExit(i32),
    Signalled(String),
    TimedOut,
    Cancelled,
    Error(String),
}

impl HostExecStatus {
    pub fn is_in_flight(&self) -> bool {
        matches!(self, Self::Queued | Self::Connecting | Self::Running)
    }

    pub fn is_success(&self) -> bool {
        matches!(self, Self::Succeeded)
    }

    pub fn is_failed(&self) -> bool {
        matches!(
            self,
            Self::FailedExit(_)
                | Self::Signalled(_)
                | Self::TimedOut
                | Self::Cancelled
                | Self::Error(_)
        )
    }

    pub fn short_label(&self) -> String {
        match self {
            Self::Queued => "Queued".to_string(),
            Self::Connecting => "Connecting...".to_string(),
            Self::Running => "Running...".to_string(),
            Self::Succeeded => "exit 0".to_string(),
            Self::FailedExit(code) => format!("exit {code}"),
            Self::Signalled(sig) => format!("SIG{sig}"),
            Self::TimedOut => "Timed out".to_string(),
            Self::Cancelled => "Cancelled".to_string(),
            Self::Error(_) => "Error".to_string(),
        }
    }
}

/// Completed outcome for one host in a multi-host run.
#[derive(Clone, PartialEq, Eq)]
pub struct HostExecOutcome {
    pub host_id: String,
    pub label: String,
    pub destination: String,
    pub env_badge: Option<String>,
    pub status: HostExecStatus,
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub timed_out: bool,
    pub cancelled: bool,
    pub duration_ms: u64,
    pub error: Option<String>,
    /// The command was sent to the server, so it may have run (or still be running).
    pub command_sent: bool,
    /// The wait ended before the command did, as far as anything said: a time limit, a cancel
    /// or a lost connection. A channel the server closed itself is not one of these.
    pub interrupted: bool,
}

/// Sizes only: output and server text are never put in a log.
impl fmt::Debug for HostExecOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match &self.status {
            HostExecStatus::Error(_) => "Error".to_string(),
            HostExecStatus::Signalled(_) => "Signalled".to_string(),
            other => format!("{other:?}"),
        };
        f.debug_struct("HostExecOutcome")
            .field("host_id", &self.host_id)
            .field("status", &kind)
            .field("stdout_len", &self.stdout.len())
            .field("stderr_len", &self.stderr.len())
            .field("error_len", &self.error.as_ref().map(String::len))
            .field("command_sent", &self.command_sent)
            .field("duration_ms", &self.duration_ms)
            .finish_non_exhaustive()
    }
}

impl HostExecOutcome {
    /// The command went out and the wait for it was cut short.
    pub fn may_still_run(&self) -> bool {
        self.command_sent && self.interrupted && self.exit_code.is_none() && self.signal.is_none()
    }

    /// [`HostExecStatus::short_label`], saying so when the command
    /// [may still be running](Self::may_still_run).
    pub fn short_label(&self) -> String {
        let label = self.status.short_label();
        if self.may_still_run() {
            format!("{label} (may still be running)")
        } else {
            label
        }
    }

    pub fn cancelled(target: &MultiExecTarget, duration_ms: u64) -> Self {
        Self {
            host_id: target.host_id.clone(),
            label: target.label.clone(),
            destination: target.destination.clone(),
            env_badge: target.env_badge.clone(),
            status: HostExecStatus::Cancelled,
            exit_code: None,
            signal: None,
            stdout: String::new(),
            stderr: String::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            timed_out: false,
            cancelled: true,
            duration_ms,
            error: None,
            command_sent: false,
            interrupted: false,
        }
    }

    pub fn timed_out(target: &MultiExecTarget, duration_ms: u64) -> Self {
        Self {
            host_id: target.host_id.clone(),
            label: target.label.clone(),
            destination: target.destination.clone(),
            env_badge: target.env_badge.clone(),
            status: HostExecStatus::TimedOut,
            exit_code: None,
            signal: None,
            stdout: String::new(),
            stderr: String::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            timed_out: true,
            cancelled: false,
            duration_ms,
            error: None,
            command_sent: false,
            interrupted: false,
        }
    }

    pub fn error(target: &MultiExecTarget, msg: impl Into<String>, duration_ms: u64) -> Self {
        let clean = strip_ansi_and_sanitize(&msg.into());
        Self {
            host_id: target.host_id.clone(),
            label: target.label.clone(),
            destination: target.destination.clone(),
            env_badge: target.env_badge.clone(),
            status: HostExecStatus::Error(clean.clone()),
            exit_code: None,
            signal: None,
            stdout: String::new(),
            stderr: String::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            timed_out: false,
            cancelled: false,
            duration_ms,
            error: Some(clean),
            command_sent: false,
            interrupted: false,
        }
    }

    pub fn is_success(&self) -> bool {
        self.status.is_success()
    }

    pub fn is_failed(&self) -> bool {
        self.status.is_failed()
    }
}

/// Live progress update emitted by [`run_multi_exec`].
#[derive(Clone, PartialEq, Eq)]
pub enum HostExecProgress {
    Started {
        index: usize,
        host_id: String,
        stage: HostStage,
    },
    Finished {
        index: usize,
        host_id: String,
        outcome: Box<HostExecOutcome>,
    },
}

/// No output: see [`HostExecOutcome`]'s.
impl fmt::Debug for HostExecProgress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Started { index, stage, .. } => write!(f, "Started({index}, {stage:?})"),
            Self::Finished { index, outcome, .. } => write!(f, "Finished({index}, {outcome:?})"),
        }
    }
}

/// Cooperative cancellation handle supporting both global cancel-all and per-host cancellation.
#[derive(Debug, Clone)]
pub struct MultiExecCancel {
    global: Arc<AtomicBool>,
    per_host: Arc<Vec<Arc<AtomicBool>>>,
    per_host_notify: Arc<Vec<Arc<Notify>>>,
}

impl MultiExecCancel {
    pub fn new(target_count: usize) -> Self {
        let mut per_host = Vec::with_capacity(target_count);
        let mut per_host_notify = Vec::with_capacity(target_count);
        for _ in 0..target_count {
            per_host.push(Arc::new(AtomicBool::new(false)));
            per_host_notify.push(Arc::new(Notify::new()));
        }
        Self {
            global: Arc::new(AtomicBool::new(false)),
            per_host: Arc::new(per_host),
            per_host_notify: Arc::new(per_host_notify),
        }
    }

    /// Cancel all queued and running targets.
    pub fn cancel_all(&self) {
        self.global.store(true, Ordering::Release);
        for (flag, notify) in self.per_host.iter().zip(self.per_host_notify.iter()) {
            flag.store(true, Ordering::Release);
            notify.notify_waiters();
        }
    }

    /// Cancel a single target by index.
    pub fn cancel_host(&self, index: usize) {
        if let Some(flag) = self.per_host.get(index) {
            flag.store(true, Ordering::Release);
        }
        if let Some(notify) = self.per_host_notify.get(index) {
            notify.notify_waiters();
        }
    }

    pub fn is_all_cancelled(&self) -> bool {
        self.global.load(Ordering::Acquire)
    }

    pub fn is_host_cancelled(&self, index: usize) -> bool {
        self.global.load(Ordering::Acquire)
            || self
                .per_host
                .get(index)
                .is_some_and(|f| f.load(Ordering::Acquire))
    }

    fn host_flag(&self, index: usize) -> Arc<AtomicBool> {
        self.per_host
            .get(index)
            .cloned()
            .unwrap_or_else(|| self.global.clone())
    }

    fn host_notify(&self, index: usize) -> Arc<Notify> {
        self.per_host_notify
            .get(index)
            .cloned()
            .unwrap_or_else(|| Arc::new(Notify::new()))
    }
}

/// The time limit of one host. A connector stops it while the host waits for something that the
/// host itself does not delay (a lookup in a password manager, and the turn for it).
#[derive(Clone)]
pub struct HostClock(Deadline);

/// The host's time limit stands still until this is dropped.
pub struct HostClockHold(#[allow(dead_code)] Asking);

impl HostClock {
    fn new(limit: Duration) -> HostClock {
        HostClock(Deadline::new(limit))
    }

    pub fn hold(&self) -> HostClockHold {
        HostClockHold(self.0.hold())
    }
}

/// Run `command` concurrently across `targets` using `connector` to establish or borrow an SSH
/// connection for each target.
///
/// Results are returned in the same order as `targets`. Live progress updates are streamed over
/// `progress` if provided.
pub async fn run_multi_exec<F, Fut>(
    targets: Vec<MultiExecTarget>,
    command: String,
    options: MultiExecOptions,
    cancel: MultiExecCancel,
    progress: Option<mpsc::UnboundedSender<HostExecProgress>>,
    connector: F,
) -> Result<Vec<HostExecOutcome>, MultiExecError>
where
    F: Fn(MultiExecTarget, Arc<AtomicBool>, HostClock) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<MultiExecLease, SshError>> + Send + 'static,
{
    validate_command(&command)?;
    if targets.is_empty() {
        return Err(MultiExecError::EmptyTargets);
    }
    if targets.len() > MAX_TARGETS_PER_RUN {
        return Err(MultiExecError::TooManyTargets {
            count: targets.len(),
            max: MAX_TARGETS_PER_RUN,
        });
    }

    let opts = options.normalized();
    let sem = Arc::new(Semaphore::new(opts.concurrency));
    let connector = Arc::new(connector);
    let command = Arc::new(command);
    let total = targets.len();

    let mut handles = Vec::with_capacity(total);
    for (index, target) in targets.into_iter().enumerate() {
        let sem = sem.clone();
        let connector = connector.clone();
        let command = command.clone();
        let host_flag = cancel.host_flag(index);
        let host_notify = cancel.host_notify(index);
        let progress = progress.clone();

        handles.push(tokio::spawn(async move {
            let outcome = run_single_target(
                index,
                &target,
                &command,
                opts,
                sem,
                host_flag,
                host_notify,
                progress.as_ref(),
                connector.as_ref(),
            )
            .await;

            if let Some(tx) = &progress {
                let _ = tx.send(HostExecProgress::Finished {
                    index,
                    host_id: target.host_id.clone(),
                    outcome: Box::new(outcome.clone()),
                });
            }
            (index, outcome)
        }));
    }

    let mut ordered: Vec<Option<HostExecOutcome>> = vec![None; total];
    for handle in handles {
        if let Ok((index, outcome)) = handle.await
            && index < ordered.len()
        {
            ordered[index] = Some(outcome);
        }
    }

    let mut out = Vec::with_capacity(total);
    for (idx, slot) in ordered.into_iter().enumerate() {
        if let Some(o) = slot {
            out.push(o);
        } else {
            out.push(HostExecOutcome {
                host_id: format!("target-{idx}"),
                label: format!("target-{idx}"),
                destination: String::new(),
                env_badge: None,
                status: HostExecStatus::Error("Execution task aborted unexpectedly.".into()),
                exit_code: None,
                signal: None,
                stdout: String::new(),
                stderr: String::new(),
                stdout_truncated: false,
                stderr_truncated: false,
                timed_out: false,
                cancelled: false,
                duration_ms: 0,
                error: Some("Execution task aborted unexpectedly.".into()),
                command_sent: false,
                interrupted: false,
            });
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
async fn run_single_target<F, Fut>(
    index: usize,
    target: &MultiExecTarget,
    command: &str,
    opts: MultiExecOptions,
    sem: Arc<Semaphore>,
    cancel_flag: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
    progress: Option<&mpsc::UnboundedSender<HostExecProgress>>,
    connector: &F,
) -> HostExecOutcome
where
    F: Fn(MultiExecTarget, Arc<AtomicBool>, HostClock) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<MultiExecLease, SshError>> + Send + 'static,
{
    if cancel_flag.load(Ordering::Acquire) {
        return HostExecOutcome::cancelled(target, 0);
    }

    let permit = loop {
        let notified = cancel_notify.notified();
        if cancel_flag.load(Ordering::Acquire) {
            return HostExecOutcome::cancelled(target, 0);
        }
        tokio::select! {
            biased;
            () = notified => {
                if cancel_flag.load(Ordering::Acquire) {
                    return HostExecOutcome::cancelled(target, 0);
                }
            }
            acquired = sem.clone().acquire_owned() => {
                match acquired {
                    Ok(p) => break p,
                    Err(_) => return HostExecOutcome::cancelled(target, 0),
                }
            }
        }
    };

    if cancel_flag.load(Ordering::Acquire) {
        drop(permit);
        return HostExecOutcome::cancelled(target, 0);
    }

    let started = Instant::now();
    let clock = HostClock::new(opts.timeout);
    // `clock` is the time limit; `await_bounded` adds the cancelling.
    let never = tokio::time::Instant::now() + Duration::from_secs(365 * 24 * 3600);

    if let Some(tx) = progress {
        let _ = tx.send(HostExecProgress::Started {
            index,
            host_id: target.host_id.clone(),
            stage: HostStage::Connecting,
        });
    }

    let lease = match await_bounded(
        clock.0.run(
            "the host's time limit",
            connector(target.clone(), cancel_flag.clone(), clock.clone()),
        ),
        never,
        &cancel_flag,
    )
    .await
    {
        Bounded::Done(Ok(Ok(lease))) => lease,
        Bounded::Done(Ok(Err(err))) => {
            drop(permit);
            return HostExecOutcome::error(target, err.to_string(), elapsed_ms(started));
        }
        Bounded::Done(Err(_)) | Bounded::TimedOut => {
            drop(permit);
            return HostExecOutcome::timed_out(target, elapsed_ms(started));
        }
        Bounded::Cancelled => {
            drop(permit);
            return HostExecOutcome::cancelled(target, elapsed_ms(started));
        }
    };

    if cancel_flag.load(Ordering::Acquire) {
        drop(lease);
        drop(permit);
        return HostExecOutcome::cancelled(target, elapsed_ms(started));
    }

    let remaining = clock.0.remaining();
    if remaining.is_zero() {
        drop(lease);
        drop(permit);
        return HostExecOutcome::timed_out(target, elapsed_ms(started));
    }

    if let Some(tx) = progress {
        let _ = tx.send(HostExecProgress::Started {
            index,
            host_id: target.host_id.clone(),
            stage: HostStage::Executing,
        });
    }

    let exec_opts = ExecOptions {
        timeout: remaining,
        max_bytes: opts.max_bytes_per_host,
    };

    let sent = AtomicBool::new(false);
    let result = lease
        .connection()
        .exec_command_tracked(command, exec_opts, cancel_flag.clone(), &sent)
        .await;
    let command_sent = sent.load(Ordering::Acquire);

    drop(lease);
    drop(permit);

    match result {
        Ok((out, loss)) => {
            let total_ms = elapsed_ms(started);
            let stdout = strip_ansi_and_sanitize(&String::from_utf8_lossy(&out.stdout));
            let stderr = strip_ansi_and_sanitize(&String::from_utf8_lossy(&out.stderr));
            let status = if out.cancelled {
                HostExecStatus::Cancelled
            } else if out.timed_out {
                HostExecStatus::TimedOut
            } else if let Some(sig) = &out.signal {
                HostExecStatus::Signalled(strip_ansi_and_sanitize(sig))
            } else if let Some(code) = out.exit_code {
                if code == 0 {
                    HostExecStatus::Succeeded
                } else {
                    HostExecStatus::FailedExit(code)
                }
            } else if let Some(loss) = &loss {
                HostExecStatus::Error(strip_ansi_and_sanitize(&loss.to_string()))
            } else if out.session_ended {
                HostExecStatus::Error("The connection was lost.".into())
            } else {
                HostExecStatus::Error("Remote command closed without an exit status.".into())
            };
            let error = match &status {
                HostExecStatus::Error(e) => Some(e.clone()),
                _ => None,
            };
            HostExecOutcome {
                host_id: target.host_id.clone(),
                label: target.label.clone(),
                destination: target.destination.clone(),
                env_badge: target.env_badge.clone(),
                status,
                exit_code: out.exit_code,
                signal: out.signal.map(|s| strip_ansi_and_sanitize(&s)),
                stdout,
                stderr,
                stdout_truncated: out.stdout_truncated,
                stderr_truncated: out.stderr_truncated,
                timed_out: out.timed_out,
                cancelled: out.cancelled,
                interrupted: out.timed_out || out.cancelled || out.session_ended || loss.is_some(),
                duration_ms: total_ms,
                error,
                command_sent,
            }
        }
        Err(err) => HostExecOutcome {
            command_sent,
            interrupted: command_sent,
            ..HostExecOutcome::error(target, err.to_string(), elapsed_ms(started))
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::{
        AuthMethod, ConnectOptions, DenyPrompter, StrictHostKeyChecking, known_hosts,
    };
    use russh::keys::PrivateKey;
    use russh::server::{self, Auth, Server as _, Session};
    use russh::{Channel as ServerChannel, ChannelId};
    use std::sync::atomic::AtomicUsize;
    use tokio::net::TcpListener;

    const TEST_HOST_KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW
QyNTUxOQAAACAhpRvOObRv8tPCotBlhMd3JS17QsB6pLmeTXCnWNFdugAAAJgV8A77FfAO
+wAAAAtzc2gtZWQyNTUxOQAAACAhpRvOObRv8tPCotBlhMd3JS17QsB6pLmeTXCnWNFdug
AAAEDOHu5L0+UWR0iDjQOFuLJSa7JndXqvoaVF8WZjpQMDYyGlG845tG/y08Ki0GWEx3cl
LXtCwHqkuZ5NcKdY0V26AAAAEWhvc3RpbGUtdGVzdC1vbmx5AQIDBA==
-----END OPENSSH PRIVATE KEY-----
";

    #[derive(Clone)]
    enum MockBehavior {
        Echo {
            stdout: Vec<u8>,
            stderr: Vec<u8>,
            exit_code: u32,
            delay: Duration,
        },
        Hang,
        /// Output, then the server closes the channel without an exit status.
        Close {
            stdout: Vec<u8>,
        },
        /// Some output, then the connection goes without an exit status.
        Drop {
            stdout: Vec<u8>,
        },
    }

    #[derive(Clone)]
    struct MockServer {
        behavior: MockBehavior,
        auth_seen: Arc<AtomicBool>,
    }

    struct MockHandler {
        behavior: MockBehavior,
        auth_seen: Arc<AtomicBool>,
    }

    impl server::Server for MockServer {
        type Handler = MockHandler;
        fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self::Handler {
            MockHandler {
                behavior: self.behavior.clone(),
                auth_seen: self.auth_seen.clone(),
            }
        }
    }

    impl server::Handler for MockHandler {
        type Error = russh::Error;

        async fn auth_none(&mut self, _user: &str) -> Result<Auth, Self::Error> {
            self.auth_seen.store(true, Ordering::Release);
            Ok(Auth::Accept)
        }

        async fn auth_password(
            &mut self,
            _user: &str,
            _password: &str,
        ) -> Result<Auth, Self::Error> {
            self.auth_seen.store(true, Ordering::Release);
            Ok(Auth::Accept)
        }

        async fn channel_open_session(
            &mut self,
            _channel: ServerChannel<server::Msg>,
            reply: server::ChannelOpenHandle,
            _session: &mut Session,
        ) -> Result<(), Self::Error> {
            reply.accept().await;
            Ok(())
        }

        async fn exec_request(
            &mut self,
            channel: ChannelId,
            _data: &[u8],
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            session.channel_success(channel)?;
            let handle = session.handle();
            let behavior = self.behavior.clone();
            tokio::spawn(async move {
                match behavior {
                    MockBehavior::Echo {
                        stdout,
                        stderr,
                        exit_code,
                        delay,
                    } => {
                        if !delay.is_zero() {
                            tokio::time::sleep(delay).await;
                        }
                        if !stdout.is_empty() {
                            for chunk in stdout.chunks(16 * 1024) {
                                let _ = handle.data(channel, chunk.to_vec()).await;
                            }
                        }
                        if !stderr.is_empty() {
                            let _ = handle.extended_data(channel, 1, stderr).await;
                        }
                        let _ = handle.exit_status_request(channel, exit_code).await;
                        let _ = handle.eof(channel).await;
                        let _ = handle.close(channel).await;
                    }
                    MockBehavior::Hang => {
                        tokio::time::sleep(Duration::from_secs(60)).await;
                    }
                    MockBehavior::Close { stdout } => {
                        let _ = handle.data(channel, stdout).await;
                        let _ = handle.eof(channel).await;
                        let _ = handle.close(channel).await;
                    }
                    MockBehavior::Drop { stdout } => {
                        let _ = handle.data(channel, stdout).await;
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        let _ = handle
                            .disconnect(russh::Disconnect::ByApplication, "gone".into(), "".into())
                            .await;
                    }
                }
            });
            Ok(())
        }
    }

    async fn spawn_mock_server(
        behavior: MockBehavior,
    ) -> (u16, Arc<AtomicBool>, tokio::task::JoinHandle<()>) {
        let key = PrivateKey::from_openssh(TEST_HOST_KEY).unwrap();
        let mut cfg = server::Config::default();
        cfg.keys.push(key);
        let cfg = Arc::new(cfg);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let auth_seen = Arc::new(AtomicBool::new(false));
        let mut srv = MockServer {
            behavior,
            auth_seen: auth_seen.clone(),
        };
        let handle = tokio::spawn(async move {
            let _ = srv.run_on_socket(cfg, &listener).await;
        });
        (port, auth_seen, handle)
    }

    fn write_known_hosts_for_port(port: u16) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        let key = PrivateKey::from_openssh(TEST_HOST_KEY).unwrap();
        let pubkey = key.public_key();
        known_hosts::append(&path, "127.0.0.1", port, pubkey, false).unwrap();
        dir
    }

    fn test_connect_opts(
        port: u16,
        kh: std::path::PathBuf,
        policy: StrictHostKeyChecking,
    ) -> ConnectOptions {
        let mut opts = ConnectOptions::new("127.0.0.1", port, "tester");
        opts.target.auth = vec![AuthMethod::Password];
        opts.target.identities_only = true;
        opts.target.agent_socket = Some("/nonexistent/agent.sock".into());
        opts.strict_host_key_checking = policy;
        opts.known_hosts = Some(kh);
        opts.connect_timeout_secs = 5;
        opts
    }

    fn make_target(idx: usize, port: u16) -> MultiExecTarget {
        MultiExecTarget {
            host_id: format!("h-{idx}"),
            label: format!("host-{idx}"),
            destination: format!("tester@127.0.0.1:{port}"),
            env_badge: None,
        }
    }

    #[test]
    fn validation_enforces_command_and_option_bounds() {
        assert_eq!(validate_command(""), Err(MultiExecError::EmptyCommand));
        assert_eq!(validate_command("   \n"), Err(MultiExecError::EmptyCommand));
        assert_eq!(
            validate_command("echo \x07bell"),
            Err(MultiExecError::InvalidCommandControlChars)
        );
        assert_eq!(
            validate_command("echo one\r\necho two"),
            Err(MultiExecError::InvalidCommandControlChars)
        );
        assert!(validate_command("echo hello\tthere\nworld").is_ok());
        let big = "a".repeat(MAX_COMMAND_BYTES + 1);
        assert!(matches!(
            validate_command(&big),
            Err(MultiExecError::CommandTooLong { .. })
        ));

        let low = MultiExecOptions {
            concurrency: 0,
            timeout: Duration::ZERO,
            max_bytes_per_host: 0,
        }
        .normalized();
        assert_eq!(low.concurrency, MIN_CONCURRENCY);
        assert_eq!(low.timeout, Duration::from_millis(1));
        assert_eq!(low.max_bytes_per_host, 1);

        let high = MultiExecOptions {
            concurrency: 999,
            timeout: Duration::from_secs(9999),
            max_bytes_per_host: 1024 * 1024,
        }
        .normalized();
        assert_eq!(high.concurrency, MAX_CONCURRENCY);
        assert_eq!(high.timeout, MAX_TIMEOUT);
        assert_eq!(high.max_bytes_per_host, MAX_BYTES_PER_HOST);
    }

    #[tokio::test]
    async fn parallel_execution_respects_concurrency_cap_and_collects_outputs() {
        let mut servers = Vec::new();
        let mut targets = Vec::new();
        let mut kh_dirs = Vec::new();
        let mut ports_by_id = std::collections::HashMap::new();

        for i in 0..6 {
            let (port, _auth, handle) = spawn_mock_server(MockBehavior::Echo {
                stdout: format!("\x1b[32mhello-{i}\x1b[0m\n").into_bytes(),
                stderr: if i % 2 == 0 {
                    Vec::new()
                } else {
                    format!("warn-{i}\n").into_bytes()
                },
                exit_code: if i == 3 { 2 } else { 0 },
                delay: Duration::from_millis(40),
            })
            .await;
            let kh_dir = write_known_hosts_for_port(port);
            ports_by_id.insert(format!("h-{i}"), (port, kh_dir.path().join("known_hosts")));
            targets.push(make_target(i, port));
            servers.push(handle);
            kh_dirs.push(kh_dir);
        }

        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let ports_by_id = Arc::new(ports_by_id);

        let (tx, mut rx) = mpsc::unbounded_channel();
        let cancel = MultiExecCancel::new(targets.len());

        let in_flight_c = in_flight.clone();
        let peak_c = peak.clone();
        let ports_c = ports_by_id.clone();

        let results = run_multi_exec(
            targets,
            "uname -a".into(),
            MultiExecOptions {
                concurrency: 2,
                timeout: Duration::from_secs(10),
                max_bytes_per_host: DEFAULT_MAX_BYTES_PER_HOST,
            },
            cancel,
            Some(tx),
            move |target, _cancel, _clock| {
                let in_flight = in_flight_c.clone();
                let peak = peak_c.clone();
                let (port, kh) = ports_c.get(&target.host_id).unwrap().clone();
                async move {
                    let cur = in_flight.fetch_add(1, Ordering::AcqRel) + 1;
                    peak.fetch_max(cur, Ordering::AcqRel);
                    let opts = test_connect_opts(port, kh, StrictHostKeyChecking::Yes);
                    let conn = SshConnection::connect(&opts, Arc::new(DenyPrompter)).await;
                    in_flight.fetch_sub(1, Ordering::AcqRel);
                    conn.map(|c| MultiExecLease::Direct(Arc::new(c)))
                }
            },
        )
        .await
        .unwrap();

        assert_eq!(results.len(), 6);
        assert!(
            peak.load(Ordering::Acquire) <= 2,
            "peak concurrency exceeded 2: {}",
            peak.load(Ordering::Acquire)
        );
        for (i, r) in results.iter().enumerate() {
            assert_eq!(r.stdout, format!("hello-{i}\n"));
            if i == 3 {
                assert_eq!(r.status, HostExecStatus::FailedExit(2));
                assert_eq!(r.exit_code, Some(2));
                assert!(r.is_failed());
            } else {
                assert_eq!(r.status, HostExecStatus::Succeeded);
                assert_eq!(r.exit_code, Some(0));
                assert!(r.is_success());
            }
        }

        let mut finished_events = 0;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, HostExecProgress::Finished { .. }) {
                finished_events += 1;
            }
        }
        assert_eq!(finished_events, 6);

        for h in servers {
            h.abort();
        }
    }

    #[tokio::test]
    async fn noisy_output_truncates_cleanly_without_starving_siblings() {
        let noisy_payload = vec![b'X'; 512 * 1024];
        let (p_noisy, _, h1) = spawn_mock_server(MockBehavior::Echo {
            stdout: noisy_payload,
            stderr: Vec::new(),
            exit_code: 0,
            delay: Duration::ZERO,
        })
        .await;
        let (p_ok, _, h2) = spawn_mock_server(MockBehavior::Echo {
            stdout: b"clean-ok\n".to_vec(),
            stderr: Vec::new(),
            exit_code: 0,
            delay: Duration::ZERO,
        })
        .await;

        let kh1 = write_known_hosts_for_port(p_noisy);
        let kh2 = write_known_hosts_for_port(p_ok);
        let map = Arc::new(std::collections::HashMap::from([
            ("h-0".to_string(), (p_noisy, kh1.path().join("known_hosts"))),
            ("h-1".to_string(), (p_ok, kh2.path().join("known_hosts"))),
        ]));

        let targets = vec![make_target(0, p_noisy), make_target(1, p_ok)];
        let results = run_multi_exec(
            targets,
            "yes".into(),
            MultiExecOptions {
                concurrency: 2,
                timeout: Duration::from_secs(10),
                max_bytes_per_host: 16 * 1024,
            },
            MultiExecCancel::new(2),
            None,
            move |target, _, _| {
                let (port, kh) = map.get(&target.host_id).unwrap().clone();
                async move {
                    let opts = test_connect_opts(port, kh, StrictHostKeyChecking::Yes);
                    SshConnection::connect(&opts, Arc::new(DenyPrompter))
                        .await
                        .map(|c| MultiExecLease::Direct(Arc::new(c)))
                }
            },
        )
        .await
        .unwrap();

        assert!(results[0].stdout_truncated);
        assert_eq!(results[0].stdout.len(), 16 * 1024);
        assert_eq!(results[0].exit_code, Some(0));
        assert_eq!(results[1].stdout, "clean-ok\n");
        assert!(!results[1].stdout_truncated);

        h1.abort();
        h2.abort();
    }

    #[tokio::test]
    async fn timeout_and_error_are_isolated_from_healthy_hosts() {
        let (p_hang, _, h1) = spawn_mock_server(MockBehavior::Hang).await;
        let (p_ok1, _, h2) = spawn_mock_server(MockBehavior::Echo {
            stdout: b"ok-1\n".to_vec(),
            stderr: Vec::new(),
            exit_code: 0,
            delay: Duration::ZERO,
        })
        .await;
        let (p_ok2, _, h3) = spawn_mock_server(MockBehavior::Echo {
            stdout: b"ok-2\n".to_vec(),
            stderr: Vec::new(),
            exit_code: 0,
            delay: Duration::ZERO,
        })
        .await;

        let kh_hang = write_known_hosts_for_port(p_hang);
        let kh_ok1 = write_known_hosts_for_port(p_ok1);
        let kh_ok2 = write_known_hosts_for_port(p_ok2);
        let map = Arc::new(std::collections::HashMap::from([
            (
                "h-0".to_string(),
                Some((p_hang, kh_hang.path().join("known_hosts"))),
            ),
            ("h-1".to_string(), None),
            (
                "h-2".to_string(),
                Some((p_ok1, kh_ok1.path().join("known_hosts"))),
            ),
            (
                "h-3".to_string(),
                Some((p_ok2, kh_ok2.path().join("known_hosts"))),
            ),
        ]));

        let targets = vec![
            make_target(0, p_hang),
            make_target(1, 0),
            make_target(2, p_ok1),
            make_target(3, p_ok2),
        ];

        let results = run_multi_exec(
            targets,
            "check".into(),
            MultiExecOptions {
                concurrency: 4,
                timeout: Duration::from_millis(350),
                max_bytes_per_host: DEFAULT_MAX_BYTES_PER_HOST,
            },
            MultiExecCancel::new(4),
            None,
            move |target, _, _| {
                let entry = map.get(&target.host_id).unwrap().clone();
                async move {
                    let Some((port, kh)) = entry else {
                        return Err(SshError::Channel("simulated connect failure".into()));
                    };
                    let opts = test_connect_opts(port, kh, StrictHostKeyChecking::Yes);
                    SshConnection::connect(&opts, Arc::new(DenyPrompter))
                        .await
                        .map(|c| MultiExecLease::Direct(Arc::new(c)))
                }
            },
        )
        .await
        .unwrap();

        assert!(results[0].timed_out);
        assert_eq!(results[0].status, HostExecStatus::TimedOut);
        assert!(matches!(results[1].status, HostExecStatus::Error(_)));
        assert_eq!(results[2].status, HostExecStatus::Succeeded);
        assert_eq!(results[2].stdout, "ok-1\n");
        assert_eq!(results[3].status, HostExecStatus::Succeeded);
        assert_eq!(results[3].stdout, "ok-2\n");

        h1.abort();
        h2.abort();
        h3.abort();
    }

    #[tokio::test]
    async fn per_host_and_global_cancellation_stop_in_flight_and_queued_hosts() {
        let (p_hang, _, h1) = spawn_mock_server(MockBehavior::Hang).await;
        let (p_ok, _, h2) = spawn_mock_server(MockBehavior::Echo {
            stdout: b"done\n".to_vec(),
            stderr: Vec::new(),
            exit_code: 0,
            delay: Duration::from_millis(120),
        })
        .await;
        let kh_hang = write_known_hosts_for_port(p_hang);
        let kh_ok = write_known_hosts_for_port(p_ok);

        // Per-host cancel: cancel target 0 while target 1 still succeeds.
        let map = Arc::new(std::collections::HashMap::from([
            (
                "h-0".to_string(),
                (p_hang, kh_hang.path().join("known_hosts")),
            ),
            ("h-1".to_string(), (p_ok, kh_ok.path().join("known_hosts"))),
        ]));
        let cancel = MultiExecCancel::new(2);
        let cancel_bg = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            cancel_bg.cancel_host(0);
        });

        let map_c = map.clone();
        let results = run_multi_exec(
            vec![make_target(0, p_hang), make_target(1, p_ok)],
            "sleep".into(),
            MultiExecOptions {
                concurrency: 2,
                timeout: Duration::from_secs(10),
                max_bytes_per_host: DEFAULT_MAX_BYTES_PER_HOST,
            },
            cancel,
            None,
            move |target, _, _| {
                let (port, kh) = map_c.get(&target.host_id).unwrap().clone();
                async move {
                    let opts = test_connect_opts(port, kh, StrictHostKeyChecking::Yes);
                    SshConnection::connect(&opts, Arc::new(DenyPrompter))
                        .await
                        .map(|c| MultiExecLease::Direct(Arc::new(c)))
                }
            },
        )
        .await
        .unwrap();

        assert!(results[0].cancelled);
        assert_eq!(results[0].status, HostExecStatus::Cancelled);
        assert_eq!(results[1].status, HostExecStatus::Succeeded);

        // Global cancel: concurrency 1 with 3 hanging targets -> queued hosts never connect.
        let connects = Arc::new(AtomicUsize::new(0));
        let cancel_all = MultiExecCancel::new(3);
        let cancel_all_bg = cancel_all.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            cancel_all_bg.cancel_all();
        });
        let kh_hang_path = kh_hang.path().join("known_hosts");
        let connects_c = connects.clone();
        let results2 = run_multi_exec(
            vec![
                make_target(0, p_hang),
                make_target(1, p_hang),
                make_target(2, p_hang),
            ],
            "sleep".into(),
            MultiExecOptions {
                concurrency: 1,
                timeout: Duration::from_secs(10),
                max_bytes_per_host: DEFAULT_MAX_BYTES_PER_HOST,
            },
            cancel_all,
            None,
            move |_target, _, _| {
                let connects = connects_c.clone();
                let kh = kh_hang_path.clone();
                async move {
                    connects.fetch_add(1, Ordering::AcqRel);
                    let opts = test_connect_opts(p_hang, kh, StrictHostKeyChecking::Yes);
                    SshConnection::connect(&opts, Arc::new(DenyPrompter))
                        .await
                        .map(|c| MultiExecLease::Direct(Arc::new(c)))
                }
            },
        )
        .await
        .unwrap();

        assert!(results2.iter().all(|r| r.cancelled));
        assert_eq!(
            connects.load(Ordering::Acquire),
            1,
            "queued targets must not connect after global cancel"
        );

        h1.abort();
        h2.abort();
    }

    #[tokio::test]
    async fn unknown_host_key_fails_closed_without_sending_credentials() {
        let (port, auth_seen, h) = spawn_mock_server(MockBehavior::Echo {
            stdout: b"should-never-run\n".to_vec(),
            stderr: Vec::new(),
            exit_code: 0,
            delay: Duration::ZERO,
        })
        .await;
        let empty_dir = tempfile::tempdir().unwrap();
        let empty_kh = empty_dir.path().join("known_hosts");

        for policy in [StrictHostKeyChecking::Yes, StrictHostKeyChecking::Ask] {
            let kh = empty_kh.clone();
            let results = run_multi_exec(
                vec![make_target(0, port)],
                "id".into(),
                MultiExecOptions::default(),
                MultiExecCancel::new(1),
                None,
                move |_, _, _| {
                    let kh = kh.clone();
                    async move {
                        let opts = test_connect_opts(port, kh, policy);
                        SshConnection::connect(&opts, Arc::new(DenyPrompter))
                            .await
                            .map(|c| MultiExecLease::Direct(Arc::new(c)))
                    }
                },
            )
            .await
            .unwrap();

            assert!(matches!(results[0].status, HostExecStatus::Error(_)));
            assert!(
                !auth_seen.load(Ordering::Acquire),
                "server must NEVER see auth attempt when host key is unverified ({policy:?})"
            );
        }

        h.abort();
    }

    async fn one_run(port: u16, kh: std::path::PathBuf, timeout: Duration) -> HostExecOutcome {
        let mut results = run_multi_exec(
            vec![make_target(0, port)],
            "id".into(),
            MultiExecOptions {
                timeout,
                ..MultiExecOptions::default()
            },
            MultiExecCancel::new(1),
            None,
            move |_, _, _| {
                let kh = kh.clone();
                async move {
                    let opts = test_connect_opts(port, kh, StrictHostKeyChecking::Yes);
                    SshConnection::connect(&opts, Arc::new(DenyPrompter))
                        .await
                        .map(|c| MultiExecLease::Direct(Arc::new(c)))
                }
            },
        )
        .await
        .unwrap();
        results.remove(0)
    }

    #[tokio::test]
    async fn a_held_clock_does_not_use_up_the_hosts_time_and_can_be_cancelled() {
        let one = |hold: bool, cancel: MultiExecCancel| {
            run_multi_exec(
                vec![make_target(0, 1)],
                "id".into(),
                MultiExecOptions {
                    timeout: Duration::from_millis(150),
                    ..MultiExecOptions::default()
                },
                cancel,
                None,
                move |_, _, clock: HostClock| async move {
                    let held = hold.then(|| clock.hold());
                    tokio::time::sleep(Duration::from_millis(600)).await;
                    drop(held);
                    Err(SshError::Config("the connector ended".into()))
                },
            )
        };
        let out = one(false, MultiExecCancel::new(1)).await.unwrap();
        assert_eq!(out[0].status, HostExecStatus::TimedOut);
        let out = one(true, MultiExecCancel::new(1)).await.unwrap();
        assert!(
            matches!(out[0].status, HostExecStatus::Error(_)),
            "{:?}",
            out[0]
        );

        let cancel = MultiExecCancel::new(1);
        let stop = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            stop.cancel_all();
        });
        let out = one(true, cancel).await.unwrap();
        assert_eq!(out[0].status, HostExecStatus::Cancelled);
    }

    #[tokio::test]
    async fn an_outcome_says_whether_the_command_went_out() {
        let (port, _auth, h) = spawn_mock_server(MockBehavior::Hang).await;
        let dir = write_known_hosts_for_port(port);
        let out = one_run(port, dir.path().join("known_hosts"), Duration::from_secs(2)).await;
        assert_eq!(out.status, HostExecStatus::TimedOut);
        assert!(out.command_sent);
        assert_eq!(out.short_label(), "Timed out (may still be running)");
        h.abort();

        // No known key: nothing was sent.
        let empty = tempfile::tempdir().unwrap();
        let out = one_run(
            port,
            empty.path().join("known_hosts"),
            Duration::from_secs(2),
        )
        .await;
        assert!(!out.command_sent);
        assert_eq!(out.short_label(), "Error");
    }

    #[tokio::test]
    async fn output_already_received_is_kept_when_the_connection_drops() {
        let (port, _auth, h) = spawn_mock_server(MockBehavior::Drop {
            stdout: b"half of it\n".to_vec(),
        })
        .await;
        let dir = write_known_hosts_for_port(port);
        let out = one_run(
            port,
            dir.path().join("known_hosts"),
            Duration::from_secs(10),
        )
        .await;
        assert!(matches!(out.status, HostExecStatus::Error(_)), "{out:?}");
        assert_eq!(out.stdout, "half of it\n");
        assert!(out.command_sent);
        assert!(out.may_still_run(), "{out:?}");
        h.abort();
    }

    #[tokio::test]
    async fn a_channel_closed_without_a_status_is_not_said_to_be_running() {
        let (port, _auth, h) = spawn_mock_server(MockBehavior::Close {
            stdout: b"all of it\n".to_vec(),
        })
        .await;
        let dir = write_known_hosts_for_port(port);
        let out = one_run(
            port,
            dir.path().join("known_hosts"),
            Duration::from_secs(10),
        )
        .await;
        assert_eq!(out.stdout, "all of it\n");
        assert!(out.command_sent && !out.interrupted, "{out:?}");
        assert_eq!(out.short_label(), "Error");
        h.abort();
    }

    #[test]
    fn debug_output_holds_sizes_and_no_text() {
        let target = make_target(0, 22);
        let mut out = HostExecOutcome::error(&target, "server-said-this", 1);
        out.stdout = "secret-stdout".into();
        out.stderr = "secret-stderr".into();
        let progress = HostExecProgress::Finished {
            index: 0,
            host_id: out.host_id.clone(),
            outcome: Box::new(out.clone()),
        };
        for text in [format!("{out:?}"), format!("{progress:?}")] {
            for leaked in ["secret-stdout", "secret-stderr", "server-said-this"] {
                assert!(!text.contains(leaked), "{text}");
            }
            assert!(text.contains("stdout_len: 13"), "{text}");
        }
    }
}
