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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, ReadBuf};
use tokio::time::{Instant, Sleep};

use super::RemoteDesktopError;

/// Silence after which the session asks the server a question.
pub(crate) const PROBE_AFTER: Duration = Duration::from_secs(20);
/// Silence (no byte at all) after which the connection counts as lost.
pub(crate) const DEAD_AFTER: Duration = Duration::from_secs(60);
/// Time given to the session loop to send its probe when the reader's limit is found past with no
/// probe out (the clock jumped, for example over a sleep of the computer).
pub(crate) const PROBE_GRACE: Duration = Duration::from_secs(15);
/// Whether a read error means the link itself is gone (as opposed to the server closing it): the
/// operating system's keep-alive gave up, or the peer's end vanished.
fn is_link_failure(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::TimedOut
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::NotConnected
    )
}

/// When the last byte arrived, shared between the reader and the session loop. It also says
/// whether the reader's failure was a lost link (`lost`), so the session end can report it as
/// `RemoteDesktopError::ConnectionLost` without reading the error's text.
#[derive(Clone, Debug)]
pub(crate) struct HeardClock {
    base: Instant,
    since_base_ns: Arc<AtomicU64>,
    lost: Arc<AtomicBool>,
    limit_on: Arc<AtomicBool>,
    /// When the last probe went out (ns since `base`, plus one; 0 = none yet). Written by the
    /// session loop's `Prober`, read by the reader: the reader fails a silence only when a probe
    /// that went out after the last byte stayed unanswered.
    probe_sent_ns: Arc<AtomicU64>,
}

impl HeardClock {
    fn new(now: Instant) -> Self {
        Self {
            base: now,
            since_base_ns: Arc::new(AtomicU64::new(0)),
            lost: Arc::new(AtomicBool::new(false)),
            limit_on: Arc::new(AtomicBool::new(true)),
            probe_sent_ns: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Turn the silence limit on or off. It is off for a server that cannot be asked a question
    /// (RDP without `refreshRectSupport`): its silence may be an idle desktop. The operating
    /// system's keep-alive still finds a dead link then.
    pub(crate) fn set_limit(&self, on: bool) {
        self.limit_on.store(on, Ordering::Relaxed);
    }

    /// The reader failed because the link is gone (silence limit or keep-alive), not because the
    /// server closed or sent bad data.
    pub(crate) fn lost(&self) -> bool {
        self.lost.load(Ordering::Relaxed)
    }

    /// Turn an `Io` error into `ConnectionLost` when the reader marked it as a lost link.
    pub(crate) fn typed(
        &self,
        result: Result<(), RemoteDesktopError>,
    ) -> Result<(), RemoteDesktopError> {
        match result {
            Err(RemoteDesktopError::Io(m)) if self.lost() => {
                Err(RemoteDesktopError::ConnectionLost(m))
            }
            other => other,
        }
    }

    /// The session loop sent its question now.
    fn note_probe(&self, now: Instant) {
        let ns = now.saturating_duration_since(self.base).as_nanos() as u64;
        self.probe_sent_ns
            .store(ns.saturating_add(1), Ordering::Relaxed);
    }

    /// When the last probe went out.
    fn probe_sent_at(&self) -> Option<Instant> {
        match self.probe_sent_ns.load(Ordering::Relaxed) {
            0 => None,
            ns => Some(self.base + Duration::from_nanos(ns - 1)),
        }
    }

    /// A probe went out after the last byte and nothing has been heard since.
    fn probe_unanswered(&self) -> bool {
        let sent = self.probe_sent_ns.load(Ordering::Relaxed);
        sent != 0 && sent > self.since_base_ns.load(Ordering::Relaxed)
    }

    fn touch(&self, now: Instant) {
        let ms = now.saturating_duration_since(self.base).as_nanos() as u64;
        self.since_base_ns.fetch_max(ms, Ordering::Relaxed);
    }

    /// Record local work that kept the reader paused (e.g. a full graphics decode queue) so
    /// the session is treated as busy rather than silent.
    pub(crate) fn note_activity(&self, now: Instant) {
        self.touch(now);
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
    /// The probe that was already given one grace period (a probe is graced once, so a link that
    /// stays silent after the grace still fails).
    graced_probe: Option<Instant>,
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
            graced_probe: None,
        };
        (reader, clock)
    }
}

impl<R> LiveReader<R> {
    /// The unanswered probe is older than the limit and has not had its grace period yet.
    fn probe_went_stale(&self) -> bool {
        match self.clock.probe_sent_at() {
            Some(sent) => {
                Instant::now().saturating_duration_since(sent) > self.dead_after
                    && self.graced_probe != Some(sent)
            }
            None => false,
        }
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
                if let Err(e) = &res
                    && is_link_failure(e.kind())
                {
                    this.clock.lost.store(true, Ordering::Relaxed);
                }
                Poll::Ready(res)
            }
            Poll::Pending => loop {
                match this.timer.as_mut().poll(cx) {
                    Poll::Ready(()) if !this.clock.limit_on.load(Ordering::Relaxed) => {
                        // No limit for this server: look again a limit from now.
                        this.timer.as_mut().reset(Instant::now() + this.dead_after);
                    }
                    Poll::Ready(())
                        if this.clock.last() + this.dead_after > this.timer.deadline() =>
                    {
                        // Activity (e.g. graphics decode back-pressure) moved the clock forward
                        // while the reader was paused.
                        this.timer
                            .as_mut()
                            .reset(this.clock.last() + this.dead_after);
                    }
                    Poll::Ready(()) if !this.clock.probe_unanswered() => {
                        // The limit is past but nobody has asked yet (the machine slept, so
                        // the session loop had no chance to send its probe): give it the chance
                        // before calling the link dead. A session loop that never probes while the
                        // limit is on would keep this going forever; both session loops probe
                        // whenever the limit is on (RDP turns the limit on only for a server that
                        // answers the probe), so that case does not arise.
                        this.timer.as_mut().reset(Instant::now() + PROBE_GRACE);
                    }
                    Poll::Ready(()) if this.probe_went_stale() => {
                        // A probe went out, but longer ago than the limit: the machine slept
                        // after sending it, and its answer (or the failure) could not be seen
                        // meanwhile. Give that probe one grace period to be answered.
                        this.graced_probe = this.clock.probe_sent_at();
                        this.timer.as_mut().reset(Instant::now() + PROBE_GRACE);
                    }
                    Poll::Ready(()) => {
                        this.clock.lost.store(true, Ordering::Relaxed);
                        break Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!(
                                "no data from the server for {} s",
                                this.dead_after.as_secs()
                            ),
                        )));
                    }
                    Poll::Pending => break Poll::Pending,
                }
            },
        }
    }
}

/// When to send the probe. One probe per silence: it is asked again only after a byte arrived.
#[derive(Debug, Default)]
pub(crate) struct Prober {
    sent_at: Option<Instant>,
    clock: Option<HeardClock>,
}

impl Prober {
    /// A prober that tells the reader of `clock` when it sent a probe.
    pub(crate) fn for_clock(clock: &HeardClock) -> Self {
        Self {
            sent_at: None,
            clock: Some(clock.clone()),
        }
    }

    /// True once, when the silence since `last_heard` has reached [`PROBE_AFTER`] and no probe is
    /// out yet. The caller then sends it.
    pub(crate) fn due(&mut self, last_heard: Instant, now: Instant) -> bool {
        if now.saturating_duration_since(last_heard) < PROBE_AFTER || self.outstanding(last_heard) {
            return false;
        }
        self.sent_at = Some(now);
        if let Some(clock) = &self.clock {
            clock.note_probe(now);
        }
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

    /// A lost link is told by a flag, not by the error's text: the silence limit and the system's
    /// keep-alive failures set it; a closed stream or other errors do not.
    #[test]
    fn only_a_failed_link_counts_as_lost() {
        for k in [
            io::ErrorKind::TimedOut,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::NotConnected,
        ] {
            assert!(is_link_failure(k), "{k:?}");
        }
        for k in [
            io::ErrorKind::UnexpectedEof,
            io::ErrorKind::InvalidData,
            io::ErrorKind::BrokenPipe,
            io::ErrorKind::Other,
        ] {
            assert!(!is_link_failure(k), "{k:?}");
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
        // The session loop asks after the probe time, as it does in a session.
        let probing = clock.clone();
        tokio::spawn(async move {
            tokio::time::sleep(PROBE_AFTER).await;
            Prober::for_clock(&probing).due(probing.last(), Instant::now());
        });
        let mut buf = [0u8; 4];
        let err = r.read(&mut buf).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(clock.lost(), "{err}");
        assert_eq!(Instant::now() - start, DEAD_AFTER);
        assert_eq!(clock.last(), start, "no byte was ever heard");
    }

    /// A1a-2: the clock jumps over the limit in one step (the computer slept) while the reader
    /// waits and no probe has gone out. The reader must not fail the link: it gives the session
    /// loop the chance to ask; an answer keeps the session.
    #[tokio::test(start_paused = true)]
    async fn a_jump_over_the_limit_without_a_probe_is_not_a_loss() {
        let (client, mut server) = tokio::io::duplex(64);
        let (mut r, clock) = LiveReader::new(client);
        let reader = tokio::spawn(async move {
            let mut b = [0u8; 1];
            let res = r.read_exact(&mut b).await;
            (res, b[0])
        });
        tokio::task::yield_now().await;
        tokio::time::advance(secs(120)).await; // one step, as a sleep of the machine would be
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert!(!reader.is_finished(), "no failure before anyone has asked");
        assert!(!clock.lost());
        // The session loop wakes, sees the silence and sends its probe.
        let mut prober = Prober::for_clock(&clock);
        assert!(prober.due(clock.last(), Instant::now()));
        // The server answers.
        server.write_all(&[7]).await.unwrap();
        let (res, b) = tokio::time::timeout(secs(1), reader)
            .await
            .expect("read ends")
            .unwrap();
        res.unwrap();
        assert_eq!(b, 7);
        assert!(!clock.lost());
    }

    /// The same jump, but the server never answers the probe that follows: the link is lost within
    /// the grace time after the probe, not before.
    #[tokio::test(start_paused = true)]
    async fn a_jump_then_an_unanswered_probe_is_a_loss_within_the_grace_time() {
        let (client, _server) = tokio::io::duplex(64);
        let (mut r, clock) = LiveReader::new(client);
        let reader = tokio::spawn(async move {
            let mut b = [0u8; 1];
            r.read_exact(&mut b).await
        });
        tokio::task::yield_now().await;
        tokio::time::advance(secs(120)).await;
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert!(!reader.is_finished());
        let mut prober = Prober::for_clock(&clock);
        let probe_at = Instant::now();
        assert!(prober.due(clock.last(), probe_at));
        let err = tokio::time::timeout(secs(30), reader)
            .await
            .expect("fails within the grace time")
            .unwrap()
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(clock.lost());
        assert!(Instant::now() - probe_at <= PROBE_GRACE + secs(1));
    }

    /// The probe went out at +20 s and the machine then slept past the limit: the unanswered probe
    /// is older than the limit when the machine wakes. It gets one grace period; an answer in it
    /// keeps the session, silence after it is a loss.
    #[tokio::test(start_paused = true)]
    async fn a_probe_older_than_the_limit_on_wake_gets_one_grace_period() {
        for answered in [true, false] {
            let (client, mut server) = tokio::io::duplex(64);
            let (mut r, clock) = LiveReader::new(client);
            let reader = tokio::spawn(async move {
                let mut b = [0u8; 1];
                r.read_exact(&mut b).await.map(|_| b[0])
            });
            tokio::task::yield_now().await;
            tokio::time::advance(PROBE_AFTER).await;
            tokio::task::yield_now().await;
            let mut prober = Prober::for_clock(&clock);
            assert!(prober.due(clock.last(), Instant::now()));
            // The sleep: far past the limit in one step, with the probe out and unanswered.
            tokio::time::advance(secs(200)).await;
            for _ in 0..5 {
                tokio::task::yield_now().await;
            }
            assert!(
                !reader.is_finished(),
                "answered={answered}: a grace period first"
            );
            assert!(!clock.lost());
            if answered {
                server.write_all(&[3]).await.unwrap();
                let b = tokio::time::timeout(secs(1), reader)
                    .await
                    .expect("read ends")
                    .unwrap()
                    .unwrap();
                assert_eq!(b, 3);
                assert!(!clock.lost());
            } else {
                let err = tokio::time::timeout(PROBE_GRACE + secs(2), reader)
                    .await
                    .expect("fails after the grace period")
                    .unwrap()
                    .unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::TimedOut);
                assert!(clock.lost());
            }
        }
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
        // And then it goes quiet for good: the limit counts from the last byte (the session loop
        // asks after the probe time, as in a session).
        let probing = clock.clone();
        tokio::spawn(async move {
            tokio::time::sleep(PROBE_AFTER).await;
            Prober::for_clock(&probing).due(probing.last(), Instant::now());
        });
        r.read(&mut got).await.unwrap_err();
        assert!(clock.lost());
        assert_eq!(Instant::now() - start, secs(250) + DEAD_AFTER);
    }

    /// A closed connection is not "lost": the end of the stream is the server's own answer.
    #[tokio::test(start_paused = true)]
    async fn a_closed_stream_is_an_end_of_file_not_a_loss() {
        let (client, server) = tokio::io::duplex(64);
        let (mut r, clock) = LiveReader::new(client);
        drop(server);
        let mut buf = [0u8; 4];
        assert_eq!(r.read(&mut buf).await.unwrap(), 0);
        assert!(!clock.lost());
    }

    /// With the limit off (a server that cannot be asked) a long silence is not a failure; turning
    /// it on again counts from then.
    #[tokio::test(start_paused = true)]
    async fn with_the_limit_off_silence_is_not_a_loss() {
        let (client, mut server) = tokio::io::duplex(64);
        let (mut r, clock) = LiveReader::new(client);
        clock.set_limit(false);
        let reader = tokio::spawn(async move {
            let mut b = [0u8; 1];
            let res = r.read_exact(&mut b).await;
            (res, b[0])
        });
        tokio::time::sleep(DEAD_AFTER * 3).await;
        assert!(!reader.is_finished(), "still waiting after three limits");
        assert!(!clock.lost());
        server.write_all(&[9]).await.unwrap();
        let (res, b) = tokio::time::timeout(secs(1), reader)
            .await
            .expect("read ends")
            .unwrap();
        res.unwrap();
        assert_eq!(b, 9);
    }

    /// The session end turns the reader's failure into the typed variant, and nothing else.
    #[test]
    fn the_session_end_types_a_lost_link_by_the_flag() {
        let clock = HeardClock::new(Instant::now());
        let io = || Err(RemoteDesktopError::Io("whatever the text says".into()));
        assert!(matches!(clock.typed(io()), Err(RemoteDesktopError::Io(_))));
        clock.lost.store(true, Ordering::Relaxed);
        assert!(matches!(
            clock.typed(io()),
            Err(RemoteDesktopError::ConnectionLost(_))
        ));
        assert!(matches!(
            clock.typed(Err(RemoteDesktopError::TimedOut)),
            Err(RemoteDesktopError::TimedOut)
        ));
        assert!(clock.typed(Ok(())).is_ok());
    }
}
