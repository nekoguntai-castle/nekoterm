//! The Windows session engine without the Win32 calls: the lifecycle state
//! machine, the reader/pump/waiter/writer threads, the output mailbox, the
//! bounded event sink and the close sequence. It is compiled on every OS and talks
//! to the console and the child process only through the small [`Os`] trait, so
//! the unit tests below run it on Linux against a fake console and a fake process.
//! `windows.rs` implements [`Os`] with ConPTY, a process handle and a job object (holding the shell only).
//!
//! # Lifecycle (what the tests pin down)
//!
//! * One [`Life`] value behind one lock holds the [`State`], the pseudoconsole
//!   (`Option`, `None` once taken for closing) and the `discard` flag. They change only
//!   through its transition methods, which keep them consistent: `Running` has the console
//!   and no discard; `Closing`, `Closed` and `Failed` always discard.
//! * Natural exit: the waiter reports the exit code. The pump records the final state
//!   (`Exited` / `Terminated`) **first**, so `state()`, `resize` and the writer agree at once
//!   and a later `kill()` cannot replace a real exit code. It then closes the
//!   pseudoconsole **on a helper thread** (the call can block until the console has flushed
//!   its last frame) and keeps consuming output until the reader reaches EOF, bounded by
//!   [`Timing::exit_quiet`] (silence, measured from the later of the last data and the exit)
//!   and [`Timing::exit_max`]. Output is never discarded on this path. Then it sends the
//!   final event. This is the order Windows Terminal and WezTerm use.
//! * Close request (kill, drop, receiver gone, reader/waiter failure): `Running` becomes
//!   `Closing` (discard on), the console is closed on a helper thread, the pump waits for the
//!   process, terminates the job (the shell) after [`Timing::close_grace`], and always delivers one
//!   final event, even when `ClosePseudoConsole` never returns.
//! * The reader keeps reading (and discarding) until EOF after an error, so a blocked
//!   `ClosePseudoConsole` is released; a zero-byte read is not EOF.
//!
//! UNTESTED on Windows: the logic here is exercised only with fakes.

use super::coalesce::{FrameSink, Out, Stop};
use super::{CLOSE_GRACE, Event, EventSink, IN_CHANNEL, State, TrySendEventError};
use bytes::{Bytes, BytesMut};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// Chunks the reader may have queued for the pump before it blocks.
const MAILBOX_CAP: usize = 4;
/// Size of the read arena; reads land directly in it and chunks are slices of it.
const ARENA: usize = 256 * 1024;
const MIN_SPARE: usize = 16 * 1024;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The Win32 side, as the engine needs it.
pub(crate) trait Os: Send + Sync + 'static {
    /// An open pseudoconsole. **Dropping it closes it** (`ClosePseudoConsole`), which may block.
    type Pcon: Send + 'static;
    fn resize(&self, pcon: &Self::Pcon, cols: u16, rows: u16) -> Result<(), String>;
    /// Kill the child at once (the job object that holds it). What the child started is not part of this:
    /// programs still attached to the console end when it closes, the others keep running.
    fn terminate_job(&self);
    /// Block until the child exits: its exit code.
    fn wait_exit(&self) -> Result<u32, String>;
    /// Without blocking: `None` while the child runs, `Some(code)` after it exited
    /// (`Some(None)`: it exited but the code could not be read).
    fn poll_exit(&self) -> Option<Option<u32>>;
}

/// The time constants of the lifecycle, a value so tests can shrink them.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Timing {
    /// After a natural exit: give up waiting for the reader's EOF after this much silence,
    /// measured from the later of the last output and the exit.
    pub exit_quiet: Duration,
    /// ...and in any case this long after the exit (only checked when nothing new arrived).
    pub exit_max: Duration,
    /// Close request: how long the child may take to die before the job is terminated.
    pub close_grace: Duration,
    /// After the job was terminated, how long to wait for the process before giving up.
    pub kill_wait: Duration,
    /// Poll period of the close sequence.
    pub poll: Duration,
}

impl Timing {
    pub(crate) const DEFAULT: Timing = Timing {
        exit_quiet: Duration::from_millis(1500),
        exit_max: Duration::from_secs(4),
        close_grace: CLOSE_GRACE,
        kill_wait: Duration::from_secs(5),
        poll: Duration::from_millis(20),
    };
}

// ---------------------------------------------------------------------------
// The one lifecycle value
// ---------------------------------------------------------------------------

/// State, pseudoconsole and output-discard flag, changed together under one lock.
pub(crate) struct Life<P> {
    state: State,
    pcon: Option<P>,
    discard: bool,
}

impl<P> Life<P> {
    pub(crate) fn new(pcon: P) -> Life<P> {
        Life {
            state: State::Running,
            pcon: Some(pcon),
            discard: false,
        }
    }

    /// The invariants every transition preserves.
    pub(crate) fn consistent(&self) -> bool {
        let must_discard = matches!(
            self.state,
            State::Closing | State::Closed | State::Failed(_)
        );
        (!must_discard || self.discard)
            && (!matches!(self.state, State::Running) || (self.pcon.is_some() && !self.discard))
    }

    /// `Running` becomes `Closing` (output is discarded from now on). True when it changed.
    pub(crate) fn begin_close(&mut self) -> bool {
        let changed = matches!(self.state, State::Running);
        if changed {
            self.state = State::Closing;
            self.discard = true;
        }
        debug_assert!(self.consistent());
        changed
    }

    /// The child exited with `code`. `Running` takes the real exit state, `Closing` becomes
    /// `Closed` (we closed it), a final state is never replaced. Returns the state after.
    pub(crate) fn record_exit(&mut self, code: u32) -> State {
        match self.state {
            State::Running => self.state = State::from_windows_exit_code(code),
            State::Closing => {
                self.state = State::Closed;
                self.discard = true;
            }
            _ => {}
        }
        debug_assert!(self.consistent());
        self.state.clone()
    }

    /// Record the final state after a close sequence (see [`Core::finish`]).
    fn finish(&mut self, fail: Option<&str>, exit_code: Option<u32>) -> State {
        if !self.state.is_final() {
            self.state = if let Some(msg) = fail {
                State::Failed(msg.to_string())
            } else if matches!(self.state, State::Closing) {
                State::Closed
            } else if let Some(c) = exit_code {
                State::from_windows_exit_code(c)
            } else {
                State::Failed("the exit status of the child is not available".into())
            };
            if matches!(self.state, State::Closed | State::Failed(_)) {
                self.discard = true;
            }
        }
        debug_assert!(self.consistent());
        self.state.clone()
    }

    /// Take the console to close it (once). Output is not discarded by this alone.
    fn take_pcon(&mut self) -> Option<P> {
        if matches!(self.state, State::Running) {
            return None; // a running session keeps its console
        }
        self.pcon.take()
    }

    /// Stop queueing output (the pump has stopped listening).
    fn abandon_output(&mut self) {
        if !matches!(self.state, State::Running) {
            self.discard = true;
        }
    }
}

// ---------------------------------------------------------------------------
// Mailbox: reader / waiter -> pump
// ---------------------------------------------------------------------------

#[derive(Default)]
struct MbInner {
    data: VecDeque<Bytes>,
    /// The output pipe ended (set once, consumed by the pump).
    eof: bool,
    /// The process ended with this exit code (set once, consumed by the pump).
    exit: Option<u32>,
    /// The reader or waiter could not continue.
    error: Option<String>,
    /// Somebody changed something the pump should look at (closing, receiver gone, channel space).
    poke: bool,
}

struct Mailbox {
    m: Mutex<MbInner>,
    pump_cv: Condvar,
    reader_cv: Condvar,
}

struct Taken {
    data: VecDeque<Bytes>,
    eof: bool,
    exit: Option<u32>,
    error: Option<String>,
}

impl Mailbox {
    fn new() -> Mailbox {
        Mailbox {
            m: Mutex::new(MbInner::default()),
            pump_cv: Condvar::new(),
            reader_cv: Condvar::new(),
        }
    }

    fn wake_pump(&self) {
        lock(&self.m).poke = true;
        self.pump_cv.notify_all();
    }

    fn wake_all(&self) {
        lock(&self.m).poke = true;
        self.pump_cv.notify_all();
        self.reader_cv.notify_all();
    }

    /// Reader side: queue a chunk, blocking while the mailbox is full unless `discard()`
    /// says output no longer matters. Lock order: mailbox, then `Life`; nothing takes them the other way.
    fn push_data(&self, b: Bytes, discard: &dyn Fn() -> bool) -> bool {
        let mut g = lock(&self.m);
        while g.data.len() >= MAILBOX_CAP {
            if discard() {
                return false;
            }
            g = self
                .reader_cv
                .wait(g)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        g.data.push_back(b);
        drop(g);
        self.pump_cv.notify_all();
        true
    }

    fn set_eof(&self) {
        lock(&self.m).eof = true;
        self.pump_cv.notify_all();
    }

    fn set_exit(&self, code: u32) {
        lock(&self.m).exit = Some(code);
        self.pump_cv.notify_all();
    }

    fn set_error(&self, e: String) {
        lock(&self.m).error = Some(e);
        self.pump_cv.notify_all();
    }

    /// Pump side: sleep until something is queued, an exit/eof/error arrives, somebody
    /// poked, or `timeout` passes (None = no limit); then take everything.
    fn wait(&self, timeout: Option<Duration>) -> Taken {
        let deadline = timeout.map(|t| Instant::now() + t);
        let mut g = lock(&self.m);
        loop {
            if !g.data.is_empty() || g.eof || g.exit.is_some() || g.error.is_some() || g.poke {
                break;
            }
            match deadline {
                None => {
                    g = self
                        .pump_cv
                        .wait(g)
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                }
                Some(d) => {
                    let now = Instant::now();
                    if now >= d {
                        break;
                    }
                    g = self
                        .pump_cv
                        .wait_timeout(g, d - now)
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .0;
                }
            }
        }
        g.poke = false;
        let t = Taken {
            data: std::mem::take(&mut g.data),
            eof: std::mem::take(&mut g.eof),
            exit: g.exit.take(),
            error: g.error.take(),
        };
        drop(g);
        self.reader_cv.notify_all();
        t
    }

    /// Sink side: sleep until poked (receiver space, receiver gone, closing).
    fn wait_poke(&self) {
        let mut g = lock(&self.m);
        while !g.poke {
            g = self
                .pump_cv
                .wait(g)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        g.poke = false;
    }
}

struct WriterWake {
    flag: Mutex<bool>,
    cv: Condvar,
}

impl WriterWake {
    fn notify(&self) {
        *lock(&self.flag) = true;
        self.cv.notify_all();
    }
    fn wait(&self) {
        let mut g = lock(&self.flag);
        while !*g {
            g = self
                .cv
                .wait(g)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        *g = false;
    }
}

impl std::task::Wake for WriterWake {
    fn wake(self: Arc<Self>) {
        self.notify();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.notify();
    }
}

// ---------------------------------------------------------------------------
// Core
// ---------------------------------------------------------------------------

/// State shared between the session and its worker threads.
pub(crate) struct Core<O: Os> {
    pub(crate) pid: u32,
    pub(crate) os: O,
    life: Mutex<Life<O::Pcon>>,
    mb: Mailbox,
    writer: Arc<WriterWake>,
    timing: Timing,
}

/// Wakes the pump (the waker for the output channel's `reserve` / `closed` futures).
struct PumpWake<O: Os>(Arc<Core<O>>);

impl<O: Os> std::task::Wake for PumpWake<O> {
    fn wake(self: Arc<Self>) {
        self.0.mb.wake_pump();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.mb.wake_pump();
    }
}

impl<O: Os> Core<O> {
    pub(crate) fn state(&self) -> State {
        lock(&self.life).state.clone()
    }
    fn is_closing(&self) -> bool {
        matches!(lock(&self.life).state, State::Closing)
    }
    fn is_over(&self) -> bool {
        !matches!(lock(&self.life).state, State::Running)
    }
    fn discarding(&self) -> bool {
        lock(&self.life).discard
    }

    fn notify_all(&self) {
        self.mb.wake_all();
        self.writer.notify();
    }

    /// Ask the session to close; the pump runs the close sequence. No effect once an
    /// exit (or any final state) is recorded.
    pub(crate) fn begin_close(&self) {
        let changed = lock(&self.life).begin_close();
        if changed {
            self.notify_all();
        }
    }

    pub(crate) fn kill_hard(&self) {
        self.begin_close();
        // Start closing the console too (on its own thread, never blocking the caller): the console
        // host ends the programs still attached, which the job (holding only the shell) does not.
        self.close_console_async();
        self.os.terminate_job();
    }

    /// Record the child's exit; see [`Life::record_exit`].
    fn record_exit(&self, code: u32) -> State {
        let st = lock(&self.life).record_exit(code);
        self.notify_all();
        st
    }

    fn finish(&self, fail: Option<&str>, exit_code: Option<u32>) -> State {
        let st = lock(&self.life).finish(fail, exit_code);
        self.notify_all();
        st
    }

    fn abandon_output(&self) {
        lock(&self.life).abandon_output();
        self.mb.wake_all();
    }

    /// Close the pseudoconsole (once) on a helper thread: the call may block until the
    /// console has flushed, and the reader keeps draining meanwhile. If no thread can be
    /// started it is closed here (the reader is discarding on that path, or the console is
    /// being abandoned).
    fn close_console_async(&self) {
        let p = lock(&self.life).take_pcon();
        if let Some(p) = p {
            detach_close(p);
        }
    }

    /// A worker thread could not start: nothing is delivered (the caller gets an error and
    /// no receiver). Kill the child, close the console on a detached thread, so the threads
    /// already running see EOF / the exit and drop their `Arc<Core>` (the console would
    /// otherwise keep the output pipe open for a reader that holds the core).
    fn abort_start(&self) {
        lock(&self.life).begin_close();
        self.os.terminate_job();
        self.close_console_async();
        self.notify_all();
    }

    /// Run `f` on the console while the session is `Running`.
    fn with_running_pcon<R>(
        &self,
        f: impl FnOnce(&O::Pcon) -> Result<R, String>,
    ) -> Result<R, String> {
        let g = lock(&self.life);
        match (&g.state, g.pcon.as_ref()) {
            (State::Running, Some(p)) => f(p),
            _ => Err("the session is closed".into()),
        }
    }
}

fn detach_close<P: Send + 'static>(p: P) {
    // The closure owns `p`; if the thread cannot start the closure is dropped, which closes it here.
    let _ = std::thread::Builder::new()
        .name("pty-close".into())
        .spawn(move || drop(p));
}

// ---------------------------------------------------------------------------
// Engine (the part of Session that is not Win32)
// ---------------------------------------------------------------------------

pub(crate) struct Engine<O: Os> {
    pub(crate) core: Arc<Core<O>>,
    pub(crate) input_tx: mpsc::Sender<Bytes>,
}

impl<O: Os> Engine<O> {
    pub(crate) fn pid(&self) -> u32 {
        self.core.pid
    }
    pub(crate) fn state(&self) -> State {
        self.core.state()
    }
    pub(crate) fn try_write(&self, data: Bytes) -> bool {
        self.input_tx.try_send(data).is_ok()
    }
    pub(crate) fn write_blocking(&self, data: Bytes) -> bool {
        self.input_tx.blocking_send(data).is_ok()
    }
    /// Zero sizes are clamped (see [`super::clamp_size`]); an ended session is an error.
    pub(crate) fn resize(&self, cols: u16, rows: u16) -> Result<(), String> {
        let (cols, rows) = super::clamp_size(cols, rows);
        self.core
            .with_running_pcon(|p| self.core.os.resize(p, cols, rows))
    }
    pub(crate) fn kill(&self) {
        self.core.begin_close();
    }
    pub(crate) fn kill_hard(&self) {
        self.core.kill_hard();
    }
}

impl<O: Os> Drop for Engine<O> {
    fn drop(&mut self) {
        self.kill();
    }
}

/// How to start a worker thread (a test injects failures here).
pub(crate) type Spawner<'a> = &'a dyn Fn(String, Box<dyn FnOnce() + Send>) -> std::io::Result<()>;

/// The production spawner: a named OS thread.
pub(crate) fn os_thread(name: String, f: Box<dyn FnOnce() + Send>) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name(name)
        .stack_size(crate::IO_THREAD_STACK)
        .spawn(f)
        .map(|_| ())
}

/// What one read of the output pipe produced.
pub(crate) enum ReadStep {
    /// Bytes were appended to the buffer.
    Data,
    /// A successful read of zero bytes: the writer wrote nothing. Not the end of the stream.
    Zero,
    /// The pipe is closed (broken pipe and its equivalents).
    Eof,
    /// Any other failure.
    Err(String),
}

/// Start the workers for an already running child. The pump starts last, so a failure to
/// start any thread leaves no pump behind; on failure the child is killed, the console is
/// closed (detached) and an error is returned (no receiver exists, so there is no event to deliver).
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn start<O: Os>(
    name: &str,
    os: O,
    pid: u32,
    pcon: O::Pcon,
    read: impl FnMut(&mut BytesMut) -> ReadStep + Send + 'static,
    write: impl FnMut(&[u8]) -> std::io::Result<usize> + Send + 'static,
    timing: Timing,
    spawn: Spawner<'_>,
) -> Result<(Engine<O>, mpsc::Receiver<Event>), String> {
    let (out_tx, out_rx) = mpsc::channel(super::OUT_CHANNEL);
    let engine = start_with_sink(
        name,
        os,
        pid,
        pcon,
        read,
        write,
        timing,
        spawn,
        EventSink::Pty(out_tx),
    )?;
    Ok((engine, out_rx))
}

/// Start the workers for an already running child with an explicit [`EventSink`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn start_with_sink<O: Os>(
    name: &str,
    os: O,
    pid: u32,
    pcon: O::Pcon,
    read: impl FnMut(&mut BytesMut) -> ReadStep + Send + 'static,
    write: impl FnMut(&[u8]) -> std::io::Result<usize> + Send + 'static,
    timing: Timing,
    spawn: Spawner<'_>,
    out_tx: EventSink,
) -> Result<Engine<O>, String> {
    let core = Arc::new(Core {
        pid,
        os,
        life: Mutex::new(Life::new(pcon)),
        mb: Mailbox::new(),
        writer: Arc::new(WriterWake {
            flag: Mutex::new(false),
            cv: Condvar::new(),
        }),
        timing,
    });
    let (input_tx, input_rx) = mpsc::channel(IN_CHANNEL);
    let fail = |what: &str, e: std::io::Error| {
        core.abort_start();
        format!("thread spawn failed ({what}): {e}")
    };
    let c = core.clone();
    spawn(
        format!("pty-wait-{name}"),
        Box::new(move || waiter_main(&c)),
    )
    .map_err(|e| fail("waiter", e))?;
    let c = core.clone();
    spawn(
        format!("pty-read-{name}"),
        Box::new(move || reader_main(&c, read)),
    )
    .map_err(|e| fail("reader", e))?;
    let c = core.clone();
    spawn(
        format!("pty-write-{name}"),
        Box::new(move || writer_main(&c, input_rx, write)),
    )
    .map_err(|e| fail("writer", e))?;
    let c = core.clone();
    spawn(
        format!("pty-pump-{name}"),
        Box::new(move || pump_main(out_tx, c)),
    )
    .map_err(|e| fail("pump", e))?;
    Ok(Engine { core, input_tx })
}

// ---------------------------------------------------------------------------
// Waiter, reader, writer
// ---------------------------------------------------------------------------

fn waiter_main<O: Os>(core: &Arc<Core<O>>) {
    match core.os.wait_exit() {
        Ok(code) => core.mb.set_exit(code),
        Err(e) => core.mb.set_error(e),
    }
}

fn reader_main<O: Os>(core: &Arc<Core<O>>, mut read: impl FnMut(&mut BytesMut) -> ReadStep) {
    let mut arena = BytesMut::new();
    // After a failure we keep reading, throwing the data away, until the pipe ends: closing the
    // pseudoconsole can block while its output pipe is unread (older Windows).
    let mut errored = false;
    loop {
        if arena.capacity() - arena.len() < MIN_SPARE {
            arena.reserve(ARENA);
        }
        match read(&mut arena) {
            ReadStep::Data => {
                let chunk = arena.split().freeze();
                if errored || core.discarding() {
                    continue;
                }
                core.mb.push_data(chunk, &|| core.discarding());
            }
            ReadStep::Zero => std::thread::yield_now(),
            ReadStep::Eof => {
                core.mb.set_eof();
                return;
            }
            ReadStep::Err(e) => {
                if errored {
                    return; // the drain itself fails: nothing more can be done
                }
                errored = true;
                core.mb.set_error(e);
            }
        }
    }
}

fn writer_main<O: Os>(
    core: &Arc<Core<O>>,
    mut rx: mpsc::Receiver<Bytes>,
    mut write: impl FnMut(&[u8]) -> std::io::Result<usize>,
) {
    let waker = Waker::from(core.writer.clone());
    loop {
        // Wait for input; wake on close so the thread (and its handle) goes away.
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
                    core.writer.wait();
                }
            }
        };
        let mut off = 0;
        while off < buf.len() {
            if core.is_over() {
                return;
            }
            match write(&buf[off..]) {
                Ok(0) | Err(_) => return,
                Ok(n) => off += n,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Pump: coalescing, the bounded event channel, lifecycle
// ---------------------------------------------------------------------------

struct WinSink<O: Os> {
    tx: EventSink,
    core: Arc<Core<O>>,
    waker: Waker,
    /// Completes when the receiver is dropped; polled with the pump waker so a consumer
    /// vanishing while the pty is idle still wakes the pump.
    closed: Pin<Box<dyn Future<Output = ()> + Send>>,
    gone: bool,
}

impl<O: Os> WinSink<O> {
    fn new(tx: EventSink, core: Arc<Core<O>>) -> WinSink<O> {
        let waker = Waker::from(Arc::new(PumpWake(core.clone())));
        let tx2 = tx.clone();
        WinSink {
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

    /// Send, sleeping (not polling) while the channel is full. Gives up when the receiver
    /// is gone, or, unless `final_event`, when the session starts closing.
    fn send_inner(&mut self, ev: Event, final_event: bool) -> Result<(), Stop> {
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
            self.core.mb.wait_poke();
        }
    }

    fn send_final(&mut self, state: State) {
        let _ = self.send_inner(Event::Exit(state), true);
    }
}

impl<O: Os> FrameSink for WinSink<O> {
    fn send_data(&mut self, b: Bytes) -> Result<(), Stop> {
        self.send_inner(Event::Data(b), false)
    }
}

fn pump_main<O: Os>(tx: EventSink, core: Arc<Core<O>>) {
    let mut out = Out::new(WinSink::new(tx, core));
    let end = run(&mut out);
    if matches!(end, State::Closed | State::Failed(_)) {
        out.pending.clear();
    }
    out.sink.send_final(end);
}

fn ms_until(d: Instant, now: Instant) -> Duration {
    d.saturating_duration_since(now) + Duration::from_millis(1)
}

/// The natural exit was fully handled (or abandoned): stop queueing output, the recorded
/// final state is returned.
fn finish_exited<O: Os>(core: &Core<O>) -> State {
    core.abandon_output();
    core.state()
}

/// Main loop. Returns the final state (already recorded in `Core`).
fn run<O: Os>(out: &mut Out<WinSink<O>>) -> State {
    let core = out.sink.core.clone();
    let t = core.timing;
    // When the exit was recorded; after that we only drain until the reader's EOF.
    let mut exited: Option<Instant> = None;
    let mut last_data = Instant::now();
    let mut eof = false;
    loop {
        if core.is_closing() {
            return close_sequence(out, &core, None);
        }
        if out.sink.receiver_gone() {
            if exited.is_some() {
                return finish_exited(&core);
            }
            core.begin_close();
            continue;
        }
        let now = Instant::now();
        let mut timeout: Option<Duration> = out.deadline.map(|d| ms_until(d, now));
        if let Some(x) = exited {
            let until = (last_data.max(x) + t.exit_quiet).min(x + t.exit_max);
            let w = ms_until(until, now);
            timeout = Some(timeout.map_or(w, |v| v.min(w)));
        }
        let taken = core.mb.wait(timeout);
        let now = Instant::now();
        let got = !taken.data.is_empty();
        let sent = if got {
            last_data = now;
            if out.pending.is_empty()
                && taken.data.len() == 1
                && let Some(b) = taken.data.front()
                && let Some(r) = out.try_passthrough(b, now)
            {
                r
            } else {
                if out.pending.capacity() - out.pending.len() < MIN_SPARE {
                    out.pending.reserve(ARENA);
                }
                for b in &taken.data {
                    out.pending.extend_from_slice(b);
                }
                out.after_read(now)
            }
        } else {
            out.on_timer(now)
        };
        eof |= taken.eof;
        if let Some(code) = taken.exit
            && exited.is_none()
        {
            // Record the exit before anything else is done: from here `state()`, `resize` and the
            // writer agree, and a later kill cannot replace the exit code.
            if core.record_exit(code) == State::Closed {
                return close_sequence(out, &core, None); // a close request raced the exit
            }
            exited = Some(now);
            // Closing the console flushes its last frame and then ends the output pipe; do it off
            // this thread and keep consuming. Output is not discarded on this path.
            core.close_console_async();
        }
        if let Some(e) = taken.error {
            if exited.is_none() {
                if core.is_closing() {
                    return close_sequence(out, &core, None);
                }
                core.begin_close();
                return close_sequence(out, &core, Some(&e));
            }
            // A read failure after (or co-arriving with) the exit: the output has ended as far as we can tell.
            eof = true;
        }
        if sent.is_err() {
            if exited.is_some() {
                return finish_exited(&core); // the receiver is gone
            }
            core.begin_close(); // receiver gone, or already closing
            continue;
        }
        if taken.eof && exited.is_none() {
            // The output pipe ended but the process lives on (conhost gone?): flush and keep
            // waiting for the exit or for a close request.
            if out.flush(false).is_err() {
                core.begin_close();
            }
        }
        if let Some(x) = exited {
            let silent = !got
                && (now.duration_since(last_data.max(x)) >= t.exit_quiet
                    || now.duration_since(x) >= t.exit_max);
            if eof || silent {
                let _ = out.flush(false);
                return finish_exited(&core);
            }
        }
    }
}

/// A close was requested: discard output, close the console, wait for the process,
/// terminate the job after the grace period. Always returns (even when
/// `ClosePseudoConsole` never does) and records the final state.
fn close_sequence<O: Os>(
    out: &mut Out<WinSink<O>>,
    core: &Arc<Core<O>>,
    fail: Option<&str>,
) -> State {
    out.pending.clear();
    out.deadline = None;
    core.abandon_output();
    core.close_console_async();
    let t = core.timing;
    let start = Instant::now();
    let mut killed = false;
    loop {
        if let Some(code) = core.os.poll_exit() {
            return core.finish(fail, code);
        }
        let el = start.elapsed();
        if !killed && el >= t.close_grace {
            core.os.terminate_job();
            killed = true;
        }
        if killed && el >= t.close_grace + t.kill_wait {
            return core.finish(
                Some(fail.unwrap_or("the process did not exit after it was terminated")),
                None,
            );
        }
        // Wake early when the waiter reports the exit; otherwise poll (the close path is not hot).
        let _ = core.mb.wait(Some(t.poll));
    }
}

/// Terminal size as the Windows console takes it: at least 1, at most `i16::MAX`.
pub(crate) fn console_dims(cols: u16, rows: u16) -> (i16, i16) {
    let (c, r) = super::clamp_size(cols, rows);
    (
        i16::try_from(c).unwrap_or(i16::MAX),
        i16::try_from(r).unwrap_or(i16::MAX),
    )
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod regression_tests {
    use super::*;

    struct TestOs;
    impl Os for TestOs {
        type Pcon = ();
        fn resize(&self, _pcon: &(), _cols: u16, _rows: u16) -> Result<(), String> {
            Ok(())
        }
        fn terminate_job(&self) {}
        fn wait_exit(&self) -> Result<u32, String> {
            Ok(0)
        }
        fn poll_exit(&self) -> Option<Option<u32>> {
            Some(Some(0))
        }
    }

    fn make_core() -> Arc<Core<TestOs>> {
        Arc::new(Core {
            pid: 1,
            os: TestOs,
            life: Mutex::new(Life::new(())),
            mb: Mailbox::new(),
            writer: Arc::new(WriterWake {
                flag: Mutex::new(false),
                cv: Condvar::new(),
            }),
            timing: Timing {
                exit_quiet: Duration::from_millis(50),
                exit_max: Duration::from_millis(200),
                close_grace: Duration::from_millis(50),
                kill_wait: Duration::from_millis(50),
                poll: Duration::from_millis(5),
            },
        })
    }

    #[test]
    fn co_arriving_exit_data_and_pipe_error_delivers_data_and_exited_state() {
        let core = make_core();
        core.mb.push_data(Bytes::from_static(b"first"), &|| false);
        // Incomplete UTF-8 ensures `out.pending` still holds bytes that must flush on exit.
        core.mb
            .push_data(Bytes::from_static(b"tail\xe2\x82"), &|| false);
        core.mb.set_exit(0);
        core.mb.set_error("pipe broken".into());

        let (out_tx, mut out_rx) = mpsc::channel(super::super::OUT_CHANNEL);
        let mut out = Out::new(WinSink::new(EventSink::Pty(out_tx), core.clone()));
        let end = run(&mut out);
        out.sink.send_final(end.clone());

        assert_eq!(end, State::Exited(0));
        let mut data = Vec::new();
        let mut exit_state = None;
        while let Ok(ev) = out_rx.try_recv() {
            match ev {
                Event::Data(b) => data.extend_from_slice(&b),
                Event::Exit(s) => exit_state = Some(s),
            }
        }
        assert_eq!(data, b"firsttail\xe2\x82");
        assert_eq!(exit_state, Some(State::Exited(0)));
    }
}
