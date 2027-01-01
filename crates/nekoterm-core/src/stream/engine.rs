//! The engine shared by the telnet and serial transports: lifecycle, bounded input and output,
//! the writer and reader threads.
//!
//! * Output: bounded channel of [`SessionEvent`]s. Data frames come out of the same coalescing
//!   code as the PTY (`pty/coalesce.rs`: idle-gap flush, 10 ms window, 64 KiB cap, UTF-8 tail
//!   hold). A consumer that stops reading blocks the reader thread and nothing else.
//! * Input: bounded writer queue capped at [`DATA_CAP`] bytes, written directly by
//!   [`StreamSession`] and [`Shared::inject`]; the writer thread owns the transport's write
//!   half. Protocol replies (telnet negotiation) use a separate control lane that is never
//!   behind user input. Machine-generated input (login answers) goes through the same data
//!   lane as typing, so it keeps its place in line.
//! * Lifecycle: one [`Life`] behind one lock ([`Lifecycle`]), changed only through its
//!   transition methods. `Connecting` becomes `Opened` (transport up, input accepted); the reader
//!   sends `StateChanged(Connected)` and only then makes it `Running`, so `state()` never shows
//!   `Running` (nor does an `End` follow one) without the consumer having been told `Connected`.
//!   `Running` becomes `Closing` (close /
//!   drop / receiver gone) or `Broken` (the writer failed); `Closing` can also be entered while
//!   still connecting. The reader thread, the only sender of the final event, turns that into
//!   exactly one [`SessionEnd`] after all output.
//! * Closing never blocks: it flips the state, closes the writer queue, wakes the transport
//!   (a socket shutdown) and returns. The threads exit on their own.

use super::session::{Notice, OUT_CHANNEL, SessionEnd, SessionEvent, SessionState, StateChange};
use crate::pty::coalesce::{FrameSink, Out, Stop};
use bytes::{Bytes, BytesMut};
use std::collections::VecDeque;
use std::future::Future;
use std::io::{self, Write};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::Thread;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// Retained for public API compatibility (re-exported from `stream`). Input now goes directly
/// into [`WriteQueue`], bounded by [`DATA_CAP`].
pub const IN_CHANNEL: usize = 256;
/// Bytes of user input the writer queue holds before writers block or `try_send` reports full.
pub const DATA_CAP: usize = 256 * 1024;
/// Bytes of protocol replies that may wait for the socket. More means the peer floods us
/// with requests while not reading: the session is failed instead of growing without bound.
pub const CTL_CAP: usize = 1 << 20;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Where the engine is in its life.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Life {
    /// Resolving, connecting, opening: no transport yet.
    Connecting,
    /// The transport is up and input is accepted, but `StateChanged(Connected)` has not been
    /// sent yet. Reported as `Connecting`, so nobody sees `Running` (or an `End` after it)
    /// without having been told `Connected` first.
    Opened,
    Running,
    /// Closing was requested; the reader has not finished yet.
    Closing,
    /// The writer (or the protocol layer) failed; the reader reports this end (`Failed`, or `Faulted`
    /// when the I/O error is known).
    Broken(SessionEnd),
    Ended(SessionEnd),
}

/// The lifecycle value and its transitions. The only place the state changes.
pub(crate) struct Lifecycle(Mutex<Life>);

impl Lifecycle {
    fn new() -> Lifecycle {
        Lifecycle(Mutex::new(Life::Connecting))
    }
    pub(crate) fn public_state(&self) -> SessionState {
        match &*lock(&self.0) {
            Life::Connecting | Life::Opened => SessionState::Connecting,
            Life::Running => SessionState::Running,
            Life::Closing | Life::Broken(_) => SessionState::Closing,
            Life::Ended(e) => SessionState::Ended(e.clone()),
        }
    }
    /// Carrying traffic (connected, not closing, broken or over).
    pub(crate) fn is_running(&self) -> bool {
        matches!(*lock(&self.0), Life::Opened | Life::Running)
    }
    /// Not closing, broken or over: connecting or running.
    pub(crate) fn is_live(&self) -> bool {
        matches!(
            *lock(&self.0),
            Life::Connecting | Life::Opened | Life::Running
        )
    }
    /// Local close was requested (or already completed as `ClosedLocally`).
    pub(crate) fn is_closing(&self) -> bool {
        matches!(
            *lock(&self.0),
            Life::Closing | Life::Ended(SessionEnd::ClosedLocally)
        )
    }
    /// `Connecting` becomes `Opened` (transport up, input accepted, `Connected` not yet sent).
    /// False when a close (or failure) got there first.
    pub(crate) fn opened(&self) -> bool {
        let mut st = lock(&self.0);
        if matches!(*st, Life::Connecting) {
            *st = Life::Opened;
            true
        } else {
            false
        }
    }
    /// `Opened` becomes `Running`. Only the reader calls it, right after it sent `Connected`.
    fn announced(&self) -> bool {
        let mut st = lock(&self.0);
        if matches!(*st, Life::Opened) {
            *st = Life::Running;
            true
        } else {
            false
        }
    }
    /// `Connecting`, `Opened` or `Running` becomes `Closing`. Returns true when this call made the change.
    pub(crate) fn begin_close(&self) -> bool {
        let mut st = lock(&self.0);
        if matches!(*st, Life::Connecting | Life::Opened | Life::Running) {
            *st = Life::Closing;
            true
        } else {
            false
        }
    }
    /// `Connecting`, `Opened` or `Running` becomes `Broken`. A session that is already closing or over keeps its state.
    pub(crate) fn break_with(&self, why: SessionEnd) -> bool {
        let mut st = lock(&self.0);
        if matches!(*st, Life::Connecting | Life::Opened | Life::Running) {
            *st = Life::Broken(why);
            true
        } else {
            false
        }
    }
    /// Called once by the reader thread when it stops: record and return the final value.
    /// `natural` is what the reader observed (EOF or an error); a close or a writer failure that
    /// happened first takes precedence, since the read error is usually its consequence.
    pub(crate) fn finish(&self, natural: SessionEnd) -> SessionEnd {
        let mut st = lock(&self.0);
        let end = match &*st {
            Life::Connecting | Life::Opened | Life::Running => natural,
            Life::Closing => SessionEnd::ClosedLocally,
            Life::Broken(m) => m.clone(),
            Life::Ended(e) => e.clone(),
        };
        *st = Life::Ended(end.clone());
        end
    }
}

/// What a transport must offer to the shared session shell.
pub(crate) trait Backend: Send + Sync + 'static {
    /// The terminal changed size (telnet NAWS). Must not block.
    fn resize(&self, cols: u16, rows: u16) -> io::Result<()>;
    /// Unblock a reader or writer stuck in I/O so the threads notice the state change
    /// (a socket shutdown). Must not block and must be safe to call repeatedly.
    fn wake(&self);
}

/// One piece of input. `tag` 0 is what the user typed; other values mark machine-generated
/// input whose delivery the transport wants to hear about ([`Encoder::written`]).
pub(crate) struct Chunk {
    pub data: Bytes,
    #[cfg_attr(not(any(feature = "telnet", feature = "serial")), allow(dead_code))]
    pub tag: u32,
}

/// What the writer thread sends next.
enum Next {
    Ctl(Vec<u8>),
    Data(Chunk),
    Closed,
}

struct Q {
    ctl: Vec<u8>,
    data: VecDeque<Chunk>,
    data_bytes: usize,
    closed: bool,
}

/// The writer queue: a control lane (never behind user input) and a bounded data lane.
pub(crate) struct WriteQueue {
    q: Mutex<Q>,
    cv: Condvar,
    space_notify: tokio::sync::Notify,
}

impl WriteQueue {
    fn new() -> WriteQueue {
        WriteQueue {
            q: Mutex::new(Q {
                ctl: Vec::new(),
                data: VecDeque::new(),
                data_bytes: 0,
                closed: false,
            }),
            cv: Condvar::new(),
            space_notify: tokio::sync::Notify::new(),
        }
    }

    #[cfg_attr(not(feature = "telnet"), allow(dead_code))]
    /// Queue protocol bytes. False when the lane would exceed [`CTL_CAP`] or the queue is closed.
    pub(crate) fn push_ctl(&self, b: &[u8]) -> bool {
        if b.is_empty() {
            return true;
        }
        let mut q = lock(&self.q);
        if q.closed || q.ctl.len() + b.len() > CTL_CAP {
            return false;
        }
        q.ctl.extend_from_slice(b);
        drop(q);
        self.cv.notify_all();
        true
    }

    /// Queue user input without waiting. Returns `Closed` when closed or `Full(data)` when
    /// `data_bytes >= DATA_CAP`. An empty queue accepts a single chunk even if larger than
    /// `DATA_CAP`, matching [`push_data`](Self::push_data).
    pub(crate) fn try_push_data(&self, c: Chunk) -> Result<(), super::TryWriteError> {
        let mut q = lock(&self.q);
        if q.closed {
            return Err(super::TryWriteError::Closed);
        }
        if c.data.is_empty() && c.tag == 0 {
            return Ok(());
        }
        if q.data_bytes >= DATA_CAP {
            return Err(super::TryWriteError::Full(c.data));
        }
        q.data_bytes += c.data.len();
        q.data.push_back(c);
        drop(q);
        self.cv.notify_all();
        Ok(())
    }

    /// Queue user input; blocks while the lane is full. False when the queue was closed.
    pub(crate) fn push_data(&self, c: Chunk) -> bool {
        let mut q = lock(&self.q);
        if q.closed {
            return false;
        }
        if c.data.is_empty() && c.tag == 0 {
            return true;
        }
        while !q.closed && q.data_bytes >= DATA_CAP {
            q = self
                .cv
                .wait(q)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        if q.closed {
            return false;
        }
        q.data_bytes += c.data.len();
        q.data.push_back(c);
        drop(q);
        self.cv.notify_all();
        true
    }

    /// Queue user input asynchronously, waiting until space is available or the queue closes.
    pub(crate) async fn push_data_async(&self, c: Chunk) -> bool {
        {
            let mut q = lock(&self.q);
            if q.closed {
                return false;
            }
            if c.data.is_empty() && c.tag == 0 {
                return true;
            }
            if q.data_bytes < DATA_CAP {
                q.data_bytes += c.data.len();
                q.data.push_back(c);
                drop(q);
                self.cv.notify_all();
                return true;
            }
        }
        loop {
            let mut notified = std::pin::pin!(self.space_notify.notified());
            // Register before locking `self.q` so a `next()` or `close()` notification
            // between unlock and `.await` cannot be missed.
            notified.as_mut().enable();
            {
                let mut q = lock(&self.q);
                if q.closed {
                    return false;
                }
                if q.data_bytes < DATA_CAP {
                    q.data_bytes += c.data.len();
                    q.data.push_back(c);
                    drop(q);
                    self.cv.notify_all();
                    return true;
                }
            }
            notified.await;
        }
    }

    fn next(&self) -> Next {
        let mut q = lock(&self.q);
        loop {
            if q.closed {
                return Next::Closed;
            }
            if !q.ctl.is_empty() {
                return Next::Ctl(std::mem::take(&mut q.ctl));
            }
            if let Some(c) = q.data.pop_front() {
                q.data_bytes -= c.data.len();
                drop(q);
                self.cv.notify_all();
                self.space_notify.notify_waiters();
                return Next::Data(c);
            }
            q = self
                .cv
                .wait(q)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    pub(crate) fn close(&self) {
        lock(&self.q).closed = true;
        self.cv.notify_all();
        self.space_notify.notify_waiters();
    }
}

/// State shared by the session handle and its threads.
pub(crate) struct Shared {
    pub(crate) life: Lifecycle,
    pub(crate) queue: Arc<WriteQueue>,
    backend: Box<dyn Backend>,
    /// The thread that is (or will be) the reader: unparked on close. During connecting it is
    /// the thread that waits for the transport.
    reader: Mutex<Option<Thread>>,
}

impl Shared {
    pub(crate) fn unpark_reader(&self) {
        if let Some(t) = lock(&self.reader).as_ref() {
            t.unpark();
        }
    }

    /// Register the calling thread as the one to unpark on close.
    pub(crate) fn set_reader(&self) {
        *lock(&self.reader) = Some(std::thread::current());
    }

    /// Stop everything that can be stopped without waiting: queue, blocked I/O, reader.
    fn stop_io(&self) {
        self.queue.close();
        self.backend.wake();
        self.unpark_reader();
    }

    /// Close request. Never blocks.
    pub(crate) fn close(&self) {
        self.life.begin_close();
        self.stop_io();
    }

    /// The protocol or the writer failed: the reader will report `why` as the end.
    pub(crate) fn fail(&self, why: SessionEnd) {
        self.life.break_with(why);
        self.stop_io();
    }

    /// Queue machine-generated input behind what the user already typed. False when the write
    /// queue is full or gone.
    #[cfg_attr(not(feature = "telnet"), allow(dead_code))]
    pub(crate) fn inject(&self, data: Bytes, tag: u32) -> bool {
        self.queue.try_push_data(Chunk { data, tag }).is_ok()
    }
}

/// The session handle shared by telnet and serial: write input, resize, close. Dropping it
/// closes the session. Use it through [`ByteSession`](super::ByteSession) (telnet and serial
/// sessions dereference to it).
pub struct StreamSession {
    shared: Arc<Shared>,
}

impl StreamSession {
    /// Queue input without waiting. False when the queue is full, the transport is not open yet,
    /// or the session is closing or over. Input is accepted from the moment the transport is open,
    /// which can be a moment before `Connected` is sent (the public state still says connecting);
    /// the app refuses typing on the public state.
    pub fn try_write(&self, data: Bytes) -> bool {
        self.shared.life.is_running()
            && self
                .shared
                .queue
                .try_push_data(Chunk { data, tag: 0 })
                .is_ok()
    }

    /// Non-blocking write that distinguishes a full queue (returning the original `Bytes`) from
    /// an inactive or closed session.
    pub fn try_send(&self, data: Bytes) -> Result<(), super::TryWriteError> {
        self.try_send_tagged(data, 0)
    }

    /// Non-blocking tagged write on the shared data lane. Tag `0` is normal user input; transports
    /// may assign non-zero tags (for example serial raw sends bypassing `tx_eol` and local echo).
    pub(crate) fn try_send_tagged(
        &self,
        data: Bytes,
        tag: u32,
    ) -> Result<(), super::TryWriteError> {
        try_send_tagged_shared(&self.shared, data, tag)
    }

    /// Clone the internal shared state without cloning [`StreamSession`]'s `Drop` close behavior.
    #[cfg_attr(not(feature = "serial"), allow(dead_code))]
    pub(crate) fn shared_arc(&self) -> Arc<Shared> {
        self.shared.clone()
    }

    /// Queue input, waiting for room. Must not be called from an async task.
    pub fn write_blocking(&self, data: Bytes) -> bool {
        self.shared.life.is_running() && self.shared.queue.push_data(Chunk { data, tag: 0 })
    }

    pub async fn write(&self, data: Bytes) -> bool {
        self.shared.life.is_running()
            && self
                .shared
                .queue
                .push_data_async(Chunk { data, tag: 0 })
                .await
    }

    /// Tell the peer the terminal size changed (telnet NAWS); a no-op for serial. Accepted
    /// while connecting (the size is used once connected).
    pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        if !self.shared.life.is_live() {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "the session is not running",
            ));
        }
        self.shared.backend.resize(cols.max(1), rows.max(1))
    }

    /// Close the session. Returns at once; the final event follows on the receiver.
    pub fn close(&self) {
        self.shared.close();
    }

    /// Same as [`close`](Self::close); the name PTY sessions use.
    pub fn kill(&self) {
        self.close();
    }

    pub fn state(&self) -> SessionState {
        self.shared.life.public_state()
    }
}

impl Drop for StreamSession {
    fn drop(&mut self) {
        self.shared.close();
    }
}

pub(crate) fn try_send_tagged_shared(
    shared: &Shared,
    data: Bytes,
    tag: u32,
) -> Result<(), super::TryWriteError> {
    if !shared.life.is_running() {
        return Err(super::TryWriteError::Closed);
    }
    shared.queue.try_push_data(Chunk { data, tag })
}

pub(crate) struct Parts {
    pub shared: Arc<Shared>,
    pub out_tx: mpsc::Sender<SessionEvent>,
}

/// Create the channels, the lifecycle (in `Connecting`) and the session handle for a transport.
/// The first event, `StateChanged(Connecting)`, is already in the receiver.
pub(crate) fn new_session(
    make_backend: impl FnOnce(&Arc<WriteQueue>) -> Box<dyn Backend>,
) -> (StreamSession, Parts, mpsc::Receiver<SessionEvent>) {
    let (out_tx, out_rx) = mpsc::channel(OUT_CHANNEL);
    let _ = out_tx.try_send(SessionEvent::StateChanged(StateChange::Connecting));
    let queue = Arc::new(WriteQueue::new());
    let backend = make_backend(&queue);
    let shared = Arc::new(Shared {
        life: Lifecycle::new(),
        queue,
        backend,
        reader: Mutex::new(None),
    });
    (
        StreamSession {
            shared: shared.clone(),
        },
        Parts { shared, out_tx },
        out_rx,
    )
}

// ---------------------------------------------------------------------------
// Writer side
// ---------------------------------------------------------------------------

/// `write_all` that notices a close: timeouts and `WouldBlock` retry while the session runs.
pub(crate) fn write_all_live(w: &mut dyn Write, mut buf: &[u8], shared: &Shared) -> io::Result<()> {
    while !buf.is_empty() {
        if !shared.life.is_running() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "session closed"));
        }
        match w.write(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "the peer stopped accepting data",
                ));
            }
            Ok(n) => buf = &buf[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Turns input chunks into wire bytes, on the writer thread.
pub(crate) trait Encoder: Send + 'static {
    /// Append the wire form of `chunk` to `out` (line-ending translation, IAC doubling, ...).
    fn encode(&mut self, chunk: &Chunk, out: &mut Vec<u8>);
    /// The wire form of `chunk` was written to the transport in full.
    fn written(&mut self, _chunk: &Chunk) {}
}

/// Start the writer thread. `w` is the transport's write half.
pub(crate) fn spawn_writer<W, E>(shared: Arc<Shared>, mut w: W, mut enc: E) -> io::Result<()>
where
    W: Write + Send + 'static,
    E: Encoder,
{
    std::thread::Builder::new()
        .name("stream-writer".into())
        .stack_size(crate::IO_THREAD_STACK)
        .spawn(move || {
            let mut scratch = Vec::new();
            loop {
                let r = match shared.queue.next() {
                    Next::Closed => break,
                    Next::Ctl(v) => write_all_live(&mut w, &v, &shared),
                    Next::Data(c) => {
                        scratch.clear();
                        enc.encode(&c, &mut scratch);
                        let r = write_all_live(&mut w, &scratch, &shared);
                        if r.is_ok() {
                            enc.written(&c);
                        }
                        r
                    }
                };
                if let Err(e) = r {
                    if shared.life.is_live() {
                        shared.fail(SessionEnd::faulted("write failed", &e));
                    }
                    break;
                }
                let _ = w.flush();
            }
        })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Reader side
// ---------------------------------------------------------------------------

/// One read step's outcome.
pub(crate) enum Read {
    /// Input was consumed; output bytes may have been appended to `pending`.
    Progress,
    /// The timeout passed with no input.
    Timeout,
    /// The peer closed the stream.
    #[cfg_attr(not(feature = "telnet"), allow(dead_code))]
    Eof,
}

/// An event other than output data, produced by a read step. It is delivered after the data
/// the same step produced.
pub(crate) enum Side {
    #[cfg_attr(not(feature = "serial"), allow(dead_code))]
    Echo(Bytes),
    #[cfg_attr(not(feature = "serial"), allow(dead_code))]
    Notice(Notice),
    State(StateChange),
}

/// The read half of a transport, as the shared reader loop needs it.
pub(crate) trait Source: Send {
    /// Wait up to `timeout` (`None` = until something happens) for input and append the output
    /// it produces to `pending` and other events to `side`.
    fn read_into(
        &mut self,
        pending: &mut BytesMut,
        side: &mut Vec<Side>,
        timeout: Option<Duration>,
    ) -> io::Result<Read>;
    /// The reader is stopping and the final event has not been sent: give up OS resources now
    /// (so a consumer reacting to the final event can reopen the device).
    fn release(&mut self) {}
}

struct ThreadWaker(Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

struct EventSink {
    tx: mpsc::Sender<SessionEvent>,
    shared: Arc<Shared>,
    waker: Waker,
}

impl EventSink {
    fn new(shared: &Arc<Shared>, tx: mpsc::Sender<SessionEvent>) -> EventSink {
        shared.set_reader();
        EventSink {
            tx,
            shared: shared.clone(),
            waker: Waker::from(Arc::new(ThreadWaker(std::thread::current()))),
        }
    }

    /// Send, parking (not polling) while the channel is full. Gives up when the receiver is
    /// gone or, unless `final_event`, when the session starts closing.
    fn send(&mut self, ev: SessionEvent, final_event: bool) -> Result<(), Stop> {
        let ev = match self.tx.try_send(ev) {
            Ok(()) => return Ok(()),
            Err(mpsc::error::TrySendError::Closed(_)) => return Err(Stop::Gone),
            Err(mpsc::error::TrySendError::Full(ev)) => ev,
        };
        let mut fut = std::pin::pin!(self.tx.clone().reserve_owned());
        loop {
            let mut cx = Context::from_waker(&self.waker);
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(Ok(permit)) => {
                    permit.send(ev);
                    return Ok(());
                }
                Poll::Ready(Err(_)) => return Err(Stop::Gone),
                Poll::Pending => {}
            }
            if !final_event && self.shared.life.is_closing() {
                return Err(Stop::Closing);
            }
            // Unparked by capacity, by receiver drop, or by close(); the timeout is a safety net.
            std::thread::park_timeout(Duration::from_millis(250));
        }
    }
}

impl FrameSink for EventSink {
    fn send_data(&mut self, b: Bytes) -> Result<(), Stop> {
        self.send(SessionEvent::Data(b), false)
    }
}

/// Stop the writer and unblock the transport.
fn stop_threads(shared: &Shared) {
    shared.queue.close();
    shared.backend.wake();
}

/// The session ended before a reader existed (the connection failed, or it was closed while
/// connecting): record the end and deliver the one final event. Runs on the calling thread.
pub(crate) fn finish_early(
    shared: &Arc<Shared>,
    tx: mpsc::Sender<SessionEvent>,
    natural: SessionEnd,
) {
    let mut sink = EventSink::new(shared, tx);
    let end = shared.life.finish(natural);
    stop_threads(shared);
    let _ = sink.send(SessionEvent::End(end), true);
}

fn emit_side(out: &mut Out<EventSink>, side: &mut Vec<Side>) -> Result<(), Stop> {
    out.flush(false)?;
    for s in side.drain(..) {
        let ev = match s {
            Side::Echo(b) => SessionEvent::Echo(b),
            Side::Notice(n) => SessionEvent::Notice(n),
            Side::State(c) => SessionEvent::StateChanged(c),
        };
        out.sink.send(ev, false)?;
    }
    Ok(())
}

/// Run the reader loop on the current thread until the stream ends, then deliver the one final
/// event. The body of a transport's reader thread. The session must be `Opened`; this sends
/// `Connected` first and then makes it `Running`.
pub(crate) fn run_reader(
    shared: Arc<Shared>,
    tx: mpsc::Sender<SessionEvent>,
    mut source: impl Source,
) {
    let mut out = Out::new(EventSink::new(&shared, tx));
    let mut side: Vec<Side> = Vec::new();
    let mut gone = false;
    // Tell the consumer it is connected before the session shows `Running` and before anything
    // else is read or sent. A close that comes first usually still lets `Connected` through
    // (the send only checks for a close when the channel is full), and the session then ends
    // with `ClosedLocally` without ever showing `Running`; if the send is refused, there is no
    // `Connected` and no `Running`. A consumer can read `Connecting` for a moment after it got
    // `Connected` (the event goes out before the state changes), never `Running` before it.
    let announced = out
        .sink
        .send(SessionEvent::StateChanged(StateChange::Connected), false);
    if announced.is_err() {
        gone = matches!(announced, Err(Stop::Gone));
    } else {
        shared.life.announced();
    }
    let natural = loop {
        if announced.is_err() || !shared.life.is_running() {
            break SessionEnd::ClosedLocally;
        }
        let now = Instant::now();
        let timeout = out.deadline.map(|d| {
            d.saturating_duration_since(now)
                .max(Duration::from_millis(1))
        });
        const ARENA: usize = 256 * 1024;
        const MIN_SPARE: usize = 16 * 1024;
        let before = out.pending.len();
        if out.pending.capacity() - out.pending.len() < MIN_SPARE {
            out.pending.reserve(ARENA);
        }
        let step = source.read_into(&mut out.pending, &mut side, timeout);
        let now = Instant::now();
        let mut stop = None;
        let mut r = Ok(());
        match step {
            Ok(Read::Progress) => {
                r = if out.pending.len() > before {
                    out.after_read(now)
                } else {
                    out.on_timer(now)
                }
            }
            Ok(Read::Timeout) => r = out.on_timer(now),
            Ok(Read::Eof) => stop = Some(SessionEnd::ClosedByRemote),
            Err(e) => stop = Some(SessionEnd::faulted("read failed", &e)),
        }
        if r.is_ok() && !side.is_empty() {
            r = emit_side(&mut out, &mut side);
        }
        side.clear();
        match r {
            Ok(()) => {}
            Err(Stop::Gone) => {
                gone = true;
                break SessionEnd::ClosedLocally;
            }
            Err(Stop::Closing) => break SessionEnd::ClosedLocally,
        }
        if let Some(n) = stop {
            break n;
        }
    };
    if gone {
        shared.life.begin_close();
    }
    let end = shared.life.finish(natural);
    source.release();
    // Output still pending is delivered only when the stream ended on its own (EOF, error):
    // a close we asked for discards it, like the PTY.
    if !gone
        && matches!(
            end,
            SessionEnd::ClosedByRemote | SessionEnd::Failed(_) | SessionEnd::Faulted { .. }
        )
    {
        let _ = out.flush(false);
    }
    // The writer is no longer needed; do not leave it blocked in I/O.
    stop_threads(&shared);
    if !gone {
        let _ = out.sink.send(SessionEvent::End(end), true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NullBackend;
    impl Backend for NullBackend {
        fn resize(&self, _c: u16, _r: u16) -> io::Result<()> {
            Ok(())
        }
        fn wake(&self) {}
    }

    struct VecWriter(Arc<Mutex<Vec<u8>>>);
    impl Write for VecWriter {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            lock(&self.0).extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct Recorder(Arc<Mutex<Vec<u32>>>);
    impl Encoder for Recorder {
        fn encode(&mut self, c: &Chunk, out: &mut Vec<u8>) {
            out.extend_from_slice(&c.data);
        }
        fn written(&mut self, c: &Chunk) {
            lock(&self.0).push(c.tag);
        }
    }

    #[test]
    fn machine_input_keeps_its_place_in_line_with_typing_and_reports_delivery() {
        let (session, parts, _rx) = new_session(|_| Box::new(NullBackend));
        assert!(
            !session.try_write(Bytes::from_static(b"too early")),
            "not connected yet"
        );
        assert!(parts.shared.life.opened());
        let sent = Arc::new(Mutex::new(Vec::new()));
        let done = Arc::new(Mutex::new(Vec::new()));
        // Queue everything before the writer exists, so it all waits in order.
        assert!(session.try_write(Bytes::from_static(b"typed-1|")));
        assert!(parts.shared.inject(Bytes::from_static(b"ANSWER|"), 7));
        assert!(session.try_write(Bytes::from_static(b"typed-2|")));
        spawn_writer(
            parts.shared.clone(),
            VecWriter(sent.clone()),
            Recorder(done.clone()),
        )
        .unwrap();
        let t0 = Instant::now();
        while lock(&done).len() < 3 && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            lock(&sent).as_slice(),
            b"typed-1|ANSWER|typed-2|",
            "the answer must not overtake earlier typing"
        );
        assert_eq!(*lock(&done), [0, 7, 0]);
    }

    #[test]
    fn a_close_while_connecting_ends_as_closed_locally_and_input_stays_refused() {
        let (session, parts, _rx) = new_session(|_| Box::new(NullBackend));
        assert_eq!(session.state(), SessionState::Connecting);
        session.close();
        assert!(
            !parts.shared.life.opened(),
            "a closed session cannot become connected"
        );
        assert!(!session.try_write(Bytes::from_static(b"x")));
        assert_eq!(
            parts.shared.life.finish(SessionEnd::Failed("late".into())),
            SessionEnd::ClosedLocally
        );
        assert!(session.resize(1, 1).is_err());
    }

    /// A transport whose first read blocks until it is woken (by `close`).
    struct GateBackend(Arc<(Mutex<bool>, Condvar)>);
    impl Backend for GateBackend {
        fn resize(&self, _c: u16, _r: u16) -> io::Result<()> {
            Ok(())
        }
        fn wake(&self) {
            *lock(&self.0.0) = true;
            self.0.1.notify_all();
        }
    }
    struct GateSource(Arc<(Mutex<bool>, Condvar)>);
    impl Source for GateSource {
        fn read_into(
            &mut self,
            _pending: &mut BytesMut,
            _side: &mut Vec<Side>,
            _timeout: Option<Duration>,
        ) -> io::Result<Read> {
            let mut open = lock(&self.0.0);
            while !*open {
                open = self
                    .0
                    .1
                    .wait(open)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            Ok(Read::Timeout)
        }
    }

    /// Output then a read error (a reset, an unplugged device): the bytes read just before the
    /// error still reach the consumer, ahead of the end.
    struct ErrAfterOutput(u8);
    impl Source for ErrAfterOutput {
        fn read_into(
            &mut self,
            pending: &mut BytesMut,
            _side: &mut Vec<Side>,
            _timeout: Option<Duration>,
        ) -> io::Result<Read> {
            self.0 += 1;
            if self.0 <= 2 {
                // Two reads back to back: the second waits in the coalescing window.
                pending.extend_from_slice(if self.0 == 1 { b"last " } else { b"words" });
                Ok(Read::Progress)
            } else {
                Err(io::Error::new(io::ErrorKind::ConnectionReset, "reset"))
            }
        }
    }

    #[test]
    fn output_read_just_before_a_read_error_is_delivered_before_the_end() {
        let (_session, parts, mut rx) = new_session(|_| Box::new(NullBackend));
        assert!(parts.shared.life.opened());
        let (shared, tx) = (parts.shared.clone(), parts.out_tx.clone());
        run_reader(shared, tx, ErrAfterOutput(0));
        drop(parts);
        let mut data = Vec::new();
        let mut end = None;
        while let Ok(e) = rx.try_recv() {
            match e {
                SessionEvent::Data(b) => data.extend_from_slice(&b),
                SessionEvent::End(e) => end = Some(e),
                _ => {}
            }
        }
        assert_eq!(data, b"last words", "{end:?}");
        assert!(
            matches!(
                end,
                Some(SessionEnd::Faulted {
                    fault: crate::stream::Fault::Dropped,
                    ..
                })
            ),
            "{end:?}"
        );
    }

    #[test]
    fn a_session_seen_running_has_already_announced_connected_even_if_closed_at_once() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let g = gate.clone();
        let (session, parts, mut rx) = new_session(move |_| Box::new(GateBackend(g)));
        assert!(parts.shared.life.opened());
        let reader = {
            let (shared, tx) = (parts.shared.clone(), parts.out_tx.clone());
            std::thread::spawn(move || run_reader(shared, tx, GateSource(gate)))
        };
        // The reader is parked in its first read. A consumer that polls `state()` sees Running
        // and closes straight away.
        let t0 = Instant::now();
        while session.state() != SessionState::Running {
            assert!(t0.elapsed() < Duration::from_secs(5), "never Running");
            std::thread::sleep(Duration::from_millis(1));
        }
        session.close();
        reader.join().unwrap();
        drop(parts);
        let mut evs = Vec::new();
        while let Ok(e) = rx.try_recv() {
            evs.push(e);
        }
        let pos = |want: &SessionEvent| evs.iter().position(|e| e == want);
        let connected = pos(&SessionEvent::StateChanged(StateChange::Connected));
        let end = pos(&SessionEvent::End(SessionEnd::ClosedLocally));
        assert!(connected.is_some(), "Running without Connected: {evs:?}");
        assert!(connected < end, "Connected must precede End: {evs:?}");
    }

    #[test]
    fn write_queue_try_push_data_bounds_drain_and_close() {
        let q = WriteQueue::new();
        // Fill to DATA_CAP with two chunks.
        let half = DATA_CAP / 2;
        assert_eq!(
            q.try_push_data(Chunk {
                data: Bytes::from(vec![b'a'; half]),
                tag: 1,
            }),
            Ok(())
        );
        assert_eq!(
            q.try_push_data(Chunk {
                data: Bytes::from(vec![b'b'; DATA_CAP - half]),
                tag: 2,
            }),
            Ok(())
        );

        // At DATA_CAP: must return Full with the unconsumed Bytes.
        let rejected = Bytes::from_static(b"overflow");
        assert_eq!(
            q.try_push_data(Chunk {
                data: rejected.clone(),
                tag: 3,
            }),
            Err(super::super::TryWriteError::Full(rejected))
        );

        // Draining one chunk frees space for another.
        assert!(matches!(q.next(), Next::Data(c) if c.tag == 1 && c.data.len() == half));
        assert_eq!(
            q.try_push_data(Chunk {
                data: Bytes::from_static(b"fit"),
                tag: 4,
            }),
            Ok(())
        );

        // Drain the rest so the queue is empty, then verify a single oversized chunk fits.
        assert!(matches!(q.next(), Next::Data(c) if c.tag == 2));
        assert!(matches!(q.next(), Next::Data(c) if c.tag == 4));
        assert_eq!(
            q.try_push_data(Chunk {
                data: Bytes::from(vec![b'x'; DATA_CAP + 1024]),
                tag: 5,
            }),
            Ok(())
        );
        assert_eq!(
            q.try_push_data(Chunk {
                data: Bytes::from_static(b"blocked"),
                tag: 6,
            }),
            Err(super::super::TryWriteError::Full(Bytes::from_static(
                b"blocked"
            )))
        );

        // After close, try_push_data returns Closed.
        q.close();
        assert_eq!(
            q.try_push_data(Chunk {
                data: Bytes::from_static(b"after-close"),
                tag: 7,
            }),
            Err(super::super::TryWriteError::Closed)
        );
    }

    #[test]
    fn write_queue_push_data_async_wakes_on_drain_and_close() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            // 1. Wakes cleanly when next() drains space.
            let q = Arc::new(WriteQueue::new());
            assert_eq!(
                q.try_push_data(Chunk {
                    data: Bytes::from(vec![b'a'; DATA_CAP]),
                    tag: 1,
                }),
                Ok(())
            );
            let q2 = q.clone();
            let waiter = tokio::spawn(async move {
                q2.push_data_async(Chunk {
                    data: Bytes::from_static(b"second"),
                    tag: 2,
                })
                .await
            });
            // Yield so `waiter` reaches `notified.await`.
            tokio::task::yield_now().await;
            assert!(!waiter.is_finished());
            assert!(matches!(q.next(), Next::Data(c) if c.tag == 1));
            assert!(
                tokio::time::timeout(Duration::from_secs(2), waiter)
                    .await
                    .expect("waiter timed out after drain")
                    .unwrap()
            );
            assert!(matches!(q.next(), Next::Data(c) if c.tag == 2 && &c.data[..] == b"second"));

            // 2. Wakes cleanly and returns false when close() runs while full.
            assert_eq!(
                q.try_push_data(Chunk {
                    data: Bytes::from(vec![b'b'; DATA_CAP]),
                    tag: 3,
                }),
                Ok(())
            );
            let q3 = q.clone();
            let waiter2 = tokio::spawn(async move {
                q3.push_data_async(Chunk {
                    data: Bytes::from_static(b"never"),
                    tag: 4,
                })
                .await
            });
            tokio::task::yield_now().await;
            assert!(!waiter2.is_finished());
            q.close();
            let ok = tokio::time::timeout(Duration::from_secs(2), waiter2)
                .await
                .expect("waiter timed out after close")
                .unwrap();
            assert!(!ok, "push_data_async must return false when closed");
        });
    }

    #[test]
    fn write_queue_empty_writes_skip_queue_when_open_and_fail_when_closed() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            let q = WriteQueue::new();
            let empty = || Chunk {
                data: Bytes::new(),
                tag: 0,
            };

            // Open and empty: all three succeed without enqueueing anything.
            assert_eq!(q.try_push_data(empty()), Ok(()));
            assert!(q.push_data(empty()));
            assert!(q.push_data_async(empty()).await);
            assert!(lock(&q.q).data.is_empty());

            // Open and full at DATA_CAP: empty writes still succeed without blocking or returning Full.
            assert_eq!(
                q.try_push_data(Chunk {
                    data: Bytes::from(vec![b'x'; DATA_CAP]),
                    tag: 1,
                }),
                Ok(())
            );
            assert_eq!(q.try_push_data(empty()), Ok(()));
            assert!(q.push_data(empty()));
            assert!(q.push_data_async(empty()).await);
            assert_eq!(lock(&q.q).data.len(), 1);

            // Closed: empty writes still report Closed / false.
            q.close();
            assert_eq!(
                q.try_push_data(empty()),
                Err(super::super::TryWriteError::Closed)
            );
            assert!(!q.push_data(empty()));
            assert!(!q.push_data_async(empty()).await);
        });
    }

    #[test]
    fn eof_drains_buffered_tail_bytes_when_out_channel_is_full() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct BackpressureEofSource {
            ready: Arc<AtomicBool>,
            step: usize,
        }
        impl Source for BackpressureEofSource {
            fn read_into(
                &mut self,
                pending: &mut BytesMut,
                _side: &mut Vec<Side>,
                _timeout: Option<Duration>,
            ) -> io::Result<Read> {
                while !self.ready.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                if self.step < OUT_CHANNEL {
                    let byte = b'a' + (self.step as u8);
                    pending.extend_from_slice(&vec![byte; crate::pty::coalesce::FLUSH_SIZE]);
                    self.step += 1;
                    Ok(Read::Progress)
                } else if self.step == OUT_CHANNEL {
                    // Trailing incomplete UTF-8 is held in `out.pending` until `out.flush(false)` at EOF.
                    pending.extend_from_slice(b"tail\xe2\x82");
                    self.step += 1;
                    Ok(Read::Progress)
                } else {
                    Ok(Read::Eof)
                }
            }
        }

        let (session, parts, mut rx) = new_session(|_| Box::new(NullBackend));
        assert!(parts.shared.life.opened());
        let ready = Arc::new(AtomicBool::new(false));
        let reader_ready = ready.clone();
        let (shared, tx) = (parts.shared.clone(), parts.out_tx.clone());
        let reader = std::thread::spawn(move || {
            run_reader(
                shared,
                tx,
                BackpressureEofSource {
                    ready: reader_ready,
                    step: 0,
                },
            )
        });

        // Drain Connecting and Connected so all OUT_CHANNEL slots are free for data frames.
        let t0 = Instant::now();
        let mut got_connected = false;
        while !got_connected {
            assert!(t0.elapsed() < Duration::from_secs(5), "never connected");
            match rx.try_recv() {
                Ok(SessionEvent::StateChanged(StateChange::Connected)) => got_connected = true,
                Ok(_) => {}
                Err(_) => std::thread::sleep(Duration::from_millis(1)),
            }
        }
        ready.store(true, Ordering::Release);

        // Wait until the reader reaches `finish(ClosedByRemote)` and enters `out.flush(false)`
        // with a full 8-frame channel.
        while session.state() != SessionState::Ended(SessionEnd::ClosedByRemote) {
            assert!(t0.elapsed() < Duration::from_secs(5), "never reached EOF");
            std::thread::sleep(Duration::from_millis(1));
        }
        std::thread::sleep(Duration::from_millis(20));

        // Now drain everything and confirm the tail bytes were not dropped before `End`.
        drop(parts);
        let mut data = Vec::new();
        let mut end = None;
        while let Some(ev) = rx.blocking_recv() {
            match ev {
                SessionEvent::Data(b) => data.extend_from_slice(&b),
                SessionEvent::End(e) => {
                    assert!(end.is_none(), "duplicate End");
                    end = Some(e);
                }
                _ => {}
            }
        }
        reader.join().unwrap();

        assert_eq!(end, Some(SessionEnd::ClosedByRemote));
        assert_eq!(
            data.len(),
            OUT_CHANNEL * crate::pty::coalesce::FLUSH_SIZE + 6,
            "buffered tail bytes were dropped on natural EOF under backpressure"
        );
        assert!(data.ends_with(b"tail\xe2\x82"));
    }
}
