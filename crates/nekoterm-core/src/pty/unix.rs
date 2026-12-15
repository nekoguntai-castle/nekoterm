//! Unix backend: `openpty` + `fork`/`exec`, a reader thread that polls the pty
//! master (plus a wake pipe and, on Linux, a pidfd of the child), a writer
//! thread, SIGHUP/SIGKILL close and reaping. Lifecycle semantics are described
//! in [`super`]; this file only implements them with POSIX calls.
//!
//! An idle session costs no wakeups: the reader sleeps in `poll(2)` on the pty
//! master, a wake pipe and (Linux) a pidfd of the child. Without pidfd it falls
//! back to a 100 ms waitpid tick.

use super::coalesce::{FrameSink, Out, Stop};
use super::unix_spawn as spawn;
use super::{
    CLOSE_GRACE, Event, EventSink, IN_CHANNEL, OUT_CHANNEL, SpawnOptions, State, TrySendEventError,
};
use crate::spec::SpawnSpec;
use bytes::{Bytes, BytesMut};
use std::future::Future;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// Refill the read arena when less than this much spare room remains.
const MIN_SPARE: usize = 16 * 1024;
/// Size of the read arena; reads land directly in it and frames are
/// zero-copy slices of it.
const ARENA: usize = 256 * 1024;
/// Without pidfd: how often the reader checks whether the child exited.
const FALLBACK_TICK_MS: i32 = 100;
/// After the child exits, keep reading the pty for at most this long. Output
/// the child already wrote sits in the kernel's pty buffer (a few tens of KiB)
/// and drains in well under a millisecond at the 100 MB/s the reader sustains,
/// so the bound only matters when something else (a background job of the
/// shell) still holds the slave side open and the pty never reports hangup. It
/// is the longest a tab can linger after its shell has exited: long enough for
/// any buffered output, short enough that closing a tab does not feel stuck.
const EXIT_DRAIN: Duration = Duration::from_millis(200);

// ---------------------------------------------------------------------------
// Wake pipe
// ---------------------------------------------------------------------------

/// A self-pipe a thread can sleep on in `poll(2)`; also usable as a `Waker`.
struct Wake {
    r: OwnedFd,
    w: OwnedFd,
}

impl Wake {
    fn new() -> std::io::Result<Arc<Wake>> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: pipe fills the array.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: two fresh descriptors we own.
        let (r, w) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        for fd in [r.as_raw_fd(), w.as_raw_fd()] {
            // SAFETY: flag updates on descriptors we own.
            unsafe {
                let fl = libc::fcntl(fd, libc::F_GETFL);
                libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
                let fd_fl = libc::fcntl(fd, libc::F_GETFD);
                libc::fcntl(fd, libc::F_SETFD, fd_fl | libc::FD_CLOEXEC);
            }
        }
        Ok(Arc::new(Wake { r, w }))
    }

    fn fd(&self) -> RawFd {
        self.r.as_raw_fd()
    }

    fn notify(&self) {
        let b = 1u8;
        // SAFETY: one byte from a local; a full pipe (EAGAIN) already means "woken".
        unsafe { libc::write(self.w.as_raw_fd(), (&raw const b).cast(), 1) };
    }

    fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: reading into a local buffer from a non-blocking pipe.
            let n = unsafe { libc::read(self.r.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }

    /// Sleep until notified (or `timeout_ms`, -1 = forever), then clear the notification.
    fn wait(&self, timeout_ms: i32) {
        poll_fds(&mut [pollfd(self.fd(), libc::POLLIN)], timeout_ms);
        self.drain();
    }
}

impl std::task::Wake for Wake {
    fn wake(self: Arc<Self>) {
        self.notify();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.notify();
    }
}

fn pollfd(fd: RawFd, events: i16) -> libc::pollfd {
    libc::pollfd {
        fd,
        events,
        revents: 0,
    }
}

/// poll(2) that treats EINTR as a timeout; returns the number of ready entries.
fn poll_fds(fds: &mut [libc::pollfd], timeout_ms: i32) -> i32 {
    // SAFETY: a valid slice of pollfd.
    let r = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
    r.max(0)
}

// ---------------------------------------------------------------------------
// Shared state
// ---------------------------------------------------------------------------

/// State shared between the session and its worker threads.
struct Core {
    pid: i32,
    /// The single lifecycle value. While it is `Running` or `Closing` the child
    /// is not reaped, so `pid` is still ours to signal.
    state: Mutex<State>,
    reader_wake: Arc<Wake>,
    writer_wake: Arc<Wake>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

enum Reaped {
    Not,
    Done(State),
}

impl Core {
    fn state(&self) -> State {
        lock(&self.state).clone()
    }

    fn is_closing(&self) -> bool {
        matches!(*lock(&self.state), State::Closing)
    }

    /// True once the session is no longer `Running` (closing or over).
    fn is_over(&self) -> bool {
        !matches!(*lock(&self.state), State::Running)
    }

    /// Ask the session to close: `Running` becomes `Closing`, `sig` goes to the
    /// child if it is not reaped yet, and both workers are woken.
    fn begin_close(&self, sig: libc::c_int) {
        {
            let mut st = lock(&self.state);
            match *st {
                State::Running => *st = State::Closing,
                State::Closing => {}
                _ => {
                    // Already over (the child ended by itself): a parked writer may still wait.
                    self.writer_wake.notify();
                    return;
                }
            }
            // SAFETY: the child is not reaped while the state is Running/Closing (guarded by the mutex).
            unsafe { libc::kill(self.pid, sig) };
        }
        self.reader_wake.notify();
        self.writer_wake.notify();
    }

    fn signal(&self, sig: libc::c_int) {
        let st = lock(&self.state);
        if matches!(*st, State::Running | State::Closing) {
            // SAFETY: as in `begin_close`.
            unsafe { libc::kill(self.pid, sig) };
        }
    }

    /// Try to reap the child (never blocks). On success the final state is
    /// recorded and returned. `fail` turns the result into `Failed`.
    fn reap(&self, fail: Option<&str>) -> Reaped {
        let mut st = lock(&self.state);
        if st.is_final() {
            return Reaped::Done(st.clone());
        }
        let mut status: libc::c_int = 0;
        // SAFETY: waitpid on our own child with a valid out pointer.
        let r = unsafe { libc::waitpid(self.pid, &mut status, libc::WNOHANG) };
        if r == 0 {
            return Reaped::Not;
        }
        if r < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            return Reaped::Not;
        }
        let fin = if let Some(msg) = fail {
            State::Failed(msg.to_string())
        } else if r < 0 {
            // Already reaped by somebody else (SIGCHLD ignored?): the status is lost.
            State::Failed("the exit status of the child is not available".into())
        } else if matches!(*st, State::Closing) {
            State::Closed
        } else if libc::WIFSIGNALED(status) {
            State::Signaled(libc::WTERMSIG(status))
        } else {
            State::Exited(libc::WEXITSTATUS(status))
        };
        *st = fin.clone();
        // A writer parked on a full pty waits only for its own wake pipe: tell it the session is
        // over (a child that ends on its own never goes through `begin_close`).
        self.writer_wake.notify();
        Reaped::Done(fin)
    }
}

/// A running local PTY session. Output arrives on the receiver returned by
/// [`Session::spawn`]; the channel is bounded, so a consumer that stops reading
/// stops the PTY reader (backpressure). Dropping the session closes it exactly
/// like [`Session::kill`].
pub struct Session {
    core: Arc<Core>,
    master: OwnedFd,
    /// Bounded input queue feeding the writer thread. Async callers can
    /// `send().await`; threads can `blocking_send`.
    pub input_tx: mpsc::Sender<Bytes>,
    /// The start folder that was asked for and not used (the shell started elsewhere).
    cwd_fallback: Option<super::CwdFallback>,
}

fn dup_cloexec(fd: RawFd) -> std::io::Result<OwnedFd> {
    // SAFETY: plain fcntl on a descriptor we were given; the result is wrapped immediately.
    let n = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: n is a fresh descriptor we exclusively own.
    Ok(unsafe { OwnedFd::from_raw_fd(n) })
}

enum ExitWatch {
    /// An OS descriptor (`pidfd` on Linux, `kqueue` on macOS/BSD) that becomes `POLLIN` when the
    /// child exits.
    Fd(OwnedFd),
    /// The child had already exited before the watch was registered (`ESRCH`).
    #[cfg_attr(
        not(any(
            target_os = "linux",
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd"
        )),
        allow(dead_code)
    )]
    AlreadyExited,
    /// No OS exit-watch fd available (or `opts.poll_fallback`); fall back to `FALLBACK_TICK_MS`.
    PollFallback,
}

#[cfg(target_os = "linux")]
fn open_exit_watch(pid: i32) -> ExitWatch {
    // SAFETY: pidfd_open takes a pid and flags and returns a new descriptor or -1.
    let r = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if r >= 0 {
        // SAFETY: a non-negative result is a fresh descriptor we own.
        ExitWatch::Fd(unsafe { OwnedFd::from_raw_fd(r as RawFd) })
    } else if std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
        ExitWatch::AlreadyExited
    } else {
        ExitWatch::PollFallback
    }
}

#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd"
))]
fn open_exit_watch(pid: i32) -> ExitWatch {
    // SAFETY: kqueue() allocates a new kernel event queue descriptor or returns -1.
    let kq = unsafe { libc::kqueue() };
    if kq < 0 {
        return ExitWatch::PollFallback;
    }
    // SAFETY: kq is a fresh descriptor we exclusively own.
    let kq = unsafe { OwnedFd::from_raw_fd(kq) };
    // SAFETY: flag update on a descriptor we own.
    unsafe {
        let fl = libc::fcntl(kq.as_raw_fd(), libc::F_GETFD);
        if fl < 0 || libc::fcntl(kq.as_raw_fd(), libc::F_SETFD, fl | libc::FD_CLOEXEC) < 0 {
            return ExitWatch::PollFallback;
        }
    }
    // SAFETY: kevent is plain C data; zero-initialised then populated with the fields we use.
    let mut kev: libc::kevent = unsafe { std::mem::zeroed() };
    kev.ident = pid as _;
    kev.filter = libc::EVFILT_PROC;
    kev.flags = libc::EV_ADD | libc::EV_ONESHOT;
    kev.fflags = libc::NOTE_EXIT;
    loop {
        // SAFETY: registering one changelist entry on our kqueue descriptor; no eventlist output.
        let r = unsafe {
            libc::kevent(
                kq.as_raw_fd(),
                &kev,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        if r >= 0 {
            return ExitWatch::Fd(kq);
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::ESRCH) => return ExitWatch::AlreadyExited,
            _ => return ExitWatch::PollFallback,
        }
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd"
)))]
fn open_exit_watch(_pid: i32) -> ExitWatch {
    ExitWatch::PollFallback
}

/// A worker thread could not start: do not leave an unattended shell behind.
fn abort_spawn(pid: i32, e: &std::io::Error) -> String {
    let mut st = 0;
    // SAFETY: the pid was just spawned by us and is not reaped; SIGKILL cannot be ignored.
    unsafe {
        libc::kill(pid, libc::SIGKILL);
        libc::waitpid(pid, &mut st, 0);
    }
    format!("thread spawn failed: {e}")
}

impl Session {
    /// Spawn the shell and start the worker threads.
    /// `name` is only used to label the worker threads (`pty-read-<name>`).
    pub fn spawn(name: &str, spec: SpawnSpec) -> Result<(Session, mpsc::Receiver<Event>), String> {
        Self::spawn_with(name, spec, SpawnOptions::default())
    }

    pub fn spawn_with(
        name: &str,
        spec: SpawnSpec,
        opts: SpawnOptions,
    ) -> Result<(Session, mpsc::Receiver<Event>), String> {
        let (out_tx, out_rx) = mpsc::channel(OUT_CHANNEL);
        let session = Self::spawn_inner(name, spec, opts, EventSink::Pty(out_tx))?;
        Ok((session, out_rx))
    }

    pub(crate) fn spawn_stream(
        name: &str,
        spec: SpawnSpec,
    ) -> Result<(Session, mpsc::Receiver<crate::stream::SessionEvent>), String> {
        let (out_tx, out_rx) = mpsc::channel(crate::stream::OUT_CHANNEL);
        let session = Self::spawn_inner(
            name,
            spec,
            SpawnOptions::default(),
            EventSink::Stream(out_tx),
        )?;
        Ok((session, out_rx))
    }

    fn spawn_inner(
        name: &str,
        spec: SpawnSpec,
        opts: SpawnOptions,
        out_tx: EventSink,
    ) -> Result<Session, String> {
        let spawned = spawn::spawn(&spec)?;
        let pid = spawned.pid;
        let master = spawned.master;
        let cwd_fallback = spawned.cwd_fallback;
        let setup = || -> Result<_, String> {
            let raw = master.as_raw_fd();
            let read_fd = dup_cloexec(raw).map_err(|e| format!("dup failed: {e}"))?;
            let write_fd = dup_cloexec(raw).map_err(|e| format!("dup failed: {e}"))?;
            // O_NONBLOCK lives on the shared open file description: reads are
            // poll-gated and writes handle EAGAIN, so neither thread can wedge.
            // SAFETY: fcntl flag update on a descriptor we own.
            unsafe {
                let fl = libc::fcntl(raw, libc::F_GETFL);
                if fl < 0 || libc::fcntl(raw, libc::F_SETFL, fl | libc::O_NONBLOCK) < 0 {
                    return Err("failed to set pty non-blocking".to_string());
                }
            }
            let rw = Wake::new().map_err(|e| format!("pipe failed: {e}"))?;
            let ww = Wake::new().map_err(|e| format!("pipe failed: {e}"))?;
            Ok((read_fd, write_fd, rw, ww))
        };
        let (read_fd, write_fd, reader_wake, writer_wake) = match setup() {
            Ok(x) => x,
            Err(e) => {
                abort_spawn(pid, &std::io::Error::other(e.clone()));
                return Err(e);
            }
        };
        let exit_watch = if opts.poll_fallback {
            ExitWatch::PollFallback
        } else {
            open_exit_watch(pid)
        };
        let core = Arc::new(Core {
            pid,
            state: Mutex::new(State::Running),
            reader_wake: reader_wake.clone(),
            writer_wake: writer_wake.clone(),
        });
        let (input_tx, input_rx) = mpsc::channel(IN_CHANNEL);
        super::announce_cwd_fallback(&out_tx, cwd_fallback.as_ref());

        let sink = Sink::new(out_tx, core.clone());
        std::thread::Builder::new()
            .name(format!("pty-read-{name}"))
            .spawn(move || reader_main(read_fd, sink, exit_watch))
            .map_err(|e| abort_spawn(pid, &e))?;
        let c = core.clone();
        std::thread::Builder::new()
            .name(format!("pty-write-{name}"))
            .stack_size(crate::IO_THREAD_STACK)
            .spawn(move || writer_main(write_fd, input_rx, c))
            .map_err(|e| {
                // The reader owns the reaping; closing makes it reap and exit.
                core.begin_close(libc::SIGKILL);
                format!("thread spawn failed: {e}")
            })?;

        Ok(Session {
            core,
            master,
            input_tx,
            cwd_fallback,
        })
    }

    /// The start folder that was asked for and could not be used (missing, not a folder, or not
    /// answering in time): the shell started in the next candidate instead. `None` when the
    /// folder was used or none was asked for.
    pub fn cwd_fallback(&self) -> Option<&super::CwdFallback> {
        self.cwd_fallback.as_ref()
    }

    /// Process id of the child (valid to signal only while the session is running).
    pub fn pid(&self) -> u32 {
        self.core.pid as u32
    }

    /// The lifecycle state right now.
    pub fn state(&self) -> State {
        self.core.state()
    }

    /// Queue input for the shell without blocking. Returns false if the queue
    /// is full or the session is gone.
    pub fn try_write(&self, data: Bytes) -> bool {
        self.input_tx.try_send(data).is_ok()
    }

    /// Is what the user types hidden by the terminal right now (a password prompt: echo off while
    /// the line is still read in canonical mode)? Read from the PTY's terminal settings at the
    /// time of the call. A line editor that draws its own echo (readline, zle) also clears ECHO
    /// but leaves canonical mode, so it is not mistaken for a password prompt. `None`: unknown.
    pub fn input_hidden(&self) -> Option<bool> {
        // SAFETY: tcgetattr writes into a local termios for our open master descriptor.
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(self.master.as_raw_fd(), &mut t) } != 0 {
            return None;
        }
        Some(t.c_lflag & libc::ECHO == 0 && t.c_lflag & libc::ICANON != 0)
    }

    /// Queue input, blocking the calling thread while the queue is full.
    /// Never call from an async executor thread.
    pub fn write_blocking(&self, data: Bytes) -> bool {
        self.input_tx.blocking_send(data).is_ok()
    }

    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), String> {
        let (cols, rows) = super::clamp_size(cols, rows);
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: TIOCSWINSZ with a pointer to a local winsize on our master descriptor.
        let r = unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ as _, &ws) };
        if r != 0 {
            return Err(format!(
                "ioctl(TIOCSWINSZ): {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }

    /// Close the session: SIGHUP the shell (what a terminal does when its window closes),
    /// SIGKILL after [`CLOSE_GRACE`] if it ignores that, reap it, and deliver
    /// `Event::Exit(State::Closed)`. Safe to call more than once.
    pub fn kill(&self) {
        self.core.begin_close(libc::SIGHUP);
    }

    /// Like [`Session::kill`] but starts with SIGKILL (shutdown).
    pub fn kill_hard(&self) {
        self.core.begin_close(libc::SIGKILL);
        self.core.signal(libc::SIGKILL);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.kill();
    }
}

// ---------------------------------------------------------------------------
// Output sink: bounded channel with a wakeable blocking send
// ---------------------------------------------------------------------------

struct Sink {
    tx: EventSink,
    core: Arc<Core>,
    waker: Waker,
    /// Completes when the receiver is dropped. Polled with the wake-pipe waker,
    /// so a consumer vanishing while the pty is idle still wakes the reader.
    closed: Pin<Box<dyn Future<Output = ()> + Send>>,
    gone: bool,
}

impl Sink {
    fn new(tx: EventSink, core: Arc<Core>) -> Sink {
        let waker = Waker::from(core.reader_wake.clone());
        let tx2 = tx.clone();
        Sink {
            tx,
            core,
            waker,
            closed: Box::pin(async move { tx2.closed().await }),
            gone: false,
        }
    }

    fn receiver_gone(&mut self) -> bool {
        if !self.gone {
            let mut cx = Context::from_waker(&self.waker);
            self.gone = self.closed.as_mut().poll(&mut cx).is_ready();
        }
        self.gone
    }

    /// Send, sleeping on the wake pipe (not polling) while the channel is full.
    /// Gives up when the receiver is gone, or, unless `final_event`, when the
    /// session starts closing.
    fn send_inner(&mut self, ev: Event, final_event: bool) -> Result<(), Stop> {
        // Fast path: room in the channel.
        let ev = match self.tx.try_send(ev) {
            Ok(()) => return Ok(()),
            Err(TrySendEventError::Closed) => {
                self.gone = true;
                return Err(Stop::Gone);
            }
            Err(TrySendEventError::Full(ev)) => ev,
        };
        let tx = self.tx.clone();
        let mut fut = std::pin::pin!(tx.reserve());
        loop {
            let mut cx = Context::from_waker(&self.waker);
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(Ok(permit)) => {
                    permit.send(ev);
                    return Ok(());
                }
                Poll::Ready(Err(())) => {
                    self.gone = true;
                    return Err(Stop::Gone);
                }
                Poll::Pending => {}
            }
            if self.receiver_gone() {
                return Err(Stop::Gone);
            }
            if !final_event && self.core.is_closing() {
                return Err(Stop::Closing);
            }
            self.core.reader_wake.wait(-1);
        }
    }

    fn send_final(&mut self, state: State) {
        let _ = self.send_inner(Event::Exit(state), true);
    }
}

impl FrameSink for Sink {
    fn send_data(&mut self, b: Bytes) -> Result<(), Stop> {
        self.send_inner(Event::Data(b), false)
    }
}

// ---------------------------------------------------------------------------
// Reader
// ---------------------------------------------------------------------------

fn read_into(fd: RawFd, buf: &mut BytesMut) -> std::io::Result<usize> {
    let spare = buf.spare_capacity_mut();
    // SAFETY: we pass the spare region's pointer/len; read writes at most len
    // bytes and we only claim as initialised what read reports.
    let n = unsafe { libc::read(fd, spare.as_mut_ptr().cast(), spare.len()) };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let n = n as usize;
    // SAFETY: the first n bytes of the spare region were just written by read().
    unsafe { buf.set_len(buf.len() + n) };
    Ok(n)
}

struct Reader {
    fd: OwnedFd,
    out: Out<Sink>,
    exit_watch: ExitWatch,
}

fn ms_until(d: Instant, now: Instant) -> i32 {
    i32::try_from(d.saturating_duration_since(now).as_millis() + 1).unwrap_or(i32::MAX)
}

fn reader_main(fd: OwnedFd, sink: Sink, exit_watch: ExitWatch) {
    let mut r = Reader {
        fd,
        out: Out::new(sink),
        exit_watch,
    };
    let end = r.run();
    if matches!(end, State::Closed | State::Failed(_)) {
        r.out.pending.clear();
    }
    r.out.sink.send_final(end);
}

impl Reader {
    fn core(&self) -> Arc<Core> {
        self.out.sink.core.clone()
    }

    fn exit_fd_raw(&self) -> RawFd {
        match &self.exit_watch {
            ExitWatch::Fd(fd) => fd.as_raw_fd(),
            ExitWatch::AlreadyExited | ExitWatch::PollFallback => -1,
        }
    }

    fn has_exit_fd(&self) -> bool {
        matches!(self.exit_watch, ExitWatch::Fd(_))
    }

    /// Main loop. Returns the final state (already recorded in `Core`).
    fn run(&mut self) -> State {
        let core = self.core();
        let raw = self.fd.as_raw_fd();
        let mut eof = false;
        let mut exit: Option<(State, Instant)> = None;
        let mut last_check = Instant::now();
        let mut checked_already_exited = false;

        loop {
            if core.is_closing() {
                return self.close_sequence(None);
            }
            if self.out.sink.receiver_gone() {
                if let Some((s, _)) = exit {
                    return s;
                }
                core.begin_close(libc::SIGHUP);
                continue;
            }
            let now = Instant::now();
            let mut timeout = -1i32;
            let mut lim = |ms: i32| timeout = if timeout < 0 { ms } else { timeout.min(ms) };
            if let Some(d) = self.out.deadline {
                lim(ms_until(d, now));
            }
            if exit.is_some() {
                lim(20);
            } else {
                match self.exit_watch {
                    ExitWatch::Fd(_) => {}
                    ExitWatch::AlreadyExited => lim(if checked_already_exited { 5 } else { 0 }),
                    ExitWatch::PollFallback => lim(FALLBACK_TICK_MS),
                }
            }
            let mut fds = [
                pollfd(if eof { -1 } else { raw }, libc::POLLIN),
                pollfd(core.reader_wake.fd(), libc::POLLIN),
                pollfd(
                    if exit.is_some() {
                        -1
                    } else {
                        self.exit_fd_raw()
                    },
                    libc::POLLIN,
                ),
            ];
            poll_fds(&mut fds, timeout);
            if fds[1].revents != 0 {
                core.reader_wake.drain();
            }

            let mut got = false;
            let mut readable = false;
            if fds[0].revents & libc::POLLIN != 0 {
                readable = true;
                if self.out.pending.capacity() - self.out.pending.len() < MIN_SPARE {
                    self.out.pending.reserve(ARENA);
                }
                match read_into(raw, &mut self.out.pending) {
                    Ok(0) => eof = true,
                    Ok(_) => got = true,
                    Err(e) => match e.raw_os_error() {
                        Some(libc::EAGAIN) | Some(libc::EINTR) => {}
                        Some(libc::EIO) => eof = true, // the normal "slave closed" on Linux
                        _ => return self.fail(format!("reading the pty failed: {e}")),
                    },
                }
            } else if fds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                eof = true;
            }

            let now = Instant::now();
            let sent = if got {
                self.out.after_read(now)
            } else {
                self.out.on_timer(now)
            };
            if sent.is_err() {
                if let Some((s, _)) = exit {
                    return s;
                }
                core.begin_close(libc::SIGHUP); // receiver gone, or already closing
                continue;
            }

            // Watch for the child exiting (OS exit fd readiness, immediate check, or fallback tick).
            if exit.is_none() {
                let due = match self.exit_watch {
                    ExitWatch::Fd(_) => fds[2].revents != 0,
                    ExitWatch::AlreadyExited => {
                        checked_already_exited = true;
                        true
                    }
                    ExitWatch::PollFallback => {
                        !got || now.duration_since(last_check)
                            >= Duration::from_millis(FALLBACK_TICK_MS as u64)
                    }
                };
                if due {
                    last_check = now;
                    if let Reaped::Done(s) = core.reap(None) {
                        exit = Some((s, now));
                    }
                }
            }
            if let Some((_, t)) = &exit
                && (!readable || now.duration_since(*t) > EXIT_DRAIN)
            {
                eof = true;
            }

            if eof {
                if self.out.flush(false).is_err() {
                    if let Some((s, _)) = exit {
                        return s;
                    }
                    core.begin_close(libc::SIGHUP);
                    continue;
                }
                if let Some((s, _)) = exit {
                    return s;
                }
                // The tty is gone but the child lives on: sleep until it exits (or we are closed).
            }
        }
    }

    /// The reader cannot continue: shut the child down and report why.
    fn fail(&mut self, why: String) -> State {
        self.core().begin_close(libc::SIGHUP);
        self.close_sequence(Some(&why))
    }

    /// SIGHUP was sent: discard output, wait for the child, SIGKILL after the grace period.
    fn close_sequence(&mut self, fail: Option<&str>) -> State {
        let core = self.core();
        let raw = self.fd.as_raw_fd();
        self.out.pending.clear();
        self.out.deadline = None;
        let start = Instant::now();
        let mut killed = false;
        let mut master_done = false;
        let mut scratch = [0u8; 8192];
        loop {
            if let Reaped::Done(s) = core.reap(fail) {
                return s;
            }
            let el = start.elapsed();
            if !killed && el >= CLOSE_GRACE {
                core.signal(libc::SIGKILL);
                killed = true;
            }
            // Keep the tty drained so a child blocked on a full pty can still die.
            while !master_done {
                // SAFETY: reading into a local buffer from a non-blocking descriptor.
                let n = unsafe { libc::read(raw, scratch.as_mut_ptr().cast(), scratch.len()) };
                if n > 0 {
                    continue;
                }
                if n == 0
                    || !matches!(
                        std::io::Error::last_os_error().raw_os_error(),
                        Some(libc::EAGAIN) | Some(libc::EINTR)
                    )
                {
                    master_done = true;
                }
                break;
            }
            let wait = if killed {
                50
            } else if self.has_exit_fd() {
                ms_until(start + CLOSE_GRACE, Instant::now())
            } else {
                20
            };
            let mut fds = [
                pollfd(if master_done { -1 } else { raw }, libc::POLLIN),
                pollfd(self.exit_fd_raw(), libc::POLLIN),
            ];
            poll_fds(&mut fds, wait);
        }
    }
}

// ---------------------------------------------------------------------------
// Writer
// ---------------------------------------------------------------------------

fn writer_main(fd: OwnedFd, mut rx: mpsc::Receiver<Bytes>, core: Arc<Core>) {
    let raw = fd.as_raw_fd();
    let wake = core.writer_wake.clone();
    let waker = Waker::from(wake.clone());
    loop {
        // Wait for input; wake on close so the thread (and its descriptor) goes away.
        let buf = match rx.try_recv() {
            Ok(b) => b,
            Err(mpsc::error::TryRecvError::Disconnected) => return,
            Err(mpsc::error::TryRecvError::Empty) => {
                let mut fut = std::pin::pin!(rx.recv());
                loop {
                    let mut cx = Context::from_waker(&waker);
                    match fut.as_mut().poll(&mut cx) {
                        Poll::Ready(Some(b)) => break b,
                        Poll::Ready(None) => return,
                        Poll::Pending => {}
                    }
                    if core.is_over() {
                        return;
                    }
                    wake.wait(-1);
                }
            }
        };
        let mut off = 0;
        while off < buf.len() {
            if core.is_over() {
                return;
            }
            // SAFETY: writing from a live slice into a valid fd.
            let n = unsafe { libc::write(raw, buf[off..].as_ptr().cast(), buf.len() - off) };
            if n >= 0 {
                off += n as usize;
                continue;
            }
            match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::EINTR) => {}
                Some(libc::EAGAIN) => {
                    // The pty input queue is full: sleep until it drains or we are closed.
                    let mut fds = [pollfd(raw, libc::POLLOUT), pollfd(wake.fd(), libc::POLLIN)];
                    poll_fds(&mut fds, -1);
                    wake.drain();
                }
                _ => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    //! The real blocking `Sink` (the wake-pipe send that gives the output channel its
    //! backpressure), not the `try_send` stand-in the shared coalescing tests use.
    use super::*;

    fn core() -> Arc<Core> {
        // pid 0 is never signalled here: these tests set the state directly instead of calling `begin_close`.
        Arc::new(Core {
            pid: 0,
            state: Mutex::new(State::Running),
            reader_wake: Wake::new().expect("pipe"),
            writer_wake: Wake::new().expect("pipe"),
        })
    }

    fn data(b: &'static [u8]) -> Bytes {
        Bytes::from_static(b)
    }

    fn within<T>(h: std::thread::JoinHandle<T>) -> T {
        let end = Instant::now() + Duration::from_secs(5);
        while !h.is_finished() {
            assert!(Instant::now() < end, "the sender is still blocked");
            std::thread::sleep(Duration::from_millis(5));
        }
        h.join().expect("sender thread")
    }

    #[test]
    fn a_full_channel_blocks_the_send_until_the_consumer_reads() {
        let (tx, mut rx) = mpsc::channel(1);
        let mut sink = Sink::new(EventSink::Pty(tx), core());
        assert!(sink.send_data(data(b"a")).is_ok());
        let h = std::thread::spawn(move || sink.send_data(data(b"b")).is_ok());
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !h.is_finished(),
            "the second frame must wait: that is the backpressure"
        );
        assert!(matches!(rx.blocking_recv(), Some(Event::Data(b)) if &b[..] == b"a"));
        assert!(within(h));
        assert!(matches!(rx.blocking_recv(), Some(Event::Data(b)) if &b[..] == b"b"));
    }

    #[test]
    fn a_blocked_send_ends_when_the_receiver_goes_away() {
        let (tx, rx) = mpsc::channel(1);
        let mut sink = Sink::new(EventSink::Pty(tx), core());
        assert!(sink.send_data(data(b"a")).is_ok());
        let h = std::thread::spawn(move || matches!(sink.send_data(data(b"b")), Err(Stop::Gone)));
        std::thread::sleep(Duration::from_millis(50));
        drop(rx);
        assert!(within(h), "Stop::Gone, and no hang");
    }

    #[test]
    fn a_blocked_data_send_gives_up_when_the_session_starts_closing_but_the_final_event_waits() {
        let (tx, mut rx) = mpsc::channel(1);
        let c = core();
        let mut sink = Sink::new(EventSink::Pty(tx), c.clone());
        assert!(sink.send_data(data(b"a")).is_ok());
        let c2 = c.clone();
        let h = std::thread::spawn(move || {
            let r = sink.send_data(data(b"b"));
            (matches!(r, Err(Stop::Closing)), sink)
        });
        std::thread::sleep(Duration::from_millis(50));
        *lock(&c2.state) = State::Closing;
        c2.reader_wake.notify();
        let (closing, mut sink) = within(h);
        assert!(closing, "Stop::Closing");
        // The final event is different: it waits for room however the session is closing.
        let h = std::thread::spawn(move || sink.send_final(State::Closed));
        std::thread::sleep(Duration::from_millis(100));
        assert!(!h.is_finished(), "the final event waits for the consumer");
        assert!(matches!(rx.blocking_recv(), Some(Event::Data(_))));
        within(h);
        assert!(matches!(
            rx.blocking_recv(),
            Some(Event::Exit(State::Closed))
        ));
    }

    #[test]
    fn coalesced_frames_go_through_the_real_sink_in_order() {
        let (tx, mut rx) = mpsc::channel(2);
        let mut out = Out::new(Sink::new(EventSink::Pty(tx), core()));
        let t0 = Instant::now();
        out.pending.extend_from_slice(b"one");
        assert!(out.after_read(t0).is_ok());
        out.pending.extend_from_slice(b"two");
        assert!(out.after_read(t0 + Duration::from_millis(1)).is_ok());
        assert!(out.on_timer(t0 + Duration::from_millis(50)).is_ok());
        assert!(matches!(rx.try_recv(), Ok(Event::Data(b)) if &b[..] == b"one"));
        assert!(matches!(rx.try_recv(), Ok(Event::Data(b)) if &b[..] == b"two"));
        // A third flush against a full channel blocks inside `flush` and resumes when the consumer reads.
        out.pending.extend_from_slice(b"x");
        assert!(out.flush(false).is_ok());
        out.pending.extend_from_slice(b"y");
        assert!(out.flush(false).is_ok());
        let h = std::thread::spawn(move || {
            out.pending.extend_from_slice(b"z");
            out.flush(false).is_ok()
        });
        std::thread::sleep(Duration::from_millis(100));
        assert!(!h.is_finished());
        assert!(matches!(rx.blocking_recv(), Some(Event::Data(b)) if &b[..] == b"x"));
        assert!(within(h));
    }

    fn hidden_after(script: &str, want: bool) -> bool {
        let spec = SpawnSpec {
            exec: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            cwd: None,
            env: vec![("PATH".into(), "/usr/bin:/bin".into())],
            cols: 80,
            rows: 24,
        };
        let (s, _rx) = Session::spawn("t", spec).expect("spawn");
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end {
            if s.input_hidden() == Some(want) && script.contains("stty") == want {
                s.kill();
                return true;
            }
            if !want && s.input_hidden() == Some(false) {
                std::thread::sleep(Duration::from_millis(300));
                let still = s.input_hidden() == Some(false);
                s.kill();
                return still;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        s.kill();
        false
    }

    #[test]
    fn input_is_hidden_only_while_echo_is_off_in_line_mode() {
        // A plain terminal echoes: not hidden.
        assert!(hidden_after("sleep 4", false));
        // `read -s` / sudo / ssh password prompts: echo off, line mode.
        assert!(hidden_after("stty -echo; sleep 4", true));
        // A line editor (readline, zle) or a full-screen program: echo off but raw mode, typing is shown.
        assert!(hidden_after("stty -echo -icanon; sleep 4", false));
    }

    fn run_exit_case(script: &str, poll_fallback: bool) -> State {
        let spec = SpawnSpec {
            exec: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            cwd: None,
            env: vec![("PATH".into(), "/usr/bin:/bin".into())],
            cols: 80,
            rows: 24,
        };
        let (_s, mut rx) =
            Session::spawn_with("t-exit", spec, SpawnOptions { poll_fallback }).expect("spawn");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match rx.try_recv() {
                Ok(Event::Exit(state)) => return state,
                Ok(Event::Data(_)) => {}
                Err(mpsc::error::TryRecvError::Empty) => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    panic!("event channel closed before Event::Exit");
                }
            }
        }
        panic!("timed out waiting for Event::Exit (poll_fallback={poll_fallback})");
    }

    #[test]
    fn pty_exit_reaps_with_os_watch_and_poll_fallback() {
        for poll_fallback in [false, true] {
            assert_eq!(run_exit_case("exit 7", poll_fallback), State::Exited(7));
        }
    }

    #[test]
    fn fast_exiting_pty_children_never_miss_exit_watch() {
        for _ in 0..8 {
            assert_eq!(run_exit_case("true", false), State::Exited(0));
        }
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    #[test]
    fn kqueue_exit_watch_handles_already_exited_pid_with_esrch() {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "true"])
            .spawn()
            .expect("spawn child");
        let pid = child.id() as i32;
        let _ = child.wait().expect("reap child");
        assert!(matches!(open_exit_watch(pid), ExitWatch::AlreadyExited));
    }

    /// E-5: a writer parked on a full pty ends when the child exits by itself (the final state
    /// is recorded by the reaper, not by `begin_close`).
    #[test]
    fn writer_blocked_on_a_full_pty_ends_when_the_child_exits_on_its_own() {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: pipe fills two valid descriptors.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: both descriptors are fresh and owned here.
        let (read_end, write_end) =
            unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        // SAFETY: plain fcntl on our own descriptor.
        unsafe {
            let fl = libc::fcntl(write_end.as_raw_fd(), libc::F_GETFL);
            libc::fcntl(write_end.as_raw_fd(), libc::F_SETFL, fl | libc::O_NONBLOCK);
        }
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .expect("spawn child");
        let c = Arc::new(Core {
            pid: child.id() as i32,
            state: Mutex::new(State::Running),
            reader_wake: Wake::new().expect("pipe"),
            writer_wake: Wake::new().expect("pipe"),
        });
        let (tx, rx) = mpsc::channel(2);
        let c2 = c.clone();
        let h = std::thread::spawn(move || writer_main(write_end, rx, c2));
        // Far more than a pipe holds, and nobody reads: the writer parks on POLLOUT.
        assert!(tx.try_send(Bytes::from(vec![b'x'; 4 << 20])).is_ok());
        std::thread::sleep(Duration::from_millis(300));
        assert!(!h.is_finished(), "the writer should be parked");
        // The child exits on its own; the reaper records the final state.
        let end = Instant::now() + Duration::from_secs(5);
        while matches!(c.reap(None), Reaped::Not) {
            assert!(Instant::now() < end, "child was not reaped");
            std::thread::sleep(Duration::from_millis(5));
        }
        within(h);
        // Already reaped above; this only tells clippy the child was waited for.
        let _ = child.wait();
        drop(read_end);
    }
}
