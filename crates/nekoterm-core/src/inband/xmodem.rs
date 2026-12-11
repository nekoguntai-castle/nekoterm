//! XMODEM (checksum, CRC-16, 1K) and YMODEM (batch, and YMODEM-G streaming), written from
//! Chuck Forsberg's public XMODEM and YMODEM documents.
//!
//! Wire format: `SOH|STX, n, !n, data (128|1024), check` where the check is a one-byte additive
//! checksum or CRC-16/XMODEM (big endian). The receiver opens with `C` (CRC), `NAK` (checksum) or
//! `G` (YMODEM-G streaming); the sender ends a file with `EOT`; the receiver answers the first
//! `EOT` with `NAK` and the second with `ACK` (protection against a line-noise `EOT`); YMODEM
//! sends a block 0 per file (`name NUL size mtime-octal ...`) and an all-zero block 0 to end the
//! batch; after the `ACK` of a file's `EOT` a YMODEM receiver prompts again with `C`/`G`.
//! `CAN CAN` aborts in either direction.
//!
//! These protocols cannot escape anything: the pipe must carry all 256 byte values unchanged
//! (the driver warns when [`PipeProps`] says it does not; `props` is otherwise ignored here).
//!
//! # Behaviours for the edge cases
//!
//! * XMODEM has no file name: a download is announced as `xmodem.bin`; the sink decides the final
//!   name. The size is unknown, so the padding of the last block (`0x1A`, or whatever the sender
//!   used) is kept: the file is a whole number of blocks long. YMODEM files are trimmed to the
//!   announced size.
//! * Sizes the remote announces are hints. [`Limits::max_file_bytes`], `max_batch_bytes` and
//!   `max_files` are enforced on what actually arrives; an announced size above a limit ends the
//!   transfer at the header. A YMODEM file that delivers more than its announced size plus one
//!   block ends the transfer.
//! * An unsafe YMODEM file name (empty after cleaning, `..`, too long) refuses that one file
//!   (`FileResult::Failed(BadName)`); the receiver keeps the protocol alive and discards the
//!   file's data. A name with path parts is reduced to its leaf by [`sanitize_name`].
//! * Receiver `Skip`: YMODEM discards the rest of the current file's data (the protocol runs on,
//!   the sink's partial is closed with `finish(false)`); before a file starts it skips the next
//!   file. XMODEM cannot skip, so `Skip` there cancels (as does a sink answering `SinkOpen::Skip`
//!   for the one XMODEM file, with `Cancelled { by_user: false }`).
//! * A sender begins only on a request that stands alone (not glued to printable text) and only
//!   after two consecutive ones of the same kind, followed by 200 ms of silence: `C`, NAK and `G`
//!   occur in shell output ("Ctrl-C", the echo of `rx Changes.txt`), and answering those would
//!   type the file into the shell. Receivers repeat their request every few seconds, so the start
//!   is delayed by one repeat interval.
//! * Sender `Skip`: the current file ends early with `EOT` (the receiver keeps a truncated
//!   file; this is all these protocols can do); before a YMODEM file starts, the next file is
//!   not sent; for XMODEM before data starts it cancels.
//! * A sender with more than one file in XMODEM, no file, or more than `max_files` fails with
//!   `Mismatch`/`LimitExceeded` before sending anything.
//! * Any abort the machine decides on sends `CAN CAN`; a remote `CAN CAN` is not answered.
//! * A block number that is neither the expected one nor the previous one ends the transfer
//!   (the spec's rule); a bad check or a lost frame is `NAK`ed and retried, at most
//!   [`Limits::max_retries`] times in a row. YMODEM-G aborts on the first error.
//! * The second `EOT` only counts when nothing else arrived since the first; XMODEM still cannot
//!   tell a file cut short by two adjacent noise `EOT` bytes from a complete one (it has no size
//!   or whole-file check): use YMODEM or ZMODEM over a noisy line.
//! * More than 64 KiB of non-protocol bytes without a valid frame in between is a flood and
//!   ends the transfer.

use super::common::{Batch, Watchdog, earliest};
use super::crc::crc16_xmodem;
use super::*;
use std::collections::VecDeque;
use std::io;

const SOH: u8 = 0x01;
const STX: u8 = 0x02;
const EOT: u8 = 0x04;
const ACK: u8 = 0x06;
const NAK: u8 = 0x15;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1A;
const CRC_CHAR: u8 = b'C';
const G_CHAR: u8 = b'G';

/// Non-protocol bytes tolerated between valid frames.
const GARBAGE_CAP: usize = 64 * 1024;
/// A burst of YMODEM-G blocks per `pump`.
const BURST: usize = 64 * 1024;
const XMODEM_NAME: &str = "xmodem.bin";
/// After a damaged frame the receiver discards input until the line has been quiet this long, then NAKs.
const BAD_FRAME_QUIET: Duration = Duration::from_millis(300);
/// Two or more CAN in a row followed by this much silence are a cancel.
const CAN_QUIET: Duration = Duration::from_millis(250);
/// Text bytes after a run of CAN at the start of the input that make it a cancel without waiting.
const CAN_TEXT: usize = 8;
/// The sender waits this long past its retry time for the answer to the closing header: a receiver
/// that dropped it short asks for it again on a timer of its own, about as long as ours.
const FINAL_GRACE: Duration = Duration::from_secs(1);
/// NAKs to an EOT closer together than this count as one.
const NAK_DUP: Duration = Duration::from_millis(50);
/// Non-protocol bytes in a row (since the last good frame) after which a 0x04 is taken for data.
const HUNT_GARBAGE: usize = 16;
/// The "our ACK of the last EOT was lost" memory lasts at least this long (lsz repeats its EOT
/// every 10 s).
const EOT_CLOSED_MIN: Duration = Duration::from_secs(30);
/// The receiver purges a noisy line for at most this long after a damaged frame, then NAKs anyway.
const PURGE_CAP: Duration = Duration::from_secs(3);

/// A byte a shell or bootloader prints after a cancel: everything but what starts or ends a frame
/// (SOH, STX, EOT) and NUL. Bytes from 0x80 up are text only while the text so far is valid UTF-8
/// (see `track_can`): binary data is not, and localized messages are.
fn can_text(b: u8) -> bool {
    !matches!(b, 0x00 | SOH | STX | EOT)
}

fn checksum(data: &[u8]) -> u8 {
    data.iter().fold(0u8, |a, &b| a.wrapping_add(b))
}

/// `f` is a whole frame with a valid block number pair and a valid CRC-16.
fn crc_frame_ok(f: &[u8]) -> bool {
    let Some(&h) = f.first() else {
        return false;
    };
    if (h != SOH && h != STX) || f.len() != frame_len(h, true) || f[1] != !f[2] {
        return false;
    }
    let end = f.len() - 2;
    crc16_xmodem(&f[3..end]) == u16::from_be_bytes([f[end], f[end + 1]])
}

fn frame_len(hdr: u8, crc: bool) -> usize {
    3 + if hdr == STX { 1024 } else { 128 } + if crc { 2 } else { 1 }
}

/// Append one block to `dst`: header, number, complement, data padded to `size`, check.
fn push_frame(dst: &mut Vec<u8>, hdr: u8, num: u8, data: &[u8], size: usize, pad: u8, crc: bool) {
    dst.extend_from_slice(&[hdr, num, !num]);
    let start = dst.len();
    dst.extend_from_slice(data);
    dst.resize(start + size, pad);
    let chk = if crc {
        crc16_xmodem(&dst[start..]).to_be_bytes().to_vec()
    } else {
        vec![checksum(&dst[start..])]
    };
    dst.extend_from_slice(&chk);
}

// ================================================================================================
// Receiver
// ================================================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RState {
    /// YMODEM: waiting for a block 0.
    AwaitHeader,
    /// Waiting for data block `expected` (or EOT).
    Data,
}

struct RFile {
    size: Option<u64>,
    written: u64,
    raw: u64,
    /// The data is thrown away (skipped, refused or failed file).
    discard: bool,
    /// `FileDone` was already emitted for it.
    reported: bool,
}

/// Receives one XMODEM file or a YMODEM batch.
pub struct Receiver {
    limits: Limits,
    sink: Box<dyn FileSink>,
    ymodem: bool,
    g: bool,
    crc: bool,
    kind: XmodemKind,
    state: RState,
    started: bool,
    buf: Vec<u8>,
    cans: u8,
    garbage: usize,
    /// Non-protocol bytes since the last good frame or our last NAK: a stream being hunted through.
    hunted: usize,
    expected: u8,
    got_data_block: bool,
    eot_seen: bool,
    /// YMODEM: the last file was just stored and no header has come since (a repeated EOT means our ACK was lost).
    eot_closed: Option<Instant>,
    /// When the purge after the current damaged frame began (it is cut short after `PURGE_CAP`).
    purge_since: Option<Instant>,
    /// After a damaged frame: discard input until the line has been quiet until this moment, then NAK.
    quiet_until: Option<Instant>,
    /// Two or more CAN in a row were seen; a cancel unless other bytes follow before this moment.
    can_at: Option<Instant>,
    /// A run of CAN began the input (right after our prompt, ACK or NAK): the text bytes that came
    /// after it so far. A cancel once the line is quiet for `CAN_QUIET` or [`CAN_TEXT`] text bytes
    /// followed; data after the run (not text) means it was frame data that lost its first bytes.
    can_hold: Option<Vec<u8>>,
    /// The transfer ended on a run of CAN: the rest of that run is not the terminal's.
    can_ended: bool,
    /// Bytes received since our last prompt, NAK or ACK went out (a CAN run that is all of them is a cancel).
    since_prompt: u32,
    /// After a checksum fallback: a checksum-sized piece that failed, kept to see whether one more
    /// byte makes it a CRC frame (the sender never left CRC).
    probe: Option<Vec<u8>>,
    fell_back: bool,
    file: Option<RFile>,
    skip_next: bool,
    batch: Batch,
    wd: Watchdog,
    retries: u32,
    got_any: bool,
    /// A frame start byte was seen: the sender answers our prompt, so it is no checksum-only sender.
    heard_frame: bool,
    /// Timer expiries since the last good frame that found a frame one byte short of a CRC frame.
    short_frames: u32,
    prompt: Option<u8>,
    next_retry: Option<Instant>,
    phase: Phase,
    rest: Vec<u8>,
    protocol: Protocol,
}

impl Receiver {
    pub fn new(
        protocol: Protocol,
        kind: XmodemKind,
        _props: PipeProps,
        limits: Limits,
        sink: Box<dyn FileSink>,
        start: Instant,
    ) -> Receiver {
        let ymodem = matches!(protocol, Protocol::Ymodem { .. });
        let g = matches!(protocol, Protocol::Ymodem { g: true });
        let crc = ymodem || kind != XmodemKind::Checksum;
        let wd = Watchdog::new(start, limits.stall_timeout);
        Receiver {
            limits,
            sink,
            ymodem,
            g,
            crc,
            kind,
            state: if ymodem {
                RState::AwaitHeader
            } else {
                RState::Data
            },
            started: false,
            buf: Vec::with_capacity(1100),
            cans: 0,
            garbage: 0,
            hunted: 0,
            expected: if ymodem { 0 } else { 1 },
            got_data_block: false,
            eot_seen: false,
            eot_closed: None,
            purge_since: None,
            quiet_until: None,
            can_at: None,
            can_hold: None,
            can_ended: false,
            since_prompt: 0,
            probe: None,
            fell_back: false,
            file: None,
            skip_next: false,
            batch: Batch::new(),
            wd,
            retries: 0,
            got_any: false,
            heard_frame: false,
            short_frames: 0,
            prompt: None,
            next_retry: None,
            phase: Phase::Running,
            rest: Vec::new(),
            protocol,
        }
    }

    fn start_char(&self) -> u8 {
        if self.g {
            G_CHAR
        } else if self.crc {
            CRC_CHAR
        } else {
            NAK
        }
    }

    fn set_prompt(&mut self, io: &Io, p: Option<u8>) {
        self.prompt = p;
        self.hunted = 0;
        self.since_prompt = 0;
        self.next_retry = Some(io.now + self.limits.retry_timeout);
    }

    fn begin(&mut self, io: &mut Io) {
        if !self.started {
            self.started = true;
            self.wd.touch(io.now);
            let c = self.start_char();
            io.out.push(c);
            self.set_prompt(io, Some(c));
        }
    }

    // ---- ending ----

    fn end(&mut self, io: &mut Io, ev: TransferEvent, phase: Phase, can: bool) {
        if self.phase != Phase::Running {
            return;
        }
        if can {
            io.out.extend_from_slice(&[CAN, CAN]);
        }
        self.sink
            .transfer_over(matches!(ev, TransferEvent::Finished { .. }));
        io.events.push(ev);
        self.phase = phase;
        self.buf.clear();
        self.quiet_until = None;
        self.can_at = None;
        if let Some(h) = self.can_hold.take() {
            self.rest.extend_from_slice(&h);
        }
        self.prompt = None;
        self.next_retry = None;
    }

    fn close_file_failed(&mut self, io: &mut Io, reason: &FailReason) {
        if let Some(f) = self.file.take()
            && !f.reported
        {
            let _ = self.sink.finish(false);
            self.batch.end_file(io, FileResult::Failed(reason.clone()));
        }
    }

    fn abort(&mut self, io: &mut Io, reason: FailReason, can: bool) {
        if self.phase != Phase::Running {
            return;
        }
        self.close_file_failed(io, &reason);
        self.end(io, TransferEvent::Failed(reason), Phase::Aborted, can);
    }

    fn cancel(&mut self, io: &mut Io, by_user: bool) {
        if self.phase != Phase::Running {
            return;
        }
        self.close_file_failed(io, &FailReason::Protocol("cancelled".into()));
        self.end(
            io,
            TransferEvent::Cancelled { by_user },
            Phase::Aborted,
            true,
        );
    }

    fn finish_ok(&mut self, io: &mut Io) {
        let ev = self.batch.finished();
        self.end(io, ev, Phase::Done, false);
    }

    // ---- files ----

    /// Open the sink for a file. False when the transfer ended in here.
    fn open_file(
        &mut self,
        io: &mut Io,
        name: String,
        size: Option<u64>,
        mtime: Option<i64>,
        name_changed: bool,
    ) -> bool {
        if let Err(r) = self.batch.within_limits(&self.limits, size.unwrap_or(0)) {
            self.abort(io, r, true);
            return false;
        }
        self.batch.start_file(io, &name, size, 0);
        let meta = FileMeta {
            name,
            size,
            mtime,
            name_changed,
            ..FileMeta::default()
        };
        let outcome = if self.skip_next {
            self.skip_next = false;
            Ok(SinkOpen::Skip)
        } else {
            self.sink.open(&meta)
        };
        let mut f = RFile {
            size,
            written: 0,
            raw: 0,
            discard: false,
            reported: false,
        };
        match outcome {
            Ok(SinkOpen::Fresh) => {
                self.file = Some(f);
                true
            }
            Ok(SinkOpen::Skip) => {
                f.discard = true;
                f.reported = true;
                self.batch.end_file(io, FileResult::Skipped);
                self.file = Some(f);
                if self.ymodem {
                    true
                } else {
                    self.cancel(io, false);
                    false
                }
            }
            Err(e) => self.refuse_file(io, f, FailReason::Io(e.to_string())),
        }
    }

    /// The file cannot be taken: report it, discard its data; XMODEM (one file) ends.
    fn refuse_file(&mut self, io: &mut Io, mut f: RFile, reason: FailReason) -> bool {
        f.discard = true;
        f.reported = true;
        self.batch.end_file(io, FileResult::Failed(reason.clone()));
        self.file = Some(f);
        if self.ymodem {
            true
        } else {
            self.abort(io, reason, true);
            false
        }
    }

    /// Account for and store one block's data. False when the transfer ended in here.
    fn process_data(&mut self, io: &mut Io, data: &[u8]) -> bool {
        let max_file = self.limits.max_file_bytes;
        let verdict = match self.file.as_mut() {
            None => return true,
            Some(f) => {
                f.raw = f.raw.saturating_add(data.len() as u64);
                let take = match f.size {
                    Some(s) => (data.len() as u64).min(s.saturating_sub(f.written)),
                    None => data.len() as u64,
                } as usize;
                let raw_cap = f.size.unwrap_or(max_file).saturating_add(1024);
                if f.raw > raw_cap {
                    Err(match f.size {
                        Some(_) => FailReason::Protocol("more data than announced".into()),
                        None => {
                            FailReason::LimitExceeded(format!("file larger than {max_file} bytes"))
                        }
                    })
                } else if f.written.saturating_add(take as u64) > max_file {
                    Err(FailReason::LimitExceeded(format!(
                        "file larger than {max_file} bytes"
                    )))
                } else if let Err(r) = self
                    .batch
                    .within_limits(&self.limits, f.written + take as u64)
                {
                    Err(r)
                } else if f.discard || take == 0 {
                    Ok(())
                } else {
                    match self.sink.write(&data[..take]) {
                        Ok(()) => {
                            f.written += take as u64;
                            Ok(())
                        }
                        Err(e) => Err(FailReason::Io(e.to_string())),
                    }
                }
            }
        };
        match verdict {
            Ok(()) => {
                if let Some(f) = &self.file
                    && !f.discard
                {
                    let w = f.written;
                    self.batch.progress(io, w);
                }
                true
            }
            Err(r) => {
                self.abort(io, r, true);
                false
            }
        }
    }

    // ---- input ----

    fn bad(&mut self, io: &mut Io, why: &str) {
        if self.g {
            self.abort(io, FailReason::Protocol(why.into()), true);
            return;
        }
        self.retries += 1;
        if self.retries > self.limits.max_retries {
            self.abort(io, FailReason::TooManyErrors, true);
            return;
        }
        io.out.push(NAK);
        self.set_prompt(io, Some(NAK));
    }

    /// A frame arrived whole but damaged. Part of what follows may still be on its way (a start
    /// byte seen inside data makes the receiver cut the frame too early), and a NAK now would be
    /// answered by a resend that is cut at the same place again. Like lrz and rz, throw away input
    /// until the line is quiet, then NAK (see `tick`).
    fn bad_frame(&mut self, io: &mut Io) {
        if self.g {
            self.bad(io, "bad block");
            return;
        }
        self.retries += 1;
        if self.retries > self.limits.max_retries {
            self.abort(io, FailReason::TooManyErrors, true);
            return;
        }
        self.buf.clear();
        self.next_retry = None;
        self.purge_since = Some(io.now);
        self.quiet_until = Some(io.now + BAD_FRAME_QUIET);
    }

    /// Track a run of CAN bytes seen between frames. Right after a good frame or our own prompt
    /// (nothing hunted yet) a run of two or more is a cancel, and so is what follows it when that is
    /// text or silence (a bootloader sends CAN CAN and then text, or nothing); but frame data that
    /// lost its first bytes can start with 0x18 0x18 too and goes on at line speed, so there the
    /// decision waits for the next bytes (see `can_hold`). While hunting through data after damage,
    /// 0x18 data bytes are common, so there a run of two or more is a cancel only once the line goes
    /// quiet (see `tick`). Five or more followed by a backspace (what lrz and sz send) cancel at once.
    fn track_can(&mut self, io: &mut Io, b: u8) {
        if b == CAN {
            if self.can_hold.as_ref().is_some_and(|h| !h.is_empty()) {
                // A CAN after text: not a cancel's tail but data.
                self.can_hold = None;
                self.can_at = None;
                self.cans = 0;
            }
            self.cans = self.cans.saturating_add(1);
            if self.cans >= 2 {
                if self.hunted == 0
                    && self.quiet_until.is_none()
                    && self.since_prompt == u32::from(self.cans)
                {
                    self.can_hold.get_or_insert_with(Vec::new);
                }
                self.can_at = Some(io.now + CAN_QUIET);
            }
            return;
        }
        let run = self.cans;
        self.cans = 0;
        if b == 0x08 && run >= 5 {
            self.can_at = None;
            self.rest.push(b);
            self.abort(io, FailReason::RemoteCancelled(String::new()), false);
            return;
        }
        if let Some(h) = self.can_hold.as_mut() {
            let utf8_ok = b < 0x80 || {
                let mut t = h.clone();
                t.push(b);
                match std::str::from_utf8(&t) {
                    Ok(_) => true,
                    Err(e) => e.error_len().is_none(),
                }
            };
            if can_text(b) && utf8_ok {
                h.push(b);
                if h.len() >= CAN_TEXT {
                    self.abort(io, FailReason::RemoteCancelled(String::new()), false);
                } else {
                    self.can_at = Some(io.now + CAN_QUIET);
                }
                return;
            }
            // Binary right after the run: frame data, not a cancel.
            self.can_hold = None;
        }
        self.can_at = None;
    }

    fn good(&mut self, io: &Io) {
        self.retries = 0;
        self.got_any = true;
        self.garbage = 0;
        self.hunted = 0;
        self.since_prompt = 0;
        self.short_frames = 0;
        self.wd.touch(io.now);
    }

    fn on_frame(&mut self, io: &mut Io, f: &[u8]) {
        let size = if f[0] == STX { 1024 } else { 128 };
        let (n, nc) = (f[1], f[2]);
        let (Some(data), Some(chk)) = (f.get(3..3 + size), f.get(3 + size..)) else {
            return;
        };
        let check_ok = if self.crc {
            chk.len() == 2 && crc16_xmodem(data) == u16::from_be_bytes([chk[0], chk[1]])
        } else {
            chk.len() == 1 && checksum(data) == chk[0]
        };
        if n != !nc || !check_ok {
            if self.fell_back && !self.crc && chk.len() == 1 {
                self.probe = Some(f.to_vec());
            }
            self.bad_frame(io);
            return;
        }
        match self.state {
            RState::AwaitHeader => {
                if n != 0 {
                    self.bad(io, "expected a header block");
                    return;
                }
                self.good(io);
                self.eot_seen = false;
                self.eot_closed = None;
                self.on_header(io, data);
            }
            RState::Data => {
                if n == self.expected {
                    self.good(io);
                    self.eot_seen = false;
                    if self.file.is_none()
                        && !self.ymodem
                        && !self.open_file(io, XMODEM_NAME.to_string(), None, None, false)
                    {
                        return;
                    }
                    if !self.process_data(io, data) {
                        return;
                    }
                    self.got_data_block = true;
                    self.expected = self.expected.wrapping_add(1);
                    if self.g {
                        self.prompt = None;
                        self.next_retry = None;
                    } else {
                        io.out.push(ACK);
                        self.set_prompt(io, Some(NAK));
                    }
                } else if n == self.expected.wrapping_sub(1) {
                    // The sender missed our ACK: acknowledge again, store nothing.
                    if self.g {
                        self.abort(
                            io,
                            FailReason::Protocol("repeated block in a streaming transfer".into()),
                            true,
                        );
                        return;
                    }
                    self.retries += 1;
                    if self.retries > self.limits.max_retries {
                        self.abort(io, FailReason::TooManyErrors, true);
                        return;
                    }
                    io.out.push(ACK);
                    if self.ymodem && self.expected == 1 && !self.got_data_block {
                        let c = self.start_char();
                        io.out.push(c);
                        self.set_prompt(io, Some(c));
                    }
                } else {
                    self.abort(
                        io,
                        FailReason::Protocol("block number out of sequence".into()),
                        true,
                    );
                }
            }
        }
    }

    fn on_header(&mut self, io: &mut Io, data: &[u8]) {
        let end = data.iter().position(|&b| b == 0).unwrap_or(data.len());
        let name_raw = &data[..end];
        if name_raw.is_empty() {
            io.out.push(ACK);
            self.finish_ok(io);
            return;
        }
        let info: &[u8] = if end < data.len() {
            let r = &data[end + 1..];
            &r[..r.iter().position(|&b| b == 0).unwrap_or(r.len())]
        } else {
            &[]
        };
        let text = String::from_utf8_lossy(info);
        let mut it = text.split_ascii_whitespace();
        let size = it.next().and_then(|s| s.parse::<u64>().ok());
        let mtime = it
            .next()
            .and_then(|s| i64::from_str_radix(s, 8).ok())
            .filter(|&m| m > 0)
            .map(super::common::sane_mtime);
        let ok = match sanitize_name(name_raw) {
            Ok(name) => {
                let changed = super::names::name_changed(name_raw, &name);
                self.open_file(io, name, size, mtime, changed)
            }
            Err(e) => {
                if let Err(r) = self.batch.within_limits(&self.limits, size.unwrap_or(0)) {
                    self.abort(io, r, true);
                    return;
                }
                self.batch.start_file(io, "(unsafe name refused)", size, 0);
                let f = RFile {
                    size,
                    written: 0,
                    raw: 0,
                    discard: true,
                    reported: true,
                };
                self.batch
                    .end_file(io, FileResult::Failed(FailReason::BadName(e.to_string())));
                self.file = Some(f);
                true
            }
        };
        if !ok {
            return;
        }
        self.state = RState::Data;
        self.expected = 1;
        self.got_data_block = false;
        io.out.push(ACK);
        let c = self.start_char();
        io.out.push(c);
        self.set_prompt(io, Some(c));
    }

    fn on_eot(&mut self, io: &mut Io) {
        self.cans = 0;
        self.can_at = None;
        self.can_hold = None;
        if self.state == RState::AwaitHeader
            && self.eot_closed.is_some_and(|t| {
                io.now.saturating_duration_since(t)
                    < (self.limits.retry_timeout * 2).max(EOT_CLOSED_MIN)
            })
        {
            // The sender repeats the EOT of the file just stored: our ACK was lost. Acknowledge
            // it again and prompt for the next header.
            self.retries += 1;
            if self.retries > self.limits.max_retries {
                self.abort(io, FailReason::TooManyErrors, true);
                return;
            }
            io.out.push(ACK);
            let c = self.start_char();
            io.out.push(c);
            self.set_prompt(io, Some(c));
            return;
        }
        if self.state == RState::AwaitHeader {
            // A late EOT (our ACK was lost, or noise): ask for the header again.
            self.bad(io, "EOT where a header was expected");
            if self.phase == Phase::Running && !self.g {
                let c = self.start_char();
                io.out.push(c);
                self.set_prompt(io, Some(c));
            }
            return;
        }
        self.wd.touch(io.now);
        if !self.eot_seen {
            self.eot_seen = true;
            io.out.push(NAK);
            self.set_prompt(io, Some(NAK));
            return;
        }
        // Second EOT: the file is complete.
        if self.file.is_none()
            && !self.ymodem
            && !self.open_file(io, XMODEM_NAME.to_string(), None, None, false)
        {
            return;
        }
        if let Some(f) = self.file.take()
            && !f.reported
        {
            match f.size {
                Some(s) if f.written < s => {
                    let _ = self.sink.finish(false);
                    self.batch.end_file(
                        io,
                        FileResult::Failed(FailReason::Protocol(
                            "file shorter than announced".into(),
                        )),
                    );
                }
                _ => match self.sink.finish(true) {
                    Ok(stored_as) => self.batch.end_file(
                        io,
                        FileResult::Done {
                            bytes: f.written,
                            stored_as,
                        },
                    ),
                    Err(e) => {
                        self.file = Some(RFile {
                            reported: false,
                            ..f
                        });
                        self.abort(io, FailReason::Io(e.to_string()), true);
                        return;
                    }
                },
            }
        }
        self.eot_seen = false;
        io.out.push(ACK);
        if self.ymodem {
            self.eot_closed = Some(io.now);
            self.state = RState::AwaitHeader;
            self.expected = 0;
            let c = self.start_char();
            io.out.push(c);
            self.set_prompt(io, Some(c));
        } else {
            self.finish_ok(io);
        }
    }
}

impl Machine for Receiver {
    fn protocol(&self) -> Protocol {
        self.protocol
    }

    fn input(&mut self, io: &mut Io, data: &[u8]) {
        let mut pos = 0;
        while pos < data.len() {
            if self.phase != Phase::Running {
                let mut tail = &data[pos..];
                if self.can_ended {
                    let n = tail.iter().take_while(|&&b| b == CAN).count();
                    tail = &tail[n..];
                    self.can_ended = tail.is_empty();
                }
                self.rest.extend_from_slice(tail);
                return;
            }
            if self.quiet_until.is_some() {
                // After a damaged frame: wait for the line to go quiet before the NAK.
                let b = data[pos];
                pos += 1;
                self.since_prompt = self.since_prompt.saturating_add(1);
                if let Some(mut p) = self.probe.take() {
                    p.push(b);
                    if crc_frame_ok(&p) {
                        // The sender never left CRC: back to it, and this frame is good.
                        self.crc = true;
                        self.fell_back = false;
                        self.quiet_until = None;
                        self.on_frame(io, &p);
                        continue;
                    }
                }
                // A line that never goes quiet must not starve the NAK: past the cap it is sent anyway.
                if self
                    .purge_since
                    .is_none_or(|t| io.now.saturating_duration_since(t) < PURGE_CAP)
                {
                    self.quiet_until = Some(io.now + BAD_FRAME_QUIET);
                }
                self.track_can(io, b);
                self.eot_seen = false;
                self.garbage += 1;
                if self.garbage > GARBAGE_CAP {
                    self.abort(
                        io,
                        FailReason::Protocol("flood of non-protocol bytes".into()),
                        true,
                    );
                }
                continue;
            }
            if self.buf.is_empty() {
                let b = data[pos];
                pos += 1;
                self.since_prompt = self.since_prompt.saturating_add(1);
                match b {
                    SOH | STX => {
                        self.cans = 0;
                        self.can_at = None;
                        self.can_hold = None;
                        self.eot_seen = false;
                        self.heard_frame = true;
                        self.buf.push(b);
                    }
                    EOT if self.hunted >= HUNT_GARBAGE && self.heard_frame => {
                        // Many non-protocol bytes since the last good frame: most likely data met
                        // while hunting for a frame start (a frame lost its first bytes), not an
                        // EOT, which only follows an acknowledged block. Start the double check over.
                        self.eot_seen = false;
                    }
                    EOT => self.on_eot(io),
                    CAN => self.track_can(io, b),
                    _ => {
                        // Anything between the two EOTs means the first was noise.
                        self.eot_closed = None;
                        self.track_can(io, b);
                        self.eot_seen = false;
                        self.garbage += 1;
                        self.hunted += 1;
                        if self.garbage > GARBAGE_CAP {
                            self.abort(
                                io,
                                FailReason::Protocol("flood of non-protocol bytes".into()),
                                true,
                            );
                        }
                    }
                }
                continue;
            }
            let need = frame_len(self.buf[0], self.crc);
            let take = need.saturating_sub(self.buf.len()).min(data.len() - pos);
            self.buf.extend_from_slice(&data[pos..pos + take]);
            pos += take;
            if self.buf.len() >= need {
                let f = std::mem::take(&mut self.buf);
                self.on_frame(io, &f);
                if self.buf.is_empty() {
                    self.buf = f;
                    self.buf.clear();
                }
            }
        }
    }

    fn tick(&mut self, io: &mut Io) {
        if self.phase != Phase::Running {
            return;
        }
        if !self.started {
            self.begin(io);
            return;
        }
        if self.wd.expired(io.now) {
            self.abort(io, FailReason::Stalled, true);
            return;
        }
        if self.can_at.is_some_and(|t| io.now >= t) {
            // Two or more CAN and then silence: the sender cancelled.
            self.abort(io, FailReason::RemoteCancelled(String::new()), false);
            return;
        }
        if self.can_hold.is_some() {
            // A cancel may be under way: write nothing (a prompt or NAK now would reach the shell
            // the sender has just returned to) until the next bytes or the quiet time decide.
            return;
        }
        if self.quiet_until.is_some_and(|t| io.now >= t) {
            // The line is quiet after a damaged frame: ask for it again.
            self.quiet_until = None;
            self.hunted = 0;
            io.out.push(NAK);
            self.set_prompt(io, Some(NAK));
            return;
        }
        if self.next_retry.is_some_and(|t| io.now >= t) {
            // A half-received frame that stopped coming is dropped. One that is exactly a checksum
            // frame long, again and again, is a checksum-only sender answering `C` (see below).
            if self.buf.first().is_some_and(|&h| h == SOH || h == STX)
                && self.buf.len() + 1 == frame_len(self.buf[0], true)
            {
                self.short_frames += 1;
            }
            self.hunted = 0;
            self.buf.clear();
            if let Some(p) = self.prompt {
                self.retries += 1;
                if self.retries > self.limits.max_retries {
                    let r = if self.got_any {
                        FailReason::TooManyErrors
                    } else {
                        FailReason::Stalled
                    };
                    self.abort(io, r, true);
                    return;
                }
                if !self.got_any
                    && (!self.heard_frame || self.short_frames >= 2)
                    && self.kind == XmodemKind::Crc
                    && !self.ymodem
                    && self.crc
                    && self.retries >= 3
                {
                    // Nobody answers `C`: the sender may only know the checksum.
                    self.crc = false;
                    self.fell_back = true;
                    self.prompt = Some(NAK);
                    io.out.push(NAK);
                } else {
                    io.out.push(p);
                }
            }
            self.next_retry = Some(io.now + self.limits.retry_timeout);
        }
    }

    fn pump(&mut self, io: &mut Io) {
        if self.phase == Phase::Running {
            self.begin(io);
        }
    }

    fn control(&mut self, io: &mut Io, c: Control) {
        if self.phase != Phase::Running {
            return;
        }
        match c {
            Control::Cancel => self.cancel(io, true),
            Control::Skip => {
                if !self.ymodem {
                    self.cancel(io, true);
                    return;
                }
                match self.file.as_mut() {
                    Some(f) if !f.reported => {
                        f.discard = true;
                        f.reported = true;
                        let _ = self.sink.finish(false);
                        self.batch.end_file(io, FileResult::Skipped);
                    }
                    Some(_) => {}
                    None => self.skip_next = true,
                }
            }
            _ => {}
        }
    }

    fn deadline(&self) -> Option<Instant> {
        if self.phase != Phase::Running {
            return None;
        }
        if !self.started {
            return Some(self.wd.deadline());
        }
        if self.can_hold.is_some() {
            return earliest(Some(self.wd.deadline()), self.can_at);
        }
        earliest(
            earliest(Some(self.wd.deadline()), self.next_retry),
            earliest(self.quiet_until, self.can_at),
        )
    }

    fn phase(&self) -> Phase {
        self.phase
    }

    fn take_rest(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.rest)
    }

    fn wants_pump(&self) -> bool {
        self.phase == Phase::Running && !self.started
    }
}

// ================================================================================================
// Sender
// ================================================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SState {
    /// Waiting for the receiver's `C`, `NAK` or `G`.
    WaitStart,
    /// Block 0 sent, waiting for its ACK.
    HeaderSent,
    /// Block 0 acknowledged, waiting for the receiver's prompt before the data.
    AwaitDataStart,
    /// Ready to send the next block (or EOT).
    Data,
    /// A block is out, waiting for its ACK.
    WaitAck,
    /// EOT sent.
    EotSent,
    /// YMODEM: the file is acknowledged; waiting for the prompt for the next block 0.
    AwaitNextHeader,
    /// The empty block 0 is out.
    FinalHeaderSent,
}

/// How long a request byte must stand alone: silence before and after it (or only line ends or
/// other request bytes next to it).
const REQUEST_QUIET: Duration = Duration::from_millis(200);
/// How old the closing header must be before a lone `C` after it counts as a request for it again.
const FINAL_C_HOLD: Duration = Duration::from_millis(1500);
/// Requests of the same kind, standing alone, before a manual sender writes anything.
const REQUESTS_NEEDED: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Prev {
    /// Nothing received yet.
    Start,
    LineEnd,
    /// A request byte (`C`, NAK, `G`).
    Request,
    /// Anything else: text or noise.
    Other,
}

/// Decides when the receiver's `C`, NAK or `G` is a real request. The bytes also occur in shell
/// output (`Ctrl-C`, the echo of `rx Changes.txt`), and answering one of those would type the
/// file into the shell. A request counts when it stands alone (not glued to other characters:
/// silence of [`REQUEST_QUIET`] or only line ends and other request bytes on each side) and when
/// [`REQUESTS_NEEDED`] consecutive ones of the same kind did (receivers repeat theirs every few
/// seconds); text in between starts the count again.
#[derive(Debug)]
struct StartGate {
    last_at: Option<Instant>,
    prev: Prev,
    /// Whether the latest request byte had a clean beginning.
    lead_ok: bool,
    /// The latest request byte, when its end is not decided yet: kind and time.
    cand: Option<(u8, Instant)>,
    kind: u8,
    count: u32,
}

impl StartGate {
    fn new() -> StartGate {
        StartGate {
            last_at: None,
            prev: Prev::Start,
            lead_ok: false,
            cand: None,
            kind: 0,
            count: 0,
        }
    }

    /// The candidate's end was clean: it counts.
    fn confirm(&mut self) {
        let Some((kind, _)) = self.cand.take() else {
            return;
        };
        if !self.lead_ok {
            self.count = 0;
            return;
        }
        if kind == self.kind {
            self.count += 1;
        } else {
            self.kind = kind;
            self.count = 1;
        }
    }

    /// One received byte.
    fn byte(&mut self, b: u8, is_request: bool, now: Instant) {
        let quiet = self
            .last_at
            .is_none_or(|t| now.saturating_duration_since(t) >= REQUEST_QUIET);
        let line_end = matches!(b, 0x0d | 0x0a);
        if self.cand.is_some() {
            if is_request || line_end || quiet {
                self.confirm();
            } else {
                // Glued to text: not a request.
                self.cand = None;
                self.count = 0;
            }
        }
        if is_request {
            let lead = quiet
                || matches!(self.prev, Prev::Start | Prev::LineEnd)
                || (self.prev == Prev::Request && self.lead_ok);
            self.lead_ok = lead;
            self.cand = Some((b, now));
            self.prev = Prev::Request;
        } else if line_end {
            self.prev = Prev::LineEnd;
        } else {
            self.count = 0;
            self.prev = Prev::Other;
        }
        self.last_at = Some(now);
    }

    /// Silence after the last byte: the last request (if any) counts, and when enough of them did
    /// the request is certain (`Some(kind)`). Starting only in silence also means the receiver's
    /// next repeat is a full interval away, not a stale one that could be taken for an answer.
    fn timer(&mut self, now: Instant) -> Option<u8> {
        let last = self.last_at?;
        if now.saturating_duration_since(last) < REQUEST_QUIET {
            return None;
        }
        self.confirm();
        if self.count >= REQUESTS_NEEDED {
            return Some(self.kind);
        }
        None
    }

    fn deadline(&self) -> Option<Instant> {
        if self.cand.is_some() || self.count >= REQUESTS_NEEDED {
            self.last_at.map(|t| t + REQUEST_QUIET)
        } else {
            None
        }
    }
}

struct SFile {
    source: Box<dyn FileSource>,
    ahead: Vec<u8>,
    eof: bool,
    /// Bytes framed so far (including the block waiting for its ACK).
    sent: u64,
    acked: u64,
}

impl SFile {
    fn fill(&mut self) -> io::Result<()> {
        while !self.eof && self.ahead.len() < 1024 {
            let have = self.ahead.len();
            self.ahead.resize(1024, 0);
            let n = self.source.read(&mut self.ahead[have..])?;
            self.ahead.truncate(have + n);
            if n == 0 {
                self.eof = true;
            }
        }
        Ok(())
    }
}

/// Sends one XMODEM file or a YMODEM batch.
pub struct Sender {
    protocol: Protocol,
    kind: XmodemKind,
    limits: Limits,
    /// The pipe loses nothing (PTY, SSH, telnet in binary mode): nothing is retried blindly.
    reliable: bool,
    ymodem: bool,
    g: bool,
    crc: bool,
    queue: VecDeque<OutFile>,
    cur: Option<SFile>,
    state: SState,
    gate: StartGate,
    begun: bool,
    blk: u8,
    last: Vec<u8>,
    pending: usize,
    eot_naks: u32,
    last_eot_nak: Option<Instant>,
    /// The read in which the last NAK to an EOT came, and whether the EOT was sent again since.
    nak_read: u64,
    resent_since_nak: bool,
    read_no: u64,
    /// The read during which a header was last written: bytes of that same read were on the line
    /// before the write, so none of them answers it (a duplicated ACK and prompt after an EOT).
    wrote_read: u64,
    /// NAKs seen (in separate reads) while waiting for the prompt for the next header, and when the
    /// last one came: the receiver did not take the EOT whose ACK we saw (that ACK was a stale one).
    late_naks: u32,
    late_nak_at: Option<Instant>,
    /// When the receiver last ACKed an EOT, and whether that ACK was already doubted once (the EOT
    /// is sent again at most once for it).
    eot_acked_at: Option<Instant>,
    late_resent: bool,
    /// When we last wrote an EOT or frame (a NAK counts as an answer only soon after), and how many
    /// EOTs went out for this file in all: line noise that looks like a NAK cannot draw them forever.
    last_write: Option<Instant>,
    eot_total: u32,
    /// A `C` or `G` that ended a read while the closing header is unanswered: a request to send it
    /// again, unless text follows (the `C` of a shell prompt such as `C:\>`) before the quiet time ends.
    final_prompt: Option<(u8, Instant)>,
    retries: u32,
    cans: u8,
    resend_at: Option<Instant>,
    skip_cur: bool,
    skip_next: bool,
    batch: Batch,
    wd: Watchdog,
    phase: Phase,
    rest: Vec<u8>,
}

impl Sender {
    pub fn new(
        protocol: Protocol,
        kind: XmodemKind,
        props: PipeProps,
        limits: Limits,
        files: Vec<OutFile>,
        start: Instant,
    ) -> Sender {
        let reliable = props.eight_bit && !props.escape_ctl;
        let ymodem = matches!(protocol, Protocol::Ymodem { .. });
        let wd = Watchdog::new(start, limits.stall_timeout);
        Sender {
            protocol,
            kind,
            limits,
            reliable,
            ymodem,
            g: false,
            crc: true,
            queue: files.into(),
            cur: None,
            state: SState::WaitStart,
            gate: StartGate::new(),
            begun: false,
            blk: 0,
            last: Vec::with_capacity(1100),
            pending: 0,
            eot_naks: 0,
            last_eot_nak: None,
            nak_read: 0,
            resent_since_nak: false,
            read_no: 0,
            wrote_read: 0,
            late_naks: 0,
            late_nak_at: None,
            eot_acked_at: None,
            late_resent: false,
            last_write: None,
            eot_total: 0,
            final_prompt: None,
            retries: 0,
            cans: 0,
            resend_at: None,
            skip_cur: false,
            skip_next: false,
            batch: Batch::new(),
            wd,
            phase: Phase::Running,
            rest: Vec::new(),
        }
    }

    fn end(&mut self, io: &mut Io, ev: TransferEvent, phase: Phase, can: bool) {
        if self.phase != Phase::Running {
            return;
        }
        if can {
            io.out.extend_from_slice(&[CAN, CAN]);
        }
        io.events.push(ev);
        self.phase = phase;
        self.resend_at = None;
    }

    fn abort(&mut self, io: &mut Io, reason: FailReason, can: bool) {
        if self.phase != Phase::Running {
            return;
        }
        if self.cur.take().is_some() {
            self.batch.end_file(io, FileResult::Failed(reason.clone()));
        }
        self.end(io, TransferEvent::Failed(reason), Phase::Aborted, can);
    }

    fn cancel(&mut self, io: &mut Io) {
        if self.phase != Phase::Running {
            return;
        }
        if self.cur.take().is_some() {
            self.batch.end_file(
                io,
                FileResult::Failed(FailReason::Protocol("cancelled".into())),
            );
        }
        self.end(
            io,
            TransferEvent::Cancelled { by_user: true },
            Phase::Aborted,
            true,
        );
    }

    /// Check the job once, before the first byte. False when it ended.
    fn ensure_begun(&mut self, io: &mut Io) -> bool {
        if self.phase != Phase::Running {
            return false;
        }
        if self.begun {
            return true;
        }
        self.begun = true;
        self.wd.touch(io.now);
        let n = self.queue.len();
        let bad = if n == 0 {
            Some(FailReason::Mismatch("no files to send".into()))
        } else if !self.ymodem && n != 1 {
            Some(FailReason::Mismatch("XMODEM sends exactly one file".into()))
        } else if self.queue.iter().any(|f| f.meta.is_dir) {
            Some(FailReason::Mismatch(
                "directories cannot be sent with this protocol".into(),
            ))
        } else if n as u64 > u64::from(self.limits.max_files) {
            Some(FailReason::LimitExceeded(format!(
                "more than {} files",
                self.limits.max_files
            )))
        } else {
            None
        };
        if let Some(r) = bad {
            self.end(io, TransferEvent::Failed(r), Phase::Aborted, false);
            return false;
        }
        // An empty name is the end-of-batch header on the wire, and a NUL ends the name early.
        if self.ymodem
            && self
                .queue
                .iter()
                .any(|f| f.meta.name.is_empty() || f.meta.name.contains('\0'))
        {
            let r = FailReason::Mismatch("a file name is empty or contains NUL".into());
            self.end(io, TransferEvent::Failed(r), Phase::Aborted, true);
            return false;
        }
        true
    }

    /// `b` cannot be an answer to the last EOT (or closing header) of a pipe that loses nothing.
    fn receiver_left(&self, b: u8) -> bool {
        let waiting = match self.state {
            SState::EotSent => self.reliable && !self.ymodem,
            SState::FinalHeaderSent => true,
            _ => false,
        };
        waiting && !matches!(b, ACK | NAK | CAN | CRC_CHAR | G_CHAR)
    }

    /// End the transfer: every block was acknowledged but the last EOT or the closing header got
    /// no answer. Reported as finished and not confirmed.
    fn finish_unanswered(&mut self, io: &mut Io) {
        self.file_over(io);
        let ev = self.batch.finished_unconfirmed();
        self.end(io, ev, Phase::Done, false);
    }

    /// When a lone `C` seen at `t` after the closing header counts as a request for it again: the line
    /// stayed quiet for [`REQUEST_QUIET`], and the header is at least [`FINAL_C_HOLD`] old. A receiver
    /// that dropped the header asks again only when its own timer runs out, seconds later; the first
    /// bytes of a shell prompt come at once, and the rest of a slow one (a prompt command that takes
    /// a moment) may follow later than the quiet time. Writing the header into a shell would be garbage.
    fn final_prompt_due(&self, t: Instant) -> Instant {
        let quiet = t + REQUEST_QUIET;
        let aged = self
            .resend_at
            .and_then(|r| (r + FINAL_C_HOLD).checked_sub(self.limits.retry_timeout));
        aged.map_or(quiet, |a| a.max(quiet))
    }

    fn resendable(&self) -> bool {
        matches!(
            self.state,
            SState::HeaderSent | SState::WaitAck | SState::EotSent | SState::FinalHeaderSent
        )
    }

    fn arm(&mut self, io: &Io) {
        self.last_write = Some(io.now);
        if self.state == SState::EotSent {
            self.eot_total = self.eot_total.saturating_add(1);
        }
        self.resend_at = Some(io.now + self.limits.retry_timeout);
    }

    /// Send block 0 of the next file, or the empty one that ends the batch.
    fn send_next_header(&mut self, io: &mut Io) {
        if self.skip_next {
            self.skip_next = false;
            if let Some(of) = self.queue.pop_front() {
                self.batch.start_file(io, &of.meta.name, of.meta.size, 0);
                self.batch.end_file(io, FileResult::Skipped);
            }
        }
        self.last.clear();
        match self.queue.pop_front() {
            Some(of) => {
                let m = &of.meta;
                self.batch.start_file(io, &m.name, m.size, 0);
                let mut h = m.name.as_bytes().to_vec();
                h.push(0);
                if let Some(s) = m.size {
                    h.extend_from_slice(s.to_string().as_bytes());
                    if let Some(t) = m.mtime.filter(|&t| t > 0) {
                        h.extend_from_slice(format!(" {t:o}").as_bytes());
                    }
                }
                let (hdr, size) = if h.len() <= 128 {
                    (SOH, 128)
                } else {
                    (STX, 1024)
                };
                push_frame(&mut self.last, hdr, 0, &h, size, 0, self.crc);
                self.cur = Some(SFile {
                    source: of.source,
                    ahead: Vec::new(),
                    eof: false,
                    sent: 0,
                    acked: 0,
                });
                self.state = SState::HeaderSent;
            }
            None => {
                push_frame(&mut self.last, SOH, 0, &[], 128, 0, self.crc);
                self.state = SState::FinalHeaderSent;
            }
        }
        io.out.extend_from_slice(&self.last);
        self.wrote_read = self.read_no;
        self.late_naks = 0;
        self.late_resent = false;
        self.eot_total = 0;
        self.blk = 1;
        self.eot_naks = 0;
        self.last_eot_nak = None;
        self.arm(io);
    }

    /// The receiver asked for data: XMODEM begins its one file, YMODEM sends block 0.
    fn begin_file(&mut self, io: &mut Io) {
        if self.ymodem {
            self.send_next_header(io);
        } else if let Some(of) = self.queue.pop_front() {
            self.batch.start_file(io, &of.meta.name, of.meta.size, 0);
            self.cur = Some(SFile {
                source: of.source,
                ahead: Vec::new(),
                eof: false,
                sent: 0,
                acked: 0,
            });
            self.blk = 1;
            self.state = SState::Data;
        }
    }

    fn file_over(&mut self, io: &mut Io) {
        if let Some(f) = self.cur.take() {
            let r = if self.skip_cur {
                FileResult::Skipped
            } else {
                FileResult::Done {
                    bytes: f.sent,
                    stored_as: None,
                }
            };
            self.batch.end_file(io, r);
        }
        self.skip_cur = false;
    }

    fn send_eot(&mut self, io: &mut Io) {
        self.resent_since_nak = false;
        io.out.push(EOT);
        self.last.clear();
        self.last.push(EOT);
        self.state = SState::EotSent;
        self.arm(io);
    }

    /// Frame the next block of data into the output. False when the transfer ended.
    fn data_block(&mut self, io: &mut Io) -> bool {
        let skip = self.skip_cur;
        let (crc, one_k) = (self.crc, self.kind == XmodemKind::OneK);
        let Some(f) = self.cur.as_mut() else {
            self.send_eot(io);
            return true;
        };
        if let Err(e) = f.fill() {
            self.abort(io, FailReason::Io(e.to_string()), true);
            return false;
        }
        if skip || f.ahead.is_empty() {
            self.send_eot(io);
            return true;
        }
        let big = one_k && crc && f.ahead.len() >= 1024;
        let n = if big { 1024 } else { f.ahead.len().min(128) };
        let (hdr, size) = if big { (STX, 1024) } else { (SOH, 128) };
        let pad = if self.ymodem { 0 } else { SUB };
        let chunk: Vec<u8> = f.ahead.drain(..n).collect();
        f.sent += n as u64;
        self.pending = n;
        self.last.clear();
        push_frame(&mut self.last, hdr, self.blk, &chunk, size, pad, crc);
        io.out.extend_from_slice(&self.last);
        true
    }

    fn resend(&mut self, io: &mut Io) {
        self.resent_since_nak = true;
        self.retries += 1;
        let cap = if self.state == SState::EotSent {
            self.limits.max_retries.min(2)
        } else {
            self.limits.max_retries
        };
        if self.retries > cap {
            self.abort(io, FailReason::TooManyErrors, true);
            return;
        }
        io.out.extend_from_slice(&self.last);
        self.arm(io);
    }

    /// The receiver's request is certain: begin.
    fn start_with(&mut self, io: &mut Io, kind: u8) {
        match kind {
            CRC_CHAR => self.crc = true,
            NAK => self.crc = false,
            _ => {
                self.crc = true;
                self.g = true;
            }
        }
        self.wd.touch(io.now);
        self.retries = 0;
        self.begin_file(io);
    }

    /// The receiver acknowledged the EOT: the file is stored.
    fn eot_acked(&mut self, io: &mut Io) {
        self.late_naks = 0;
        self.eot_acked_at = Some(io.now);
        self.late_nak_at = None;
        self.wd.touch(io.now);
        self.retries = 0;
        self.resend_at = None;
        self.file_over(io);
        if self.ymodem {
            self.state = SState::AwaitNextHeader;
        } else {
            let ev = self.batch.finished();
            self.end(io, ev, Phase::Done, false);
        }
    }

    fn on_byte(&mut self, io: &mut Io, b: u8) {
        if b == CAN {
            self.cans += 1;
            if self.cans >= 2 {
                self.abort(io, FailReason::RemoteCancelled(String::new()), false);
            }
            return;
        }
        self.cans = 0;
        match (self.state, b) {
            (SState::WaitStart, _) => {
                let is_request = matches!(b, CRC_CHAR | NAK) || (b == G_CHAR && self.ymodem);
                self.gate.byte(b, is_request, io.now);
            }
            (SState::HeaderSent | SState::FinalHeaderSent, ACK)
                if self.wrote_read == self.read_no =>
            {
                // Read together with the answer that made us write this header: it was on the line before
                // the header, so it is a duplicate (the receiver answered a duplicated EOT twice). For
                // the closing header it would end the batch before the receiver has seen the header.
            }
            (SState::HeaderSent, ACK) => {
                self.wd.touch(io.now);
                self.retries = 0;
                self.resend_at = None;
                self.state = SState::AwaitDataStart;
            }
            (SState::HeaderSent | SState::WaitAck | SState::FinalHeaderSent, NAK) => {
                if self.g {
                    self.abort(
                        io,
                        FailReason::Protocol("the receiver reported an error".into()),
                        true,
                    );
                } else {
                    self.resend(io);
                }
            }
            (SState::AwaitDataStart, CRC_CHAR | G_CHAR | NAK) => {
                self.wd.touch(io.now);
                // Streaming (G) is decided by the first prompt of the session only: a later `C` that
                // reads `G` (one bit apart) is a damaged prompt, and streaming to a receiver that
                // ACKs every block would stall the batch.
                self.state = SState::Data;
            }
            (SState::WaitAck, ACK) => {
                self.wd.touch(io.now);
                self.retries = 0;
                self.resend_at = None;
                self.blk = self.blk.wrapping_add(1);
                let n = self.pending as u64;
                self.pending = 0;
                if let Some(f) = self.cur.as_mut() {
                    f.acked += n;
                    let a = f.acked;
                    self.batch.progress(io, a);
                }
                self.state = SState::Data;
            }
            (SState::Data, NAK) if self.g => {
                self.abort(
                    io,
                    FailReason::Protocol("the receiver reported an error".into()),
                    true,
                );
            }
            (SState::EotSent, NAK) => {
                // The first NAK to an EOT is the protocol's own double check. A second NAK at once
                // is the receiver's timer repeating its prompt next to the answer to the EOT, not an
                // answer to the EOT we send next.
                // Only a repeat that came in the same read, or within [`NAK_DUP`] when no EOT was
                // repeated on a timer or by a second NAK since, counts as the same answer: a NAK
                // after that is the answer to an EOT we repeated, and dropping it would lose a retry.
                if self.last_eot_nak.is_some_and(|t| {
                    self.nak_read == self.read_no
                        || (!self.resent_since_nak && io.now.saturating_duration_since(t) < NAK_DUP)
                }) {
                    return;
                }
                self.last_eot_nak = Some(io.now);
                self.nak_read = self.read_no;
                self.eot_naks += 1;
                // A NAK soon after our write is (most likely) from a live receiver: the repeats that follow
                // are answers, not blind retries into a shell, so the cap on silent repeats starts over.
                // Line noise can look like a NAK, so the EOTs for one file are capped in all.
                if self.eot_total > self.limits.max_retries {
                    self.abort(io, FailReason::TooManyErrors, true);
                    return;
                }
                if self.last_write.is_some_and(|t| {
                    io.now.saturating_duration_since(t) <= self.limits.retry_timeout
                }) {
                    self.retries = 0;
                }

                if self.eot_naks > 1 {
                    self.resend(io);
                } else {
                    io.out.extend_from_slice(&self.last);
                    self.arm(io);
                }
            }
            (SState::EotSent, ACK) => self.eot_acked(io),
            (SState::EotSent, CRC_CHAR | G_CHAR)
                if self.ymodem
                    && self.cur.as_ref().is_some_and(|f| f.sent > 0)
                    && (self.eot_naks >= 1 || self.retries >= 1) =>
            {
                // A YMODEM receiver prompts for the next header only after it stored the file. Its
                // ACK was lost or damaged, and EOT was already repeated: take the prompt for both.
                self.eot_acked(io);
                if self.phase == Phase::Running && self.state == SState::AwaitNextHeader {
                    self.send_next_header(io);
                }
            }
            (SState::FinalHeaderSent, CRC_CHAR | G_CHAR) => {
                // The receiver asks for a header again: it did not take the closing one (it arrived
                // short and the receiver dropped it). Send it again, within the retry limit.
                self.resend(io);
            }
            (SState::AwaitNextHeader, CRC_CHAR | G_CHAR) => {
                self.wd.touch(io.now);
                self.send_next_header(io);
            }
            (SState::AwaitNextHeader, NAK) if self.ymodem && !self.g => {
                // The receiver prompts for a header with `C`. A NAK, again and again, is its answer to
                // the first EOT: the ACK we took for the EOT was a stale one. Send the EOT again (the
                // receiver answers one it already took with ACK and the prompt).
                let in_window = self.eot_acked_at.is_some_and(|t| {
                    io.now.saturating_duration_since(t) <= self.limits.retry_timeout * 2
                });
                if !in_window || self.late_resent {
                    return;
                }
                let fresh = self
                    .late_nak_at
                    .is_none_or(|t| io.now.saturating_duration_since(t) >= NAK_DUP);
                if !fresh {
                    return;
                }
                self.late_nak_at = Some(io.now);
                self.late_naks += 1;
                if self.late_naks >= 2 {
                    self.late_naks = 0;
                    self.retries = 0;
                    self.late_resent = true;
                    self.eot_naks = 0;
                    self.last_eot_nak = None;
                    self.send_eot(io);
                }
            }
            (SState::FinalHeaderSent, ACK) => {
                let ev = self.batch.finished();
                self.end(io, ev, Phase::Done, false);
            }
            _ => {}
        }
    }
}

impl Machine for Sender {
    fn protocol(&self) -> Protocol {
        self.protocol
    }

    fn input(&mut self, io: &mut Io, data: &[u8]) {
        if !self.ensure_begun(io) && self.phase == Phase::Running {
            return;
        }
        self.read_no += 1;
        let last_ack = data.iter().rposition(|&x| x == ACK);
        for (i, &b) in data.iter().enumerate() {
            if self.phase != Phase::Running {
                self.rest.extend_from_slice(&data[i..]);
                return;
            }
            if let Some((c, _)) = self.final_prompt.take()
                && self.receiver_left(b)
            {
                // The `C` was the start of text (a prompt such as `C:\>`), not a request.
                self.rest.push(c);
                self.finish_unanswered(io);
                self.rest.extend_from_slice(&data[i..]);
                return;
            }
            if self.state == SState::FinalHeaderSent && matches!(b, CRC_CHAR | G_CHAR) {
                match data.get(i + 1) {
                    None => {
                        // Ends the read: a request unless text follows soon (see `tick`).
                        self.final_prompt = Some((b, io.now));
                        continue;
                    }
                    Some(&nx) if self.receiver_left(nx) => {
                        self.finish_unanswered(io);
                        self.rest.extend_from_slice(&data[i..]);
                        return;
                    }
                    Some(_) => {}
                }
            }
            if self.receiver_left(b) {
                // Text where a one-byte answer was due: the receiver has exited without answering (lrz's
                // `rx` and `rb` were seen to) and this is the shell's. Every block was acknowledged, so
                // the file or batch is complete, and the text belongs to the terminal, not to us.
                self.finish_unanswered(io);
                self.rest.extend_from_slice(&data[i..]);
                return;
            }
            if self.state == SState::EotSent && b == NAK && last_ack.is_some_and(|p| p > i) {
                // A NAK (the receiver's own repeat of its prompt) right before the ACK of our EOT:
                // the ACK settles it; answering the NAK first would only burn a retry.
                continue;
            }
            self.on_byte(io, b);
        }
    }

    fn tick(&mut self, io: &mut Io) {
        if !self.ensure_begun(io) {
            return;
        }
        // Every file is acknowledged and only the closing empty header is unanswered. A receiver is
        // allowed to leave right after reading it (lrz's `rb` was seen to exit before its ACK reached
        // us); resending binary to a shell prompt would only do harm: the batch is complete.
        if self.state == SState::FinalHeaderSent
            && self
                .final_prompt
                .is_some_and(|(_, t)| io.now >= self.final_prompt_due(t))
        {
            self.final_prompt = None;
            self.resend(io);
            return;
        }
        if self.state == SState::FinalHeaderSent
            && self.resend_at.is_some_and(|t| io.now >= t + FINAL_GRACE)
        {
            self.finish_unanswered(io);
            return;
        }
        // The same for the EOT of a last file (XMODEM, or the last YMODEM file) on a pipe that loses
        // nothing: the receiver was seen to leave without answering (lrz's `rx`), and an EOT is Ctrl-D,
        // which logs a shell out when it arrives at a prompt. Every block was acknowledged: the file is
        // complete. Pipes that can lose bytes still retry (at most twice, see `resend`).
        if self.state == SState::EotSent
            && self.reliable
            && !self.ymodem
            && self.resend_at.is_some_and(|t| io.now >= t)
        {
            self.finish_unanswered(io);
            return;
        }
        if self.state == SState::WaitStart
            && let Some(kind) = self.gate.timer(io.now)
        {
            self.start_with(io, kind);
            return;
        }
        if self.wd.expired(io.now) {
            self.abort(io, FailReason::Stalled, true);
            return;
        }
        if self.resendable()
            && self.state != SState::FinalHeaderSent
            && self.resend_at.is_some_and(|t| io.now >= t)
        {
            self.resend(io);
        }
    }

    fn pump(&mut self, io: &mut Io) {
        if !self.ensure_begun(io) || self.state != SState::Data {
            return;
        }
        if self.g {
            let start = io.out.len();
            while self.phase == Phase::Running
                && self.state == SState::Data
                && io.out.len() - start < BURST
            {
                let before = io.out.len();
                if !self.data_block(io) {
                    return;
                }
                if self.state == SState::Data && io.out.len() > before {
                    // Streaming: no ACK is coming; the block is as good as acknowledged.
                    self.blk = self.blk.wrapping_add(1);
                    let n = self.pending as u64;
                    self.pending = 0;
                    if let Some(f) = self.cur.as_mut() {
                        f.acked += n;
                        let a = f.acked;
                        self.batch.progress(io, a);
                    }
                }
            }
        } else if self.data_block(io) && self.state == SState::Data {
            self.state = SState::WaitAck;
            self.arm(io);
        }
    }

    fn control(&mut self, io: &mut Io, c: Control) {
        if self.phase != Phase::Running {
            return;
        }
        match c {
            Control::Cancel => self.cancel(io),
            Control::Skip => {
                if self.cur.is_some() {
                    self.skip_cur = true;
                } else if self.ymodem {
                    self.skip_next = true;
                } else {
                    self.cancel(io);
                }
            }
            _ => {}
        }
    }

    fn deadline(&self) -> Option<Instant> {
        if self.phase != Phase::Running {
            return None;
        }
        let r = if self.resendable() {
            if self.state == SState::FinalHeaderSent {
                self.resend_at.map(|t| t + FINAL_GRACE)
            } else {
                self.resend_at
            }
        } else {
            None
        };
        let r = earliest(r, self.final_prompt.map(|(_, t)| self.final_prompt_due(t)));
        let g = if self.state == SState::WaitStart {
            self.gate.deadline()
        } else {
            None
        };
        earliest(earliest(Some(self.wd.deadline()), r), g)
    }

    fn phase(&self) -> Phase {
        self.phase
    }

    fn take_rest(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.rest)
    }

    fn wants_pump(&self) -> bool {
        self.phase == Phase::Running && self.state == SState::Data
    }
}

// ================================================================================================
// Tests
// ================================================================================================

#[cfg(test)]
mod tests {
    use super::super::testkit::*;
    use super::*;

    const ALL: [Protocol; 5] = [
        Protocol::Xmodem(XmodemKind::Checksum),
        Protocol::Xmodem(XmodemKind::Crc),
        Protocol::Xmodem(XmodemKind::OneK),
        Protocol::Ymodem { g: false },
        Protocol::Ymodem { g: true },
    ];
    const SIZES: [usize; 9] = [0, 1, 127, 128, 129, 1023, 1024, 1025, 100_000];

    fn kind_of(p: Protocol) -> XmodemKind {
        match p {
            Protocol::Xmodem(k) => k,
            _ => XmodemKind::OneK,
        }
    }

    fn pair(p: Protocol, files: Vec<OutFile>, sink: &MemSink, limits: Limits) -> Sim {
        let now = Instant::now();
        let s = Sender::new(p, kind_of(p), PipeProps::CLEAN, limits.clone(), files, now);
        let r = Receiver::new(
            p,
            kind_of(p),
            PipeProps::CLEAN,
            limits,
            Box::new(sink.clone()),
            now,
        );
        Sim::new(Box::new(s), Box::new(r), Chunking::Whole)
    }

    fn with_chunking(p: Protocol, files: Vec<OutFile>, sink: &MemSink, ch: Chunking) -> Sim {
        let mut sim = pair(p, files, sink, Limits::default());
        sim_set_chunking(&mut sim, ch);
        sim
    }

    fn sim_set_chunking(sim: &mut Sim, ch: Chunking) {
        // Rebuild with the requested chunking, keeping the machines.
        let a = std::mem::replace(&mut sim.a.m, Box::new(Dummy));
        let b = std::mem::replace(&mut sim.b.m, Box::new(Dummy));
        *sim = Sim::new(a, b, ch);
    }

    #[test]
    fn a_lost_final_ack_does_not_fail_a_complete_batch() {
        // The receiver may leave right after the closing empty header, before its ACK reaches us.
        let p = Protocol::Ymodem { g: false };
        let files = || {
            vec![
                MemSource::file("a", data(300, 1)),
                MemSource::file("b", data(5, 2)),
            ]
        };
        let mut sim = with_chunking(p, files(), &MemSink::new(), Chunking::Whole);
        let total = sim.run(1_000_000).b_to_a;
        let sink = MemSink::new();
        let mut sim = with_chunking(p, files(), &sink, Chunking::Whole).faults_b_to_a(Faults {
            die_after: total - 1,
            ..Faults::default()
        });
        let o = sim.run(1_000_000);
        assert!(!o.stuck);
        assert!(
            matches!(
                final_event(&o.a_events),
                Some(TransferEvent::Finished { files_ok: 2, .. })
            ),
            "{:?}",
            final_event(&o.a_events)
        );
        assert_eq!(sink.taken().len(), 2);
        // And it ended within one retry period, not after the stall timeout.
        assert!(
            o.elapsed < Limits::default().stall_timeout,
            "{:?}",
            o.elapsed
        );
    }

    #[test]
    fn an_unanswered_eot_never_reaches_a_shell_twice() {
        // EOT is Ctrl-D: sent to a shell prompt (the receiver having left) it logs the shell out.
        let p = Protocol::Xmodem(XmodemKind::Crc);
        let run = |props: PipeProps, die: Option<usize>| {
            let now = Instant::now();
            let s = Sender::new(
                p,
                kind_of(p),
                props,
                Limits::default(),
                vec![MemSource::file("a", data(200, 1))],
                now,
            );
            let r = Receiver::new(
                p,
                kind_of(p),
                PipeProps::CLEAN,
                Limits::default(),
                Box::new(MemSink::new()),
                now,
            );
            let mut sim = Sim::new(Box::new(s), Box::new(r), Chunking::Whole);
            if let Some(d) = die {
                sim = sim.faults_b_to_a(Faults {
                    die_after: d,
                    ..Faults::default()
                });
            }
            sim.run(1_000_000)
        };
        let clean = run(PipeProps::CLEAN, None);
        assert!(!clean.stuck);
        // The receiver answers everything except the EOTs: its output stops after the last block's ACK.
        let dead = clean.b_to_a - 2;
        // A pipe that loses nothing: no EOT is repeated; every block was acknowledged, so the file counts.
        let o = run(PipeProps::CLEAN, Some(dead));
        assert!(
            matches!(
                final_event(&o.a_events),
                Some(TransferEvent::Finished {
                    files_ok: 1,
                    confirmed: false,
                    ..
                })
            ),
            "{:?}",
            final_event(&o.a_events)
        );
        assert!(
            o.a_to_b < clean.a_to_b,
            "one EOT only: {} vs {}",
            o.a_to_b,
            clean.a_to_b
        );
        // A pipe that can lose bytes retries, but at most twice.
        let o = run(PipeProps::CAUTIOUS, Some(dead));
        assert!(
            matches!(
                final_event(&o.a_events),
                Some(TransferEvent::Failed(FailReason::TooManyErrors))
            ),
            "{:?}",
            final_event(&o.a_events)
        );
        // Clean: blocks + 2 EOT; here: blocks + 3 EOT (the first and two retries) + the CAN CAN of the abort.
        assert!(
            o.a_to_b <= clean.a_to_b + 3,
            "{} vs {}",
            o.a_to_b,
            clean.a_to_b
        );
    }

    struct Dummy;
    impl Machine for Dummy {
        fn protocol(&self) -> Protocol {
            Protocol::Zmodem
        }
        fn input(&mut self, _: &mut Io, _: &[u8]) {}
        fn tick(&mut self, _: &mut Io) {}
        fn pump(&mut self, _: &mut Io) {}
        fn control(&mut self, _: &mut Io, _: Control) {}
        fn deadline(&self) -> Option<Instant> {
            None
        }
        fn phase(&self) -> Phase {
            Phase::Done
        }
        fn take_rest(&mut self) -> Vec<u8> {
            Vec::new()
        }
        fn wants_pump(&self) -> bool {
            false
        }
    }

    fn data(n: usize, seed: u64) -> Vec<u8> {
        Rng::new(seed).bytes(n)
    }

    fn assert_clean_roundtrip(p: Protocol, n: usize, ch: Chunking) {
        let orig = data(n, 42 + n as u64);
        let sink = MemSink::new();
        let mut sim = with_chunking(p, vec![MemSource::file("a b.bin", orig.clone())], &sink, ch);
        let o = sim.run(60_000_000);
        let label = format!("{p} n={n} {ch:?}");
        assert!(!o.stuck, "{label}: stuck");
        assert_eq!(final_count(&o.a_events), 1, "{label}");
        assert_eq!(final_count(&o.b_events), 1, "{label}");
        assert!(
            matches!(
                final_event(&o.a_events),
                Some(TransferEvent::Finished {
                    files_ok: 1,
                    confirmed: true,
                    ..
                })
            ),
            "{label}: sender {:?}",
            final_event(&o.a_events)
        );
        assert!(
            matches!(
                final_event(&o.b_events),
                Some(TransferEvent::Finished { files_ok: 1, .. })
            ),
            "{label}: receiver {:?}",
            final_event(&o.b_events)
        );
        let got = sink.taken();
        assert_eq!(got.len(), 1, "{label}");
        assert!(got[0].complete, "{label}");
        if matches!(p, Protocol::Ymodem { .. }) {
            assert_eq!(got[0].meta.name, "a b.bin");
            assert_eq!(got[0].meta.size, Some(n as u64));
            assert_eq!(got[0].meta.mtime, Some(1_700_000_000));
            assert_eq!(got[0].data, orig, "{label}");
        } else {
            assert_eq!(got[0].meta.name, XMODEM_NAME);
            let blocks = n.div_ceil(128) * 128;
            assert_eq!(got[0].data.len(), blocks, "{label}");
            assert_eq!(&got[0].data[..n], &orig[..], "{label}");
            assert!(got[0].data[n..].iter().all(|&b| b == SUB), "{label}");
        }
    }

    #[test]
    fn roundtrip_all_variants_sizes_and_chunkings() {
        for p in ALL {
            for n in SIZES {
                for ch in [
                    Chunking::Whole,
                    Chunking::Bytes,
                    Chunking::Random {
                        seed: 3 + n as u64,
                        max: 300,
                    },
                ] {
                    assert_clean_roundtrip(p, n, ch);
                }
            }
        }
    }

    #[test]
    fn checksum_wire_vector() {
        // XMODEM, checksum: after the receiver's NAK the sender emits SOH 01 FE, "A" padded with
        // 127 x 0x1A, and the byte sum mod 256: 0x41 + 127 * 0x1A = 3367 = 13 * 256 + 39 = 0x27.
        let now = Instant::now();
        let mut s = Sender::new(
            Protocol::Xmodem(XmodemKind::Checksum),
            XmodemKind::Checksum,
            PipeProps::CLEAN,
            Limits::default(),
            vec![MemSource::file("x", b"A".to_vec())],
            now,
        );
        let (mut out, mut ev) = (Vec::new(), Vec::new());
        // The receiver's NAK, repeated after a pause, as a real one does.
        let now = now + Duration::from_secs(1);
        let mut io = Io {
            out: &mut out,
            events: &mut ev,
            now,
        };
        s.input(&mut io, &[NAK]);
        io.now = now + Duration::from_secs(3);
        s.input(&mut io, &[NAK]);
        io.now = now + Duration::from_secs(4);
        s.tick(&mut io);
        s.pump(&mut io);
        let now = io.now;
        let mut want = vec![SOH, 0x01, 0xFE, b'A'];
        want.extend(std::iter::repeat_n(SUB, 127));
        want.push(0x27);
        assert_eq!(out, want);
        // EOT after the ACK.
        out.clear();
        let mut io = Io {
            out: &mut out,
            events: &mut ev,
            now,
        };
        s.input(&mut io, &[ACK]);
        s.pump(&mut io);
        assert_eq!(out, [EOT]);
    }

    #[test]
    fn crc_wire_vector_and_receiver_accepts_it() {
        // A block of 128 zero bytes has CRC-16 0x0000 (the register stays 0): SOH 01 FE 00*128 00 00.
        let mut blk = vec![SOH, 0x01, 0xFE];
        blk.extend(std::iter::repeat_n(0u8, 128));
        blk.extend_from_slice(&[0, 0]);
        let sink = MemSink::new();
        let now = Instant::now();
        let mut r = Receiver::new(
            Protocol::Xmodem(XmodemKind::Crc),
            XmodemKind::Crc,
            PipeProps::CLEAN,
            Limits::default(),
            Box::new(sink.clone()),
            now,
        );
        let mut h = Harness::new(now);
        h.pump(&mut r);
        assert_eq!(h.take_out(), [b'C']);
        h.input(&mut r, &blk);
        assert_eq!(h.take_out(), [ACK]);
        h.input(&mut r, &[EOT]);
        assert_eq!(h.take_out(), [NAK]);
        h.input(&mut r, &[EOT, b'$', b' ']);
        assert_eq!(h.take_out(), [ACK]);
        assert_eq!(r.phase(), Phase::Done);
        assert_eq!(r.take_rest(), b"$ ");
        let got = sink.taken();
        assert_eq!(got[0].data, vec![0u8; 128]);
        // The sender produces the same bytes with a known CRC: "123456789" padded with SUB.
        let mut s = Sender::new(
            Protocol::Xmodem(XmodemKind::Crc),
            XmodemKind::Crc,
            PipeProps::CLEAN,
            Limits::default(),
            vec![MemSource::file("x", b"123456789".to_vec())],
            now,
        );
        let mut h = Harness::new(now);
        h.start(&mut s, b'C');
        h.pump(&mut s);
        let out = h.take_out();
        assert_eq!(&out[..3], [SOH, 1, 0xFE]);
        let c = crc16_xmodem(&out[3..131]);
        assert_eq!(out[131..], c.to_be_bytes());
        // And the check value of the CRC itself is the published one.
        assert_eq!(crc16_xmodem(b"123456789"), 0x31C3);
    }

    /// Drive one machine by hand.
    struct Harness {
        out: Vec<u8>,
        ev: Vec<TransferEvent>,
        now: Instant,
    }
    impl Harness {
        fn new(now: Instant) -> Harness {
            Harness {
                out: Vec::new(),
                ev: Vec::new(),
                now,
            }
        }
        fn io(&mut self) -> Io<'_> {
            Io {
                out: &mut self.out,
                events: &mut self.ev,
                now: self.now,
            }
        }
        fn input(&mut self, m: &mut dyn Machine, d: &[u8]) {
            let mut io = self.io();
            m.input(&mut io, d);
        }
        /// The receiver's request, twice and standing alone, as a real one repeats it.
        fn start(&mut self, m: &mut dyn Machine, b: u8) {
            for _ in 0..2 {
                self.input(m, &[b]);
                self.now += Duration::from_millis(300);
                self.tick(m);
            }
        }
        fn pump(&mut self, m: &mut dyn Machine) {
            let mut io = self.io();
            m.pump(&mut io);
        }
        fn tick(&mut self, m: &mut dyn Machine) {
            let mut io = self.io();
            m.tick(&mut io);
        }
        fn control(&mut self, m: &mut dyn Machine, c: Control) {
            let mut io = self.io();
            m.control(&mut io, c);
        }
        fn take_out(&mut self) -> Vec<u8> {
            std::mem::take(&mut self.out)
        }
        fn finals(&self) -> Vec<&TransferEvent> {
            self.ev
                .iter()
                .filter(|e| {
                    matches!(
                        e,
                        TransferEvent::Finished { .. }
                            | TransferEvent::Cancelled { .. }
                            | TransferEvent::Failed(_)
                    )
                })
                .collect()
        }
    }

    fn rx(p: Protocol, limits: Limits) -> (Receiver, MemSink, Harness) {
        let sink = MemSink::new();
        let now = Instant::now();
        let r = Receiver::new(
            p,
            kind_of(p),
            PipeProps::CLEAN,
            limits,
            Box::new(sink.clone()),
            now,
        );
        (r, sink, Harness::new(now))
    }

    fn block(num: u8, payload: &[u8], crc: bool, pad: u8) -> Vec<u8> {
        let mut v = Vec::new();
        push_frame(&mut v, SOH, num, payload, 128, pad, crc);
        v
    }

    fn header_block(name: &[u8], info: &str) -> Vec<u8> {
        let mut h = name.to_vec();
        h.push(0);
        h.extend_from_slice(info.as_bytes());
        block(0, &h, true, 0)
    }

    #[test]
    fn ymodem_batch_of_three() {
        let files = vec![
            (b"my file.txt".to_vec(), data(5, 1)),
            ("日本語 🐈.bin".as_bytes().to_vec(), data(1500, 2)),
            (b"empty".to_vec(), Vec::new()),
        ];
        for g in [false, true] {
            for ch in [
                Chunking::Whole,
                Chunking::Bytes,
                Chunking::Random { seed: 9, max: 200 },
            ] {
                let sink = MemSink::new();
                let outs = files
                    .iter()
                    .map(|(n, d)| {
                        let mut f = MemSource::file(&String::from_utf8_lossy(n), d.clone());
                        f.meta.mtime = Some(1_234_567_890);
                        f
                    })
                    .collect();
                let mut sim = with_chunking(Protocol::Ymodem { g }, outs, &sink, ch);
                let o = sim.run(10_000_000);
                assert!(!o.stuck);
                assert!(
                    matches!(
                        final_event(&o.a_events),
                        Some(TransferEvent::Finished { files_ok: 3, .. })
                    ),
                    "{:?}",
                    final_event(&o.a_events)
                );
                assert!(matches!(
                    final_event(&o.b_events),
                    Some(TransferEvent::Finished {
                        files_ok: 3,
                        files_failed: 0,
                        ..
                    })
                ));
                let got = sink.taken();
                assert_eq!(got.len(), 3);
                for (g, (n, d)) in got.iter().zip(&files) {
                    assert_eq!(g.meta.name.as_bytes(), &n[..]);
                    assert_eq!(&g.data, d);
                    assert_eq!(g.meta.size, Some(d.len() as u64));
                    assert_eq!(g.meta.mtime, Some(1_234_567_890));
                }
                let done: Vec<_> = o
                    .b_events
                    .iter()
                    .filter(|e| matches!(e, TransferEvent::FileDone { .. }))
                    .collect();
                assert_eq!(done.len(), 3);
            }
        }
    }

    #[test]
    fn faults_never_deliver_wrong_data() {
        let orig = data(20_000, 5);
        let mut completed = 0;
        for p in [
            Protocol::Xmodem(XmodemKind::Crc),
            Protocol::Xmodem(XmodemKind::OneK),
            Protocol::Xmodem(XmodemKind::Checksum),
            Protocol::Ymodem { g: false },
            Protocol::Ymodem { g: true },
        ] {
            for seed in 1..=12u64 {
                let sink = MemSink::new();
                // Rates per protocol: about one damaged block in five for the 128-byte kinds,
                // fewer errors per byte for 1K blocks, and almost none for the streaming kind,
                // which gives up at the first error by design.
                let k = match p {
                    Protocol::Xmodem(XmodemKind::Crc | XmodemKind::Checksum) => 10,
                    Protocol::Ymodem { g: true } => 1,
                    _ => 2,
                };
                let faults = |s| Faults {
                    drop_ppm: 40 * k,
                    corrupt_ppm: 80 * k,
                    garbage_ppm: 20 * k,
                    seed: s,
                    ..Faults::default()
                };
                let mut sim = pair(
                    p,
                    vec![MemSource::file("f", orig.clone())],
                    &sink,
                    Limits::default(),
                )
                .faults_a_to_b(faults(seed))
                .faults_b_to_a(faults(seed + 100));
                let o = sim.run(5_000_000);
                assert!(!o.stuck, "{p} seed {seed}: stuck");
                assert!(
                    o.elapsed < Duration::from_secs(3600),
                    "{p} seed {seed}: {:?}",
                    o.elapsed
                );
                assert_eq!(final_count(&o.b_events), 1, "{p} seed {seed}");
                if std::env::var("XM_DEBUG").is_ok() {
                    eprintln!(
                        "{p} seed {seed}: sender {:?} receiver {:?} t={:?}",
                        final_event(&o.a_events),
                        final_event(&o.b_events),
                        o.elapsed
                    );
                }
                for f in sink.taken() {
                    // The one-byte checksum misses about 1 in 256 damaged blocks (a dropped byte
                    // plus a garbage byte can even cancel out): only bounded time is asserted for it.
                    if f.complete && p != Protocol::Xmodem(XmodemKind::Checksum) {
                        completed += 1;
                        assert_eq!(
                            &f.data[..orig.len().min(f.data.len())],
                            &orig[..orig.len().min(f.data.len())],
                            "{p} seed {seed}: wrong bytes"
                        );
                        if matches!(p, Protocol::Ymodem { .. }) {
                            assert_eq!(f.data, orig, "{p} seed {seed}");
                        } else {
                            assert!(
                                f.data.len() >= orig.len(),
                                "{p} seed {seed}: short {} of {}",
                                f.data.len(),
                                orig.len()
                            );
                        }
                    }
                }
            }
        }
        assert!(
            completed > 15,
            "faults were mild enough that many runs should complete: {completed}"
        );
    }

    #[test]
    fn dead_link_ends_in_bounded_time() {
        let sink = MemSink::new();
        let mut sim = pair(
            Protocol::Ymodem { g: false },
            vec![MemSource::file("f", data(50_000, 8))],
            &sink,
            Limits::default(),
        )
        .faults_b_to_a(Faults {
            die_after: 5,
            ..Faults::default()
        });
        let o = sim.run(1_000_000);
        assert!(!o.stuck);
        assert!(matches!(
            final_event(&o.a_events),
            Some(TransferEvent::Failed(_))
        ));
        assert!(o.elapsed <= Duration::from_secs(120));
    }

    // ---- hostile peers ----

    #[test]
    fn garbage_flood_ends_the_transfer() {
        let (mut r, _s, mut h) = rx(Protocol::Xmodem(XmodemKind::Crc), Limits::default());
        h.pump(&mut r);
        h.take_out();
        for _ in 0..50 {
            h.input(&mut r, &[0xAA; 4096]);
        }
        assert_eq!(r.phase(), Phase::Aborted);
        assert!(matches!(
            h.finals()[0],
            TransferEvent::Failed(FailReason::Protocol(_))
        ));
        assert_eq!(h.take_out(), [CAN, CAN]);
        // The rest of the flood is handed back, not eaten.
        assert!(!r.take_rest().is_empty());
    }

    #[test]
    fn endless_eot_is_bounded() {
        let (mut r, _s, mut h) = rx(Protocol::Ymodem { g: false }, Limits::default());
        h.pump(&mut r);
        h.take_out();
        for _ in 0..1000 {
            h.input(&mut r, &[EOT]);
        }
        assert_eq!(r.phase(), Phase::Aborted);
        assert!(matches!(
            h.finals()[0],
            TransferEvent::Failed(FailReason::TooManyErrors)
        ));
        // XMODEM: NAK, ACK, done; the other EOTs are the terminal's.
        let (mut r, _s, mut h) = rx(Protocol::Xmodem(XmodemKind::Crc), Limits::default());
        h.pump(&mut r);
        h.input(&mut r, &[EOT; 10]);
        assert_eq!(r.phase(), Phase::Done);
        assert_eq!(r.take_rest(), vec![EOT; 8]);
    }

    #[test]
    fn oversize_announced_size_and_real_overflow() {
        let (mut r, sink, mut h) = rx(Protocol::Ymodem { g: false }, Limits::default());
        h.pump(&mut r);
        h.take_out();
        h.input(&mut r, &header_block(b"big", "1000000000000 0"));
        assert!(
            matches!(
                h.finals()[0],
                TransferEvent::Failed(FailReason::LimitExceeded(_))
            ),
            "{:?}",
            h.finals()
        );
        assert_eq!(h.take_out(), [CAN, CAN]);
        assert!(sink.taken().is_empty());
        // XMODEM: size unknown; the cap applies to what arrives.
        let (mut r, sink, mut h) = rx(
            Protocol::Xmodem(XmodemKind::Crc),
            Limits {
                max_file_bytes: 1000,
                ..Limits::default()
            },
        );
        h.pump(&mut r);
        let mut n = 1u8;
        while r.phase() == Phase::Running && n < 40 {
            h.input(&mut r, &block(n, &[7; 128], true, SUB));
            n += 1;
        }
        assert!(
            matches!(
                h.finals()[0],
                TransferEvent::Failed(FailReason::LimitExceeded(_))
            ),
            "{:?}",
            h.finals()
        );
        assert!(n <= 10, "stopped after {n} blocks");
        assert!(
            sink.taken()
                .iter()
                .all(|f| !f.complete && f.data.len() <= 1000)
        );
        // YMODEM: announces 10 bytes, sends and sends.
        let (mut r, _s, mut h) = rx(Protocol::Ymodem { g: false }, Limits::default());
        h.pump(&mut r);
        h.input(&mut r, &header_block(b"liar", "10 0"));
        let mut n = 1u8;
        while r.phase() == Phase::Running && n < 40 {
            h.input(&mut r, &block(n, &[7; 128], true, 0));
            n += 1;
        }
        assert!(
            matches!(
                h.finals()[0],
                TransferEvent::Failed(FailReason::Protocol(_))
            ),
            "{:?}",
            h.finals()
        );
        assert!(n < 12);
    }

    #[test]
    fn batch_limits() {
        let (mut r, _s, mut h) = rx(
            Protocol::Ymodem { g: false },
            Limits {
                max_files: 2,
                ..Limits::default()
            },
        );
        h.pump(&mut r);
        for i in 0..3 {
            if r.phase() != Phase::Running {
                break;
            }
            h.input(&mut r, &header_block(format!("f{i}").as_bytes(), "1 0"));
            h.input(&mut r, &block(1, b"x", true, 0));
            h.input(&mut r, &[EOT]);
            h.input(&mut r, &[EOT]);
        }
        assert!(
            matches!(
                h.finals()[0],
                TransferEvent::Failed(FailReason::LimitExceeded(_))
            ),
            "{:?}",
            h.finals()
        );
        let (mut r, _s, mut h) = rx(
            Protocol::Ymodem { g: false },
            Limits {
                max_batch_bytes: 100,
                ..Limits::default()
            },
        );
        h.pump(&mut r);
        h.input(&mut r, &header_block(b"f", "500 0"));
        assert!(matches!(
            h.finals()[0],
            TransferEvent::Failed(FailReason::LimitExceeded(_))
        ));
    }

    #[test]
    fn hostile_names_are_sanitised_or_refused() {
        let (mut r, sink, mut h) = rx(Protocol::Ymodem { g: false }, Limits::default());
        h.pump(&mut r);
        h.input(&mut r, &header_block(b"../../etc/passwd", "3 0"));
        h.input(&mut r, &block(1, b"abc", true, 0));
        h.input(&mut r, &[EOT]);
        h.input(&mut r, &[EOT]);
        // A name with nothing safe in it: refused, protocol continues, data discarded.
        h.input(&mut r, &header_block(b"..", "3 0"));
        h.input(&mut r, &block(1, b"xyz", true, 0));
        h.input(&mut r, &[EOT]);
        h.input(&mut r, &[EOT]);
        h.input(&mut r, &header_block(b"", ""));
        assert_eq!(r.phase(), Phase::Done);
        let got = sink.taken();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].meta.name, "passwd");
        assert_eq!(got[0].data, b"abc");
        assert!(h.ev.iter().any(|e| matches!(
            e,
            TransferEvent::FileDone {
                result: FileResult::Failed(FailReason::BadName(_)),
                ..
            }
        )));
        assert!(matches!(
            h.finals()[0],
            TransferEvent::Finished {
                files_ok: 1,
                files_failed: 1,
                ..
            }
        ));
    }

    #[test]
    fn duplicate_blocks_are_stored_once_and_jumps_abort() {
        let (mut r, sink, mut h) = rx(Protocol::Xmodem(XmodemKind::Crc), Limits::default());
        h.pump(&mut r);
        h.take_out();
        let b1 = block(1, b"one", true, SUB);
        h.input(&mut r, &b1);
        h.input(&mut r, &b1);
        assert_eq!(h.take_out(), [ACK, ACK]);
        h.input(&mut r, &block(2, b"two", true, SUB));
        h.take_out();
        h.input(&mut r, &[EOT]);
        h.input(&mut r, &[EOT]);
        let got = sink.taken();
        assert_eq!(got[0].data.len(), 256);
        assert_eq!(&got[0].data[..3], b"one");
        assert_eq!(&got[0].data[128..131], b"two");
        // A jump.
        let (mut r, sink, mut h) = rx(Protocol::Xmodem(XmodemKind::Crc), Limits::default());
        h.pump(&mut r);
        h.take_out();
        h.input(&mut r, &block(1, b"one", true, SUB));
        h.take_out();
        h.input(&mut r, &block(5, b"jump", true, SUB));
        assert!(matches!(
            h.finals()[0],
            TransferEvent::Failed(FailReason::Protocol(_))
        ));
        assert_eq!(h.take_out(), [CAN, CAN]);
        assert!(sink.taken().iter().all(|f| !f.complete));
    }

    #[test]
    fn bad_crc_is_nakked_and_retried_to_a_limit() {
        let (mut r, _s, mut h) = rx(
            Protocol::Xmodem(XmodemKind::Crc),
            Limits {
                max_retries: 3,
                ..Limits::default()
            },
        );
        h.pump(&mut r);
        h.take_out();
        let mut bad = block(1, b"x", true, SUB);
        let l = bad.len();
        bad[l - 1] ^= 1;
        h.input(&mut r, &bad);
        // The NAK waits until the line has been quiet: the rest of a cut frame may still arrive.
        assert!(h.take_out().is_empty());
        h.now += BAD_FRAME_QUIET;
        h.tick(&mut r);
        assert_eq!(h.take_out(), [NAK]);
        h.input(&mut r, &block(1, b"x", true, SUB));
        assert_eq!(h.take_out(), [ACK]);
        for _ in 0..4 {
            h.input(&mut r, &bad.clone());
            h.now += BAD_FRAME_QUIET;
            h.tick(&mut r);
        }
        assert!(matches!(
            h.finals()[0],
            TransferEvent::Failed(FailReason::TooManyErrors)
        ));
    }

    #[test]
    fn remote_can_aborts_even_split_across_chunks() {
        // Two CAN and then silence (what this crate's own sender sends), in one piece or split.
        for split in [false, true] {
            let (mut r, _s, mut h) = rx(Protocol::Xmodem(XmodemKind::Crc), Limits::default());
            h.pump(&mut r);
            h.take_out();
            if split {
                h.input(&mut r, &[CAN]);
                h.input(&mut r, &[CAN]);
            } else {
                h.input(&mut r, &[CAN, CAN]);
            }
            // Silence decides it: nothing follows the run.
            assert_eq!(r.phase(), Phase::Running);
            h.now += CAN_QUIET;
            h.tick(&mut r);
            assert_eq!(r.phase(), Phase::Aborted);
            assert!(matches!(
                h.finals()[0],
                TransferEvent::Failed(FailReason::RemoteCancelled(_))
            ));
            assert!(h.take_out().is_empty(), "a remote cancel is not answered");
        }
        // What lrz and sz send: eight CAN and eight backspaces. Ends at once; the backspaces are
        // the terminal's.
        let (mut r, _s, mut h) = rx(Protocol::Xmodem(XmodemKind::Crc), Limits::default());
        h.pump(&mut r);
        h.take_out();
        let mut cancel = vec![CAN; 8];
        cancel.extend_from_slice(&[8; 8]);
        h.input(&mut r, &cancel);
        assert_eq!(r.phase(), Phase::Aborted);
        assert_eq!(r.take_rest(), [8; 8]);
        // A single CAN between frames is noise, and so are two followed by data (0x18 bytes met
        // while hunting for a frame start).
        let (mut r, _s, mut h) = rx(Protocol::Xmodem(XmodemKind::Crc), Limits::default());
        h.pump(&mut r);
        h.input(&mut r, &[CAN, b'q', CAN]);
        assert_eq!(r.phase(), Phase::Running);
        h.input(&mut r, &[CAN, CAN, b'q']);
        h.now += CAN_QUIET;
        h.tick(&mut r);
        assert_eq!(r.phase(), Phase::Running);
        // Two CAN at a frame boundary followed by text are a cancel (a bootloader's "CAN CAN Aborted"):
        // at once when the text goes on for [`CAN_TEXT`] bytes, or when the line goes quiet.
        // (Replaces: "a cancel at once, whatever follows".)
        for cans in [2usize, 3, 4, 5, 9] {
            let (mut r, _s, mut h) = rx(Protocol::Xmodem(XmodemKind::Crc), Limits::default());
            h.pump(&mut r);
            h.take_out();
            let mut v = vec![CAN; cans];
            v.extend_from_slice(b"Aborted\r\n> ");
            h.input(&mut r, &v);
            assert_eq!(r.phase(), Phase::Aborted, "{cans} CAN then text");
            assert_eq!(r.take_rest(), b"Aborted\r\n> ");
        }
        let (mut r, _s, mut h) = rx(Protocol::Xmodem(XmodemKind::Crc), Limits::default());
        h.pump(&mut r);
        h.input(&mut r, &[CAN, CAN, b'q']);
        assert_eq!(r.phase(), Phase::Running);
        h.now += CAN_QUIET;
        h.tick(&mut r);
        assert_eq!(r.phase(), Phase::Aborted);
        assert_eq!(r.take_rest(), b"q");
    }

    #[test]
    fn local_cancel_sends_exactly_two_can() {
        let (mut r, _s, mut h) = rx(Protocol::Ymodem { g: false }, Limits::default());
        h.pump(&mut r);
        h.take_out();
        h.control(&mut r, Control::Cancel);
        assert_eq!(h.take_out(), [CAN, CAN]);
        assert!(matches!(
            h.finals()[0],
            TransferEvent::Cancelled { by_user: true }
        ));
        h.control(&mut r, Control::Cancel);
        h.tick(&mut r);
        assert_eq!(h.finals().len(), 1);
        assert!(h.take_out().is_empty());
        // Sender.
        let now = Instant::now();
        let mut s = Sender::new(
            Protocol::Xmodem(XmodemKind::Crc),
            XmodemKind::Crc,
            PipeProps::CLEAN,
            Limits::default(),
            vec![MemSource::file("a", vec![1; 500])],
            now,
        );
        let mut h = Harness::new(now);
        h.start(&mut s, b'C');
        h.pump(&mut s);
        h.take_out();
        h.control(&mut s, Control::Cancel);
        assert_eq!(h.take_out(), [CAN, CAN]);
        assert!(matches!(
            h.finals()[0],
            TransferEvent::Cancelled { by_user: true }
        ));
        assert!(h.ev.iter().any(|e| matches!(
            e,
            TransferEvent::FileDone {
                result: FileResult::Failed(_),
                ..
            }
        )));
    }

    #[test]
    fn receiver_skip_discards_the_current_file_and_continues() {
        let (mut r, sink, mut h) = rx(Protocol::Ymodem { g: false }, Limits::default());
        h.pump(&mut r);
        h.input(&mut r, &header_block(b"a", "300 0"));
        h.input(&mut r, &block(1, &[1; 128], true, 0));
        h.control(&mut r, Control::Skip);
        h.input(&mut r, &block(2, &[2; 128], true, 0));
        h.input(&mut r, &block(3, &[3; 44], true, 0));
        h.input(&mut r, &[EOT]);
        h.input(&mut r, &[EOT]);
        h.input(&mut r, &header_block(b"b", "2 0"));
        h.input(&mut r, &block(1, b"hi", true, 0));
        h.input(&mut r, &[EOT]);
        h.input(&mut r, &[EOT]);
        h.input(&mut r, &header_block(b"", ""));
        assert_eq!(r.phase(), Phase::Done);
        assert!(matches!(
            h.finals()[0],
            TransferEvent::Finished {
                files_ok: 1,
                files_skipped: 1,
                ..
            }
        ));
        let got = sink.taken();
        assert!(!got[0].complete);
        assert_eq!(got[1].data, b"hi");
        // Skip before a file: the next one is skipped without being opened for writing.
        let (mut r, sink, mut h) = rx(Protocol::Ymodem { g: false }, Limits::default());
        h.pump(&mut r);
        h.control(&mut r, Control::Skip);
        h.input(&mut r, &header_block(b"a", "2 0"));
        h.input(&mut r, &block(1, b"hi", true, 0));
        h.input(&mut r, &[EOT]);
        h.input(&mut r, &[EOT]);
        h.input(&mut r, &header_block(b"", ""));
        assert!(sink.taken().is_empty());
        assert!(matches!(
            h.finals()[0],
            TransferEvent::Finished {
                files_skipped: 1,
                ..
            }
        ));
        // XMODEM cannot skip: it cancels.
        let (mut r, _s, mut h) = rx(Protocol::Xmodem(XmodemKind::Crc), Limits::default());
        h.pump(&mut r);
        h.take_out();
        h.control(&mut r, Control::Skip);
        assert_eq!(h.take_out(), [CAN, CAN]);
    }

    #[test]
    fn sink_skip_and_error() {
        let sink = MemSink::new();
        sink.skip.lock().map(|mut s| s.push("a".into())).ok();
        let now = Instant::now();
        let mut r = Receiver::new(
            Protocol::Ymodem { g: false },
            XmodemKind::OneK,
            PipeProps::CLEAN,
            Limits::default(),
            Box::new(sink.clone()),
            now,
        );
        let mut h = Harness::new(now);
        h.pump(&mut r);
        h.input(&mut r, &header_block(b"a", "2 0"));
        h.input(&mut r, &block(1, b"hi", true, 0));
        h.input(&mut r, &[EOT]);
        h.input(&mut r, &[EOT]);
        h.input(&mut r, &header_block(b"", ""));
        assert!(matches!(
            h.finals()[0],
            TransferEvent::Finished {
                files_skipped: 1,
                ..
            }
        ));
        // A full disk fails the transfer.
        let mut sink = MemSink::new();
        sink.fail_after = Some(10);
        let mut r = Receiver::new(
            Protocol::Xmodem(XmodemKind::Crc),
            XmodemKind::Crc,
            PipeProps::CLEAN,
            Limits::default(),
            Box::new(sink),
            now,
        );
        let mut h = Harness::new(now);
        h.pump(&mut r);
        h.input(&mut r, &block(1, &[1; 128], true, SUB));
        assert!(matches!(
            h.finals()[0],
            TransferEvent::Failed(FailReason::Io(_))
        ));
    }

    #[test]
    fn receiver_prompt_repeats_and_falls_back_to_checksum() {
        let (mut r, _s, mut h) = rx(Protocol::Xmodem(XmodemKind::Crc), Limits::default());
        h.pump(&mut r);
        assert_eq!(h.take_out(), [b'C']);
        let mut seen = Vec::new();
        for _ in 0..5 {
            h.now += Duration::from_secs(5);
            h.tick(&mut r);
            seen.extend(h.take_out());
        }
        assert_eq!(&seen[..2], [b'C', b'C']);
        assert!(seen.contains(&NAK), "falls back to checksum: {seen:?}");
        // Silent forever: bounded.
        let (mut r, _s, mut h) = rx(Protocol::Ymodem { g: true }, Limits::default());
        h.pump(&mut r);
        assert_eq!(h.take_out(), [b'G']);
        let mut n = 0;
        while r.phase() == Phase::Running && n < 1000 {
            h.now += Duration::from_secs(5);
            h.tick(&mut r);
            n += 1;
        }
        assert!(
            matches!(h.finals()[0], TransferEvent::Failed(FailReason::Stalled)),
            "{:?}",
            h.finals()
        );
    }

    #[test]
    fn receiver_is_independent_of_chunking() {
        // Record what a real sender says to a receiver, then feed it in different cuts.
        let orig = data(5000, 77);
        let sink = MemSink::new();
        let mut sim = with_chunking(
            Protocol::Ymodem { g: false },
            vec![
                MemSource::file("f", orig.clone()),
                MemSource::file("g", data(300, 78)),
            ],
            &sink,
            Chunking::Whole,
        );
        sim.keep_log = true;
        let o = sim.run(1_000_000);
        assert!(!o.stuck);
        let wire = sim.log_a_to_b.clone();
        let mut results = Vec::new();
        for ch in [vec![wire.len()], vec![1], vec![7], vec![1, 1029, 2, 500]] {
            let sink = MemSink::new();
            let (mut r, _s2, mut h) = rx(Protocol::Ymodem { g: false }, Limits::default());
            r.sink = Box::new(sink.clone());
            h.pump(&mut r);
            let mut pos = 0;
            let mut i = 0;
            while pos < wire.len() {
                let n = ch[i % ch.len()].min(wire.len() - pos);
                h.input(&mut r, &wire[pos..pos + n]);
                pos += n;
                i += 1;
            }
            let evs: Vec<_> =
                h.ev.iter()
                    .filter(|e| !matches!(e, TransferEvent::Progress { .. }))
                    .cloned()
                    .collect();
            results.push((
                h.out.clone(),
                evs,
                sink.taken()
                    .into_iter()
                    .map(|f| (f.meta.name, f.data))
                    .collect::<Vec<_>>(),
            ));
        }
        for r in &results[1..] {
            assert_eq!(r, &results[0]);
        }
        assert_eq!(results[0].2[0].1, orig);
    }

    // ---- sender corner cases ----

    #[test]
    fn sender_rejects_bad_jobs() {
        let now = Instant::now();
        let two = vec![MemSource::file("a", vec![1]), MemSource::file("b", vec![2])];
        let mut s = Sender::new(
            Protocol::Xmodem(XmodemKind::Crc),
            XmodemKind::Crc,
            PipeProps::CLEAN,
            Limits::default(),
            two,
            now,
        );
        let mut h = Harness::new(now);
        h.start(&mut s, b'C');
        assert!(matches!(
            h.finals()[0],
            TransferEvent::Failed(FailReason::Mismatch(_))
        ));
        assert!(h.out.is_empty());
        let mut s = Sender::new(
            Protocol::Ymodem { g: false },
            XmodemKind::OneK,
            PipeProps::CLEAN,
            Limits::default(),
            vec![],
            now,
        );
        let mut h = Harness::new(now);
        h.pump(&mut s);
        assert!(matches!(
            h.finals()[0],
            TransferEvent::Failed(FailReason::Mismatch(_))
        ));
        let many: Vec<_> = (0..3)
            .map(|i| MemSource::file(&format!("f{i}"), vec![1]))
            .collect();
        let mut s = Sender::new(
            Protocol::Ymodem { g: false },
            XmodemKind::OneK,
            PipeProps::CLEAN,
            Limits {
                max_files: 2,
                ..Limits::default()
            },
            many,
            now,
        );
        let mut h = Harness::new(now);
        h.pump(&mut s);
        assert!(matches!(
            h.finals()[0],
            TransferEvent::Failed(FailReason::LimitExceeded(_))
        ));
    }

    #[test]
    fn an_unacknowledged_end_is_finished_but_not_confirmed_and_the_text_goes_back() {
        let p = Protocol::Xmodem(XmodemKind::Crc);
        let now = Instant::now();
        let mk = || {
            Sender::new(
                p,
                kind_of(p),
                PipeProps::CLEAN,
                Limits::default(),
                vec![MemSource::file("a", data(10, 1))],
                now,
            )
        };
        let reach_eot = |s: &mut Sender, h: &mut Harness| {
            h.start(s, b'C');
            h.pump(s); // block 1
            h.input(s, &[ACK]);
            h.take_out();
            h.pump(s); // nothing left: the EOT
            assert_eq!(h.take_out(), [EOT]);
        };
        // The receiver's text instead of an ACK: ended, not confirmed, text handed back.
        let mut s = mk();
        let mut h = Harness::new(now);
        reach_eot(&mut s, &mut h);
        h.input(&mut s, b"\r\nuser@host:~$ ");
        assert_eq!(s.phase(), Phase::Done);
        assert!(matches!(
            h.finals()[0],
            TransferEvent::Finished {
                files_ok: 1,
                confirmed: false,
                ..
            }
        ));
        assert_eq!(s.take_rest(), b"\r\nuser@host:~$ ");
        // Silence: the same.
        let mut s = mk();
        let mut h = Harness::new(now);
        reach_eot(&mut s, &mut h);
        h.now += Duration::from_secs(6);
        h.tick(&mut s);
        assert_eq!(s.phase(), Phase::Done);
        assert!(matches!(
            h.finals()[0],
            TransferEvent::Finished {
                confirmed: false,
                ..
            }
        ));
        // An ACK: confirmed.
        let mut s = mk();
        let mut h = Harness::new(now);
        reach_eot(&mut s, &mut h);
        h.input(&mut s, &[ACK]);
        assert!(matches!(
            h.finals()[0],
            TransferEvent::Finished {
                confirmed: true,
                ..
            }
        ));
    }

    #[test]
    fn sender_remote_cancel_and_silence() {
        let now = Instant::now();
        let mk = || {
            Sender::new(
                Protocol::Ymodem { g: false },
                XmodemKind::OneK,
                PipeProps::CLEAN,
                Limits::default(),
                vec![MemSource::file("a", vec![1; 3000])],
                now,
            )
        };
        let mut s = mk();
        let mut h = Harness::new(now);
        h.start(&mut s, b'C');
        h.take_out();
        h.input(&mut s, &[CAN, CAN]);
        assert!(matches!(
            h.finals()[0],
            TransferEvent::Failed(FailReason::RemoteCancelled(_))
        ));
        assert!(h.out.is_empty());
        // A receiver that said C and then went silent: resends, then fails, in bounded time.
        let mut s = mk();
        let mut h = Harness::new(now);
        h.start(&mut s, b'C');
        let first = h.take_out();
        let mut resent = 0;
        let mut n = 0;
        while s.phase() == Phase::Running && n < 100 {
            h.now += Duration::from_secs(5);
            h.tick(&mut s);
            if h.take_out() == first {
                resent += 1;
            }
            n += 1;
        }
        assert!(resent >= 1);
        assert!(
            matches!(
                h.finals()[0],
                TransferEvent::Failed(FailReason::Stalled | FailReason::TooManyErrors)
            ),
            "{:?}",
            h.finals()
        );
        // A sender that gets no start at all is bounded too.
        let mut s = mk();
        let mut h = Harness::new(now);
        h.pump(&mut s);
        h.now += Duration::from_secs(31);
        h.tick(&mut s);
        assert!(matches!(
            h.finals()[0],
            TransferEvent::Failed(FailReason::Stalled)
        ));
    }

    #[test]
    fn sender_skip_ends_the_file_early_and_g_streams_without_acks() {
        let now = Instant::now();
        let mut s = Sender::new(
            Protocol::Ymodem { g: false },
            XmodemKind::OneK,
            PipeProps::CLEAN,
            Limits::default(),
            vec![
                MemSource::file("a", vec![1; 5000]),
                MemSource::file("b", vec![2; 10]),
            ],
            now,
        );
        let mut h = Harness::new(now);
        h.start(&mut s, b'C');
        h.input(&mut s, &[ACK]);
        h.input(&mut s, b"C");
        h.pump(&mut s);
        h.take_out();
        h.control(&mut s, Control::Skip);
        h.input(&mut s, &[ACK]);
        h.pump(&mut s);
        assert_eq!(h.take_out(), [EOT]);
        h.input(&mut s, &[NAK]);
        assert_eq!(h.take_out(), [EOT]);
        h.input(&mut s, &[ACK, b'C']);
        let hdr = h.take_out();
        assert_eq!(hdr[0], SOH);
        assert_eq!(&hdr[3..5], b"b\0");
        assert!(h.ev.iter().any(|e| matches!(
            e,
            TransferEvent::FileDone {
                result: FileResult::Skipped,
                ..
            }
        )));
        // G: one pump yields several blocks without any ACK, bounded by the burst size.
        let mut s = Sender::new(
            Protocol::Ymodem { g: true },
            XmodemKind::OneK,
            PipeProps::CLEAN,
            Limits::default(),
            vec![MemSource::file("a", vec![1; 300_000])],
            now,
        );
        let mut h = Harness::new(now);
        h.start(&mut s, b'G');
        h.input(&mut s, &[ACK]);
        h.input(&mut s, b"G");
        h.take_out();
        h.pump(&mut s);
        let n = h.take_out().len();
        assert!((BURST..BURST + 2048).contains(&n), "{n}");
        assert!(s.wants_pump());
        // A NAK in streaming mode is an error.
        h.input(&mut s, &[NAK]);
        assert!(matches!(
            h.finals()[0],
            TransferEvent::Failed(FailReason::Protocol(_))
        ));
    }

    #[test]
    fn rest_after_sender_done() {
        let now = Instant::now();
        let mut s = Sender::new(
            Protocol::Xmodem(XmodemKind::Crc),
            XmodemKind::Crc,
            PipeProps::CLEAN,
            Limits::default(),
            vec![MemSource::file("a", vec![])],
            now,
        );
        let mut h = Harness::new(now);
        h.start(&mut s, b'C');
        h.pump(&mut s);
        assert_eq!(h.take_out(), [EOT]);
        h.input(&mut s, &[NAK]);
        h.input(&mut s, &[ACK, b'$']);
        assert_eq!(s.phase(), Phase::Done);
        assert_eq!(s.take_rest(), b"$");
    }
    #[test]
    fn a_receiver_that_leaves_without_answering_hands_its_text_back() {
        // lrz's `rx` was seen to exit without answering the last EOT; its shell's prompt follows.
        let now = Instant::now();
        let mk = |p: Protocol, props: PipeProps| {
            Sender::new(
                p,
                XmodemKind::Crc,
                props,
                Limits::default(),
                vec![MemSource::file("a", vec![])],
                now,
            )
        };
        let mut s = mk(Protocol::Xmodem(XmodemKind::Crc), PipeProps::CLEAN);
        let mut h = Harness::new(now);
        h.start(&mut s, b'C');
        h.pump(&mut s);
        assert_eq!(h.take_out(), [EOT]);
        h.input(&mut s, b"\r\n$ ");
        assert_eq!(s.phase(), Phase::Done);
        assert!(
            matches!(h.finals()[0], TransferEvent::Finished { files_ok: 1, .. }),
            "{:?}",
            h.finals()
        );
        assert_eq!(s.take_rest(), b"\r\n$ ");
        // A pipe that may lose bytes: text is noise there; the EOT is repeated instead.
        let mut s = mk(Protocol::Xmodem(XmodemKind::Crc), PipeProps::CAUTIOUS);
        let mut h = Harness::new(now);
        h.start(&mut s, b'C');
        h.pump(&mut s);
        h.take_out();
        h.input(&mut s, b"$");
        assert_eq!(s.phase(), Phase::Running);
    }

    // ---- review fixes: in-band recovery ----

    /// A YMODEM sender with `files`, past the first prompt, waiting after the header's ACK.
    fn ymodem_sender(files: Vec<OutFile>) -> (Sender, Harness) {
        let now = Instant::now();
        let mut s = Sender::new(
            Protocol::Ymodem { g: false },
            XmodemKind::OneK,
            PipeProps::CLEAN,
            Limits::default(),
            files,
            now,
        );
        let mut h = Harness::new(now);
        h.start(&mut s, b'C');
        h.input(&mut s, &[ACK]);
        h.input(&mut s, b"C");
        (s, h)
    }

    #[test]
    fn a_prompt_after_the_closing_header_is_not_answered_with_binary() {
        // lrz's `rb` left after the closing header and the shell prints `C:\>`: the `C` is text.
        let (mut s, mut h) = ymodem_sender(vec![MemSource::file("a", vec![1; 10])]);
        h.pump(&mut s);
        h.input(&mut s, &[ACK]);
        h.pump(&mut s);
        h.input(&mut s, &[NAK]);
        h.take_out();
        h.input(&mut s, &[ACK, b'C']);
        h.take_out();
        assert_eq!(s.state, SState::FinalHeaderSent);
        h.input(&mut s, b"C:\\>");
        assert_eq!(s.phase(), Phase::Done);
        assert!(h.take_out().is_empty(), "nothing is written to the shell");
        assert_eq!(s.take_rest(), b"C:\\>");
        // The same split over two reads: the `C` waits for the line to stay quiet.
        let (mut s, mut h) = ymodem_sender(vec![MemSource::file("a", vec![1; 10])]);
        h.pump(&mut s);
        h.input(&mut s, &[ACK]);
        h.pump(&mut s);
        h.input(&mut s, &[NAK]);
        h.take_out();
        h.input(&mut s, &[ACK, b'C']);
        h.take_out();
        h.input(&mut s, b"C");
        assert!(h.take_out().is_empty());
        h.input(&mut s, b":\\>");
        assert_eq!(s.phase(), Phase::Done);
        assert!(h.take_out().is_empty());
        assert_eq!(s.take_rest(), b"C:\\>");
        // A lone `C` that stays alone is the receiver asking for the header again.
        let (mut s, mut h) = ymodem_sender(vec![MemSource::file("a", vec![1; 10])]);
        h.pump(&mut s);
        h.input(&mut s, &[ACK]);
        h.pump(&mut s);
        h.input(&mut s, &[NAK]);
        h.take_out();
        h.input(&mut s, &[ACK, b'C']);
        let closing = h.take_out();
        h.input(&mut s, b"C");
        assert!(h.take_out().is_empty());
        h.now += REQUEST_QUIET;
        h.tick(&mut s);
        assert!(
            h.take_out().is_empty(),
            "too soon after the header: could be a shell prompt"
        );
        h.now += FINAL_C_HOLD;
        h.tick(&mut s);
        assert_eq!(h.take_out(), closing);
        assert_eq!(s.phase(), Phase::Running);
    }

    #[test]
    fn a_prompt_is_no_ack_for_an_empty_files_eot() {
        // Two files, the first empty: after one NAK a `C` must not be taken for the ACK of an EOT
        // that was never stored, or file two's header goes into file one.
        let (mut s, mut h) = ymodem_sender(vec![
            MemSource::file("a", Vec::new()),
            MemSource::file("b", vec![2; 10]),
        ]);
        h.take_out();
        h.pump(&mut s);
        assert_eq!(h.take_out(), [EOT]);
        h.input(&mut s, &[NAK]);
        assert_eq!(h.take_out(), [EOT]);
        h.input(&mut s, b"C");
        assert!(h.take_out().is_empty(), "no header for file two yet");
        assert_eq!(s.state, SState::EotSent);
        h.input(&mut s, &[ACK, b'C']);
        let hdr = h.take_out();
        assert_eq!(&hdr[3..5], b"b\0");
    }

    #[test]
    fn frame_data_that_starts_18_18_after_a_prompt_is_not_a_cancel() {
        // A frame that lost its SOH, block numbers and first bytes, whose payload starts 0x18 0x18,
        // arrives right after our prompt: the data goes on at line speed, so it is no cancel.
        let (mut r, _s, mut h) = rx(Protocol::Xmodem(XmodemKind::Crc), Limits::default());
        h.pump(&mut r);
        h.take_out();
        let mut frame = vec![CAN, CAN];
        frame.extend((0..126u8).map(|i| i.wrapping_mul(37).wrapping_add(1) | 0x80));
        frame.extend_from_slice(&[0x12, 0x34]);
        h.input(&mut r, &frame);
        assert_eq!(r.phase(), Phase::Running);
        h.now += CAN_QUIET;
        h.tick(&mut r);
        assert_eq!(r.phase(), Phase::Running);
        // The sender's resend after our NAK or prompt is taken as usual.
        h.now += Limits::default().retry_timeout;
        h.tick(&mut r);
        h.take_out();
        h.input(&mut r, &block(1, b"abc", true, SUB));
        assert_eq!(r.phase(), Phase::Running);
        assert_eq!(h.take_out(), [ACK]);
        // Data that begins with a few text-like bytes after the run is binary soon enough as well.
        let (mut r, _s, mut h) = rx(Protocol::Xmodem(XmodemKind::Crc), Limits::default());
        h.pump(&mut r);
        h.input(&mut r, &[CAN, CAN, b'a', b'b', 0x00, 0xFF, 0x10, b'c']);
        h.now += CAN_QUIET;
        h.tick(&mut r);
        assert_eq!(r.phase(), Phase::Running);
        // A cancel followed by a prompt and then silence, text split across reads, is still one.
        let (mut r, _s, mut h) = rx(Protocol::Xmodem(XmodemKind::Crc), Limits::default());
        h.pump(&mut r);
        h.input(&mut r, &[CAN, CAN, b'\r']);
        h.input(&mut r, b"\n$ ");
        assert_eq!(r.phase(), Phase::Running);
        h.now += CAN_QUIET;
        h.tick(&mut r);
        assert_eq!(r.phase(), Phase::Aborted);
        assert_eq!(r.take_rest(), b"\r\n$ ");
    }

    #[test]
    fn a_prompt_split_after_the_c_is_not_answered_with_binary_when_the_rest_is_late() {
        // The `C` of a shell prompt, and the rest of it more than REQUEST_QUIET later (a prompt
        // command that takes a moment): nothing is written to the shell meanwhile.
        let (mut s, mut h) = ymodem_sender(vec![MemSource::file("a", vec![1; 10])]);
        h.pump(&mut s);
        h.input(&mut s, &[ACK]);
        h.pump(&mut s);
        h.input(&mut s, &[NAK]);
        h.take_out();
        h.input(&mut s, &[ACK, b'C']);
        h.take_out();
        h.input(&mut s, b"C");
        h.now += REQUEST_QUIET + Duration::from_millis(100);
        h.tick(&mut s);
        assert!(h.take_out().is_empty(), "nothing is written to the shell");
        h.input(&mut s, b":\\>");
        assert_eq!(s.phase(), Phase::Done);
        assert!(h.take_out().is_empty());
        assert_eq!(s.take_rest(), b"C:\\>");
    }

    #[test]
    fn a_duplicated_ack_and_prompt_after_an_eot_do_not_skip_the_header_answer() {
        // The EOT was duplicated and the receiver answered each with ACK and `C`, both in one read.
        // The second pair was on the line before our header: it does not acknowledge it.
        let (mut s, mut h) = ymodem_sender(vec![
            MemSource::file("a", vec![1; 10]),
            MemSource::file("b", vec![2; 10]),
        ]);
        h.pump(&mut s);
        h.input(&mut s, &[ACK]);
        h.pump(&mut s);
        h.input(&mut s, &[NAK]);
        h.take_out();
        h.input(&mut s, &[ACK, b'C', ACK, b'C']);
        assert_eq!(s.state, SState::HeaderSent);
        assert_eq!(h.take_out().len(), 133, "the header, once");
        h.pump(&mut s);
        assert!(
            h.take_out().is_empty(),
            "no data before the header is acknowledged"
        );
        h.input(&mut s, &[ACK]);
        assert_eq!(s.state, SState::AwaitDataStart);
        // The same for the closing header: the second ACK must not end the batch before it was seen.
        let (mut s, mut h) = ymodem_sender(vec![MemSource::file("a", vec![1; 10])]);
        h.pump(&mut s);
        h.input(&mut s, &[ACK]);
        h.pump(&mut s);
        h.input(&mut s, &[NAK]);
        h.take_out();
        h.input(&mut s, &[ACK, b'C', ACK, b'C']);
        assert_eq!(s.state, SState::FinalHeaderSent);
        assert_eq!(s.phase(), Phase::Running);
        h.input(&mut s, &[ACK]);
        assert_eq!(s.phase(), Phase::Done);
    }

    #[test]
    fn naks_while_a_header_prompt_is_due_mean_the_eot_was_not_taken() {
        // A stale ACK took the file's EOT for acknowledged; the receiver still waits for the second
        // EOT and NAKs on its timer. One NAK is its answer to the EOT; the repeat means resend it.
        let (mut s, mut h) = ymodem_sender(vec![MemSource::file("a", vec![1; 10])]);
        h.pump(&mut s);
        h.input(&mut s, &[ACK]);
        h.pump(&mut s);
        h.take_out();
        h.input(&mut s, &[ACK]);
        assert_eq!(s.state, SState::AwaitNextHeader);
        h.input(&mut s, &[NAK]);
        assert!(h.take_out().is_empty());
        h.now += Limits::default().retry_timeout;
        h.input(&mut s, &[NAK]);
        assert_eq!(h.take_out(), [EOT]);
        assert_eq!(s.state, SState::EotSent);
        // The ACK and prompt that follow are taken as usual.
        h.input(&mut s, &[ACK, b'C']);
        assert_eq!(s.state, SState::FinalHeaderSent);
    }

    #[test]
    fn naks_from_a_live_receiver_keep_the_eot_going_but_silence_does_not() {
        // Each NAK is an answer from a receiver that is there: the cap of two repeats is for silence.
        let (mut s, mut h) = ymodem_sender(vec![MemSource::file("a", vec![1; 10])]);
        h.pump(&mut s);
        h.input(&mut s, &[ACK]);
        h.pump(&mut s);
        h.take_out();
        for i in 0..6 {
            h.now += Duration::from_millis(100);
            h.input(&mut s, &[NAK]);
            assert_eq!(h.take_out(), [EOT], "NAK {i}");
            assert_eq!(s.phase(), Phase::Running);
        }
    }

    #[test]
    fn a_cancel_followed_by_utf8_text_is_a_cancel() {
        let (mut r, _s, mut h) = rx(Protocol::Xmodem(XmodemKind::Crc), Limits::default());
        h.pump(&mut r);
        h.take_out();
        let mut v = vec![CAN, CAN];
        v.extend_from_slice("Übertragung abgebrochen ✓\r\n> ".as_bytes());
        h.input(&mut r, &v);
        assert_eq!(r.phase(), Phase::Aborted);
        assert_eq!(r.take_rest(), "Übertragung abgebrochen ✓\r\n> ".as_bytes());
    }

    #[test]
    fn line_noise_that_looks_like_a_nak_cannot_draw_eots_forever() {
        // A serial console with no receiver behind it, and noise bytes 0x15: each one is no answer
        // to anything. The EOTs for the file are capped in all.
        let (mut s, mut h) = ymodem_sender(vec![MemSource::file("a", vec![1; 10])]);
        h.pump(&mut s);
        h.input(&mut s, &[ACK]);
        h.pump(&mut s);
        h.take_out();
        let mut eots = 0;
        for _ in 0..200 {
            h.now += Duration::from_millis(100);
            h.input(&mut s, &[NAK]);
            eots += h.take_out().iter().filter(|&&b| b == EOT).count();
            if s.phase() != Phase::Running {
                break;
            }
        }
        assert_eq!(s.phase(), Phase::Aborted);
        assert!(eots <= 12, "{eots} EOTs");
    }

    #[test]
    fn a_stale_ack_naks_count_only_soon_and_resend_once() {
        let limits = Limits::default();
        let mk = || {
            let (mut s, mut h) = ymodem_sender(vec![MemSource::file("a", vec![1; 10])]);
            h.pump(&mut s);
            h.input(&mut s, &[ACK]);
            h.pump(&mut s);
            h.take_out();
            h.input(&mut s, &[ACK]);
            assert_eq!(s.state, SState::AwaitNextHeader);
            (s, h)
        };
        // NAKs long after the ACK are not about it.
        let (mut s, mut h) = mk();
        h.now += limits.retry_timeout * 3;
        h.input(&mut s, &[NAK]);
        h.now += limits.retry_timeout;
        h.input(&mut s, &[NAK]);
        assert!(h.take_out().is_empty());
        assert_eq!(s.state, SState::AwaitNextHeader);
        // Once only: after the resent EOT is ACKed again, more NAKs do not send it a second time.
        let (mut s, mut h) = mk();
        h.input(&mut s, &[NAK]);
        h.now += Duration::from_secs(1);
        h.input(&mut s, &[NAK]);
        assert_eq!(h.take_out(), [EOT]);
        h.input(&mut s, &[ACK]);
        assert_eq!(s.state, SState::AwaitNextHeader);
        for _ in 0..4 {
            h.now += Duration::from_secs(1);
            h.input(&mut s, &[NAK]);
        }
        assert!(h.take_out().is_empty());
    }

    #[test]
    fn a_receiver_writes_nothing_while_a_cancel_is_pending() {
        // The sender cancelled (CAN CAN, then silence) and is back at its shell: a prompt, NAK or
        // retry from us during the wait for the quiet time would be typed into that shell.
        let retry = Limits::default().retry_timeout;
        let (mut r, _s, mut h) = rx(Protocol::Xmodem(XmodemKind::Crc), Limits::default());
        h.pump(&mut r);
        h.take_out();
        h.now += retry - Duration::from_millis(100);
        h.input(&mut r, &[CAN, CAN]);
        assert!(r.deadline().is_some_and(|d| d <= h.now + CAN_QUIET));
        h.now += Duration::from_millis(150);
        h.tick(&mut r);
        assert!(
            h.take_out().is_empty(),
            "nothing is written during the wait"
        );
        assert_eq!(r.phase(), Phase::Running);
        h.now += CAN_QUIET;
        h.tick(&mut r);
        assert_eq!(r.phase(), Phase::Aborted);
        assert!(h.take_out().is_empty());
    }

    #[test]
    fn naks_to_an_eot_in_separate_reads_are_both_answered() {
        // On a fast link the second NAK answers the EOT that went out after the first.
        let (mut s, mut h) = ymodem_sender(vec![MemSource::file("a", vec![1; 10])]);
        h.pump(&mut s);
        h.input(&mut s, &[ACK]);
        h.pump(&mut s);
        assert_eq!(h.take_out().last(), Some(&EOT));
        h.input(&mut s, &[NAK]);
        assert_eq!(h.take_out(), [EOT]);
        h.now += NAK_DUP + Duration::from_millis(10);
        h.input(&mut s, &[NAK]);
        assert_eq!(h.take_out(), [EOT], "the second NAK is not swallowed");
        // And a third, after the EOT was repeated for the second: answered at once as well.
        h.input(&mut s, &[NAK]);
        assert_eq!(h.take_out(), [EOT]);
        // Two NAKs in one read are one answer.
        let (mut s, mut h) = ymodem_sender(vec![MemSource::file("a", vec![1; 10])]);
        h.pump(&mut s);
        h.input(&mut s, &[ACK]);
        h.pump(&mut s);
        h.take_out();
        h.input(&mut s, &[NAK, NAK]);
        assert_eq!(h.take_out(), [EOT]);
    }

    #[test]
    fn a_timer_nak_right_after_the_answer_is_not_a_second_answer() {
        // The receiver's answer to the EOT and its prompt timer's NAK arrive in two reads 10 ms
        // apart: one EOT is repeated, not two (which would burn a retry).
        let (mut s, mut h) = ymodem_sender(vec![MemSource::file("a", vec![1; 10])]);
        h.pump(&mut s);
        h.input(&mut s, &[ACK]);
        h.pump(&mut s);
        h.take_out();
        h.input(&mut s, &[NAK]);
        assert_eq!(h.take_out(), [EOT]);
        h.now += Duration::from_millis(10);
        h.input(&mut s, &[NAK]);
        assert!(h.take_out().is_empty());
        // Once the EOT was repeated on a timer, a NAK is its answer, however soon it comes.
        h.now += Limits::default().retry_timeout;
        h.tick(&mut s);
        assert_eq!(h.take_out(), [EOT]);
        h.input(&mut s, &[NAK]);
        h.now += Duration::from_millis(10);
        assert_eq!(h.take_out(), [EOT]);
    }

    #[test]
    fn a_can_run_that_does_not_start_the_input_is_not_a_cancel() {
        // A frame that stopped coming (the timer dropped it), then data that starts 18 18: not the
        // first bytes after our prompt, so not an immediate cancel.
        let (mut r, _s, mut h) = rx(Protocol::Xmodem(XmodemKind::Crc), Limits::default());
        h.pump(&mut r);
        h.take_out();
        h.input(&mut r, &[SOH, 1, 0xFE]);
        h.now += Limits::default().retry_timeout;
        h.tick(&mut r);
        h.take_out();
        h.input(&mut r, &[CAN, CAN, b'x', b'y']);
        assert_eq!(r.phase(), Phase::Running);
        h.now += CAN_QUIET;
        h.tick(&mut r);
        assert_eq!(r.phase(), Phase::Running);
        // After a good frame and our ACK, a run at the very start is a cancel.
        let (mut r, _s, mut h) = rx(Protocol::Xmodem(XmodemKind::Crc), Limits::default());
        h.pump(&mut r);
        h.input(&mut r, &block(1, b"abc", true, SUB));
        h.take_out();
        h.input(&mut r, &[CAN, CAN, b'$']);
        h.now += CAN_QUIET;
        h.tick(&mut r);
        assert_eq!(r.phase(), Phase::Aborted);
    }

    #[test]
    fn a_crc_session_that_fell_back_returns_to_crc_when_a_crc_frame_comes() {
        let (mut r, sink, mut h) = rx(Protocol::Xmodem(XmodemKind::Crc), Limits::default());
        h.pump(&mut r);
        h.take_out();
        // Three frames that each lost a byte on a CRC link: the receiver goes to checksum mode.
        let mut short = block(1, b"hello", true, SUB);
        short.remove(10);
        let mut last = Vec::new();
        for _ in 0..3 {
            h.input(&mut r, &short);
            h.now += Limits::default().retry_timeout;
            h.tick(&mut r);
            last = h.take_out();
        }
        assert_eq!(last, [NAK]);
        // The sender answers the NAK with a CRC frame after all.
        h.input(&mut r, &block(1, b"hello", true, SUB));
        assert_eq!(h.take_out(), [ACK]);
        assert!(r.crc);
        h.input(&mut r, &block(2, b"world", true, SUB));
        assert_eq!(h.take_out(), [ACK]);
        h.input(&mut r, &[EOT]);
        h.input(&mut r, &[EOT]);
        assert_eq!(r.phase(), Phase::Done);
        assert_eq!(&sink.taken()[0].data[..5], b"hello");
    }

    #[test]
    fn an_eot_repeat_long_after_is_still_acknowledged_within_the_window() {
        // lsz repeats its EOT every 10 s: the memory must outlast that.
        let (mut r, _s, mut h) = rx(Protocol::Ymodem { g: false }, Limits::default());
        h.pump(&mut r);
        h.take_out();
        h.input(&mut r, &header_block(b"a", "3"));
        h.input(&mut r, &block(1, b"abc", true, 0));
        h.input(&mut r, &[EOT]);
        h.input(&mut r, &[EOT]);
        h.take_out();
        h.now += Duration::from_secs(12);
        h.input(&mut r, &[EOT]);
        assert_eq!(h.take_out().first(), Some(&ACK));
    }

    #[test]
    fn two_eots_in_one_read_end_the_file() {
        let (mut r, sink, mut h) = rx(Protocol::Xmodem(XmodemKind::Crc), Limits::default());
        h.pump(&mut r);
        h.take_out();
        h.input(&mut r, &block(1, b"abc", true, SUB));
        h.take_out();
        h.input(&mut r, &[EOT, EOT]);
        assert_eq!(r.phase(), Phase::Done);
        assert_eq!(h.take_out(), [NAK, ACK]);
        assert_eq!(sink.taken().len(), 1);
    }

    #[test]
    fn a_checksum_only_sender_answering_c_is_followed() {
        let (mut r, sink, mut h) = rx(Protocol::Xmodem(XmodemKind::Crc), Limits::default());
        h.pump(&mut r);
        assert_eq!(h.take_out(), [CRC_CHAR]);
        // A checksum frame (132 bytes) where a CRC frame (133) was expected, answered to each `C`.
        let frame = block(1, b"hello", false, SUB);
        let mut last = Vec::new();
        for _ in 0..3 {
            h.input(&mut r, &frame);
            h.now += Limits::default().retry_timeout;
            h.tick(&mut r);
            last = h.take_out();
        }
        assert_eq!(last, [NAK], "checksum mode after three short frames");
        h.input(&mut r, &frame);
        assert_eq!(h.take_out(), [ACK]);
        h.input(&mut r, &[EOT]);
        h.input(&mut r, &[EOT]);
        assert_eq!(r.phase(), Phase::Done);
        let got = sink.taken();
        assert_eq!(&got[0].data[..5], b"hello");
        // One frame that lost a byte on a CRC link is no reason to change mode.
        let (mut r, _s, mut h) = rx(Protocol::Xmodem(XmodemKind::Crc), Limits::default());
        h.pump(&mut r);
        h.take_out();
        let mut short = block(1, b"hello", true, SUB);
        short.remove(10);
        h.input(&mut r, &short);
        h.now += Limits::default().retry_timeout;
        h.tick(&mut r);
        assert_eq!(h.take_out(), [CRC_CHAR]);
    }

    #[test]
    fn a_noisy_line_cannot_starve_the_nak_after_a_damaged_frame() {
        let (mut r, _s, mut h) = rx(Protocol::Xmodem(XmodemKind::Crc), Limits::default());
        h.pump(&mut r);
        h.take_out();
        let mut bad = block(1, b"x", true, SUB);
        let l = bad.len();
        bad[l - 1] ^= 1;
        h.input(&mut r, &bad);
        let mut naked_at = None;
        for i in 1..=80 {
            // A byte every 100 ms: the line is never quiet for 300 ms.
            h.now += Duration::from_millis(100);
            h.input(&mut r, b"z");
            h.tick(&mut r);
            if h.take_out().contains(&NAK) {
                naked_at = Some(i * 100);
                break;
            }
        }
        let t = naked_at.expect("a NAK within 8 s");
        assert!(t <= 3_500, "NAK after {t} ms");
    }

    #[test]
    fn an_eot_after_a_sender_banner_is_an_eot() {
        // `sx` of an empty file prints a banner and sends only the EOT.
        let (mut r, sink, mut h) = rx(Protocol::Xmodem(XmodemKind::Crc), Limits::default());
        h.pump(&mut r);
        h.take_out();
        h.input(
            &mut r,
            b"Sending empty.txt, 0 blocks: Give your local XMODEM receive command now.\r\n",
        );
        h.input(&mut r, &[EOT]);
        assert_eq!(h.take_out(), [NAK]);
        h.input(&mut r, &[EOT]);
        assert_eq!(r.phase(), Phase::Done);
        assert_eq!(sink.taken().len(), 1);
    }

    #[test]
    fn hunted_bytes_are_forgotten_when_a_prompt_goes_out() {
        let (mut r, _s, mut h) = rx(Protocol::Xmodem(XmodemKind::Crc), Limits::default());
        h.pump(&mut r);
        h.input(&mut r, &block(1, b"abc", true, SUB));
        h.take_out();
        h.input(&mut r, &[b'q'; 40]);
        // The NAK of the retry timer starts the hunt over: this EOT is real.
        h.now += Limits::default().retry_timeout;
        h.tick(&mut r);
        assert_eq!(h.take_out(), [NAK]);
        h.input(&mut r, &[EOT]);
        assert_eq!(h.take_out(), [NAK]);
        h.input(&mut r, &[EOT]);
        assert_eq!(r.phase(), Phase::Done);
    }

    #[test]
    fn an_old_eot_closed_flag_does_not_ack_noise() {
        let finish_first_file = || {
            let (mut r, _s, mut h) = rx(Protocol::Ymodem { g: false }, Limits::default());
            h.pump(&mut r);
            h.take_out();
            h.input(&mut r, &header_block(b"a", "3"));
            h.input(&mut r, &block(1, b"abc", true, 0));
            h.input(&mut r, &[EOT]);
            h.input(&mut r, &[EOT]);
            h.take_out();
            (r, h)
        };
        // At once, the repeat of an EOT whose ACK was lost is acknowledged again.
        let (mut r, mut h) = finish_first_file();
        h.input(&mut r, &[EOT]);
        assert_eq!(h.take_out().first(), Some(&ACK));
        // Long after, a 0x04 in the line is noise.
        let (mut r, mut h) = finish_first_file();
        h.now += Duration::from_secs(31);
        h.input(&mut r, &[EOT]);
        assert_ne!(h.take_out().first(), Some(&ACK));
        // After any other byte too.
        let (mut r, mut h) = finish_first_file();
        h.input(&mut r, b"x");
        h.input(&mut r, &[EOT]);
        assert_ne!(h.take_out().first(), Some(&ACK));
    }
}
