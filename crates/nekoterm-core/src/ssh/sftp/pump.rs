//! The pipelined copy loop: a reader and a writer joined by a bounded channel. See the memory
//! notes in `transfer.rs`.

use super::client::SftpFile;
use super::error::SftpError;
use super::progress::RateLimiter;
use super::transfer::{Info, Run, Signal, TransferOptions, or_stop, remote_reader_info};
use crate::ssh::Untrusted;
use bytes::{Bytes, BytesMut};
use futures_util::future::BoxFuture;
use futures_util::stream::{FuturesUnordered, StreamExt};
use std::collections::BTreeMap;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{Notify, mpsc};

/// Explicit wire-enqueue barrier shared between `FXP_READ` futures and the trailing `FXP_FSTAT`:
/// `end_fstat` awaits `wait_clear()` so `FXP_FSTAT` #2 can never enter the session writer channel
/// ahead of any previously queued `FXP_READ`, even under `FuturesUnordered` yielding, channel
/// backpressure, or tight `max_inflight` limits.
pub(crate) struct SendBarrier {
    unsent: AtomicUsize,
    notify: Notify,
}

impl SendBarrier {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            unsent: AtomicUsize::new(0),
            notify: Notify::new(),
        })
    }

    /// Register one request that has not yet been enqueued into the session writer channel.
    pub(crate) fn track(self: &Arc<Self>) -> SendPermit {
        self.unsent.fetch_add(1, Ordering::Relaxed);
        SendPermit {
            barrier: Some(self.clone()),
        }
    }

    pub(crate) fn is_clear(&self) -> bool {
        self.unsent.load(Ordering::Acquire) == 0
    }

    pub(crate) async fn wait_clear(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_clear() {
                return;
            }
            notified.await;
        }
    }
}

/// RAII guard for one unsent read request. Calling [`mark_sent`](Self::mark_sent) (or dropping the
/// guard on error/cancel) decrements `unsent` once and wakes waiters when it reaches zero.
pub(crate) struct SendPermit {
    barrier: Option<Arc<SendBarrier>>,
}

impl SendPermit {
    pub(crate) fn mark_sent(&mut self) {
        if let Some(b) = self.barrier.take()
            && b.unsent.fetch_sub(1, Ordering::AcqRel) == 1
        {
            b.notify.notify_waiters();
        }
    }
}

impl Drop for SendPermit {
    fn drop(&mut self) {
        self.mark_sent();
    }
}

pub(crate) enum Reader {
    Local(tokio::fs::File),
    Remote(SftpFile),
}

pub(crate) enum Writer {
    Local {
        file: tokio::fs::File,
        shown: PathBuf,
    },
    Remote(SftpFile),
}

pub(crate) enum PumpEnd {
    Done,
    Stopped(Signal),
}

/// Result or still-in-flight future for chunk 0 prefetched on the wire alongside open-time `fstat`.
pub(crate) enum PrefetchState<'a> {
    Ready(Result<Bytes, SftpError>),
    Inflight(BoxFuture<'a, Result<Bytes, SftpError>>),
}

/// Chunk 0 prefetched on the wire alongside the open-time `fstat`.
pub(crate) struct Prefetch<'a> {
    pub want: u32,
    pub state: PrefetchState<'a>,
    /// Shared send barrier tracking whether the prefetched `READ(0)` has entered the writer channel.
    pub barrier: Arc<SendBarrier>,
}

pub(crate) struct PumpConfig<'a> {
    pub start: u64,
    pub size: Option<u64>,
    pub prefetched: Option<Prefetch<'a>>,
    /// Pipeline a trailing `fstat` on a remote reader once the final read is queued (or EOF is
    /// reached when the size is unknown).
    pub pipeline_end_fstat: bool,
    /// Optional atomic updated on every contiguous acknowledged write so periodic checkpoints
    /// observe real progress before the pump returns.
    pub live_acked: Option<Arc<std::sync::atomic::AtomicU64>>,
}

pub(crate) struct PumpOut {
    /// Length of the contiguous prefix of the destination known to be written (acknowledged).
    /// Resuming from `written` is always safe.
    pub written: u64,
    /// Trailing `fstat` result when `pipeline_end_fstat` was set and the remote reader issued it.
    pub at_end: Option<Result<Option<Info>, SftpError>>,
}

/// Effective chunk size for `pump`, clamped by options and both endpoints' SFTP limits.
pub(crate) fn chunk_size(o: &TransferOptions, reader: &Reader, dst_write_len: Option<u32>) -> u32 {
    let mut chunk = o.chunk_size.clamp(1024, 1 << 20);
    if let Reader::Remote(f) = reader {
        chunk = chunk.min(f_limits(f).0);
    }
    if let Some(wl) = dst_write_len {
        chunk = chunk.min(wl);
    }
    chunk
}

/// Copy from `reader` to `writer` starting at `cfg.start`. On return (whatever the outcome)
/// `PumpOut::written` is the length of the contiguous prefix of the destination known to be
/// written (acknowledged). Resuming from it is always safe.
pub(crate) async fn pump<'a>(
    run: &Run,
    reader: &'a Reader,
    writer: &Writer,
    cfg: PumpConfig<'a>,
) -> (Result<PumpEnd, SftpError>, PumpOut) {
    let o = &*run.opts;
    let dst_write_len = match writer {
        Writer::Remote(f) => Some(f_limits(f).1),
        Writer::Local { .. } => None,
    };
    let chunk = chunk_size(o, reader, dst_write_len);
    // Requests in flight: the bytes target divided by the request size, within the count cap.
    let by_bytes = (o.pipeline_bytes / u64::from(chunk)).max(1);
    let depth = usize::try_from(by_bytes)
        .unwrap_or(usize::MAX)
        .min(o.pipeline_depth)
        .clamp(1, 1024);
    let (tx, rx) = mpsc::channel::<(u64, Bytes)>((depth / 2).max(1));
    let start = cfg.start;
    let live_acked = cfg.live_acked.clone();
    let mut written = start;
    let mut at_end = None;
    let read_fut = read_loop(run, reader, cfg, chunk, depth, tx, &mut at_end);
    let write_fut = write_loop(run, writer, start, depth, rx, &mut written, live_acked);
    let (r, w) = tokio::join!(read_fut, write_fut);
    // The writer's error (a refusal, a full disk) is the root cause; the reader may merely
    // have found its channel closed.
    let end = match (r, w) {
        (_, Err(e)) => Err(e),
        (Err(e), _) => Err(e),
        (Ok(PumpEnd::Stopped(s)), _) | (_, Ok(PumpEnd::Stopped(s))) => Ok(PumpEnd::Stopped(s)),
        (Ok(PumpEnd::Done), Ok(PumpEnd::Done)) => Ok(PumpEnd::Done),
    };
    (end, PumpOut { written, at_end })
}

fn f_limits(f: &SftpFile) -> (u32, u32) {
    let l = f.limits();
    (l.read_len, l.write_len)
}

type ReadFut<'a> = BoxFuture<'a, (u64, Result<Bytes, SftpError>)>;
type EndFstatFut<'a> = BoxFuture<'a, Result<Option<Info>, SftpError>>;

async fn poll_opt_fstat(opt: &mut Option<EndFstatFut<'_>>) -> Result<Option<Info>, SftpError> {
    match opt.as_mut() {
        Some(f) => f.await,
        None => std::future::pending().await,
    }
}

/// A chunk slot may take this many replies before the size of the replies is looked at.
const REPLY_GRACE: u32 = 64;
/// After that the replies of a slot must average at least this many bytes. The test is progress
/// per reply, not a count: a server that announces 1 MiB reads and answers 1 KiB (a thousand
/// replies a slot) is slow, a server that answers a byte at a time is attacking our request and
/// buffer budget.
const MIN_AVG_REPLY: usize = 512;

/// A chunk being assembled: it is requested once and, if the server answers short, the rest of
/// *this slot* is requested again, so the number of slots (and of buffered bytes) never grows.
struct Slot {
    want: u32,
    buf: Vec<u8>,
    replies: u32,
}

async fn read_loop<'a>(
    run: &Run,
    reader: &'a Reader,
    cfg: PumpConfig<'a>,
    chunk: u32,
    depth: usize,
    tx: mpsc::Sender<(u64, Bytes)>,
    at_end: &mut Option<Result<Option<Info>, SftpError>>,
) -> Result<PumpEnd, SftpError> {
    let PumpConfig {
        start,
        size,
        prefetched,
        pipeline_end_fstat,
        live_acked: _,
    } = cfg;
    let ctl = &run.ctl;
    let limit = size.unwrap_or_else(|| start.saturating_add(run.opts.max_unknown_size));
    match reader {
        Reader::Local(file) => {
            // `tokio::fs::File` needs `&mut`; this loop is the only user.
            let mut file = file
                .try_clone()
                .await
                .map_err(|e| SftpError::local("read", Path::new("<source>"), &e))?;
            file.seek(SeekFrom::Start(start))
                .await
                .map_err(|e| SftpError::local("seek", Path::new("<source>"), &e))?;
            let mut off = start;
            while off < limit {
                let want = (limit - off).min(u64::from(chunk)) as usize;
                let mut buf = BytesMut::with_capacity(want);
                while buf.len() < want {
                    let rem = (want - buf.len()) as u64;
                    let n = match or_stop(ctl, (&mut file).take(rem).read_buf(&mut buf)).await {
                        Ok(r) => {
                            r.map_err(|e| SftpError::local("read", Path::new("<source>"), &e))?
                        }
                        Err(s) => return Ok(PumpEnd::Stopped(s)),
                    };
                    if n == 0 {
                        break;
                    }
                }
                let got = buf.len();
                if got == 0 {
                    break;
                }
                let n = got as u64;
                match or_stop(ctl, tx.send((off, buf.freeze()))).await {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => return Ok(PumpEnd::Done), // the writer ended; it reports why
                    Err(s) => return Ok(PumpEnd::Stopped(s)),
                }
                off += n;
                if got < want {
                    break;
                }
            }
            if let Some(total) = size
                && off < total
            {
                return Err(SftpError::SizeMismatch {
                    path: Untrusted::line("source", 10),
                    expected: total,
                    actual: off,
                });
            }
            Ok(PumpEnd::Done)
        }
        Reader::Remote(file) => {
            let mut next_issue = start;
            let mut next_emit = start;
            let mut tx = Some(tx);
            let mut inflight: FuturesUnordered<ReadFut<'a>> = FuturesUnordered::new();
            let mut slots: BTreeMap<u64, Slot> = BTreeMap::new();
            let mut done: BTreeMap<u64, Bytes> = BTreeMap::new();
            let mut eof_at: Option<u64> = None;
            let mut saw_short_read = false;
            let mut end_fstat: Option<EndFstatFut<'a>> = None;
            let mut end_fstat_done: Option<Result<Option<Info>, SftpError>> = None;
            let send_barrier = match (&prefetched, start) {
                (Some(p), 0) => p.barrier.clone(),
                _ => SendBarrier::new(),
            };
            fn issue_read<'f>(
                inflight: &mut FuturesUnordered<ReadFut<'f>>,
                barrier: &Arc<SendBarrier>,
                file: &'f SftpFile,
                slot_off: u64,
                at: u64,
                len: u32,
            ) {
                let mut permit = barrier.track();
                inflight.push(Box::pin(async move {
                    let res = file
                        .read_at_notifying(at, len, move || {
                            permit.mark_sent();
                        })
                        .await;
                    (slot_off, res)
                }));
            }

            // Seed slot 0 from the chunk prefetched on the wire alongside the open-time `fstat`.
            if start == 0
                && let Some(Prefetch { want, state, .. }) = prefetched
            {
                let want = u64::from(want).min(limit) as u32;
                if want > 0 {
                    next_issue = u64::from(want);
                    match state {
                        PrefetchState::Ready(res) => {
                            let b = res?;
                            if b.len() > want as usize {
                                return Err(SftpError::Protocol(
                                    "read: the server sent more than was asked".into(),
                                ));
                            }
                            if b.is_empty() {
                                eof_at = Some(0);
                            } else {
                                slots.insert(
                                    0,
                                    Slot {
                                        want,
                                        buf: Vec::new(),
                                        replies: 0,
                                    },
                                );
                                match push_slot_reply(&mut slots, 0, b)? {
                                    SlotAction::Done(chunk_bytes) => {
                                        done.insert(0, chunk_bytes);
                                    }
                                    SlotAction::More { at, rest } => {
                                        saw_short_read = true;
                                        issue_read(&mut inflight, &send_barrier, file, 0, at, rest);
                                    }
                                }
                            }
                        }
                        PrefetchState::Inflight(fut) => {
                            slots.insert(
                                0,
                                Slot {
                                    want,
                                    buf: Vec::new(),
                                    replies: 0,
                                },
                            );
                            inflight.push(Box::pin(async move {
                                let res = fut.await.and_then(|b| {
                                    if b.len() > want as usize {
                                        Err(SftpError::Protocol(
                                            "read: the server sent more than was asked".into(),
                                        ))
                                    } else {
                                        Ok(b)
                                    }
                                });
                                (0, res)
                            }));
                        }
                    }
                }
            }

            loop {
                loop {
                    // Emit what is complete and in order.
                    while let Some(b) = done.remove(&next_emit) {
                        let n = b.len() as u64;
                        let Some(sender) = tx.as_ref() else {
                            return Err(SftpError::Protocol(
                                "internal: data emitted after writer channel closed".into(),
                            ));
                        };
                        match or_stop(ctl, sender.send((next_emit, b))).await {
                            Ok(Ok(())) => {}
                            Ok(Err(_)) => return Ok(PumpEnd::Done),
                            Err(s) => return Ok(PumpEnd::Stopped(s)),
                        }
                        next_emit += n;
                    }
                    // Emitting freed room: refill (slots = requests outstanding + chunks buffered).
                    let mut issued = false;
                    while slots.len() + done.len() < depth && eof_at.is_none() && next_issue < limit
                    {
                        let len = (limit - next_issue).min(u64::from(chunk)) as u32;
                        slots.insert(
                            next_issue,
                            Slot {
                                want: len,
                                buf: Vec::new(),
                                replies: 0,
                            },
                        );
                        issue_read(
                            &mut inflight,
                            &send_barrier,
                            file,
                            next_issue,
                            next_issue,
                            len,
                        );
                        next_issue += u64::from(len);
                        issued = true;
                    }
                    if !issued {
                        break;
                    }
                }

                // Drop `tx` once every emittable byte has been handed to `write_loop`, so its
                // final flush overlaps with the trailing `fstat` round-trip.
                let no_more_data = done.is_empty()
                    && ((next_issue >= limit && slots.is_empty())
                        || eof_at.is_some_and(|eof| {
                            next_emit >= eof && slots.keys().next().is_none_or(|&off| off >= eof)
                        }));
                if no_more_data {
                    tx = None;
                }

                // Pipeline the trailing `fstat` behind the final `FXP_READ` (or once EOF is
                // reached for an unknown size, or after short-read follow-ups drain). Waiting on
                // `send_barrier` guarantees `FXP_FSTAT` #2 only enters the session writer channel
                // after every queued `FXP_READ` has done so.
                let should_issue_fstat = pipeline_end_fstat
                    && end_fstat.is_none()
                    && end_fstat_done.is_none()
                    && match size {
                        Some(_) => {
                            (!saw_short_read && next_issue >= limit)
                                || (inflight.is_empty()
                                    && slots.is_empty()
                                    && (next_issue >= limit || eof_at.is_some()))
                        }
                        None => eof_at
                            .is_some_and(|eof| slots.keys().next().is_none_or(|&off| off >= eof)),
                    };
                if should_issue_fstat {
                    let barrier = send_barrier.clone();
                    end_fstat = Some(Box::pin(async move {
                        barrier.wait_clear().await;
                        remote_reader_info(file).await
                    }));
                }

                if inflight.is_empty() && end_fstat.is_none() {
                    break;
                }

                tokio::select! {
                    biased;
                    s = ctl.wait_stop() => return Ok(PumpEnd::Stopped(s)),
                    Some((slot_off, res)) = inflight.next(), if !inflight.is_empty() => {
                        let b = res?;
                        if b.is_empty() {
                            let Some(slot) = slots.get_mut(&slot_off) else {
                                return Err(SftpError::Protocol(
                                    "internal: reply for an unknown slot".into(),
                                ));
                            };
                            // The end of the file, inside or at the start of this slot.
                            let at = slot_off + slot.buf.len() as u64;
                            eof_at = Some(eof_at.map_or(at, |e| e.min(at)));
                            if let Some(eof) = eof_at {
                                done.retain(|&off, _| off < eof);
                            }
                            if let Some(s) = slots.remove(&slot_off)
                                && !s.buf.is_empty()
                                && eof_at.is_none_or(|eof| slot_off < eof)
                            {
                                done.insert(slot_off, Bytes::from(s.buf));
                            }
                            continue;
                        }
                        if eof_at.is_some_and(|eof| slot_off >= eof) {
                            slots.remove(&slot_off);
                            continue;
                        }
                        match push_slot_reply(&mut slots, slot_off, b)? {
                            SlotAction::Done(chunk_bytes) => {
                                done.insert(slot_off, chunk_bytes);
                            }
                            SlotAction::More { at, rest } => {
                                saw_short_read = true;
                                // Drop any speculative end-time `fstat` immediately so we neither
                                // trust a stale answer nor wait on a parked one; a fresh `fstat`
                                // runs once all reads finish.
                                end_fstat = None;
                                end_fstat_done = None;
                                issue_read(&mut inflight, &send_barrier, file, slot_off, at, rest);
                            }
                        }
                    }
                    res = poll_opt_fstat(&mut end_fstat), if end_fstat.is_some() => {
                        end_fstat = None;
                        end_fstat_done = Some(res);
                    }
                }
            }
            *at_end = end_fstat_done;
            match size {
                Some(total) if next_emit < total => Err(SftpError::SizeMismatch {
                    path: file.path().display(),
                    expected: total,
                    actual: next_emit,
                }),
                None if next_emit >= limit => Err(SftpError::Limit(
                    "file without a size is larger than the configured maximum",
                )),
                _ => Ok(PumpEnd::Done),
            }
        }
    }
}

type WriteFut<'a> = BoxFuture<'a, Result<(u64, u64), SftpError>>;

async fn write_loop(
    run: &Run,
    writer: &Writer,
    start: u64,
    depth: usize,
    mut rx: mpsc::Receiver<(u64, Bytes)>,
    written: &mut u64,
    live_acked: Option<Arc<std::sync::atomic::AtomicU64>>,
) -> Result<PumpEnd, SftpError> {
    let ctl = &run.ctl;
    let mut limiter = run
        .opts
        .rate_limit
        .map(|r| RateLimiter::new(r, Instant::now()));
    let mut expect = start;
    *written = start;
    match writer {
        Writer::Local { file, shown } => {
            let mut file = file
                .try_clone()
                .await
                .map_err(|e| SftpError::local("write", shown, &e))?;
            loop {
                let item = match or_stop(ctl, rx.recv()).await {
                    Ok(i) => i,
                    Err(s) => {
                        let _ = file.flush().await;
                        return Ok(PumpEnd::Stopped(s));
                    }
                };
                let Some((off, data)) = item else { break };
                if off != expect {
                    return Err(SftpError::Protocol("internal: chunks out of order".into()));
                }
                if let Some(l) = limiter.as_mut() {
                    let d = l.delay_for(data.len() as u64, Instant::now());
                    if !d.is_zero()
                        && let Err(s) = or_stop(ctl, tokio::time::sleep(d)).await
                    {
                        let _ = file.flush().await;
                        return Ok(PumpEnd::Stopped(s));
                    }
                }
                // A write that fails half way may leave part of the chunk behind.
                file.write_all(&data)
                    .await
                    .map_err(|e| SftpError::local("write", shown, &e))?;
                expect += data.len() as u64;
                *written = expect;
                if let Some(a) = &live_acked {
                    a.store(expect, Ordering::Relaxed);
                }
                run.tracker.add_bytes(data.len() as u64);
                if run.over_cap() {
                    return Err(SftpError::Limit(
                        "the transfer moved more than the configured total limit",
                    ));
                }
            }
            file.flush()
                .await
                .map_err(|e| SftpError::local("write", shown, &e))?;
            Ok(PumpEnd::Done)
        }
        Writer::Remote(file) => {
            let mut inflight: FuturesUnordered<WriteFut<'_>> = FuturesUnordered::new();
            let mut stop: Option<Signal> = None;
            let mut failure: Option<SftpError> = None;
            // Acknowledged ranges: `acked` is the contiguous prefix, `ahead` what was
            // acknowledged beyond a gap (writes may complete out of order).
            let mut acked = start;
            let mut ahead: std::collections::BTreeMap<u64, u64> = std::collections::BTreeMap::new();
            let mut account =
                |r: Result<(u64, u64), SftpError>, failure: &mut Option<SftpError>| match r {
                    Ok((off, n)) => {
                        if off == acked {
                            acked += n;
                            while let Some(l) = ahead.remove(&acked) {
                                acked += l;
                            }
                            if let Some(a) = &live_acked {
                                a.store(acked, Ordering::Relaxed);
                            }
                        } else {
                            ahead.insert(off, n);
                        }
                        run.tracker.add_bytes(n);
                        if run.over_cap() && failure.is_none() {
                            *failure = Some(SftpError::Limit(
                                "the transfer moved more than the configured total limit",
                            ));
                        }
                    }
                    Err(e) => {
                        if failure.is_none() {
                            *failure = Some(e);
                        }
                    }
                };
            loop {
                if failure.is_some() {
                    break;
                }
                // Make room first: the writer never holds more than `depth` writes.
                while inflight.len() >= depth {
                    match or_stop(ctl, inflight.next()).await {
                        Ok(Some(r)) => account(r, &mut failure),
                        Ok(None) => break,
                        Err(s) => {
                            stop = Some(s);
                            break;
                        }
                    }
                }
                if stop.is_some() || failure.is_some() {
                    break;
                }
                let item = tokio::select! {
                    biased;
                    s = ctl.wait_stop() => { stop = Some(s); None }
                    Some(r) = inflight.next(), if !inflight.is_empty() => { account(r, &mut failure); continue }
                    i = rx.recv() => match i { Some(i) => Some(i), None => break },
                };
                let Some((off, data)) = item else { break };
                if off != expect {
                    return Err(SftpError::Protocol("internal: chunks out of order".into()));
                }
                if let Some(l) = limiter.as_mut() {
                    let d = l.delay_for(data.len() as u64, Instant::now());
                    if !d.is_zero()
                        && let Err(s) = or_stop(ctl, tokio::time::sleep(d)).await
                    {
                        stop = Some(s);
                        break;
                    }
                }
                expect += data.len() as u64;
                let n = data.len() as u64;
                inflight.push(Box::pin(async move {
                    file.write_at(off, &data).await?;
                    Ok((off, n))
                }));
            }
            // Drain what was sent: on pause so the partial file is a clean prefix; on success
            // because it is the work; on cancel or failure to avoid leaving requests behind.
            if stop != Some(Signal::Cancel) {
                while let Some(r) = inflight.next().await {
                    account(r, &mut failure);
                }
            }
            *written = acked;
            if let Some(e) = failure {
                return Err(e);
            }
            Ok(match stop {
                Some(s) => PumpEnd::Stopped(s),
                None => PumpEnd::Done,
            })
        }
    }
}

enum SlotAction {
    Done(Bytes),
    More { at: u64, rest: u32 },
}

fn push_slot_reply(
    slots: &mut BTreeMap<u64, Slot>,
    slot_off: u64,
    b: Bytes,
) -> Result<SlotAction, SftpError> {
    let Some(slot) = slots.get_mut(&slot_off) else {
        return Err(SftpError::Protocol(
            "internal: reply for an unknown slot".into(),
        ));
    };
    if slot.buf.is_empty() && b.len() >= slot.want as usize {
        slots.remove(&slot_off);
        return Ok(SlotAction::Done(b));
    }
    if slot.buf.is_empty() {
        slot.buf.reserve(slot.want as usize);
    }
    slot.buf.extend_from_slice(&b);
    slot.replies += 1;
    if (slot.buf.len() as u32) < slot.want {
        // A short reply that is not the end: ask for the rest of this slot, and only it.
        if slot.replies >= REPLY_GRACE && slot.buf.len() / (slot.replies as usize) < MIN_AVG_REPLY {
            return Err(SftpError::Protocol(
                "the server answers reads with far less data than asked for".into(),
            ));
        }
        let at = slot_off + slot.buf.len() as u64;
        let rest = slot.want - slot.buf.len() as u32;
        Ok(SlotAction::More { at, rest })
    } else {
        let s = slots
            .remove(&slot_off)
            .ok_or_else(|| SftpError::Protocol("internal: reply for an unknown slot".into()))?;
        Ok(SlotAction::Done(Bytes::from(s.buf)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_single_reply_is_zero_copy_fast_path() {
        let mut slots = BTreeMap::new();
        slots.insert(
            64,
            Slot {
                want: 32,
                buf: Vec::new(),
                replies: 0,
            },
        );
        let reply = Bytes::from(vec![0x5a; 32]);
        let ptr = reply.as_ptr();
        let res = push_slot_reply(&mut slots, 64, reply).unwrap();
        assert!(slots.is_empty());
        match res {
            SlotAction::Done(out) => {
                assert_eq!(out.as_ptr(), ptr, "full reply must pass through zero-copy");
                assert_eq!(out.len(), 32);
            }
            SlotAction::More { .. } => panic!("expected Done"),
        }
    }

    #[test]
    fn short_replies_reserve_and_accumulate() {
        let mut slots = BTreeMap::new();
        slots.insert(
            0,
            Slot {
                want: 2048,
                buf: Vec::new(),
                replies: 0,
            },
        );
        match push_slot_reply(&mut slots, 0, Bytes::from(vec![1u8; 1024])).unwrap() {
            SlotAction::More { at, rest } => {
                assert_eq!(at, 1024);
                assert_eq!(rest, 1024);
            }
            SlotAction::Done(_) => panic!("expected More"),
        }
        assert!(slots.get(&0).unwrap().buf.capacity() >= 2048);
        match push_slot_reply(&mut slots, 0, Bytes::from(vec![2u8; 1024])).unwrap() {
            SlotAction::Done(out) => {
                assert_eq!(out.len(), 2048);
                assert!(out[..1024].iter().all(|&b| b == 1));
                assert!(out[1024..].iter().all(|&b| b == 2));
            }
            SlotAction::More { .. } => panic!("expected Done"),
        }
        assert!(slots.is_empty());
    }
}
