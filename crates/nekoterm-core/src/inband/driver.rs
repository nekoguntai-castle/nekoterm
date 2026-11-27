//! The async driver: sits between a session's event receiver and the GUI.
//!
//! [`attach`] takes the `Receiver<SessionEvent>` a session constructor returned (and the session
//! for writing) and returns [`Inband`]: a new event receiver ([`InbandEvent`], the original
//! events plus [`TransferEvent`]s) and an [`InbandControl`] for accept, decline, skip, cancel and
//! manual starts (XMODEM and YMODEM have no signature).
//!
//! Behaviour that matters for correctness:
//!
//! * Ordinary output is forwarded as the same `Bytes` (no copy), in order. The only exception is
//!   the few bytes the detector withholds because they might begin a signature (at most
//!   [`DetectorConfig::hold_timeout`], then they are forwarded).
//! * A recognised start is an *offer*: nothing is sent and nothing is written until
//!   [`InbandControl::accept`]. While an offer waits, the output after the signature is kept (up
//!   to 256 KiB, then the session is not read any more: backpressure) and, if the offer is
//!   declined without aborting the remote, all of it is shown as ordinary output. An unanswered
//!   offer is declined that way after `offer_timeout`, so output never stays hidden.
//! * A transfer reads the session through the same bounded channel as before (backpressure to the
//!   session's reader) and writes through a separate task, so a full write queue never stops
//!   reading (no deadlock between two sides that both write). Senders are asked for more data only
//!   when fewer than 64 KiB wait to be written: a slow pipe slows the sender.
//! * When a transfer ends, `Done` hands back the bytes that followed it; `Aborted` (cancel,
//!   failure) swallows protocol leftovers for a short while (until the line is quiet for 250 ms,
//!   at most 3 s, or until text arrives) so the terminal is not filled with binary junk, then
//!   normal output resumes.
//! * A session that ends during a transfer ends the transfer (`Failed(SessionEnded)`) before the
//!   `End` event is forwarded.

use super::detect::{Detector, DetectorConfig, Trigger};
use super::*;
use crate::stream::{ByteSession, SessionEvent};
use bytes::Bytes;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tokio::time::Instant as TInstant;

/// What the GUI receives: the session's own events and the transfer's.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum InbandEvent {
    Session(SessionEvent),
    Transfer(TransferEvent),
}

pub struct InbandOptions {
    pub detector: DetectorConfig,
    /// What the pipe carries; `None` asks the session at the time of the accept.
    pub props: Option<PipeProps>,
    pub limits: Limits,
    /// An offer nobody answers is declined (output shown, nothing sent) after this long.
    pub offer_timeout: Duration,
}

impl Default for InbandOptions {
    fn default() -> InbandOptions {
        InbandOptions {
            detector: DetectorConfig::default(),
            props: None,
            limits: Limits::default(),
            offer_timeout: Duration::from_secs(30),
        }
    }
}

enum Cmd {
    Control(Control),
    Start { protocol: Protocol, role: Role },
}

/// Controls for the driver; cheap to clone, usable from any thread.
#[derive(Clone)]
pub struct InbandControl {
    tx: mpsc::UnboundedSender<Cmd>,
}

impl InbandControl {
    /// Take part in the offered transfer. False when the driver is gone.
    pub fn accept(&self, role: Role) -> bool {
        self.tx.send(Cmd::Control(Control::Accept(role))).is_ok()
    }
    /// Refuse the offer; `abort_remote` also sends the protocol's abort (see [`Control::Decline`]).
    pub fn decline(&self, abort_remote: bool) -> bool {
        self.tx
            .send(Cmd::Control(Control::Decline { abort_remote }))
            .is_ok()
    }
    /// Skip the current file.
    pub fn skip(&self) -> bool {
        self.tx.send(Cmd::Control(Control::Skip)).is_ok()
    }
    /// Abort the transfer (or decline the offer, aborting the remote).
    pub fn cancel(&self) -> bool {
        self.tx.send(Cmd::Control(Control::Cancel)).is_ok()
    }
    /// Start a transfer the remote side is waiting for without a signature (XMODEM, YMODEM: the
    /// user ran `rx`/`sx`/`rb`/`sb` there). The role says which side we are.
    pub fn start(&self, protocol: Protocol, role: Role) -> bool {
        self.tx.send(Cmd::Start { protocol, role }).is_ok()
    }
}

/// The result of [`attach`].
pub struct Inband {
    pub control: InbandControl,
    pub events: mpsc::Receiver<InbandEvent>,
    pub task: JoinHandle<()>,
}

/// Attach to a session. Must be called inside a Tokio runtime ([`attach_on`] takes a handle).
pub fn attach(
    session: Arc<dyn ByteSession>,
    rx: mpsc::Receiver<SessionEvent>,
    opts: InbandOptions,
) -> Inband {
    attach_on(&tokio::runtime::Handle::current(), session, rx, opts)
}

pub fn attach_on(
    rt: &tokio::runtime::Handle,
    session: Arc<dyn ByteSession>,
    rx: mpsc::Receiver<SessionEvent>,
    opts: InbandOptions,
) -> Inband {
    let (ev_tx, events) = mpsc::channel(64);
    let (ctl_tx, ctl_rx) = mpsc::unbounded_channel();
    let task = rt.spawn(async move {
        Task::new(session, ev_tx, opts).run(rx, ctl_rx).await;
    });
    Inband {
        control: InbandControl { tx: ctl_tx },
        events,
        task,
    }
}

const HIGH_WATER: usize = 64 * 1024;
const OFFER_BUFFER_CAP: usize = 256 * 1024;
const DRAIN_QUIET: Duration = Duration::from_millis(250);
const DRAIN_MAX: Duration = Duration::from_secs(3);

enum St {
    Idle,
    Offered {
        trig: Trigger,
        held: Vec<u8>,
        buffered: Vec<Bytes>,
        buffered_len: usize,
        since: Instant,
    },
    Running(Box<dyn Machine>),
    Draining {
        since: Instant,
        last: Instant,
    },
    Closed,
}

struct Task {
    session: Arc<dyn ByteSession>,
    ev_tx: mpsc::Sender<InbandEvent>,
    opts: InbandOptions,
    det: Detector,
    st: St,
    wtx: mpsc::UnboundedSender<(u64, Bytes)>,
    /// Output queued before the epoch changed is dropped by the writer (a transfer ended).
    epoch: Arc<AtomicU64>,
    queued: Arc<AtomicUsize>,
    wfail: Arc<AtomicBool>,
    wnote: Arc<Notify>,
    gone: bool,
}

fn tnow() -> Instant {
    Instant::now()
}

fn to_tokio(i: Instant) -> TInstant {
    TInstant::from_std(i)
}

/// True for a byte that only a protocol produces (control characters other than the usual text
/// ones, the high half, `ZDLE`).
fn junk_byte(b: u8) -> bool {
    b >= 0x80
        || b == 0x18
        || b == 0x11
        || b == 0x13
        || (b < 0x20 && !matches!(b, b'\r' | b'\n' | b'\t' | 0x08 | 0x07 | 0x1b))
}

impl Task {
    fn new(
        session: Arc<dyn ByteSession>,
        ev_tx: mpsc::Sender<InbandEvent>,
        opts: InbandOptions,
    ) -> Task {
        let (wtx, mut wrx) = mpsc::unbounded_channel::<(u64, Bytes)>();
        let epoch = Arc::new(AtomicU64::new(0));
        let queued = Arc::new(AtomicUsize::new(0));
        let wfail = Arc::new(AtomicBool::new(false));
        let wnote = Arc::new(Notify::new());
        {
            let (session, queued, wfail, wnote, epoch) = (
                session.clone(),
                queued.clone(),
                wfail.clone(),
                wnote.clone(),
                epoch.clone(),
            );
            tokio::spawn(async move {
                while let Some((e, b)) = wrx.recv().await {
                    let n = b.len();
                    // Stale protocol data must not reach the shell after the transfer is over.
                    let ok = e < epoch.load(Ordering::Acquire) || session.write(b).await;
                    queued.fetch_sub(n, Ordering::AcqRel);
                    if !ok {
                        wfail.store(true, Ordering::Release);
                    }
                    wnote.notify_one();
                }
            });
        }
        Task {
            det: Detector::new(opts.detector.clone()),
            session,
            ev_tx,
            opts,
            st: St::Idle,
            wtx,
            epoch,
            queued,
            wfail,
            wnote,
            gone: false,
        }
    }

    async fn emit(&mut self, ev: InbandEvent) {
        if self.ev_tx.send(ev).await.is_err() {
            self.gone = true;
        }
    }

    async fn emit_data(&mut self, b: Bytes) {
        if !b.is_empty() {
            self.emit(InbandEvent::Session(SessionEvent::Data(b))).await;
        }
    }

    async fn emit_tx(&mut self, evs: Vec<TransferEvent>) {
        for e in evs {
            self.emit(InbandEvent::Transfer(e)).await;
        }
    }

    fn queue(&mut self, out: Vec<u8>) {
        if out.is_empty() {
            return;
        }
        self.queued.fetch_add(out.len(), Ordering::AcqRel);
        let _ = self
            .wtx
            .send((self.epoch.load(Ordering::Acquire), Bytes::from(out)));
    }

    fn props(&self) -> PipeProps {
        self.opts
            .props
            .unwrap_or_else(|| PipeProps::of_session(self.session.as_ref()))
    }

    fn deadline(&self) -> Option<Instant> {
        match &self.st {
            St::Idle => self.det.deadline(),
            St::Offered { since, .. } => Some(*since + self.opts.offer_timeout),
            St::Running(m) => m.deadline(),
            St::Draining { since, last } => Some((*last + DRAIN_QUIET).min(*since + DRAIN_MAX)),
            St::Closed => None,
        }
    }

    async fn run(
        mut self,
        mut rx: mpsc::Receiver<SessionEvent>,
        mut ctl: mpsc::UnboundedReceiver<Cmd>,
    ) {
        let mut ctl_open = true;
        loop {
            if self.gone || matches!(self.st, St::Closed) {
                break;
            }
            // Ask a running machine for more output while the pipe has room.
            self.pump().await;
            if self.gone {
                break;
            }
            let dl = self.deadline();
            let paused = matches!(&self.st, St::Offered { buffered_len, .. } if *buffered_len >= OFFER_BUFFER_CAP);
            let sleep = async {
                match dl {
                    Some(d) => tokio::time::sleep_until(to_tokio(d)).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                ev = rx.recv(), if !paused => {
                    match ev {
                        Some(ev) => self.on_session(ev).await,
                        None => self.on_session(SessionEvent::End(crate::stream::SessionEnd::ClosedByRemote)).await,
                    }
                }
                cmd = ctl.recv(), if ctl_open => {
                    match cmd {
                        Some(c) => self.on_cmd(c).await,
                        None => ctl_open = false,
                    }
                }
                _ = self.wnote.notified() => {}
                _ = sleep => self.on_timer().await,
            }
        }
        // The consumer left or the session ended: let the writer finish what it has.
        let _ = &self.session;
    }

    async fn pump(&mut self) {
        loop {
            let want = matches!(&self.st, St::Running(m) if m.wants_pump());
            if !want
                || self.queued.load(Ordering::Acquire) >= HIGH_WATER
                || self.wfail.load(Ordering::Acquire)
            {
                break;
            }
            self.call(|m, io| m.pump(io)).await;
        }
    }

    /// Run `f` on the machine, then deliver its events and output and act on a phase change.
    async fn call(&mut self, f: impl FnOnce(&mut dyn Machine, &mut Io)) {
        let St::Running(mut m) = std::mem::replace(&mut self.st, St::Idle) else {
            return;
        };
        let mut out = Vec::new();
        let mut events = Vec::new();
        {
            let mut io = Io {
                out: &mut out,
                events: &mut events,
                now: tnow(),
            };
            f(m.as_mut(), &mut io);
        }
        let phase = m.phase();
        if phase == Phase::Aborted {
            // Whatever was still waiting to be written is protocol data nobody wants any more.
            self.epoch.fetch_add(1, Ordering::AcqRel);
        }
        self.queue(out);
        self.emit_tx(events).await;
        match phase {
            Phase::Running => self.st = St::Running(m),
            Phase::Done => {
                let rest = m.take_rest();
                self.st = St::Idle;
                self.det = Detector::new(self.opts.detector.clone());
                if !rest.is_empty() {
                    self.on_idle_data(Bytes::from(rest)).await;
                }
            }
            Phase::Aborted => {
                let now = tnow();
                self.st = St::Draining {
                    since: now,
                    last: now,
                };
                // What came after the abort in the same chunk is judged like later chunks (the
                // remote's message and prompt are shown).
                let rest = m.take_rest();
                if !rest.is_empty() {
                    Box::pin(self.on_session(SessionEvent::Data(Bytes::from(rest)))).await;
                }
            }
        }
    }

    async fn on_session(&mut self, ev: SessionEvent) {
        match ev {
            SessionEvent::Data(b) => match &mut self.st {
                St::Idle => self.on_idle_data(b).await,
                St::Offered {
                    buffered,
                    buffered_len,
                    ..
                } => {
                    *buffered_len += b.len();
                    buffered.push(b);
                }
                St::Running(_) => {
                    self.call(move |m, io| m.input(io, &b)).await;
                }
                St::Draining { since, last } => {
                    let now = tnow();
                    let in_time = now.duration_since(*since) < DRAIN_MAX;
                    // Protocol leftovers are dropped up to the last byte only a protocol writes;
                    // text after it (the remote's own message, the shell prompt) is shown.
                    match b.iter().rposition(|&c| junk_byte(c)).filter(|_| in_time) {
                        Some(i) if i + 1 == b.len() => *last = now,
                        Some(i) => {
                            self.st = St::Idle;
                            self.det = Detector::new(self.opts.detector.clone());
                            self.on_idle_data(b.slice(i + 1..)).await;
                        }
                        None => {
                            self.st = St::Idle;
                            self.det = Detector::new(self.opts.detector.clone());
                            self.on_idle_data(b).await;
                        }
                    }
                }
                St::Closed => {}
            },
            SessionEvent::End(e) => {
                self.finish_for_end().await;
                self.emit(InbandEvent::Session(SessionEvent::End(e))).await;
                self.st = St::Closed;
            }
            other => self.emit(InbandEvent::Session(other)).await,
        }
    }

    /// The session is over: release withheld output, end a transfer or an offer.
    async fn finish_for_end(&mut self) {
        match std::mem::replace(&mut self.st, St::Idle) {
            St::Idle => {
                let held = self.det.flush();
                self.emit_data(Bytes::from(held)).await;
            }
            St::Offered {
                trig,
                held,
                buffered,
                ..
            } => {
                let _ = trig;
                self.emit_data(Bytes::from(held)).await;
                for b in buffered {
                    self.emit_data(b).await;
                }
                self.emit(InbandEvent::Transfer(TransferEvent::Cancelled {
                    by_user: false,
                }))
                .await;
            }
            St::Running(mut m) => {
                let mut out = Vec::new();
                let mut events = Vec::new();
                {
                    let mut io = Io {
                        out: &mut out,
                        events: &mut events,
                        now: tnow(),
                    };
                    m.control(&mut io, Control::Cancel);
                }
                // The pipe is gone: the abort bytes are not sent; the result is a failure.
                let events: Vec<_> = events
                    .into_iter()
                    .map(|e| {
                        if matches!(e, TransferEvent::Cancelled { .. }) {
                            TransferEvent::Failed(FailReason::SessionEnded)
                        } else {
                            e
                        }
                    })
                    .collect();
                self.emit_tx(events).await;
            }
            St::Draining { .. } | St::Closed => {}
        }
    }

    async fn on_idle_data(&mut self, b: Bytes) {
        let scan = self.det.feed(&b, tnow());
        if !scan.head.is_empty() {
            self.emit_data(Bytes::from(scan.head)).await;
        }
        if scan.trigger.is_none() {
            if scan.pass_end == b.len() {
                self.emit_data(b).await;
            } else {
                self.emit_data(b.slice(..scan.pass_end)).await;
            }
            return;
        }
        if scan.pass_end > 0 {
            self.emit_data(b.slice(..scan.pass_end)).await;
        }
        let Some(trig) = scan.trigger else { return };
        let mut held = trig.pending.clone();
        held.extend_from_slice(&b[trig.offset..]);
        let offer = Offer {
            direction: trig.direction,
            protocol: trig.protocol,
            files: Vec::new(),
            source: OfferSource::Detected,
        };
        self.st = St::Offered {
            trig,
            held,
            buffered: Vec::new(),
            buffered_len: 0,
            since: tnow(),
        };
        self.emit(InbandEvent::Transfer(TransferEvent::Offered(offer)))
            .await;
    }

    async fn on_timer(&mut self) {
        match &self.st {
            St::Idle => {
                let held = self.det.flush();
                self.emit_data(Bytes::from(held)).await;
            }
            St::Offered { .. } => self.decline(false).await,
            St::Running(_) => self.call(|m, io| m.tick(io)).await,
            St::Draining { .. } => {
                self.st = St::Idle;
                self.det = Detector::new(self.opts.detector.clone());
            }
            St::Closed => {}
        }
    }

    /// Leave the offer: optionally tell the remote to stop; show what was kept unless we aborted.
    async fn decline(&mut self, abort_remote: bool) {
        self.decline_with(abort_remote, true).await
    }

    async fn decline_with(&mut self, abort_remote: bool, announce: bool) {
        let St::Offered {
            trig,
            held,
            buffered,
            ..
        } = std::mem::replace(&mut self.st, St::Idle)
        else {
            return;
        };
        self.det = Detector::new(self.opts.detector.clone());
        if abort_remote && trig.protocol == Protocol::Trzsz {
            self.queue(trzsz::decline_bytes());
            let now = tnow();
            if announce {
                self.emit(InbandEvent::Transfer(TransferEvent::Cancelled {
                    by_user: true,
                }))
                .await;
            }
            self.st = St::Draining {
                since: now,
                last: now,
            };
        } else if abort_remote {
            // Let the protocol say what its own abort looks like: a machine that never started.
            let role = match trig.direction {
                Direction::Download => Role::Receive(Box::new(MemSink::new())),
                Direction::Upload => Role::Send(Vec::new()),
            };
            let mut m = build_machine(
                trig.protocol,
                role,
                self.props(),
                self.opts.limits.clone(),
                tnow(),
            );
            let mut out = Vec::new();
            let mut events = Vec::new();
            {
                let mut io = Io {
                    out: &mut out,
                    events: &mut events,
                    now: tnow(),
                };
                m.input(&mut io, &held);
                io.out.clear();
                m.control(&mut io, Control::Cancel);
            }
            self.queue(out);
            let now = tnow();
            if announce {
                self.emit(InbandEvent::Transfer(TransferEvent::Cancelled {
                    by_user: true,
                }))
                .await;
            }
            self.st = St::Draining {
                since: now,
                last: now,
            };
        } else {
            self.emit(InbandEvent::Transfer(TransferEvent::Cancelled {
                by_user: true,
            }))
            .await;
            let sig_len = if trig.protocol == Protocol::Trzsz {
                19
            } else {
                6
            };
            self.on_idle_data_all(held, buffered, sig_len).await;
        }
    }

    /// Ordinary output again: these bytes go through the detector like anything else (so a second
    /// signature among them is offered, not lost).
    async fn on_idle_data_all(&mut self, held: Vec<u8>, buffered: Vec<Bytes>, sig_len: usize) {
        // The first bytes are the signature that was declined: show them as they are; what
        // follows is scanned again like any output.
        let split = sig_len.min(held.len());
        self.emit_data(Bytes::copy_from_slice(&held[..split])).await;
        if split < held.len() {
            self.on_idle_data(Bytes::copy_from_slice(&held[split..]))
                .await;
        }
        if !matches!(self.st, St::Idle) {
            // A second signature among them: the rest waits behind that offer.
            if let St::Offered {
                buffered: b,
                buffered_len,
                ..
            } = &mut self.st
            {
                for x in buffered {
                    *buffered_len += x.len();
                    b.push(x);
                }
            }
            return;
        }
        for b in buffered {
            self.on_idle_data(b).await;
            if !matches!(self.st, St::Idle) {
                break;
            }
        }
    }

    async fn on_cmd(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Start { protocol, role } => {
                if !matches!(self.st, St::Idle) {
                    self.emit(InbandEvent::Transfer(TransferEvent::Failed(
                        FailReason::Mismatch("a transfer is already in progress".into()),
                    )))
                    .await;
                    return;
                }
                // A receiver has been prompting since the user started it, so its first `C`/NAK
                // came before this call and was shown as output; a sender is therefore started as
                // if that prompt had just arrived (the receiver's later retries are ignored by a
                // sender that is already sending).
                let kick = match (&role, protocol) {
                    (Role::Send(_), Protocol::Xmodem(XmodemKind::Checksum)) => Some(0x15u8),
                    (Role::Send(_), Protocol::Ymodem { g: true }) => Some(b'G'),
                    (Role::Send(_), Protocol::Xmodem(_) | Protocol::Ymodem { .. }) => Some(b'C'),
                    _ => None,
                };
                let m = build_machine(
                    protocol,
                    role,
                    self.props(),
                    self.opts.limits.clone(),
                    tnow(),
                );
                self.st = St::Running(m);
                if let Some(b) = kick {
                    self.call(move |m, io| m.input(io, &[b])).await;
                }
            }
            Cmd::Control(c) => match c {
                Control::Accept(role) => {
                    let St::Offered {
                        trig,
                        held,
                        buffered,
                        ..
                    } = std::mem::replace(&mut self.st, St::Idle)
                    else {
                        self.emit(InbandEvent::Transfer(TransferEvent::Failed(
                            FailReason::Mismatch("no transfer is offered".into()),
                        )))
                        .await;
                        return;
                    };
                    if role.direction() != trig.direction {
                        self.emit(InbandEvent::Transfer(TransferEvent::Failed(
                            FailReason::Mismatch(
                                "the accepted role does not match the offered direction".into(),
                            ),
                        )))
                        .await;
                        // The remote is told to stop: the offer ends here, with this one final event.
                        self.st = St::Offered {
                            trig,
                            held,
                            buffered_len: buffered.iter().map(Bytes::len).sum(),
                            buffered,
                            since: tnow(),
                        };
                        self.decline_with(true, false).await;
                        return;
                    }
                    let m = build_machine(
                        trig.protocol,
                        role,
                        self.props(),
                        self.opts.limits.clone(),
                        tnow(),
                    );
                    self.st = St::Running(m);
                    self.call(move |m, io| m.input(io, &held)).await;
                    for b in buffered {
                        if !matches!(self.st, St::Running(_)) {
                            // The transfer ended on the first bytes: the rest is ordinary output.
                            self.on_session(SessionEvent::Data(b)).await;
                        } else {
                            self.call(move |m, io| m.input(io, &b)).await;
                        }
                    }
                }
                Control::Decline { abort_remote } => self.decline(abort_remote).await,
                Control::Cancel => match &self.st {
                    St::Offered { .. } => self.decline(true).await,
                    St::Running(_) => self.call(|m, io| m.control(io, Control::Cancel)).await,
                    _ => {}
                },
                Control::Skip => {
                    if matches!(self.st, St::Running(_)) {
                        self.call(|m, io| m.control(io, Control::Skip)).await;
                    }
                }
            },
        }
    }
}
