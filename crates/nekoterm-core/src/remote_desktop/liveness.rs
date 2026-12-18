//! Is the server still there? A remote desktop session that goes quiet is either idle (a desktop
//! that does not change sends nothing at all) or dead (a pulled cable, a sleeping laptop, a NAT
//! entry that expired: no FIN or RST ever arrives). Only a question tells them apart.
//!
//! The rule, for both protocols:
//! - Any byte from the server counts as proof of life (`LiveReader` records it), so a slow server
//!   or a big update arriving in pieces is never dropped.
//! - After [`PROBE_AFTER`] without a byte the session asks a tiny question the server must answer
//!   (RDP: a one-pixel Refresh Rect; VNC: a one-pixel non-incremental update request).
//! - After [`DEAD_AFTER`] without a single byte the read fails with a "no data" error, which the
//!   session end reports as `DisconnectReason::ConnectionLost`. The limit is enforced inside the
//!   reader, so it also covers a server that stops in the middle of an update.
//!
//! 20 s lets the probe go out well before the limit and costs one 20-byte message per 20 s of
//! silence; 60 s is long enough to ride out a Wi-Fi roam or a VPN re-key (a few seconds to some
//! ten seconds) and short enough that a dead link is noticed within a minute.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, ReadBuf};
use tokio::time::{Instant, Sleep};

/// Silence after which the session asks the server a question.
pub(crate) const PROBE_AFTER: Duration = Duration::from_secs(20);
/// Silence (no byte at all) after which the connection counts as lost.
pub(crate) const DEAD_AFTER: Duration = Duration::from_secs(60);
/// Part of the read error's text that marks it as this timeout (`is_lost`).
const LOST_TEXT: &str = "no data from the server";

/// Whether an I/O error text is the one `LiveReader` makes when the server stayed silent.
pub(crate) fn is_lost(message: &str) -> bool {
    message.contains(LOST_TEXT)
}

/// When the last byte arrived, shared between the reader and the session loop.
#[derive(Clone, Debug)]
pub(crate) struct HeardClock {
    base: Instant,
    since_base_ns: Arc<AtomicU64>,
}

impl HeardClock {
    fn new(now: Instant) -> Self {
        Self {
            base: now,
            since_base_ns: Arc::new(AtomicU64::new(0)),
        }
    }

    fn touch(&self, now: Instant) {
        let ms = now.saturating_duration_since(self.base).as_nanos() as u64;
        self.since_base_ns.fetch_max(ms, Ordering::Relaxed);
    }

    /// When the last byte arrived (the start of the session before the first one).
    pub(crate) fn last(&self) -> Instant {
        self.base + Duration::from_nanos(self.since_base_ns.load(Ordering::Relaxed))
    }
}

/// An `AsyncRead` that notes every byte and fails after [`DEAD_AFTER`] without one.
pub(crate) struct LiveReader<R> {
    inner: R,
    clock: HeardClock,
    dead_after: Duration,
    timer: Pin<Box<Sleep>>,
}

impl<R> LiveReader<R> {
    pub(crate) fn new(inner: R) -> (Self, HeardClock) {
        Self::with_limit(inner, DEAD_AFTER)
    }

    fn with_limit(inner: R, dead_after: Duration) -> (Self, HeardClock) {
        let now = Instant::now();
        let clock = HeardClock::new(now);
        let reader = Self {
            inner,
            clock: clock.clone(),
            dead_after,
            timer: Box::pin(tokio::time::sleep_until(now + dead_after)),
        };
        (reader, clock)
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for LiveReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = &mut *self;
        let before = buf.filled().len();
        match Pin::new(&mut this.inner).poll_read(cx, buf) {
            Poll::Ready(res) => {
                if res.is_ok() && buf.filled().len() > before {
                    let now = Instant::now();
                    this.clock.touch(now);
                    this.timer.as_mut().reset(now + this.dead_after);
                }
                Poll::Ready(res)
            }
            Poll::Pending => match this.timer.as_mut().poll(cx) {
                Poll::Ready(()) => Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "connection lost ({LOST_TEXT} for {} s)",
                        this.dead_after.as_secs()
                    ),
                ))),
                Poll::Pending => Poll::Pending,
            },
        }
    }
}

/// When to send the probe. One probe per silence: it is asked again only after a byte arrived.
#[derive(Debug, Default)]
pub(crate) struct Prober {
    sent_at: Option<Instant>,
}

impl Prober {
    /// True once, when the silence since `last_heard` has reached [`PROBE_AFTER`] and no probe is
    /// out yet. The caller then sends it.
    pub(crate) fn due(&mut self, last_heard: Instant, now: Instant) -> bool {
        if now.saturating_duration_since(last_heard) < PROBE_AFTER || self.outstanding(last_heard) {
            return false;
        }
        self.sent_at = Some(now);
        true
    }

    /// A probe went out and nothing has been heard since.
    pub(crate) fn outstanding(&self, last_heard: Instant) -> bool {
        self.sent_at.is_some_and(|s| s > last_heard)
    }

    /// When the session loop should look again: when the probe is due, or (with one out) when the
    /// reader gives up. With a probe out it is never sooner than a second from `now`, so a wake
    /// just before the reader's own limit cannot spin.
    pub(crate) fn next_wake(&self, last_heard: Instant, now: Instant) -> Instant {
        if self.outstanding(last_heard) {
            (last_heard + DEAD_AFTER).max(now + Duration::from_secs(1))
        } else {
            last_heard + PROBE_AFTER
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    #[test]
    fn the_limits_leave_room_for_a_probe_and_its_answer() {
        assert!(PROBE_AFTER * 2 <= DEAD_AFTER);
        assert!(PROBE_AFTER >= secs(10));
    }

    #[test]
    fn only_the_reader_s_own_error_counts_as_lost() {
        let text = io::Error::new(
            io::ErrorKind::TimedOut,
            format!("connection lost ({LOST_TEXT} for 60 s)"),
        )
        .to_string();
        assert!(is_lost(&text));
        for other in [
            "connection reset by peer",
            "I/O error: timed out",
            "unexpected end of file",
            "",
        ] {
            assert!(!is_lost(other), "{other}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_prober_asks_once_per_silence_and_again_after_a_byte() {
        let t0 = Instant::now();
        let mut p = Prober::default();
        assert!(!p.due(t0, t0 + secs(19)), "not yet");
        assert_eq!(p.next_wake(t0, t0 + secs(5)), t0 + PROBE_AFTER);
        assert!(
            p.due(t0, t0 + secs(20)),
            "due after twenty seconds of silence"
        );
        assert!(
            !p.due(t0, t0 + secs(21)),
            "asked once, then waits for an answer"
        );
        assert!(!p.due(t0, t0 + secs(59)));
        assert!(p.outstanding(t0));
        assert_eq!(p.next_wake(t0, t0 + secs(21)), t0 + DEAD_AFTER);
        // Past the limit with a probe out: look again in a second, never at once.
        assert_eq!(
            p.next_wake(t0, t0 + secs(61)),
            t0 + secs(62),
            "no spinning near the limit"
        );
        // A byte arrives at +30 s: the probe is answered; twenty more quiet seconds, another one.
        let heard = t0 + secs(30);
        assert!(!p.outstanding(heard));
        assert!(!p.due(heard, heard + secs(19)));
        assert!(p.due(heard, heard + secs(20)));
    }

    /// A server that sends nothing at all: the read fails at the limit, not before.
    #[tokio::test(start_paused = true)]
    async fn a_silent_server_ends_the_read_after_the_limit() {
        let (client, _server) = tokio::io::duplex(64);
        let (mut r, clock) = LiveReader::new(client);
        let start = Instant::now();
        let mut buf = [0u8; 4];
        let err = r.read(&mut buf).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(is_lost(&err.to_string()), "{err}");
        assert_eq!(Instant::now() - start, DEAD_AFTER);
        assert_eq!(clock.last(), start, "no byte was ever heard");
    }

    /// A slow but living server is never dropped: every byte restarts the count, also in the
    /// middle of one message, and a read that is not being waited on does not use up time.
    #[tokio::test(start_paused = true)]
    async fn any_byte_restarts_the_limit() {
        let (client, mut server) = tokio::io::duplex(64);
        let (mut r, clock) = LiveReader::new(client);
        let start = Instant::now();
        let feeder = tokio::spawn(async move {
            // One byte every 50 s: far more than the limit in all, never more than it in a gap.
            for b in 1..=5u8 {
                tokio::time::sleep(secs(50)).await;
                server.write_all(&[b]).await.unwrap();
            }
            server
        });
        let mut got = [0u8; 5];
        r.read_exact(&mut got).await.expect("a slow server stays");
        assert_eq!(got, [1, 2, 3, 4, 5]);
        assert_eq!(Instant::now() - start, secs(250));
        assert_eq!(clock.last(), start + secs(250));
        let _server = feeder.await.unwrap();
        // And then it goes quiet for good: the limit counts from the last byte.
        let err = r.read(&mut got).await.unwrap_err();
        assert!(is_lost(&err.to_string()));
        assert_eq!(Instant::now() - start, secs(250) + DEAD_AFTER);
    }

    /// A closed connection is not "lost": the end of the stream is the server's own answer.
    #[tokio::test(start_paused = true)]
    async fn a_closed_stream_is_an_end_of_file_not_a_loss() {
        let (client, server) = tokio::io::duplex(64);
        let (mut r, _clock) = LiveReader::new(client);
        drop(server);
        let mut buf = [0u8; 4];
        assert_eq!(r.read(&mut buf).await.unwrap(), 0);
    }
}
