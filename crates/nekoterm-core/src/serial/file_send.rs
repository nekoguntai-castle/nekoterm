//! Paced raw file transmission over a serial port.
//!
//! Runs on a dedicated worker thread (`serial-file-send`, stack [`crate::IO_THREAD_STACK`]),
//! opening the file off the UI thread with [`crate::platform::open_regular_nofollow`] and
//! streaming incrementally with a `BufReader`. Uses the serial raw TX lane (`TAG_RAW`) so
//! binary files are never corrupted by the bookmark's `tx_eol` or echoed locally.

use super::eol::{Eol, Translator};
use super::{Ctl, Link, TAG_RAW};
use crate::stream::{Shared, TryWriteError, try_send_tagged_shared};
use bytes::Bytes;
use std::io::{self, BufReader, Read};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::Thread;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// Hard maximum size for a single paced raw file send (16 MiB).
pub const MAX_RAW_SEND_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum configurable inter-byte delay (1 s).
pub const MAX_INTER_BYTE_MS: u64 = 1_000;
/// Maximum configurable inter-line delay (10 s).
pub const MAX_INTER_LINE_MS: u64 = 10_000;

const CHUNK_SIZE: usize = 256;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
const FULL_RETRY_WAIT: Duration = Duration::from_millis(10);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PacedSendConfig {
    pub inter_byte_delay: Duration,
    pub inter_line_delay: Duration,
    /// Line-ending translation applied to file bytes before raw send (`Eol::Keep` by default).
    pub tx_eol: Eol,
    /// Maximum accepted file length (clamped to [`MAX_RAW_SEND_BYTES`]).
    pub max_file_bytes: u64,
}

impl Default for PacedSendConfig {
    fn default() -> Self {
        PacedSendConfig {
            inter_byte_delay: Duration::ZERO,
            inter_line_delay: Duration::ZERO,
            tx_eol: Eol::Keep,
            max_file_bytes: MAX_RAW_SEND_BYTES,
        }
    }
}

impl PacedSendConfig {
    fn sanitized(mut self) -> Self {
        self.inter_byte_delay = self
            .inter_byte_delay
            .min(Duration::from_millis(MAX_INTER_BYTE_MS));
        self.inter_line_delay = self
            .inter_line_delay
            .min(Duration::from_millis(MAX_INTER_LINE_MS));
        self.max_file_bytes = self.max_file_bytes.clamp(1, MAX_RAW_SEND_BYTES);
        self
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum PacedSendEvent {
    Progress {
        bytes_sent: u64,
        total_bytes: u64,
        rate_bps: f64,
    },
    Finished {
        bytes_sent: u64,
    },
    Cancelled {
        bytes_sent: u64,
    },
    Failed {
        bytes_sent: u64,
        error: String,
    },
}

/// Handle to a running paced raw file send. Dropping it cancels the worker promptly.
pub struct PacedSendHandle {
    cancel: Arc<AtomicBool>,
    worker: Thread,
}

impl PacedSendHandle {
    /// Request immediate cancellation and wake the worker thread from any pacing sleep.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.worker.unpark();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }
}

impl Drop for PacedSendHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub(super) fn spawn_file_send(
    shared: Arc<Shared>,
    ctl: Arc<Ctl>,
    path: PathBuf,
    config: PacedSendConfig,
) -> io::Result<(PacedSendHandle, mpsc::UnboundedReceiver<PacedSendEvent>)> {
    let config = config.sanitized();
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_w = cancel.clone();
    let (tx, rx) = mpsc::unbounded_channel();

    let join = std::thread::Builder::new()
        .name("serial-file-send".into())
        .stack_size(crate::IO_THREAD_STACK)
        .spawn(move || {
            run_worker(shared, ctl, path, config, cancel_w, tx);
        })?;

    Ok((
        PacedSendHandle {
            cancel,
            worker: join.thread().clone(),
        },
        rx,
    ))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WaitOutcome {
    Done,
    Cancelled,
    LinkDown,
    Closed,
}

fn park_sleep(dur: Duration, cancel: &AtomicBool, ctl: &Ctl, shared: &Shared) -> WaitOutcome {
    if dur.is_zero() {
        return check_live(cancel, ctl, shared);
    }
    let deadline = Instant::now() + dur;
    loop {
        let state = check_live(cancel, ctl, shared);
        if state != WaitOutcome::Done {
            return state;
        }
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            return WaitOutcome::Done;
        };
        if rem.is_zero() {
            return WaitOutcome::Done;
        }
        std::thread::park_timeout(rem.min(Duration::from_millis(50)));
    }
}

fn check_live(cancel: &AtomicBool, ctl: &Ctl, shared: &Shared) -> WaitOutcome {
    if cancel.load(Ordering::SeqCst) {
        return WaitOutcome::Cancelled;
    }
    if !shared.life.is_running() {
        return WaitOutcome::Closed;
    }
    if ctl.link_state() != Link::Up {
        return WaitOutcome::LinkDown;
    }
    WaitOutcome::Done
}

fn send_raw_checked(
    shared: &Shared,
    ctl: &Ctl,
    cancel: &AtomicBool,
    mut payload: Bytes,
) -> WaitOutcome {
    loop {
        let state = check_live(cancel, ctl, shared);
        if state != WaitOutcome::Done {
            return state;
        }
        match try_send_tagged_shared(shared, payload, TAG_RAW) {
            Ok(()) => return WaitOutcome::Done,
            Err(TryWriteError::Closed) => return WaitOutcome::Closed,
            Err(TryWriteError::Full(returned)) => {
                payload = returned;
                std::thread::park_timeout(FULL_RETRY_WAIT);
            }
        }
    }
}

fn format_limit_label(max_bytes: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    const KIB: u64 = 1024;
    if max_bytes >= MIB && max_bytes.is_multiple_of(MIB) {
        format!("{} MiB", max_bytes / MIB)
    } else if max_bytes >= KIB && max_bytes.is_multiple_of(KIB) {
        format!("{} KiB", max_bytes / KIB)
    } else {
        format!("{max_bytes} bytes")
    }
}

fn run_worker(
    shared: Arc<Shared>,
    ctl: Arc<Ctl>,
    path: PathBuf,
    config: PacedSendConfig,
    cancel: Arc<AtomicBool>,
    tx: mpsc::UnboundedSender<PacedSendEvent>,
) {
    if crate::platform::is_unc_or_device_path(&path) {
        let _ = tx.send(PacedSendEvent::Failed {
            bytes_sent: 0,
            error: "Refusing to send a network or device path.".into(),
        });
        return;
    }
    let file = match crate::platform::open_regular_nofollow(&path) {
        Ok(f) => f,
        Err(e) => {
            let _ = tx.send(PacedSendEvent::Failed {
                bytes_sent: 0,
                error: format!("Could not open file: {e}"),
            });
            return;
        }
    };
    let meta = match file.metadata() {
        Ok(m) => m,
        Err(e) => {
            let _ = tx.send(PacedSendEvent::Failed {
                bytes_sent: 0,
                error: format!("Could not inspect file: {e}"),
            });
            return;
        }
    };
    let total_bytes = meta.len();
    if total_bytes == 0 {
        let _ = tx.send(PacedSendEvent::Failed {
            bytes_sent: 0,
            error: "The selected file is empty.".into(),
        });
        return;
    }
    if total_bytes > config.max_file_bytes {
        let _ = tx.send(PacedSendEvent::Failed {
            bytes_sent: 0,
            error: format!(
                "File exceeds the {} raw send limit.",
                format_limit_label(config.max_file_bytes)
            ),
        });
        return;
    }

    let mut reader = BufReader::new(file.take(config.max_file_bytes.saturating_add(1)));
    let mut translator = Translator::new(config.tx_eol);
    let mut read_buf = [0u8; 4096];
    let mut carry_cr = false;
    let mut wire_buf = Vec::with_capacity(CHUNK_SIZE * 2);

    let started = Instant::now();
    let mut last_progress = started.checked_sub(PROGRESS_INTERVAL).unwrap_or(started);
    let mut bytes_sent: u64 = 0;

    let _ = tx.send(PacedSendEvent::Progress {
        bytes_sent: 0,
        total_bytes,
        rate_bps: 0.0,
    });

    loop {
        match check_live(&cancel, &ctl, &shared) {
            WaitOutcome::Done => {}
            WaitOutcome::Cancelled => {
                let _ = tx.send(PacedSendEvent::Cancelled { bytes_sent });
                return;
            }
            WaitOutcome::LinkDown => {
                let _ = tx.send(PacedSendEvent::Failed {
                    bytes_sent,
                    error: "Serial port disconnected during file send.".into(),
                });
                return;
            }
            WaitOutcome::Closed => {
                let _ = tx.send(PacedSendEvent::Failed {
                    bytes_sent,
                    error: "Serial session closed during file send.".into(),
                });
                return;
            }
        }

        let start_off = if carry_cr {
            read_buf[0] = b'\r';
            carry_cr = false;
            1
        } else {
            0
        };

        let n = match reader.read(&mut read_buf[start_off..]) {
            Ok(0) => {
                if start_off == 0 {
                    break;
                }
                0
            }
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                if start_off == 1 {
                    carry_cr = true;
                }
                continue;
            }
            Err(e) => {
                let _ = tx.send(PacedSendEvent::Failed {
                    bytes_sent,
                    error: format!("Read error during file send: {e}"),
                });
                return;
            }
        };

        let eof = n == 0;
        let mut avail = start_off + n;
        // Hold a trailing `\r` across non-EOF read boundaries so `\r\n` is never split into a
        // bare `\r` plus `\n` (which would double-pause on `inter_line_delay`).
        if !eof && avail > 1 && read_buf[avail - 1] == b'\r' {
            avail -= 1;
            carry_cr = true;
        }

        if bytes_sent.saturating_add(avail as u64) > config.max_file_bytes {
            let _ = tx.send(PacedSendEvent::Failed {
                bytes_sent,
                error: "File grew past the raw send limit while reading.".into(),
            });
            return;
        }

        let slice = &read_buf[..avail];
        let mut pos = 0usize;
        while pos < slice.len() {
            let (step_end, pause_line) = next_step(slice, pos, &config);
            let piece = &slice[pos..step_end];
            pos = step_end;

            wire_buf.clear();
            if translator.is_keep() {
                wire_buf.extend_from_slice(piece);
            } else {
                translator.apply(piece, &mut wire_buf);
            }

            if !config.inter_byte_delay.is_zero() && wire_buf.len() > 1 {
                for (idx, &b) in wire_buf.iter().enumerate() {
                    let payload = Bytes::copy_from_slice(&[b]);
                    match send_raw_checked(&shared, &ctl, &cancel, payload) {
                        WaitOutcome::Done => {}
                        WaitOutcome::Cancelled => {
                            let _ = tx.send(PacedSendEvent::Cancelled { bytes_sent });
                            return;
                        }
                        WaitOutcome::LinkDown => {
                            let _ = tx.send(PacedSendEvent::Failed {
                                bytes_sent,
                                error: "Serial port disconnected during file send.".into(),
                            });
                            return;
                        }
                        WaitOutcome::Closed => {
                            let _ = tx.send(PacedSendEvent::Failed {
                                bytes_sent,
                                error: "Serial session closed during file send.".into(),
                            });
                            return;
                        }
                    }
                    if idx + 1 < wire_buf.len() {
                        match park_sleep(config.inter_byte_delay, &cancel, &ctl, &shared) {
                            WaitOutcome::Done => {}
                            WaitOutcome::Cancelled => {
                                let _ = tx.send(PacedSendEvent::Cancelled { bytes_sent });
                                return;
                            }
                            WaitOutcome::LinkDown => {
                                let _ = tx.send(PacedSendEvent::Failed {
                                    bytes_sent,
                                    error: "Serial port disconnected during file send.".into(),
                                });
                                return;
                            }
                            WaitOutcome::Closed => {
                                let _ = tx.send(PacedSendEvent::Failed {
                                    bytes_sent,
                                    error: "Serial session closed during file send.".into(),
                                });
                                return;
                            }
                        }
                    }
                }
            } else if !wire_buf.is_empty() {
                let payload = Bytes::copy_from_slice(&wire_buf);
                match send_raw_checked(&shared, &ctl, &cancel, payload) {
                    WaitOutcome::Done => {}
                    WaitOutcome::Cancelled => {
                        let _ = tx.send(PacedSendEvent::Cancelled { bytes_sent });
                        return;
                    }
                    WaitOutcome::LinkDown => {
                        let _ = tx.send(PacedSendEvent::Failed {
                            bytes_sent,
                            error: "Serial port disconnected during file send.".into(),
                        });
                        return;
                    }
                    WaitOutcome::Closed => {
                        let _ = tx.send(PacedSendEvent::Failed {
                            bytes_sent,
                            error: "Serial session closed during file send.".into(),
                        });
                        return;
                    }
                }
            }

            bytes_sent = bytes_sent.saturating_add(piece.len() as u64);

            let now = Instant::now();
            if now.saturating_duration_since(last_progress) >= PROGRESS_INTERVAL {
                last_progress = now;
                let elapsed = now.saturating_duration_since(started).as_secs_f64();
                let rate_bps = if elapsed > 0.001 {
                    bytes_sent as f64 / elapsed
                } else {
                    0.0
                };
                let _ = tx.send(PacedSendEvent::Progress {
                    bytes_sent,
                    total_bytes: total_bytes.max(bytes_sent),
                    rate_bps,
                });
            }

            let more_bytes = pos < slice.len() || carry_cr || bytes_sent < total_bytes;
            let delay = step_delay(&config, pause_line, more_bytes);
            if !delay.is_zero() {
                match park_sleep(delay, &cancel, &ctl, &shared) {
                    WaitOutcome::Done => {}
                    WaitOutcome::Cancelled => {
                        let _ = tx.send(PacedSendEvent::Cancelled { bytes_sent });
                        return;
                    }
                    WaitOutcome::LinkDown => {
                        let _ = tx.send(PacedSendEvent::Failed {
                            bytes_sent,
                            error: "Serial port disconnected during file send.".into(),
                        });
                        return;
                    }
                    WaitOutcome::Closed => {
                        let _ = tx.send(PacedSendEvent::Failed {
                            bytes_sent,
                            error: "Serial session closed during file send.".into(),
                        });
                        return;
                    }
                }
            }
        }
        if eof {
            break;
        }
    }

    let _ = tx.send(PacedSendEvent::Finished { bytes_sent });
}

fn next_step(slice: &[u8], pos: usize, config: &PacedSendConfig) -> (usize, bool) {
    if !config.inter_byte_delay.is_zero() {
        let b = slice[pos];
        if b == b'\r' {
            if slice.get(pos + 1) == Some(&b'\n') {
                // Consume CRLF as one logical line break so CrToLf/CrToCrLf never absorb the
                // `\n` and lose the inter-line delay, and Keep never double-pauses.
                return (pos + 2, true);
            }
            return (pos + 1, true);
        }
        return (pos + 1, b == b'\n');
    }
    let mut limit = (pos + CHUNK_SIZE).min(slice.len());
    // Avoid splitting a CRLF pair right at the chunk boundary.
    if limit < slice.len() && limit > pos && slice[limit - 1] == b'\r' && slice[limit] == b'\n' {
        limit += 1;
    }
    if !config.inter_line_delay.is_zero() {
        for (i, &b) in slice[pos..limit].iter().enumerate() {
            if b == b'\n' {
                return (pos + i + 1, true);
            }
            if b == b'\r' {
                if slice.get(pos + i + 1) == Some(&b'\n') {
                    return (pos + i + 2, true);
                }
                return (pos + i + 1, true);
            }
        }
    }
    (limit, false)
}

fn step_delay(config: &PacedSendConfig, pause_line: bool, more_bytes: bool) -> Duration {
    if !more_bytes {
        return Duration::ZERO;
    }
    let mut d = config.inter_byte_delay;
    if pause_line {
        d = d.saturating_add(config.inter_line_delay);
    }
    d
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::serial::mock::{Device, World};
    use crate::serial::{Reconnect, SerialOptions, SerialSession};
    use crate::stream::SessionState;

    fn wait_running(s: &SerialSession) {
        let t0 = Instant::now();
        while s.state() != SessionState::Running {
            assert!(t0.elapsed() < Duration::from_secs(5), "never running");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn drain_events(
        rx: &mut mpsc::UnboundedReceiver<PacedSendEvent>,
        timeout: Duration,
    ) -> Vec<PacedSendEvent> {
        let t0 = Instant::now();
        let mut out = Vec::new();
        loop {
            while let Ok(ev) = rx.try_recv() {
                let done = matches!(
                    ev,
                    PacedSendEvent::Finished { .. }
                        | PacedSendEvent::Cancelled { .. }
                        | PacedSendEvent::Failed { .. }
                );
                out.push(ev);
                if done {
                    return out;
                }
            }
            assert!(
                t0.elapsed() < timeout,
                "timed out waiting for terminal file send event; got {out:?}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn sends_file_raw_with_inter_byte_and_inter_line_pacing() {
        let dev = Device::new();
        let world = World::new(Some(dev.clone()), None);
        let mut opts = SerialOptions::new(115_200);
        // Ensure bookmark tx_eol does NOT corrupt raw binary file bytes.
        opts.tx_eol = Eol::CrToCrLf;
        let (s, _rx) = SerialSession::open_with(world.env(), "/dev/mock0", opts).unwrap();
        wait_running(&s);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fw.bin");
        let payload = b"\x01\x0D\nAB";
        std::fs::write(&path, payload).unwrap();

        let cfg = PacedSendConfig {
            inter_byte_delay: Duration::from_millis(5),
            inter_line_delay: Duration::from_millis(20),
            tx_eol: Eol::Keep,
            max_file_bytes: MAX_RAW_SEND_BYTES,
        };
        let t0 = Instant::now();
        let (_handle, mut ev_rx) = s.send_file_paced(path, cfg).unwrap();
        let events = drain_events(&mut ev_rx, Duration::from_secs(5));
        let elapsed = t0.elapsed();

        assert!(
            matches!(
                events.last(),
                Some(PacedSendEvent::Finished { bytes_sent: 5 })
            ),
            "expected Finished(5), got {events:?}"
        );
        // 4 inter-byte gaps (20ms) + 1 inter-line gap (20ms) >= 35ms.
        assert!(elapsed >= Duration::from_millis(30), "elapsed={elapsed:?}");

        let w0 = Instant::now();
        while dev.written.lock().unwrap().as_slice() != payload {
            assert!(w0.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(s.tx_bytes(), 5);
        s.close();
    }

    #[test]
    fn cancels_promptly_during_long_inter_line_delay() {
        let dev = Device::new();
        let world = World::new(Some(dev), None);
        let (s, _rx) =
            SerialSession::open_with(world.env(), "/dev/mock0", SerialOptions::new(115_200))
                .unwrap();
        wait_running(&s);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lines.txt");
        std::fs::write(&path, b"line1\nline2\nline3\n").unwrap();

        let cfg = PacedSendConfig {
            inter_byte_delay: Duration::ZERO,
            inter_line_delay: Duration::from_secs(5),
            tx_eol: Eol::Keep,
            max_file_bytes: MAX_RAW_SEND_BYTES,
        };
        let (handle, mut ev_rx) = s.send_file_paced(path, cfg).unwrap();
        std::thread::sleep(Duration::from_millis(30));

        let cancel_t0 = Instant::now();
        handle.cancel();
        let events = drain_events(&mut ev_rx, Duration::from_secs(2));
        let cancel_elapsed = cancel_t0.elapsed();

        assert!(
            matches!(events.last(), Some(PacedSendEvent::Cancelled { .. })),
            "expected Cancelled, got {events:?}"
        );
        assert!(
            cancel_elapsed < Duration::from_millis(150),
            "cancel took too long: {cancel_elapsed:?}"
        );
        s.close();
    }

    #[test]
    fn aborts_on_link_down_without_silent_data_loss() {
        let dev = Device::new();
        let world = World::new(Some(dev.clone()), None);
        let mut opts = SerialOptions::new(115_200);
        opts.reconnect = Some(Reconnect {
            interval: Duration::from_secs(10),
            give_up_after: None,
            same_device_only: false,
        });
        let (s, _rx) = SerialSession::open_with(world.env(), "/dev/mock0", opts).unwrap();
        wait_running(&s);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("slow.txt");
        std::fs::write(&path, b"line1\nline2\nline3\nline4\n").unwrap();

        let cfg = PacedSendConfig {
            inter_byte_delay: Duration::ZERO,
            inter_line_delay: Duration::from_millis(100),
            tx_eol: Eol::Keep,
            max_file_bytes: MAX_RAW_SEND_BYTES,
        };
        let (_handle, mut ev_rx) = s.send_file_paced(path, cfg).unwrap();
        std::thread::sleep(Duration::from_millis(25));

        // Simulate USB unplug while file send is paused between lines.
        dev.hung_up.store(true, Ordering::SeqCst);
        *world.plugged.lock().unwrap() = None;

        let events = drain_events(&mut ev_rx, Duration::from_secs(3));
        assert!(
            matches!(
                events.last(),
                Some(PacedSendEvent::Failed { error, .. }) if error.contains("disconnected")
            ),
            "expected Failed(disconnected), got {events:?}"
        );
        s.close();
    }

    #[test]
    fn rejects_empty_oversized_and_symlink_files() {
        let dev = Device::new();
        let world = World::new(Some(dev), None);
        let (s, _rx) =
            SerialSession::open_with(world.env(), "/dev/mock0", SerialOptions::new(115_200))
                .unwrap();
        wait_running(&s);

        let dir = tempfile::tempdir().unwrap();

        // 1. Empty file.
        let empty = dir.path().join("empty.bin");
        std::fs::write(&empty, b"").unwrap();
        let (_h, mut rx) = s
            .send_file_paced(empty, PacedSendConfig::default())
            .unwrap();
        let evs = drain_events(&mut rx, Duration::from_secs(2));
        assert!(
            matches!(
                evs.last(),
                Some(PacedSendEvent::Failed { bytes_sent: 0, .. })
            ),
            "{evs:?}"
        );

        // 2. Oversized file (against configured max) — sub-MiB limit formatted clearly, never "0 MiB".
        let big = dir.path().join("big.bin");
        std::fs::write(&big, vec![b'x'; 256]).unwrap();
        let cfg = PacedSendConfig {
            max_file_bytes: 64,
            ..Default::default()
        };
        let (_h, mut rx) = s.send_file_paced(big.clone(), cfg).unwrap();
        let evs = drain_events(&mut rx, Duration::from_secs(2));
        assert!(
            matches!(
                evs.last(),
                Some(PacedSendEvent::Failed {
                    bytes_sent: 0,
                    error,
                }) if error.contains("64 bytes") && !error.contains("0 MiB")
            ),
            "{evs:?}"
        );

        // 3. Symlink file (Unix).
        #[cfg(unix)]
        {
            let link = dir.path().join("link.bin");
            std::os::unix::fs::symlink(&big, &link).unwrap();
            let (_h, mut rx) = s.send_file_paced(link, PacedSendConfig::default()).unwrap();
            let evs = drain_events(&mut rx, Duration::from_secs(2));
            assert!(
                matches!(
                    evs.last(),
                    Some(PacedSendEvent::Failed { bytes_sent: 0, .. })
                ),
                "{evs:?}"
            );
        }

        s.close();
    }

    #[test]
    fn drop_handle_cancels_worker() {
        let dev = Device::new();
        let world = World::new(Some(dev), None);
        let (s, _rx) =
            SerialSession::open_with(world.env(), "/dev/mock0", SerialOptions::new(115_200))
                .unwrap();
        wait_running(&s);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("drop.txt");
        std::fs::write(&path, b"a\nb\nc\n").unwrap();

        let cfg = PacedSendConfig {
            inter_byte_delay: Duration::ZERO,
            inter_line_delay: Duration::from_secs(5),
            tx_eol: Eol::Keep,
            max_file_bytes: MAX_RAW_SEND_BYTES,
        };
        let (handle, mut ev_rx) = s.send_file_paced(path, cfg).unwrap();
        std::thread::sleep(Duration::from_millis(25));
        let t0 = Instant::now();
        drop(handle);
        let events = drain_events(&mut ev_rx, Duration::from_secs(2));
        assert!(
            matches!(events.last(), Some(PacedSendEvent::Cancelled { .. })),
            "{events:?}"
        );
        assert!(t0.elapsed() < Duration::from_millis(150));
        s.close();
    }

    #[test]
    fn crlf_with_cr_to_lf_and_inter_byte_honors_inter_line_delay() {
        let dev = Device::new();
        let world = World::new(Some(dev.clone()), None);
        let (s, _rx) =
            SerialSession::open_with(world.env(), "/dev/mock0", SerialOptions::new(115_200))
                .unwrap();
        wait_running(&s);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crlf.txt");
        // Two CRLF line breaks + one bare CR line break before final byte 'Z'.
        std::fs::write(&path, b"A\r\nB\r\nC\rZ").unwrap();

        let cfg = PacedSendConfig {
            inter_byte_delay: Duration::from_millis(3),
            inter_line_delay: Duration::from_millis(25),
            tx_eol: Eol::CrToLf,
            max_file_bytes: MAX_RAW_SEND_BYTES,
        };
        let t0 = Instant::now();
        let (_handle, mut ev_rx) = s.send_file_paced(path, cfg).unwrap();
        let events = drain_events(&mut ev_rx, Duration::from_secs(5));
        let elapsed = t0.elapsed();

        assert!(
            matches!(
                events.last(),
                Some(PacedSendEvent::Finished { bytes_sent: 9 })
            ),
            "{events:?}"
        );
        // 3 line breaks * 25ms = 75ms minimum; verify CrToLf did not skip inter-line pauses.
        assert!(
            elapsed >= Duration::from_millis(70),
            "expected >=70ms for 3 line breaks with 25ms inter_line_delay, got {elapsed:?}"
        );

        let w0 = Instant::now();
        while dev.written.lock().unwrap().as_slice() != b"A\nB\nC\nZ" {
            assert!(w0.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
        s.close();
    }
}
