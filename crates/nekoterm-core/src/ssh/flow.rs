//! Per-channel flow control.
//!
//! Stock russh refills a channel's receive window when data *arrives* and then awaits a send
//! into a 100-slot channel inside the one task that serves the whole connection. A consumer
//! that stops reading therefore freezes every other channel, new channel opens, keystrokes
//! and keepalives. The patched copy in `third_party/russh` (see NEKOTERM.md there) lets us
//! turn that refill off (`manual_window_adjust`) and give window back ourselves
//! (`ChannelWriteHalf::window_consumed`). This module is the other half of that bargain:
//!
//! * a [`Pipe`] task per channel drains russh's channel immediately into a queue, so the
//!   connection task is never blocked by a consumer;
//! * window is returned to the server only when the consumer takes data out of the queue
//!   (shell: handed to the UI channel; forward: written to the socket; stream: read);
//! * so a stalled consumer stops *its own* remote sender once the window (4 MiB) is used up,
//!   memory per channel is bounded by the window, and nothing else is affected.

use bytes::{Bytes, BytesMut};
use russh::client::Msg;
use russh::{ChannelMsg, ChannelReadHalf, ChannelWriteHalf};
use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::Notify;

/// Receive window per channel (also `client::Config::window_size`).
pub(crate) const WINDOW: u32 = 4 * 1024 * 1024;
/// Give window back in steps of this many bytes (the server keeps at least `WINDOW` minus this).
const CREDIT_STEP: u32 = 256 * 1024;
/// Small data chunks are merged up to this size so a flood of tiny packets cannot make the queue large.
const MERGE_LIMIT: usize = 16 * 1024;

pub(crate) enum Item {
    Data(Bytes),
    /// Extended data (stderr).
    Ext(Bytes),
    ExitStatus(u32),
    ExitSignal(String),
    /// The peer will send no more data (it may still be waiting for our side).
    Eof,
    /// The channel is over (peer close, EOF handling is left to the stream, local stop, or transport loss).
    End,
}

enum Chunk {
    Whole(Bytes),
    Acc(BytesMut),
}

impl Chunk {
    fn into_bytes(self) -> Bytes {
        match self {
            Chunk::Whole(b) => b,
            Chunk::Acc(b) => b.freeze(),
        }
    }
}

impl Chunk {
    fn len(&self) -> usize {
        match self {
            Chunk::Whole(b) => b.len(),
            Chunk::Acc(b) => b.len(),
        }
    }

    /// Append `data` in place if the result stays within `MERGE_LIMIT`.
    fn try_append(&mut self, data: &[u8]) -> bool {
        if self.len() + data.len() > MERGE_LIMIT {
            return false;
        }
        match self {
            Chunk::Acc(acc) => acc.extend_from_slice(data),
            Chunk::Whole(b) => {
                let mut acc =
                    BytesMut::with_capacity((b.len() + data.len()).clamp(2048, MERGE_LIMIT));
                acc.extend_from_slice(b);
                acc.extend_from_slice(data);
                *self = Chunk::Acc(acc);
            }
        }
        true
    }
}

/// Once the queue holds this many items, small further items are packed into [`Mixed`] items.
const MAX_QUEUE_ITEMS: usize = 2048;
/// Top bit of a [`Mixed`] run length: the run is stderr.
const EXT_BIT: u32 = 1 << 31;

#[derive(Default)]
struct Mixed {
    buf: BytesMut,
    runs: VecDeque<u32>,
}

impl Mixed {
    fn append(&mut self, data: &[u8], ext: bool) {
        // Callers only pass items below MERGE_LIMIT, so lengths fit below the flag bit.
        let len = data.len() as u32;
        self.buf.extend_from_slice(data);
        let flag = if ext { EXT_BIT } else { 0 };
        if let Some(last) = self.runs.back_mut()
            && *last & EXT_BIT == flag
            && (*last & !EXT_BIT) + len < EXT_BIT
        {
            *last += len;
            return;
        }
        self.runs.push_back(flag | len);
    }
}

/// Closes the pipe state if the drain task ends in any way, a panic included, and wakes the credit
/// task so it can exit.
struct EndGuard {
    shared: Arc<Shared>,
    credit: Arc<Notify>,
}

impl Drop for EndGuard {
    fn drop(&mut self) {
        {
            let mut st = self.shared.lock();
            st.ended = true;
            self.shared.wake(&mut st);
        }
        self.credit.notify_one();
    }
}

enum Queued {
    Data(Chunk),
    Ext(Chunk),
    /// Small data and stderr items that arrived once the queue was already long, packed into one
    /// buffer so a server alternating one-byte data and stderr messages cannot cost one queue item
    /// per message. Order is kept: `runs` says which bytes of `buf` belong to which stream.
    Mixed(Mixed),
    ExitStatus(u32),
    ExitSignal(String),
    Eof,
}

#[derive(Default)]
struct State {
    queue: VecDeque<Queued>,
    queued_bytes: usize,
    ended: bool,
    /// The peer sent SSH_MSG_CHANNEL_CLOSE (an explicit `ChannelMsg::Close`). A channel that ends
    /// without one was dropped with its transport.
    peer_closed: bool,
    eof: bool,
    /// An exit status / exit signal was already queued (later repeats are dropped).
    exit_status_seen: bool,
    exit_signal_seen: bool,
    waker: Option<Waker>,
}

struct Shared {
    state: Mutex<State>,
    notify: Notify,
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    fn wake(&self, st: &mut State) {
        if let Some(w) = st.waker.take() {
            w.wake();
        }
        self.notify.notify_one();
    }
}

/// Handle to a channel's inbound queue. Dropping it stops the drain task.
pub(crate) struct Pipe {
    shared: Arc<Shared>,
    owed: Arc<AtomicU32>,
    credit_notify: Arc<Notify>,
    stopped: Arc<AtomicBool>,
    stop: Arc<Notify>,
}

trait PipeRead: Send + 'static {
    fn wait_msg(&mut self) -> impl std::future::Future<Output = Option<ChannelMsg>> + Send;
}

impl PipeRead for ChannelReadHalf {
    fn wait_msg(&mut self) -> impl std::future::Future<Output = Option<ChannelMsg>> + Send {
        self.wait()
    }
}

trait WindowSink: Send + Sync + 'static {
    fn window_consumed(&self, bytes: u32) -> impl std::future::Future<Output = ()> + Send;
}

impl WindowSink for ChannelWriteHalf<Msg> {
    async fn window_consumed(&self, bytes: u32) {
        let _ = ChannelWriteHalf::window_consumed(self, bytes).await;
    }
}

#[cfg(test)]
trait ChannelSink: Send + Sync + 'static {
    fn data_bytes(
        &self,
        data: Bytes,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<(), russh::Error>> + Send + '_>>;
    fn eof(&self) -> Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>;
    fn close_owned(self: Arc<Self>) -> Pin<Box<dyn std::future::Future<Output = ()> + Send>>;
}

#[cfg(test)]
impl ChannelSink for ChannelWriteHalf<Msg> {
    fn data_bytes(
        &self,
        data: Bytes,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<(), russh::Error>> + Send + '_>> {
        Box::pin(ChannelWriteHalf::data_bytes(self, data))
    }

    fn eof(&self) -> Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let _ = ChannelWriteHalf::eof(self).await;
        })
    }

    fn close_owned(self: Arc<Self>) -> Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(async move {
            let _ = ChannelWriteHalf::close(&self).await;
        })
    }
}

impl Pipe {
    /// Start draining `read`. `write` is used only to return window.
    pub(crate) fn start(read: ChannelReadHalf, write: Arc<ChannelWriteHalf<Msg>>) -> Pipe {
        Self::start_inner(read, write)
    }

    fn start_inner<R: PipeRead, W: WindowSink>(mut read: R, write: Arc<W>) -> Pipe {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            notify: Notify::new(),
        });
        let owed = Arc::new(AtomicU32::new(0));
        let credit_notify = Arc::new(Notify::new());
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(Notify::new());
        let (sh, stopped_task, stop_task) = (shared.clone(), stopped.clone(), stop.clone());
        // Window credit goes out from its own task. Sending it awaits russh's connection command
        // queue; doing that in the drain task would stop it reading while the connection task may
        // itself be waiting for room in this channel's queue.
        let (sh_credit, owed_credit, credit_wait) =
            (shared.clone(), owed.clone(), credit_notify.clone());
        let credit_write = write;
        tokio::spawn(async move {
            loop {
                credit_wait.notified().await;
                if sh_credit.lock().ended {
                    return;
                }
                let n = owed_credit.swap(0, Ordering::AcqRel);
                if n > 0 {
                    credit_write.window_consumed(n).await;
                }
            }
        });
        let end_guard = EndGuard {
            shared: shared.clone(),
            credit: credit_notify.clone(),
        };
        tokio::spawn(async move {
            let _end_guard = end_guard;
            async move {
            loop {
                if stopped_task.load(Ordering::Acquire) {
                    let mut st = sh.lock();
                    st.queue.clear();
                    st.queued_bytes = 0;
                    st.ended = true;
                    sh.wake(&mut st);
                    return;
                }
                tokio::select! {
                    biased;
                    () = stop_task.notified() => {
                        let mut st = sh.lock();
                        st.queue.clear();
                        st.queued_bytes = 0;
                        st.ended = true;
                        sh.wake(&mut st);
                        return;
                    }
                    m = read.wait_msg() => {
                        let mut st = sh.lock();
                        match m {
                            Some(ChannelMsg::Data { data }) => push(&mut st, data, false),
                            Some(ChannelMsg::ExtendedData { data, .. }) => push(&mut st, data, true),
                            // Each of these is queued once: repeats carry no information and
                            // cost the peer no window.
                            Some(ChannelMsg::ExitStatus { exit_status }) => {
                                if !st.exit_status_seen {
                                    st.exit_status_seen = true;
                                    st.queue.push_back(Queued::ExitStatus(exit_status));
                                }
                            }
                            Some(ChannelMsg::ExitSignal { signal_name, .. }) => {
                                if !st.exit_signal_seen {
                                    st.exit_signal_seen = true;
                                    st.queue.push_back(Queued::ExitSignal(sig_name(&signal_name)));
                                }
                            }
                            Some(ChannelMsg::Eof) => {
                                if !st.eof {
                                    st.eof = true;
                                    st.queue.push_back(Queued::Eof);
                                }
                            }
                            Some(ChannelMsg::Close) => {
                                st.peer_closed = true;
                                st.ended = true;
                                sh.wake(&mut st);
                                return;
                            }
                            None => {
                                st.ended = true;
                                sh.wake(&mut st);
                                return;
                            }
                            Some(_) => continue,
                        }
                        sh.wake(&mut st);
                    }
                }
            }
            }
            .await;
        });
        Pipe {
            shared,
            owed,
            credit_notify,
            stopped,
            stop,
        }
    }

    /// The next item, waiting for one. Window is *not* returned: call [`consumed`](Self::consumed)
    /// once the bytes were really taken (that is the backpressure).
    pub(crate) async fn next(&self) -> Item {
        loop {
            let notified = self.shared.notify.notified();
            {
                let mut st = self.shared.lock();
                if let Some(item) = pop(&mut st) {
                    return item;
                }
                if st.ended {
                    return Item::End;
                }
            }
            notified.await;
        }
    }

    /// Report `n` bytes as consumed: the window grows by that much.
    pub(crate) fn consumed(&self, n: usize) {
        let n32 = u32::try_from(n).unwrap_or(u32::MAX);
        if n32 == 0 {
            return;
        }
        let prev = self
            .owed
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                Some(cur.saturating_add(n32))
            })
            .unwrap_or(u32::MAX);
        if prev.saturating_add(n32) >= CREDIT_STEP {
            self.credit_notify.notify_one();
        }
    }

    /// Did the peer end this channel with an explicit close message? Only meaningful after `next`
    /// returned `End`. `false` for a channel that was stopped locally or that ended because its
    /// transport went away (russh then drops the channel's receiver without a `Close`).
    pub(crate) fn peer_closed(&self) -> bool {
        self.shared.lock().peer_closed
    }

    /// Stop now (we closed the channel ourselves): queued data is dropped, `next` returns `End`.
    pub(crate) fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.stop.notify_one();
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(crate) fn sig_name(s: &russh::Sig) -> String {
    use russh::Sig;
    match s {
        Sig::ABRT => "ABRT".into(),
        Sig::ALRM => "ALRM".into(),
        Sig::FPE => "FPE".into(),
        Sig::HUP => "HUP".into(),
        Sig::ILL => "ILL".into(),
        Sig::INT => "INT".into(),
        Sig::KILL => "KILL".into(),
        Sig::PIPE => "PIPE".into(),
        Sig::QUIT => "QUIT".into(),
        Sig::SEGV => "SEGV".into(),
        Sig::TERM => "TERM".into(),
        Sig::USR1 => "USR1".into(),
        Sig::Custom(c) => c.clone(),
    }
}

/// Take the next item off the queue (and its bytes off `queued_bytes`).
fn pop(st: &mut State) -> Option<Item> {
    loop {
        if let Some(Queued::Mixed(m)) = st.queue.front_mut() {
            let Some(run) = m.runs.pop_front() else {
                st.queue.pop_front();
                continue;
            };
            let len = (run & !EXT_BIT) as usize;
            let b = m.buf.split_to(len).freeze();
            if m.runs.is_empty() {
                st.queue.pop_front();
            }
            st.queued_bytes -= len;
            return Some(if run & EXT_BIT != 0 {
                Item::Ext(b)
            } else {
                Item::Data(b)
            });
        }
        return Some(match st.queue.pop_front()? {
            Queued::Data(c) => {
                let b = c.into_bytes();
                st.queued_bytes -= b.len();
                Item::Data(b)
            }
            Queued::Ext(c) => {
                let b = c.into_bytes();
                st.queued_bytes -= b.len();
                Item::Ext(b)
            }
            Queued::Mixed(_) => continue,
            Queued::ExitStatus(s) => Item::ExitStatus(s),
            Queued::ExitSignal(s) => Item::ExitSignal(s),
            Queued::Eof => Item::Eof,
        });
    }
}

fn push(st: &mut State, data: Bytes, ext: bool) {
    // Empty items cost the peer no window, so a hostile server could queue them without limit.
    if data.is_empty() {
        return;
    }
    st.queued_bytes += data.len();
    if data.len() < MERGE_LIMIT / 4 {
        // Small items are appended to the tail item of the same kind, in place.
        match st.queue.back_mut() {
            Some(Queued::Data(c)) if !ext => {
                if c.try_append(&data) {
                    return;
                }
            }
            Some(Queued::Ext(c)) if ext => {
                if c.try_append(&data) {
                    return;
                }
            }
            Some(Queued::Mixed(m)) => {
                m.append(&data, ext);
                return;
            }
            _ => {}
        }
        // Alternating kinds never merge, so a long queue packs small items of both kinds into one
        // buffer instead of one queue item per message.
        if st.queue.len() >= MAX_QUEUE_ITEMS {
            let mut m = Mixed::default();
            m.append(&data, ext);
            st.queue.push_back(Queued::Mixed(m));
            return;
        }
    }
    let chunk = Chunk::Whole(data);
    st.queue.push_back(if ext {
        Queued::Ext(chunk)
    } else {
        Queued::Data(chunk)
    });
}

type WriteFuture = Pin<Box<dyn std::future::Future<Output = Result<usize, russh::Error>> + Send>>;

struct PendingWrite {
    bytes: Bytes,
    fut: WriteFuture,
}

enum ShutdownState {
    Open,
    Closing(Pin<Box<dyn std::future::Future<Output = ()> + Send>>),
    Closed,
}

#[cfg(not(test))]
type ChannelWriter = Arc<ChannelWriteHalf<Msg>>;
#[cfg(test)]
type ChannelWriter = Arc<dyn ChannelSink>;

struct ChannelDrop {
    pipe: Pipe,
    write: ChannelWriter,
    /// Keeps the connection alive while either half of the stream exists.
    _keep: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

impl Drop for ChannelDrop {
    fn drop(&mut self) {
        // Close the channel (best effort, from a task: Drop cannot await).
        let w = self.write.clone();
        self.pipe.stop();
        if let Ok(h) = tokio::runtime::Handle::try_current() {
            h.spawn(async move {
                #[cfg(not(test))]
                let _ = w.close().await;
                #[cfg(test)]
                w.close_owned().await;
            });
        }
    }
}

/// Read half of a [`ChannelIo`], produced by [`ChannelIo::split`].
pub(crate) struct ChannelRead {
    shared: Arc<ChannelDrop>,
    /// Data taken from the queue that did not fit the caller's buffer yet.
    rest: Bytes,
}

/// Write half of a [`ChannelIo`], produced by [`ChannelIo::split`].
pub(crate) struct ChannelWrite {
    shared: Arc<ChannelDrop>,
    /// Explicit shutdown lifecycle so `poll_shutdown` never re-polls a completed future.
    closing: ShutdownState,
    out: Option<PendingWrite>,
}

impl ChannelWrite {
    fn poll_drain_out(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        let Some(pending) = self.out.as_mut() else {
            return Poll::Ready(Ok(0));
        };
        match pending.fut.as_mut().poll(cx) {
            Poll::Ready(r) => {
                self.out = None;
                match r {
                    Ok(n) => Poll::Ready(Ok(n)),
                    Err(e) => Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        e.to_string(),
                    ))),
                }
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

/// A channel as a byte stream (direct-tcpip, subsystem, jump tunnel). Reading returns window to
/// the server; a reader that stops stops only this channel. Shutdown sends EOF, dropping closes.
pub struct ChannelIo {
    rd: ChannelRead,
    wr: ChannelWrite,
}

impl ChannelIo {
    pub(crate) fn new(
        read: ChannelReadHalf,
        write: ChannelWriteHalf<Msg>,
        keep: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> ChannelIo {
        let write = Arc::new(write);
        let pipe = Pipe::start(read, write.clone());
        let shared = Arc::new(ChannelDrop {
            pipe,
            write,
            _keep: keep,
        });
        ChannelIo {
            rd: ChannelRead {
                shared: shared.clone(),
                rest: Bytes::new(),
            },
            wr: ChannelWrite {
                shared,
                closing: ShutdownState::Open,
                out: None,
            },
        }
    }

    pub(crate) fn split(self) -> (ChannelRead, ChannelWrite) {
        (self.rd, self.wr)
    }
}

impl AsyncRead for ChannelRead {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = &mut *self;
        if this.rest.is_empty() {
            let mut st = this.shared.pipe.shared.lock();
            loop {
                match pop(&mut st) {
                    Some(Item::Data(b)) => {
                        this.rest = b;
                        break;
                    }
                    Some(Item::Ext(b)) => {
                        // Stderr of a stream channel is not part of the stream; still return its window.
                        this.shared.pipe.consumed(b.len());
                    }
                    Some(_) => {}
                    None => {
                        if st.ended || st.eof {
                            return Poll::Ready(Ok(()));
                        }
                        st.waker = Some(cx.waker().clone());
                        return Poll::Pending;
                    }
                }
            }
        }
        let n = this.rest.len().min(buf.remaining());
        buf.put_slice(&this.rest[..n]);
        let _ = this.rest.split_to(n);
        this.shared.pipe.consumed(n);
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for ChannelWrite {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        if let Some(pending) = &this.out {
            // If a previous poll was cancelled and the caller now passes a different slice,
            // drain the stale in-flight write first so we never return an `n` for the wrong bytes
            // or larger than `data.len()`.
            if pending.bytes.is_empty() || !data.starts_with(&pending.bytes) {
                match this.poll_drain_out(cx) {
                    Poll::Ready(Ok(_)) => {}
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Pending => return Poll::Pending,
                }
            }
        }
        if this.out.is_none() {
            if data.is_empty() {
                return Poll::Ready(Ok(0));
            }
            let n = data.len().min(32 * 1024);
            let w = this.shared.write.clone();
            let chunk = Bytes::copy_from_slice(&data[..n]);
            let sent = chunk.clone();
            this.out = Some(PendingWrite {
                bytes: sent,
                fut: Box::pin(async move { w.data_bytes(chunk).await.map(|()| n) }),
            });
        }
        this.poll_drain_out(cx)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.poll_drain_out(cx) {
            Poll::Ready(Ok(_)) => Poll::Ready(Ok(())),
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Pending => Poll::Pending,
        }
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        if this.out.is_some() {
            match this.poll_drain_out(cx) {
                Poll::Ready(Ok(_)) => {}
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => return Poll::Pending,
            }
        }
        loop {
            match &mut this.closing {
                ShutdownState::Open => {
                    let w = this.shared.write.clone();
                    this.closing = ShutdownState::Closing(Box::pin(async move {
                        let _ = w.eof().await;
                    }));
                }
                ShutdownState::Closing(f) => match f.as_mut().poll(cx) {
                    Poll::Ready(()) => {
                        this.closing = ShutdownState::Closed;
                        return Poll::Ready(Ok(()));
                    }
                    Poll::Pending => return Poll::Pending,
                },
                ShutdownState::Closed => return Poll::Ready(Ok(())),
            }
        }
    }
}

impl AsyncRead for ChannelIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.rd).poll_read(cx, buf)
    }
}

impl AsyncWrite for ChannelIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.wr).poll_write(cx, data)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.wr).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.wr).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::mpsc;

    struct FakeRead(mpsc::UnboundedReceiver<ChannelMsg>);

    impl PipeRead for FakeRead {
        async fn wait_msg(&mut self) -> Option<ChannelMsg> {
            self.0.recv().await
        }
    }

    #[derive(Default)]
    struct FakeWrite {
        windows: Mutex<Vec<u32>>,
        written: Mutex<Vec<u8>>,
        eofs: AtomicU32,
        closes: AtomicU32,
        notify: Notify,
    }

    impl WindowSink for FakeWrite {
        async fn window_consumed(&self, bytes: u32) {
            self.windows.lock().unwrap().push(bytes);
            self.notify.notify_waiters();
        }
    }

    impl ChannelSink for FakeWrite {
        fn data_bytes(
            &self,
            data: Bytes,
        ) -> Pin<Box<dyn std::future::Future<Output = Result<(), russh::Error>> + Send + '_>>
        {
            self.written.lock().unwrap().extend_from_slice(&data);
            self.notify.notify_waiters();
            Box::pin(async { Ok(()) })
        }
        fn eof(&self) -> Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            self.eofs.fetch_add(1, Ordering::Relaxed);
            self.notify.notify_waiters();
            Box::pin(async {})
        }
        fn close_owned(self: Arc<Self>) -> Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
            self.closes.fetch_add(1, Ordering::Relaxed);
            self.notify.notify_waiters();
            Box::pin(async {})
        }
    }

    #[test]
    fn small_chunks_are_merged_and_large_ones_kept_whole() {
        let mut st = State::default();
        for _ in 0..1000 {
            push(&mut st, Bytes::from_static(b"x"), false);
        }
        // 1000 one-byte packets fit into a handful of chunks.
        assert!(st.queue.len() <= 2, "{} chunks", st.queue.len());
        assert_eq!(st.queued_bytes, 1000);
        push(&mut st, Bytes::from(vec![0u8; 30_000]), false);
        push(&mut st, Bytes::from_static(b"y"), false);
        assert!(matches!(
            st.queue.back(),
            Some(Queued::Data(Chunk::Whole(_)))
        ));
        let before = st.queue.len();
        push(&mut st, Bytes::from_static(b"z"), true);
        assert_eq!(st.queue.len(), before + 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pipe_atomic_credit_threshold_and_drop_stops_task() {
        let (tx, rx) = mpsc::unbounded_channel();
        let w = Arc::new(FakeWrite::default());
        let pipe = Pipe::start_inner(FakeRead(rx), w.clone());

        // Below CREDIT_STEP: no window_consumed sent yet.
        pipe.consumed(100_000);
        tokio::task::yield_now().await;
        assert!(w.windows.lock().unwrap().is_empty());

        // Crossing CREDIT_STEP notifies and returns total owed.
        pipe.consumed(200_000);
        while w.windows.lock().unwrap().is_empty() {
            w.notify.notified().await;
        }
        assert_eq!(*w.windows.lock().unwrap(), vec![300_000]);

        // Dropping Pipe stops the drain task cleanly (closing the channel receiver / marking ended).
        drop(pipe);
        // Once the drain task exits, `tx.send(...)` will observe receiver dropped.
        for _ in 0..50 {
            if tx.is_closed() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(tx.is_closed(), "drain task must exit when Pipe drops");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pipe_consumed_saturates_instead_of_wrapping() {
        let (_tx, rx) = mpsc::unbounded_channel();
        let w = Arc::new(FakeWrite::default());
        let pipe = Pipe::start_inner(FakeRead(rx), w.clone());

        // Set owed near u32::MAX, then consume more: must saturate at u32::MAX rather than wrap.
        pipe.owed.store(u32::MAX - 10, Ordering::Release);
        pipe.consumed(100);
        assert_eq!(pipe.owed.load(Ordering::Acquire), u32::MAX);

        while w.windows.lock().unwrap().is_empty() {
            w.notify.notified().await;
        }
        assert_eq!(*w.windows.lock().unwrap(), vec![u32::MAX]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn channel_io_split_concurrent_read_and_write() {
        let (tx, rx) = mpsc::unbounded_channel();
        let w = Arc::new(FakeWrite::default());
        let pipe = Pipe::start_inner(FakeRead(rx), w.clone());
        let shared = Arc::new(ChannelDrop {
            pipe,
            write: w.clone(),
            _keep: None,
        });
        let io = ChannelIo {
            rd: ChannelRead {
                shared: shared.clone(),
                rest: Bytes::new(),
            },
            wr: ChannelWrite {
                shared,
                closing: ShutdownState::Open,
                out: None,
            },
        };
        let (mut rd, mut wr) = io.split();

        tx.send(ChannelMsg::Data {
            data: Bytes::from_static(b"hello "),
        })
        .unwrap();
        tx.send(ChannelMsg::Data {
            data: Bytes::from_static(b"split"),
        })
        .unwrap();
        tx.send(ChannelMsg::Eof).unwrap();

        let (read_res, write_res) = tokio::join!(
            async {
                let mut out = Vec::new();
                rd.read_to_end(&mut out).await.map(|_| out)
            },
            async {
                wr.write_all(b"outbound").await?;
                wr.shutdown().await
            }
        );

        assert_eq!(read_res.unwrap(), b"hello split");
        write_res.unwrap();
        assert_eq!(&*w.written.lock().unwrap(), b"outbound");
        assert_eq!(w.eofs.load(Ordering::Relaxed), 1);

        // Close happens only after both halves are dropped.
        drop(rd);
        tokio::task::yield_now().await;
        assert_eq!(w.closes.load(Ordering::Relaxed), 0);
        drop(wr);
        while w.closes.load(Ordering::Relaxed) == 0 {
            w.notify.notified().await;
        }
        assert_eq!(w.closes.load(Ordering::Relaxed), 1);
    }

    /// Wait for `End` (the drain task needs a moment to run).
    async fn drain_to_end(pipe: &Pipe) {
        loop {
            if matches!(pipe.next().await, Item::End) {
                return;
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_explicit_close_message_is_recorded_as_the_peer_closing() {
        let (tx, rx) = mpsc::unbounded_channel();
        let pipe = Pipe::start_inner(FakeRead(rx), Arc::new(FakeWrite::default()));
        tx.send(ChannelMsg::Data {
            data: Bytes::from_static(b"bye"),
        })
        .unwrap();
        tx.send(ChannelMsg::Close).unwrap();
        drain_to_end(&pipe).await;
        assert!(pipe.peer_closed(), "the server sent CHANNEL_CLOSE");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_channel_dropped_with_its_transport_is_not_a_peer_close() {
        let (tx, rx) = mpsc::unbounded_channel();
        let pipe = Pipe::start_inner(FakeRead(rx), Arc::new(FakeWrite::default()));
        // The connection task died: russh drops the channel's sender without a `Close`.
        drop(tx);
        drain_to_end(&pipe).await;
        assert!(!pipe.peer_closed(), "no close message arrived");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stopping_the_pipe_ourselves_is_not_a_peer_close() {
        let (_tx, rx) = mpsc::unbounded_channel();
        let pipe = Pipe::start_inner(FakeRead(rx), Arc::new(FakeWrite::default()));
        pipe.stop();
        drain_to_end(&pipe).await;
        assert!(!pipe.peer_closed());
    }

    #[test]
    fn a_hostile_flood_of_tiny_or_empty_items_cannot_grow_the_queue() {
        let mut st = State::default();
        // One million one-byte stderr messages fit the window but must not become a million items.
        for _ in 0..1_000_000 {
            push(&mut st, Bytes::from_static(b"e"), true);
        }
        assert!(st.queue.len() <= 100, "{} queued items", st.queue.len());
        assert_eq!(st.queued_bytes, 1_000_000);
        // Zero-length data costs no window, so it must not be queued at all.
        let before = st.queue.len();
        for _ in 0..1_000_000 {
            push(&mut st, Bytes::new(), false);
            push(&mut st, Bytes::new(), true);
        }
        assert_eq!(st.queue.len(), before);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn repeated_exit_and_eof_messages_are_queued_once() {
        let (tx, rx) = mpsc::unbounded_channel();
        let pipe = Pipe::start_inner(FakeRead(rx), Arc::new(FakeWrite::default()));
        for _ in 0..10_000 {
            tx.send(ChannelMsg::ExitStatus { exit_status: 3 }).unwrap();
            tx.send(ChannelMsg::Eof).unwrap();
        }
        tx.send(ChannelMsg::Close).unwrap();
        let (mut statuses, mut eofs) = (0, 0);
        loop {
            match pipe.next().await {
                Item::ExitStatus(3) => statuses += 1,
                Item::Eof => eofs += 1,
                Item::End => break,
                _ => {}
            }
        }
        assert_eq!((statuses, eofs), (1, 1));
    }

    use std::sync::atomic::AtomicUsize;

    /// Bound for every wait in these tests; a pass never waits on it.
    const LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

    async fn within<F: std::future::Future>(f: F) -> F::Output {
        tokio::time::timeout(LIMIT, f)
            .await
            .expect("timed out waiting for the pipe")
    }

    /// Reads from an unbounded channel and counts how many messages the drain task has taken.
    struct CountingRead {
        rx: mpsc::UnboundedReceiver<ChannelMsg>,
        reads: Arc<AtomicUsize>,
        read_notify: Arc<Notify>,
    }

    impl PipeRead for CountingRead {
        async fn wait_msg(&mut self) -> Option<ChannelMsg> {
            let m = self.rx.recv().await;
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.read_notify.notify_one();
            m
        }
    }

    /// A window sink whose `window_consumed` does not return until the test opens the gate (as
    /// when russh's connection command queue is full).
    struct GatedWindow {
        gate: tokio::sync::Semaphore,
        calls: AtomicU32,
        entered: Notify,
    }

    impl WindowSink for GatedWindow {
        async fn window_consumed(&self, _bytes: u32) {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.entered.notify_one();
            if let Ok(p) = self.gate.acquire().await {
                p.forget();
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_drain_keeps_reading_while_a_window_credit_cannot_be_sent() {
        let (tx, rx) = mpsc::unbounded_channel();
        let reads = Arc::new(AtomicUsize::new(0));
        let read_notify = Arc::new(Notify::new());
        let sink = Arc::new(GatedWindow {
            gate: tokio::sync::Semaphore::new(0),
            calls: AtomicU32::new(0),
            entered: Notify::new(),
        });
        let pipe = Pipe::start_inner(
            CountingRead {
                rx,
                reads: reads.clone(),
                read_notify: read_notify.clone(),
            },
            sink.clone(),
        );
        // The credit send is now stuck inside `window_consumed`.
        pipe.consumed(CREDIT_STEP as usize);
        within(sink.entered.notified()).await;
        assert_eq!(sink.calls.load(Ordering::SeqCst), 1);
        // Data keeps arriving: russh's 100-slot channel queue must keep being emptied, otherwise
        // the connection task blocks on it while we wait on the connection task.
        for _ in 0..5 {
            tx.send(ChannelMsg::Data {
                data: Bytes::from_static(b"x"),
            })
            .unwrap();
        }
        within(async {
            while reads.load(Ordering::SeqCst) < 5 {
                read_notify.notified().await;
            }
        })
        .await;
        sink.gate.add_permits(1);
    }

    /// A window sink that tells the test when it is dropped (the credit task holds the only one).
    struct DropWindow(Arc<Notify>);

    impl WindowSink for DropWindow {
        async fn window_consumed(&self, _bytes: u32) {}
    }

    impl Drop for DropWindow {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }

    struct PanicRead;

    impl PipeRead for PanicRead {
        async fn wait_msg(&mut self) -> Option<ChannelMsg> {
            panic!("the drain task fails (expected by this test)");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_credit_task_exits_when_the_drain_ends() {
        let (tx, rx) = mpsc::unbounded_channel();
        let dropped = Arc::new(Notify::new());
        let _pipe = Pipe::start_inner(FakeRead(rx), Arc::new(DropWindow(dropped.clone())));
        drop(tx);
        within(dropped.notified()).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_credit_task_exits_and_the_pipe_ends_when_the_drain_panics() {
        let dropped = Arc::new(Notify::new());
        let pipe = Pipe::start_inner(PanicRead, Arc::new(DropWindow(dropped.clone())));
        within(dropped.notified()).await;
        assert!(matches!(within(pipe.next()).await, Item::End));
    }

    #[test]
    fn alternating_one_byte_data_and_stderr_cannot_grow_the_queue() {
        let mut st = State::default();
        for i in 0..1_000_000 {
            push(&mut st, Bytes::from_static(b"x"), i % 2 == 1);
        }
        assert!(st.queue.len() <= 5000, "{} queued items", st.queue.len());
        assert_eq!(st.queued_bytes, 1_000_000);
    }

    /// Feeds `msgs` through a pipe and returns what `next` yields, with window reported as consumed.
    async fn run_through_pipe(msgs: Vec<ChannelMsg>) -> (Pipe, Vec<Item>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let pipe = Pipe::start_inner(FakeRead(rx), Arc::new(FakeWrite::default()));
        for m in msgs {
            tx.send(m).unwrap();
        }
        tx.send(ChannelMsg::Close).unwrap();
        let mut items = Vec::new();
        loop {
            match within(pipe.next()).await {
                Item::End => break,
                it => {
                    match &it {
                        Item::Data(b) | Item::Ext(b) => pipe.consumed(b.len()),
                        _ => {}
                    }
                    items.push(it);
                }
            }
        }
        (pipe, items)
    }

    fn data(b: &'static [u8]) -> ChannelMsg {
        ChannelMsg::Data {
            data: Bytes::from_static(b),
        }
    }

    fn ext(b: &'static [u8]) -> ChannelMsg {
        ChannelMsg::ExtendedData {
            data: Bytes::from_static(b),
            ext: 1,
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn order_of_data_and_stderr_is_kept_when_the_queue_is_long() {
        let mut msgs = Vec::new();
        // Long queue of large items, so the small ones after it take the overflow path.
        for _ in 0..3000 {
            msgs.push(ChannelMsg::Data {
                data: Bytes::from(vec![b'L'; 5000]),
            });
        }
        msgs.extend([data(b"a"), ext(b"b"), data(b"c"), data(b"d"), ext(b"e")]);
        let (pipe, items) = run_through_pipe(msgs).await;
        // Item boundaries may differ; the order and kind of every byte must not (large filler dropped).
        let flat: Vec<(bool, u8)> = items
            .iter()
            .flat_map(|i| match i {
                Item::Data(b) => b.iter().map(|x| (false, *x)).collect::<Vec<_>>(),
                Item::Ext(b) => b.iter().map(|x| (true, *x)).collect(),
                _ => Vec::new(),
            })
            .filter(|(_, x)| *x != b'L')
            .collect();
        assert_eq!(
            flat,
            vec![
                (false, b'a'),
                (true, b'b'),
                (false, b'c'),
                (false, b'd'),
                (true, b'e')
            ],
            "order of stream bytes"
        );
        assert_eq!(pipe.shared.lock().queued_bytes, 0);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn queued_bytes_and_owed_credit_balance_after_merging() {
        let mut msgs = Vec::new();
        for i in 0..200_000 {
            msgs.push(if i % 2 == 0 { data(b"x") } else { ext(b"y") });
        }
        let (pipe, items) = run_through_pipe(msgs).await;
        let (mut d, mut e) = (0, 0);
        for it in &items {
            match it {
                Item::Data(b) => d += b.len(),
                Item::Ext(b) => e += b.len(),
                _ => {}
            }
        }
        assert_eq!((d, e), (100_000, 100_000));
        assert_eq!(pipe.shared.lock().queued_bytes, 0);
        // Below CREDIT_STEP nothing was sent yet, so every consumed byte is still owed.
        assert_eq!(pipe.owed.load(Ordering::Acquire), 200_000);
    }

    #[test]
    fn small_stderr_chunks_are_appended_in_place() {
        let mut st = State::default();
        push(&mut st, Bytes::from_static(b"a"), true);
        push(&mut st, Bytes::from_static(b"b"), true);
        let ptr = match st.queue.back() {
            Some(Queued::Ext(Chunk::Acc(acc))) => acc.as_ptr(),
            _ => panic!("stderr should accumulate in a growable chunk"),
        };
        for _ in 0..1000 {
            push(&mut st, Bytes::from_static(b"c"), true);
        }
        match st.queue.back() {
            Some(Queued::Ext(Chunk::Acc(acc))) => {
                assert_eq!(
                    acc.as_ptr(),
                    ptr,
                    "the buffer was copied instead of appended to"
                );
                assert_eq!(acc.len(), 1002);
            }
            _ => panic!("stderr should stay in one chunk"),
        }
        assert_eq!(st.queue.len(), 1);
    }
}
