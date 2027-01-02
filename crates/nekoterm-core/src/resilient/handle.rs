//! The handle a view holds ([`ResilientSession`]) and the end its engine holds ([`Port`]).

use super::LinkPhase;
use crate::stream::{
    BoxFuture, ByteSession, OUT_CHANNEL, SessionEnd, SessionEvent, SessionKind, SessionPair,
    SessionState, StateChange, TryWriteError,
};
use bytes::Bytes;
use std::any::Any;
use std::future::Future;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError, mpsc, watch};

/// Bytes of input that may wait for the server, from `write` until the engine drops the [`Input`].
pub const INPUT_BUDGET: usize = 1024 * 1024;

/// Typed or pasted input. It counts against [`INPUT_BUDGET`] until it is dropped, so an engine keeps it as long as
/// it may have to send it again.
pub(crate) struct Input {
    pub data: Bytes,
    _room: OwnedSemaphorePermit,
}

/// A Mosh or Eternal Terminal session behind [`ByteSession`].
pub struct ResilientSession {
    kind: SessionKind,
    input: mpsc::UnboundedSender<Input>,
    room: Arc<Semaphore>,
    size: watch::Sender<(u16, u16)>,
    /// True once closing was asked for. Never goes back to false.
    close: watch::Sender<bool>,
    phase: watch::Receiver<LinkPhase>,
}

/// What an engine holds. Dropping it without [`Port::finish`] ends the session as failed.
pub(crate) struct Port {
    pub input: mpsc::UnboundedReceiver<Input>,
    pub size: watch::Receiver<(u16, u16)>,
    close: watch::Receiver<bool>,
    phase: watch::Sender<LinkPhase>,
    connected: AtomicBool,
    room: Arc<Semaphore>,
    /// Output. Reserve room before taking the next piece of work, so that a slow view slows the session down.
    pub out: mpsc::Sender<SessionEvent>,
}

/// Both halves of a new session, in [`LinkPhase::AwaitingFirstContact`] and with its `Connecting` event queued.
pub(crate) fn pair(kind: SessionKind, cols: u16, rows: u16) -> (SessionPair, Port) {
    let (input, input_rx) = mpsc::unbounded_channel();
    let (size, size_rx) = watch::channel((cols, rows));
    let (close, close_rx) = watch::channel(false);
    let (phase_tx, phase) = watch::channel(LinkPhase::AwaitingFirstContact {
        since: Instant::now(),
    });
    let (out, events) = mpsc::channel(OUT_CHANNEL);
    let room = Arc::new(Semaphore::new(INPUT_BUDGET));
    let _ = out.try_send(SessionEvent::StateChanged(StateChange::Connecting));
    let session = ResilientSession {
        kind,
        input,
        room: room.clone(),
        size,
        close,
        phase,
    };
    let port = Port {
        input: input_rx,
        size: size_rx,
        close: close_rx,
        phase: phase_tx,
        connected: AtomicBool::new(false),
        room,
        out,
    };
    ((Box::new(session), events), port)
}

impl Port {
    /// Resolves when the session has to end: closed, its handle dropped, or nobody listens to its events any more.
    /// Resolves again each time it is called after that.
    pub async fn close_requested(&mut self) {
        // An error from the watch means that the handle is gone.
        self.close_signal().await
    }

    /// [`Port::close_requested`] as a future of its own, for an engine that waits for it beside the other fields of the
    /// port. It holds the event channel open, so drop it before [`Port::finish`].
    pub fn close_signal(&self) -> impl Future<Output = ()> + Send + use<> {
        let (mut close, out) = (self.close.clone(), self.out.clone());
        async move {
            tokio::select! {
                _ = close.wait_for(|c| *c) => {}
                _ = out.closed() => {}
            }
        }
    }

    /// Publish a phase, and tell the view when it is a new one. [`LinkPhase::Ended`] is set by [`Port::finish`] only.
    pub async fn set_phase(&self, phase: LinkPhase) {
        debug_assert!(!matches!(phase, LinkPhase::Ended(_)));
        let before = self.phase.send_replace(phase.clone());
        if before == phase {
            return;
        }
        let first = phase == LinkPhase::Connected && !self.connected.swap(true, Ordering::AcqRel);
        if first {
            self.emit(StateChange::Connected).await;
        }
        self.emit(StateChange::Link(phase)).await;
    }

    async fn emit(&self, change: StateChange) {
        let _ = self.out.send(SessionEvent::StateChanged(change)).await;
    }

    /// End the session: no more input is taken, and `End` is the last event.
    pub async fn finish(self, end: SessionEnd) {
        self.room.close();
        self.phase.send_replace(LinkPhase::Ended(end.clone()));
        let _ = self.out.send(SessionEvent::End(end)).await;
    }
}

impl Drop for Port {
    fn drop(&mut self) {
        self.room.close();
        if matches!(*self.phase.borrow(), LinkPhase::Ended(_)) {
            return;
        }
        let end = SessionEnd::Failed("the session stopped unexpectedly".into());
        self.phase.send_replace(LinkPhase::Ended(end.clone()));
        let _ = self.out.try_send(SessionEvent::End(end));
    }
}

impl ResilientSession {
    pub fn phase(&self) -> LinkPhase {
        self.phase.borrow().clone()
    }

    fn running(&self) -> bool {
        matches!(self.state(), SessionState::Running)
    }

    /// The budget a piece of input takes. One larger than the whole budget waits for all of it.
    fn cost(data: &Bytes) -> u32 {
        data.len().min(INPUT_BUDGET) as u32
    }

    fn queue(&self, data: Bytes, room: OwnedSemaphorePermit) -> bool {
        // Asked again: the session may have begun to close while this waited for room.
        self.running() && self.input.send(Input { data, _room: room }).is_ok()
    }
}

impl ByteSession for ResilientSession {
    fn kind(&self) -> SessionKind {
        self.kind
    }

    fn state(&self) -> SessionState {
        match &*self.phase.borrow() {
            LinkPhase::Ended(end) => SessionState::Ended(end.clone()),
            LinkPhase::Closing { .. } => SessionState::Closing,
            _ if *self.close.borrow() => SessionState::Closing,
            LinkPhase::AwaitingFirstContact { .. } => SessionState::Connecting,
            LinkPhase::Connected | LinkPhase::NoContact { .. } | LinkPhase::Reconnecting { .. } => {
                SessionState::Running
            }
        }
    }

    fn try_write(&self, data: Bytes) -> bool {
        self.try_send(data).is_ok()
    }

    fn try_send(&self, data: Bytes) -> Result<(), TryWriteError> {
        if !self.running() {
            return Err(TryWriteError::Closed);
        }
        if data.is_empty() {
            return Ok(());
        }
        match self.room.clone().try_acquire_many_owned(Self::cost(&data)) {
            Ok(room) => match self.queue(data, room) {
                true => Ok(()),
                false => Err(TryWriteError::Closed),
            },
            Err(TryAcquireError::NoPermits) => Err(TryWriteError::Full(data)),
            Err(TryAcquireError::Closed) => Err(TryWriteError::Closed),
        }
    }

    fn write<'a>(&'a self, data: Bytes) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            if !self.running() {
                return false;
            }
            if data.is_empty() {
                return true;
            }
            match self
                .room
                .clone()
                .acquire_many_owned(Self::cost(&data))
                .await
            {
                Ok(room) => self.queue(data, room),
                Err(_) => false,
            }
        })
    }

    fn write_blocking(&self, data: Bytes) -> bool {
        match crate::ssh::runtime::runtime() {
            Ok(rt) => rt.block_on(self.write(data)),
            Err(_) => false,
        }
    }

    fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        if matches!(self.phase(), LinkPhase::Ended(_)) {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "the session is not running",
            ));
        }
        self.size
            .send_if_modified(|s| std::mem::replace(s, (cols, rows)) != (cols, rows));
        Ok(())
    }

    fn close(&self) {
        // Writers that wait for room give up now, not when the engine gets to it.
        self.room.close();
        self.close.send_replace(true);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const SOON: Duration = Duration::from_secs(5);

    fn ended(s: &dyn ByteSession) -> bool {
        matches!(s.state(), SessionState::Ended(_))
    }

    #[tokio::test]
    async fn input_is_refused_before_contact_and_bounded_after_it() {
        let ((s, mut ev), mut port) = pair(SessionKind::Mosh, 80, 24);
        assert_eq!(s.state(), SessionState::Connecting);
        assert_eq!(s.try_send("x".into()), Err(TryWriteError::Closed));
        assert!(!s.write("x".into()).await);

        port.set_phase(LinkPhase::Connected).await;
        assert_eq!(s.state(), SessionState::Running);
        let big = Bytes::from(vec![b'a'; INPUT_BUDGET]);
        assert!(s.try_write(big));
        assert_eq!(s.try_send("y".into()), Err(TryWriteError::Full("y".into())));
        // Taken by the engine but not dropped: it may have to be sent again, so there is still no room.
        let held = port.input.recv().await.unwrap();
        assert!(!s.try_write("y".into()));
        drop(held);
        assert!(s.try_write("y".into()));
        assert_eq!(&port.input.recv().await.unwrap().data[..], b"y");
        // Larger than the budget: waits for all of it instead of for ever.
        assert!(s.try_write(Bytes::from(vec![b'b'; INPUT_BUDGET + 1])));

        let changes: Vec<_> = std::iter::from_fn(|| ev.try_recv().ok()).collect();
        assert_eq!(
            changes,
            [
                StateChange::Connecting,
                StateChange::Connected,
                StateChange::Link(LinkPhase::Connected)
            ]
            .map(SessionEvent::StateChanged)
        );
    }

    #[tokio::test]
    async fn the_connected_event_comes_once_and_repeats_are_silent() {
        let ((_s, mut ev), port) = pair(SessionKind::Et, 80, 24);
        let gap = LinkPhase::Reconnecting {
            since: Instant::now(),
            attempt: 1,
        };
        for p in [
            LinkPhase::Connected,
            LinkPhase::Connected,
            gap.clone(),
            LinkPhase::Connected,
        ] {
            port.set_phase(p).await;
        }
        let got: Vec<_> = std::iter::from_fn(|| ev.try_recv().ok()).collect();
        assert_eq!(
            got,
            [
                StateChange::Connecting,
                StateChange::Connected,
                StateChange::Link(LinkPhase::Connected),
                StateChange::Link(gap),
                StateChange::Link(LinkPhase::Connected),
            ]
            .map(SessionEvent::StateChanged)
        );
    }

    #[tokio::test]
    async fn closing_stops_input_at_once_and_wakes_writers_and_engine() {
        let ((s, _ev), mut port) = pair(SessionKind::Et, 80, 24);
        port.set_phase(LinkPhase::Connected).await;
        assert!(s.try_write(Bytes::from(vec![0; INPUT_BUDGET])));
        let s: Arc<dyn ByteSession> = Arc::from(s);
        let waiting = tokio::spawn({
            let s = s.clone();
            async move { s.write("late".into()).await }
        });
        tokio::task::yield_now().await;
        s.close();
        s.close();
        assert_eq!(s.state(), SessionState::Closing);
        assert_eq!(s.try_send("x".into()), Err(TryWriteError::Closed));
        assert!(!tokio::time::timeout(SOON, waiting).await.unwrap().unwrap());
        for _ in 0..2 {
            tokio::time::timeout(SOON, port.close_requested())
                .await
                .expect("the engine is told, also when it asks again");
        }
    }

    #[tokio::test]
    async fn a_dropped_handle_or_listener_asks_the_engine_to_end() {
        let ((s, ev), mut port) = pair(SessionKind::Mosh, 80, 24);
        drop(s);
        tokio::time::timeout(SOON, port.close_requested())
            .await
            .unwrap();
        drop(ev);

        let ((_s, ev), mut port) = pair(SessionKind::Mosh, 80, 24);
        drop(ev);
        tokio::time::timeout(SOON, port.close_requested())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn the_close_future_leaves_the_port_free() {
        let ((s, _ev), mut port) = pair(SessionKind::Mosh, 80, 24);
        let closing = port.close_signal();
        port.set_phase(LinkPhase::Connected).await;
        assert!(s.try_write("x".into()));
        let waiting = tokio::spawn(closing);
        assert_eq!(&port.input.recv().await.unwrap().data[..], b"x");
        assert!(!waiting.is_finished());
        s.close();
        tokio::time::timeout(SOON, waiting).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn the_end_is_last_also_when_the_engine_is_lost() {
        let ((s, mut ev), port) = pair(SessionKind::Et, 80, 24);
        port.finish(SessionEnd::Exited(5)).await;
        assert_eq!(s.state(), SessionState::Ended(SessionEnd::Exited(5)));
        assert!(s.resize(1, 1).is_err());
        ev.recv().await.unwrap();
        assert_eq!(
            ev.recv().await,
            Some(SessionEvent::End(SessionEnd::Exited(5)))
        );
        assert_eq!(ev.recv().await, None);

        let ((s, mut ev), port) = pair(SessionKind::Et, 80, 24);
        drop(port);
        assert!(ended(&*s));
        ev.recv().await.unwrap();
        assert!(matches!(
            ev.recv().await,
            Some(SessionEvent::End(SessionEnd::Failed(_)))
        ));
        assert_eq!(ev.recv().await, None);
    }

    #[tokio::test]
    async fn only_a_changed_size_reaches_the_engine() {
        let ((s, _ev), mut port) = pair(SessionKind::Mosh, 80, 24);
        s.resize(80, 24).unwrap();
        assert!(!port.size.has_changed().unwrap());
        s.resize(100, 30).unwrap();
        assert!(port.size.has_changed().unwrap());
        assert_eq!(*port.size.borrow_and_update(), (100, 30));
    }

    #[test]
    fn a_blocking_write_waits_for_room() {
        let ((s, _ev), mut port) = pair(SessionKind::Et, 80, 24);
        port.phase.send_replace(LinkPhase::Connected);
        assert!(s.write_blocking(Bytes::from(vec![0; INPUT_BUDGET])));
        let first = port.input.try_recv().unwrap();
        let writer = std::thread::spawn(move || s.write_blocking("z".into()));
        std::thread::sleep(Duration::from_millis(50));
        assert!(!writer.is_finished());
        drop(first);
        assert!(writer.join().unwrap());
    }

    #[tokio::test]
    async fn empty_writes_are_noops_and_connected_fires_once() {
        let ((s, mut ev), mut port) = pair(SessionKind::Mosh, 80, 24);
        // Even if NoContact is published before Connected, the first Connected still emits StateChange::Connected once.
        port.set_phase(LinkPhase::NoContact {
            since: Instant::now(),
        })
        .await;
        port.set_phase(LinkPhase::Connected).await;
        port.set_phase(LinkPhase::NoContact {
            since: Instant::now(),
        })
        .await;
        port.set_phase(LinkPhase::Connected).await;

        assert!(s.try_send(Bytes::new()).is_ok());
        assert!(s.write(Bytes::new()).await);
        assert!(
            port.input.try_recv().is_err(),
            "empty writes must not queue"
        );

        let mut connected_count = 0;
        while let Ok(e) = ev.try_recv() {
            if e == SessionEvent::StateChanged(StateChange::Connected) {
                connected_count += 1;
            }
        }
        assert_eq!(connected_count, 1);
    }
}
