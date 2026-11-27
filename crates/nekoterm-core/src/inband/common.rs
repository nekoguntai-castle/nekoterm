//! Bookkeeping every protocol machine shares: throttled progress events with a rate, batch
//! counters, and a stall watchdog. Pure; time comes from the caller.

use super::{FailReason, FileResult, Io, Limits, TransferEvent};
use std::time::{Duration, Instant};

/// Progress events are emitted at most this often per file (plus the last one).
pub(crate) const PROGRESS_EVERY: Duration = Duration::from_millis(100);

/// Counters for the final [`TransferEvent::Finished`] and for the per-file events.
#[derive(Debug, Default)]
pub(crate) struct Batch {
    pub index: u32,
    pub ok: u32,
    pub skipped: u32,
    pub failed: u32,
    pub bytes: u64,
    // progress / rate of the current file
    name: String,
    total: Option<u64>,
    file_bytes: u64,
    last_emit: Option<Instant>,
    rate_t: Option<Instant>,
    rate_b: u64,
    rate: f64,
    started: bool,
}

impl Batch {
    pub fn new() -> Batch {
        Batch::default()
    }

    /// A file starts (`resumed_from` bytes are already there). Emits `FileStarted`.
    pub fn start_file(&mut self, io: &mut Io, name: &str, size: Option<u64>, resumed_from: u64) {
        self.name = name.to_string();
        self.total = size;
        self.file_bytes = resumed_from;
        self.last_emit = None;
        self.rate_t = Some(io.now);
        self.rate_b = resumed_from;
        self.rate = 0.0;
        self.started = true;
        io.events.push(TransferEvent::FileStarted {
            index: self.index,
            name: name.to_string(),
            size,
            resumed_from,
        });
    }

    /// `bytes` is the file's position (including a resumed part). Emits `Progress` at most every 100 ms.
    pub fn progress(&mut self, io: &mut Io, bytes: u64) {
        if !self.started {
            return;
        }
        let delta = bytes.saturating_sub(self.file_bytes);
        self.file_bytes = bytes;
        let _ = delta;
        if let Some(t) = self.rate_t {
            let dt = io.now.saturating_duration_since(t);
            if dt >= PROGRESS_EVERY {
                let inst = bytes.saturating_sub(self.rate_b) as f64 / dt.as_secs_f64();
                self.rate = if self.rate == 0.0 {
                    inst
                } else {
                    self.rate * 0.7 + inst * 0.3
                };
                self.rate_t = Some(io.now);
                self.rate_b = bytes;
            }
        }
        let due = self
            .last_emit
            .is_none_or(|t| io.now.saturating_duration_since(t) >= PROGRESS_EVERY);
        if due {
            self.last_emit = Some(io.now);
            io.events.push(TransferEvent::Progress {
                index: self.index,
                bytes,
                total: self.total,
                rate_bps: self.rate,
            });
        }
    }

    /// The file ended. Emits a last `Progress` for complete files, then `FileDone`, and counts it.
    pub fn end_file(&mut self, io: &mut Io, result: FileResult) {
        if !self.started {
            return;
        }
        match &result {
            FileResult::Done { bytes, .. } => {
                self.ok += 1;
                self.bytes += *bytes;
                io.events.push(TransferEvent::Progress {
                    index: self.index,
                    bytes: *bytes,
                    total: self.total.or(Some(*bytes)),
                    rate_bps: self.rate,
                });
            }
            FileResult::Skipped => self.skipped += 1,
            FileResult::Failed(_) => self.failed += 1,
        }
        io.events.push(TransferEvent::FileDone {
            index: self.index,
            name: std::mem::take(&mut self.name),
            result,
        });
        self.index += 1;
        self.started = false;
    }

    pub fn in_file(&self) -> bool {
        self.started
    }

    pub fn finished(&self) -> TransferEvent {
        TransferEvent::Finished {
            files_ok: self.ok,
            files_skipped: self.skipped,
            files_failed: self.failed,
            bytes: self.bytes,
            confirmed: true,
        }
    }

    /// The batch ended, but the receiver never acknowledged the end (XMODEM and YMODEM senders).
    pub fn finished_unconfirmed(&self) -> TransferEvent {
        match self.finished() {
            TransferEvent::Finished {
                files_ok,
                files_skipped,
                files_failed,
                bytes,
                ..
            } => TransferEvent::Finished {
                files_ok,
                files_skipped,
                files_failed,
                bytes,
                confirmed: false,
            },
            other => other,
        }
    }

    /// Count `n` more bytes against the batch cap; false when `limits` say stop.
    pub fn within_limits(&self, limits: &Limits, file_bytes: u64) -> Result<(), FailReason> {
        if file_bytes > limits.max_file_bytes {
            return Err(FailReason::LimitExceeded(format!(
                "file larger than {} bytes",
                limits.max_file_bytes
            )));
        }
        if self.bytes.saturating_add(file_bytes) > limits.max_batch_bytes {
            return Err(FailReason::LimitExceeded(format!(
                "batch larger than {} bytes",
                limits.max_batch_bytes
            )));
        }
        if self.index >= limits.max_files {
            return Err(FailReason::LimitExceeded(format!(
                "more than {} files",
                limits.max_files
            )));
        }
        Ok(())
    }
}

/// Fails a transfer that makes no progress. `touch` on every sign of life that moves the transfer
/// forward (valid data, a valid reply), not on garbage.
#[derive(Debug)]
pub(crate) struct Watchdog {
    last: Instant,
    stall: Duration,
}

impl Watchdog {
    pub fn new(now: Instant, stall: Duration) -> Watchdog {
        Watchdog { last: now, stall }
    }
    pub fn touch(&mut self, now: Instant) {
        self.last = now;
    }
    pub fn expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.last) >= self.stall
    }
    pub fn deadline(&self) -> Instant {
        self.last + self.stall
    }
}

/// A remote's modification time, never later than now (the remote's claim is not trusted: a file
/// from the future sorts first for ever and confuses build tools).
pub(crate) fn sane_mtime(t: i64) -> i64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    t.min(now)
}

/// The earlier of two optional instants.
pub(crate) fn earliest(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, None) => x,
        (None, y) => y,
    }
}
