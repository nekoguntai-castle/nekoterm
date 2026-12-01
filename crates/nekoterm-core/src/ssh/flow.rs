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
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{Notify, mpsc};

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

enum Queued {
    Data(Chunk),
    Ext(Bytes),
    ExitStatus(u32),
    ExitSignal(String),
    Eof,
}

#[derive(Default)]
struct State {
    queue: VecDeque<Queued>,
    queued_bytes: usize,
    ended: bool,
    eof: bool,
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
    credit: mpsc::UnboundedSender<u32>,
    stop: Arc<Notify>,
}

impl Pipe {
    /// Start draining `read`. `write` is used only to return window.
    pub(crate) fn start(mut read: ChannelReadHalf, write: Arc<ChannelWriteHalf<Msg>>) -> Pipe {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            notify: Notify::new(),
        });
        let (credit, mut credit_rx) = mpsc::unbounded_channel::<u32>();
        let stop = Arc::new(Notify::new());
        let (sh, stop_task) = (shared.clone(), stop.clone());
        tokio::spawn(async move {
            let mut owed: u32 = 0;
            loop {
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
                    n = credit_rx.recv() => match n {
                        Some(n) => {
                            owed = owed.saturating_add(n);
                            if owed >= CREDIT_STEP {
                                let _ = write.window_consumed(owed).await;
                                owed = 0;
                            }
                        }
                        // The consumer side is gone.
                        None => return,
                    },
                    m = read.wait() => {
                        let mut st = sh.lock();
                        match m {
                            Some(ChannelMsg::Data { data }) => push(&mut st, data, false),
                            Some(ChannelMsg::ExtendedData { data, .. }) => push(&mut st, data, true),
                            Some(ChannelMsg::ExitStatus { exit_status }) => st.queue.push_back(Queued::ExitStatus(exit_status)),
                            Some(ChannelMsg::ExitSignal { signal_name, .. }) => st.queue.push_back(Queued::ExitSignal(sig_name(&signal_name))),
                            Some(ChannelMsg::Eof) => {
                                st.eof = true;
                                st.queue.push_back(Queued::Eof);
                            }
                            Some(ChannelMsg::Close) | None => {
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
        });
        Pipe {
            shared,
            credit,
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
                if let Some(q) = st.queue.pop_front() {
                    return match q {
                        Queued::Data(c) => {
                            let b = c.into_bytes();
                            st.queued_bytes -= b.len();
                            Item::Data(b)
                        }
                        Queued::Ext(b) => {
                            st.queued_bytes -= b.len();
                            Item::Ext(b)
                        }
                        Queued::ExitStatus(s) => Item::ExitStatus(s),
                        Queued::ExitSignal(s) => Item::ExitSignal(s),
                        Queued::Eof => Item::Eof,
                    };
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
        let _ = self.credit.send(u32::try_from(n).unwrap_or(u32::MAX));
    }

    /// Stop now (we closed the channel ourselves): queued data is dropped, `next` returns `End`.
    pub(crate) fn stop(&self) {
        self.stop.notify_one();
    }
}

fn sig_name(s: &russh::Sig) -> String {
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

fn push(st: &mut State, data: Bytes, ext: bool) {
    st.queued_bytes += data.len();
    if ext {
        st.queue.push_back(Queued::Ext(data));
        return;
    }
    if data.len() < MERGE_LIMIT / 4
        && let Some(Queued::Data(chunk)) = st.queue.back_mut()
    {
        match chunk {
            Chunk::Acc(acc) if acc.len() + data.len() <= MERGE_LIMIT => {
                acc.extend_from_slice(&data);
                return;
            }
            Chunk::Whole(b) if b.len() + data.len() <= MERGE_LIMIT => {
                let mut acc = BytesMut::with_capacity(b.len() + data.len());
                acc.extend_from_slice(b);
                acc.extend_from_slice(&data);
                *chunk = Chunk::Acc(acc);
                return;
            }
            _ => {}
        }
    }
    st.queue.push_back(Queued::Data(Chunk::Whole(data)));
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

/// A channel as a byte stream (direct-tcpip, subsystem, jump tunnel). Reading returns window to
/// the server; a reader that stops stops only this channel. Shutdown sends EOF, dropping closes.
pub struct ChannelIo {
    pipe: Pipe,
    write: Arc<ChannelWriteHalf<Msg>>,
    /// Data taken from the queue that did not fit the caller's buffer yet.
    rest: Bytes,
    /// Explicit shutdown lifecycle so `poll_shutdown` never re-polls a completed future.
    closing: ShutdownState,
    /// Keeps the connection alive while the stream exists.
    _keep: Option<Arc<dyn std::any::Any + Send + Sync>>,
    out: Option<PendingWrite>,
}

impl ChannelIo {
    pub(crate) fn new(
        read: ChannelReadHalf,
        write: ChannelWriteHalf<Msg>,
        keep: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> ChannelIo {
        let write = Arc::new(write);
        ChannelIo {
            pipe: Pipe::start(read, write.clone()),
            write,
            rest: Bytes::new(),
            closing: ShutdownState::Open,
            _keep: keep,
            out: None,
        }
    }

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

impl AsyncRead for ChannelIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = &mut *self;
        if this.rest.is_empty() {
            let mut st = this.pipe.shared.lock();
            loop {
                match st.queue.pop_front() {
                    Some(Queued::Data(c)) => {
                        let b = c.into_bytes();
                        st.queued_bytes -= b.len();
                        this.rest = b;
                        break;
                    }
                    Some(Queued::Ext(b)) => {
                        // Stderr of a stream channel is not part of the stream; still return its window.
                        st.queued_bytes -= b.len();
                        this.pipe.consumed(b.len());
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
        this.pipe.consumed(n);
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for ChannelIo {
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
            let w = this.write.clone();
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
                    let w = this.write.clone();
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

impl Drop for ChannelIo {
    fn drop(&mut self) {
        // Close the channel (best effort, from a task: Drop cannot await).
        let w = self.write.clone();
        self.pipe.stop();
        if let Ok(h) = tokio::runtime::Handle::try_current() {
            h.spawn(async move {
                let _ = w.close().await;
            });
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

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
}
