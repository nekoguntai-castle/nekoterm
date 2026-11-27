//! The pipelined copy loop: a reader and a writer joined by a bounded channel. See the memory
//! notes in `transfer.rs`.

use super::client::SftpFile;
use super::error::SftpError;
use super::progress::RateLimiter;
use super::transfer::{Run, Signal, or_stop};
use crate::ssh::Untrusted;
use bytes::Bytes;
use futures_util::future::BoxFuture;
use futures_util::stream::{FuturesUnordered, StreamExt};
use std::collections::BTreeMap;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::mpsc;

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

/// Copy from `reader` to `writer` starting at `start`. On return (whatever the outcome)
/// `written` is the length of the contiguous prefix of the destination known to be written
/// (acknowledged). Resuming from `written` is always safe.
pub(crate) async fn pump(
    run: &Run,
    reader: &Reader,
    writer: &Writer,
    start: u64,
    size: Option<u64>,
    written: &mut u64,
) -> Result<PumpEnd, SftpError> {
    let o = &*run.opts;
    let mut chunk = o.chunk_size.clamp(1024, 1 << 20);
    if let Reader::Remote(f) = reader {
        chunk = chunk.min(f_limits(f).0);
    }
    if let Writer::Remote(f) = writer {
        chunk = chunk.min(f_limits(f).1);
    }
    // Requests in flight: the bytes target divided by the request size, within the count cap.
    let by_bytes = (o.pipeline_bytes / u64::from(chunk)).max(1);
    let depth = usize::try_from(by_bytes)
        .unwrap_or(usize::MAX)
        .min(o.pipeline_depth)
        .clamp(1, 1024);
    let (tx, rx) = mpsc::channel::<(u64, Bytes)>((depth / 2).max(1));
    let read_fut = read_loop(run, reader, start, size, chunk, depth, tx);
    let write_fut = write_loop(run, writer, start, depth, rx, written);
    let (r, w) = tokio::join!(read_fut, write_fut);
    // The writer's error (a refusal, a full disk) is the root cause; the reader may merely
    // have found its channel closed.
    match (r, w) {
        (_, Err(e)) => Err(e),
        (Err(e), _) => Err(e),
        (Ok(PumpEnd::Stopped(s)), _) | (_, Ok(PumpEnd::Stopped(s))) => Ok(PumpEnd::Stopped(s)),
        (Ok(PumpEnd::Done), Ok(PumpEnd::Done)) => Ok(PumpEnd::Done),
    }
}

fn f_limits(f: &SftpFile) -> (u32, u32) {
    let l = f.limits();
    (l.read_len, l.write_len)
}

type ReadFut<'a> = BoxFuture<'a, (u64, Result<Bytes, SftpError>)>;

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
    start: u64,
    size: Option<u64>,
    chunk: u32,
    depth: usize,
    tx: mpsc::Sender<(u64, Bytes)>,
) -> Result<PumpEnd, SftpError> {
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
                let mut buf = vec![0u8; want];
                let mut got = 0;
                while got < want {
                    let n = match or_stop(ctl, file.read(&mut buf[got..])).await {
                        Ok(r) => {
                            r.map_err(|e| SftpError::local("read", Path::new("<source>"), &e))?
                        }
                        Err(s) => return Ok(PumpEnd::Stopped(s)),
                    };
                    if n == 0 {
                        break;
                    }
                    got += n;
                }
                buf.truncate(got);
                if got == 0 {
                    break;
                }
                let n = got as u64;
                match or_stop(ctl, tx.send((off, Bytes::from(buf)))).await {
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
            let mut inflight: FuturesUnordered<ReadFut<'a>> = FuturesUnordered::new();
            let mut slots: BTreeMap<u64, Slot> = BTreeMap::new();
            let mut done: BTreeMap<u64, Bytes> = BTreeMap::new();
            let mut eof_at: Option<u64> = None;
            fn issue<'f>(
                inflight: &mut FuturesUnordered<ReadFut<'f>>,
                file: &'f SftpFile,
                slot_off: u64,
                at: u64,
                len: u32,
            ) {
                inflight.push(Box::pin(
                    async move { (slot_off, file.read_at(at, len).await) },
                ));
            }
            loop {
                loop {
                    // Emit what is complete and in order.
                    while let Some(b) = done.remove(&next_emit) {
                        let n = b.len() as u64;
                        match or_stop(ctl, tx.send((next_emit, b))).await {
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
                        issue(&mut inflight, file, next_issue, next_issue, len);
                        next_issue += u64::from(len);
                        issued = true;
                    }
                    if !issued {
                        break;
                    }
                }
                if inflight.is_empty() {
                    break;
                }
                let next = match or_stop(ctl, inflight.next()).await {
                    Ok(n) => n,
                    Err(s) => return Ok(PumpEnd::Stopped(s)),
                };
                let Some((slot_off, res)) = next else { break };
                let b = res?;
                let Some(slot) = slots.get_mut(&slot_off) else {
                    return Err(SftpError::Protocol(
                        "internal: reply for an unknown slot".into(),
                    ));
                };
                if b.is_empty() {
                    // The end of the file, inside or at the start of this slot.
                    let at = slot_off + slot.buf.len() as u64;
                    eof_at = Some(eof_at.map_or(at, |e| e.min(at)));
                    if let Some(s) = slots.remove(&slot_off)
                        && !s.buf.is_empty()
                    {
                        done.insert(slot_off, Bytes::from(s.buf));
                    }
                    continue;
                }
                slot.buf.extend_from_slice(&b);
                slot.replies += 1;
                if (slot.buf.len() as u32) < slot.want {
                    // A short reply that is not the end: ask for the rest of this slot, and only it.
                    if slot.replies >= REPLY_GRACE
                        && slot.buf.len() / (slot.replies as usize) < MIN_AVG_REPLY
                    {
                        return Err(SftpError::Protocol(
                            "the server answers reads with far less data than asked for".into(),
                        ));
                    }
                    let at = slot_off + slot.buf.len() as u64;
                    let rest = slot.want - slot.buf.len() as u32;
                    issue(&mut inflight, file, slot_off, at, rest);
                } else if let Some(s) = slots.remove(&slot_off) {
                    done.insert(slot_off, Bytes::from(s.buf));
                }
            }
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
