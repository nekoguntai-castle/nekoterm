//! One bounded child process: no shell, capped stdout and stderr in wiped buffers, a wall-clock
//! timeout, an optional cancel flag, and no blocking join on a pipe reader.

use std::fmt;
use std::io::{Read, Write};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

/// How often a wait looks at the cancel flag.
pub const POLL: Duration = Duration::from_millis(20);

/// A flag that stops a running operation. Clones share it.
#[derive(Debug, Clone, Default)]
pub struct Cancel(Arc<AtomicBool>);

// Host discovery passes no flag.
#[cfg_attr(not(feature = "ext-secrets"), allow(dead_code))]
impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

pub struct Limits<'a> {
    /// Bytes of stdout kept; one more is read so that the caller can tell it was exceeded.
    pub stdout: usize,
    /// Bytes of stderr kept.
    pub stderr: usize,
    pub timeout: Duration,
    pub cancel: Option<&'a Cancel>,
    /// Start the child in its own process group (Unix) and kill the whole group when giving up.
    /// Too much stdout is then [`RunError::TooLarge`] at once.
    pub kill_tree: bool,
    pub thread_name: &'static str,
}

#[derive(Debug)]
pub struct Output {
    pub status: ExitStatus,
    pub stdout: Zeroizing<Vec<u8>>,
    /// Read only when the child failed.
    pub stderr: Zeroizing<Vec<u8>>,
}

#[derive(Debug)]
pub enum RunError {
    NotFound,
    Io(std::io::Error),
    MissingPipe(&'static str),
    Thread(&'static str),
    TimedOut,
    Cancelled,
    TooLarge,
}

impl fmt::Display for RunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RunError::NotFound => f.write_str("program not found"),
            RunError::Io(e) => write!(f, "{e}"),
            RunError::MissingPipe(name) => write!(f, "missing {name} pipe"),
            RunError::Thread(name) => write!(f, "failed to start {name}"),
            RunError::TimedOut => f.write_str("command timed out"),
            RunError::Cancelled => f.write_str("cancelled"),
            RunError::TooLarge => f.write_str("output too large"),
        }
    }
}

/// Keep the first `cap` bytes of `source`. With `drain` the rest is read and dropped, so that the
/// writer never blocks; without it reading stops there. The buffer never moves, so wiping it
/// wipes every copy made here.
pub fn read_capped(mut source: impl Read, cap: usize, drain: bool) -> Zeroizing<Vec<u8>> {
    let mut buf = Zeroizing::new(vec![0u8; cap]);
    let mut len = 0;
    while len < cap {
        match source.read(&mut buf[len..]) {
            Ok(0) => break,
            Ok(n) => len += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    if drain && len == cap {
        let mut rest = Zeroizing::new([0u8; 1024]);
        while matches!(source.read(&mut rest[..]), Ok(n) if n > 0) {}
    }
    buf.truncate(len);
    buf
}

fn spawn_thread(name: String, run: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name(name)
        .stack_size(crate::IO_THREAD_STACK)
        .spawn(run)
        .map(|_| ())
}

/// Kill the child (and its group, with `tree`) and reap it. The group is only signalled while the
/// child is unreaped, so its id cannot belong to anything else.
fn stop(child: &mut Child, tree: bool) {
    if tree {
        os::kill_group(child.id());
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn cancelled(limits: &Limits<'_>) -> bool {
    limits.cancel.is_some_and(Cancel::is_cancelled)
}

/// Run `command`, feeding `input` to its stdin (closed right after; no input means no stdin).
pub fn run(
    mut command: Command,
    input: Option<Zeroizing<Vec<u8>>>,
    limits: &Limits<'_>,
) -> Result<Output, RunError> {
    if cancelled(limits) {
        return Err(RunError::Cancelled);
    }
    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if limits.kill_tree {
        os::own_group(&mut command);
    }

    let mut child = {
        let _guard = crate::platform::spawn_lock();
        command.spawn().map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => RunError::NotFound,
            _ => RunError::Io(e),
        })?
    };
    let deadline = Instant::now() + limits.timeout;
    let tree = limits.kill_tree;

    let (out_rx, err_rx) = match start_pipes(&mut child, input, limits) {
        Ok(pipes) => pipes,
        Err(e) => {
            stop(&mut child, tree);
            return Err(e);
        }
    };

    // Stdout first, and only then the exit status: the child stays unreaped while anything may
    // still have to be killed.
    let stdout = loop {
        if cancelled(limits) {
            stop(&mut child, tree);
            return Err(RunError::Cancelled);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        match out_rx.recv_timeout(left.min(POLL)) {
            Ok(bytes) => break bytes,
            Err(RecvTimeoutError::Timeout) if !left.is_zero() => {}
            Err(_) => {
                stop(&mut child, tree);
                return Err(RunError::TimedOut);
            }
        }
    };
    if tree && stdout.len() > limits.stdout {
        stop(&mut child, tree);
        return Err(RunError::TooLarge);
    }

    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                stop(&mut child, tree);
                return Err(RunError::Io(e));
            }
        }
        if cancelled(limits) {
            stop(&mut child, tree);
            return Err(RunError::Cancelled);
        }
        if Instant::now() >= deadline {
            stop(&mut child, tree);
            return Err(RunError::TimedOut);
        }
        std::thread::sleep(POLL.min(Duration::from_millis(5)));
    };

    let stderr = if status.success() {
        Zeroizing::default()
    } else {
        let left = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(250));
        err_rx.recv_timeout(left).unwrap_or_default()
    };

    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

type Pipe = mpsc::Receiver<Zeroizing<Vec<u8>>>;

fn start_pipes(
    child: &mut Child,
    input: Option<Zeroizing<Vec<u8>>>,
    limits: &Limits<'_>,
) -> Result<(Pipe, Pipe), RunError> {
    let name = limits.thread_name;
    let stdout = child.stdout.take().ok_or(RunError::MissingPipe("stdout"))?;
    let stderr = child.stderr.take();
    let (out_tx, out_rx) = mpsc::channel();
    let (err_tx, err_rx) = mpsc::channel();

    if let Some(input) = input {
        let mut stdin = child.stdin.take().ok_or(RunError::MissingPipe("stdin"))?;
        // A child that never reads it must not block this thread.
        spawn_thread(format!("{name}-stdin"), move || {
            let _ = stdin.write_all(&input);
        })
        .map_err(|_| RunError::Thread("stdin writer"))?;
    }

    let out_cap = limits.stdout.saturating_add(1);
    spawn_thread(format!("{name}-stdout"), move || {
        let _ = out_tx.send(read_capped(stdout, out_cap, false));
    })
    .map_err(|_| RunError::Thread("stdout reader"))?;

    let err_cap = limits.stderr;
    spawn_thread(format!("{name}-stderr"), move || {
        if let Some(stderr) = stderr {
            let _ = err_tx.send(read_capped(stderr, err_cap, true));
        }
    })
    .map_err(|_| RunError::Thread("stderr reader"))?;

    Ok((out_rx, err_rx))
}

#[cfg(unix)]
mod os {
    use std::os::unix::process::CommandExt;

    pub fn own_group(command: &mut std::process::Command) {
        command.process_group(0);
    }

    pub fn kill_group(leader: u32) {
        let Ok(group) = libc::pid_t::try_from(leader) else {
            return;
        };
        if group > 1 {
            // SAFETY: signals the group made for this child, which is not reaped yet.
            unsafe { libc::killpg(group, libc::SIGKILL) };
        }
    }
}

/// Elsewhere only the child itself is killed.
#[cfg(not(unix))]
mod os {
    pub fn own_group(_command: &mut std::process::Command) {}

    pub fn kill_group(_leader: u32) {}
}
