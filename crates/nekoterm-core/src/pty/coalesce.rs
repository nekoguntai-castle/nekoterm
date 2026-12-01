//! Output coalescing shared by every PTY backend: bytes read from the pty
//! accumulate in `pending` and go out as frames. The first read after the pty
//! has been quiet is flushed at once (unless it ends inside a character), so a
//! keystroke echo is not delayed;
//! reads that follow within one [`WINDOW`] of a flush are batched and leave
//! together when the window ends or when [`FLUSH_SIZE`] bytes are pending. A
//! flush never splits a UTF-8 character if the rest can still arrive within the
//! window (see `utf8.rs`). The backend supplies the [`FrameSink`] (a bounded
//! channel send that blocks, which is the backpressure) and decides when to
//! call `after_read` / `on_timer`.
//!
//! # The two constants
//!
//! Measured with `scripts/selftest.sh` (a 50 MB flood through the GUI, software
//! rendering, a shared machine) by varying one value at a time and running the
//! configurations interleaved, six rounds each: WINDOW 4, 10, 16 and 33 ms and
//! FLUSH_SIZE 16, 64 and 256 KiB all gave a median flood throughput of 91 to
//! 102 MB/s and a median keystroke-to-frame latency of 19 ms (one frame at the
//! software renderer's pace; 24 ms for 256 KiB, whose runs included two hit by
//! other load on the machine), with no ordering that survived the run-to-run
//! noise. Throughput is limited by the terminal parser (about 108 MB/s on its
//! own), not by framing, so the values are chosen on the grounds below and not
//! because a neighbour was measurably better.

use crate::utf8::incomplete_tail_len;
use bytes::{Bytes, BytesMut};
use std::time::{Duration, Instant};

/// Coalescing window. It is kept under one frame at 60 Hz (16.7 ms): a held
/// byte reaches the UI at most one window late, so the extra latency stays
/// inside the frame that would have shown it anyway, while a burst of small
/// reads (a program printing line by line) still turns into one frame per
/// window instead of one per read, which saves UI wake-ups and parser calls.
pub(crate) const WINDOW: Duration = Duration::from_millis(10);
/// Flush as soon as this much is pending. A quarter of the 256 KiB read arena
/// (`unix.rs`, `win_pump.rs`), so a frame is always a small slice of one
/// arena and the [`super::OUT_CHANNEL`] frames in flight stay at about 512 KiB;
/// large enough that a flood costs one channel send per 64 KiB rather than per
/// read.
pub(crate) const FLUSH_SIZE: usize = 64 * 1024;

/// Why a send gave up.
pub(crate) enum Stop {
    /// The consumer dropped its receiver.
    Gone,
    /// The session is closing; output no longer matters.
    Closing,
}

/// Where flushed frames go. `send_data` blocks while the consumer is slow.
pub(crate) trait FrameSink {
    fn send_data(&mut self, b: Bytes) -> Result<(), Stop>;
}

pub(crate) struct Out<S: FrameSink> {
    pub(crate) pending: BytesMut,
    last_flush: Option<Instant>,
    pub(crate) deadline: Option<Instant>,
    pub(crate) sink: S,
}

impl<S: FrameSink> Out<S> {
    pub(crate) fn new(sink: S) -> Out<S> {
        Out {
            pending: BytesMut::new(),
            last_flush: None,
            deadline: None,
            sink,
        }
    }

    /// Hand pending bytes to the consumer. Blocks while the channel is full,
    /// which stops pty reads: that is the backpressure.
    /// `hold_tail` keeps a trailing incomplete UTF-8 sequence for the next frame.
    pub(crate) fn flush(&mut self, hold_tail: bool) -> Result<(), Stop> {
        let hold = if hold_tail {
            incomplete_tail_len(&self.pending)
        } else {
            0
        };
        let n = self.pending.len() - hold;
        self.deadline = None;
        if n == 0 {
            if hold > 0 {
                self.deadline = Some(Instant::now() + WINDOW);
            }
            return Ok(());
        }
        let frame = self.pending.split_to(n).freeze();
        if hold > 0 {
            self.deadline = Some(Instant::now() + WINDOW);
        }
        let r = self.sink.send_data(frame);
        self.last_flush = Some(Instant::now());
        r
    }

    /// Zero-copy fast path when `pending` is empty and a single `Bytes` chunk can flush right
    /// away. Returns `None` if coalescing or holding a partial UTF-8 tail is needed.
    pub(crate) fn try_passthrough(&mut self, b: &Bytes, now: Instant) -> Option<Result<(), Stop>> {
        if !self.pending.is_empty() || b.is_empty() {
            return None;
        }
        let idle = self
            .last_flush
            .is_none_or(|t| now.duration_since(t) >= WINDOW);
        if (idle || b.len() >= FLUSH_SIZE) && incomplete_tail_len(b) == 0 {
            self.deadline = None;
            let r = self.sink.send_data(b.clone());
            self.last_flush = Some(Instant::now());
            Some(r)
        } else {
            None
        }
    }

    /// Decide what to do after bytes were appended to `pending` at time `now`.
    pub(crate) fn after_read(&mut self, now: Instant) -> Result<(), Stop> {
        let idle = self
            .last_flush
            .is_none_or(|t| now.duration_since(t) >= WINDOW);
        if self.pending.len() >= FLUSH_SIZE {
            self.flush(true)
        } else if idle && incomplete_tail_len(&self.pending) == 0 {
            self.flush(false)
        } else {
            if self.deadline.is_none() {
                let wait = if idle {
                    WINDOW
                } else {
                    let el = self.last_flush.map_or(WINDOW, |t| now.duration_since(t));
                    WINDOW.saturating_sub(el)
                };
                self.deadline = Some(now + wait);
            }
            Ok(())
        }
    }

    /// Flush whatever the coalescing window was holding once its deadline passed.
    pub(crate) fn on_timer(&mut self, now: Instant) -> Result<(), Stop> {
        if self.deadline.is_some_and(|d| now >= d) {
            self.flush(false)
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pty::Event;
    use tokio::sync::mpsc;

    struct TestSink(mpsc::Sender<Event>);

    impl FrameSink for TestSink {
        fn send_data(&mut self, b: Bytes) -> Result<(), Stop> {
            self.0.try_send(Event::Data(b)).map_err(|_| Stop::Gone)
        }
    }

    fn sink() -> (Out<TestSink>, mpsc::Receiver<Event>) {
        let (tx, rx) = mpsc::channel(64);
        (Out::new(TestSink(tx)), rx)
    }

    fn push(out: &mut Out<TestSink>, bytes: &[u8]) {
        out.pending.extend_from_slice(bytes);
    }

    fn frames(rx: &mut mpsc::Receiver<Event>) -> Vec<Vec<u8>> {
        let mut v = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let Event::Data(b) = ev {
                v.push(b.to_vec());
            }
        }
        v
    }

    #[test]
    fn first_read_after_idle_goes_out_at_once() {
        let (mut out, mut rx) = sink();
        let t0 = Instant::now();
        push(&mut out, b"hello");
        assert!(out.after_read(t0).is_ok());
        assert_eq!(frames(&mut rx), vec![b"hello".to_vec()]);
        assert!(out.deadline.is_none());
    }

    #[test]
    fn reads_inside_the_window_are_coalesced_until_the_deadline() {
        let (mut out, mut rx) = sink();
        let t0 = Instant::now();
        push(&mut out, b"a");
        assert!(out.after_read(t0).is_ok());
        // Three more reads within the window after the flush: held.
        for (i, s) in [b"b", b"c", b"d"].iter().enumerate() {
            push(&mut out, *s);
            assert!(
                out.after_read(t0 + Duration::from_millis(1 + i as u64))
                    .is_ok()
            );
        }
        assert_eq!(frames(&mut rx), vec![b"a".to_vec()]);
        assert!(out.deadline.is_some());
        assert!(
            out.on_timer(t0 + Duration::from_millis(5)).is_ok(),
            "before the deadline nothing happens"
        );
        assert!(frames(&mut rx).is_empty());
        assert!(out.on_timer(t0 + Duration::from_millis(50)).is_ok());
        assert_eq!(frames(&mut rx), vec![b"bcd".to_vec()]);
    }

    #[test]
    fn a_split_utf8_sequence_is_held_and_completed() {
        let (mut out, mut rx) = sink();
        let t0 = Instant::now();
        // First two bytes of U+3053 (3 bytes) after an idle gap: not flushed.
        push(&mut out, b"ab\xe3\x81");
        assert!(out.after_read(t0).is_ok());
        assert!(frames(&mut rx).is_empty());
        assert!(out.deadline.is_some());
        // The last byte arrives inside the window: one frame, complete.
        push(&mut out, b"\x93");
        assert!(out.after_read(t0 + Duration::from_millis(2)).is_ok());
        assert!(out.on_timer(t0 + Duration::from_millis(20)).is_ok());
        assert_eq!(frames(&mut rx), vec!["ab\u{3053}".as_bytes().to_vec()]);
    }

    #[test]
    fn an_incomplete_sequence_is_released_when_the_window_ends() {
        let (mut out, mut rx) = sink();
        let t0 = Instant::now();
        push(&mut out, b"x\xe3");
        assert!(out.after_read(t0).is_ok());
        assert!(out.on_timer(t0 + Duration::from_millis(20)).is_ok());
        assert_eq!(frames(&mut rx), vec![b"x\xe3".to_vec()]);
    }

    #[test]
    fn a_size_triggered_flush_keeps_the_partial_character_back() {
        let (mut out, mut rx) = sink();
        let t0 = Instant::now();
        let mut data = vec![b'a'; FLUSH_SIZE];
        data.extend_from_slice(b"\xf0\x9f"); // first two bytes of a 4-byte emoji
        push(&mut out, &data);
        assert!(out.after_read(t0).is_ok());
        let f = frames(&mut rx);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].len(), FLUSH_SIZE);
        assert_eq!(&out.pending[..], b"\xf0\x9f");
    }
}
