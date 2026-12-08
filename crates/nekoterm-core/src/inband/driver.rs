//! The async driver: sits between a session's event receiver and the GUI.
//!
//! [`attach`] takes the `Receiver<SessionEvent>` a session constructor returned (and the session
//! for writing) and returns [`Inband`]: a new event receiver ([`InbandEvent`], the original
//! events plus [`TransferEvent`]s) and an [`InbandControl`] for accept, decline, skip, cancel,
//! manual starts (XMODEM and YMODEM have no signature) and pausing detection.
//!
//! Behaviour that matters for correctness:
//!
//! * Ordinary output is forwarded as the same `Bytes` (no copy), in order. The only exception is
//!   the few bytes the detector withholds because they might begin a signature (at most
//!   [`DetectorConfig::hold_timeout`], then they are forwarded). The other session events (echo,
//!   notices, state changes) keep their place relative to the output.
//! * A recognised start is an *offer* with an id. Nothing is sent and nothing is written until
//!   [`InbandControl::accept`]. While an offer waits, the output after the signature is kept (up
//!   to 256 KiB, then the session is not read any more: backpressure) and, if the offer is
//!   declined without aborting the remote, all of it is shown as ordinary output, in order and
//!   exactly once. An unanswered offer ends after `offer_timeout` with
//!   [`TransferEvent::OfferExpired`] and the output is shown the same way.
//! * Offer storms are bounded. After an offer was declined (without aborting the remote) or
//!   expired, no new offer is made until `quiet_after_decline` has passed without a chunk that
//!   contains a signature (the first such signature sends one [`InbandEvent::OfferHeld`] so the
//!   GUI can say why no offer came), and the rest of the held output is shown without being scanned for
//!   offers. At most one unanswered offer per `min_offer_interval`; signatures in between are
//!   ordinary output. Detection can also be paused for the session. A burst of output is
//!   therefore never held for longer than one offer timeout in total.
//! * Controls name the offer or transfer they answer (the id in the events). A control that does
//!   not apply to the current state (stale id, already running, nothing offered) changes nothing
//!   and is answered with [`InbandEvent::ControlIgnored`], never with a final event.
//! * A transfer reads the session through the same bounded channel as before (backpressure to the
//!   session's reader) and writes through a separate task, so a full write queue never stops
//!   reading (no deadlock between two sides that both write). Senders are asked for more data only
//!   when fewer than 64 KiB wait to be written: a slow pipe slows the sender. The queue of replies
//!   is bounded: a remote that floods and never reads fails the transfer (`Stalled`) instead of
//!   growing memory.
//! * When a transfer ends, `Done` hands back the bytes that followed it; `Aborted` (cancel,
//!   failure) swallows protocol leftovers for a short while (until the line is quiet for 250 ms,
//!   at most 3 s) so the terminal is not filled with binary junk, then normal output resumes.
//!   Text is what decodes as UTF-8 (incrementally, across chunk boundaries); junk is a C0
//!   control other than the usual text ones, invalid UTF-8 and a known protocol lead-in. Text
//!   after the last junk is shown only once the line is quiet, because binary data of a tool
//!   that has not stopped yet can look like text. Other session events that arrive meanwhile
//!   keep their place behind the text they came after.
//! * A session that ends, goes down or starts reconnecting during a transfer fails the transfer
//!   at once, before the corresponding session event is forwarded. The same during an offer ends
//!   it with `Failed(LinkLost)` (session end: `Cancelled { by_user: false }`); the output the
//!   offer held is shown as it is, without detection, and the event follows it. No offer starts
//!   while the link is down.
//! * `start` first shows the bytes the detector was withholding, then begins the transfer.

use super::detect::{Detector, DetectorConfig, Trigger};
use super::*;
use crate::stream::{ByteSession, SessionEvent, StateChange};
use bytes::Bytes;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tokio::time::Instant as TInstant;

/// Identifies one offer, and the transfer it becomes; every [`TransferEvent`] carries it.
pub type TransferId = u64;

/// What the GUI receives: the session's own events and the transfer's.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum InbandEvent {
    Session(SessionEvent),
    /// An event of the offer or transfer `id`.
    Transfer {
        id: TransferId,
        event: TransferEvent,
    },
    /// A control did not apply to the current state and was ignored. Not final: the offer or
    /// transfer it was aimed at, if any, is unchanged.
    ControlIgnored(ControlIgnored),
    /// A transfer signature arrived within the quiet period after a declined or expired offer
    /// ([`InbandOptions::quiet_after_decline`]) and was shown as ordinary output, without an
    /// offer. Sent once per quiet period (more signatures in it extend it silently), so the GUI
    /// can say why no offer came. `quiet` is the period's length: the period ends once `quiet`
    /// has passed with no signature. A signature dropped only by `min_offer_interval` sends
    /// nothing (a storm; the offer just made is on screen).
    OfferHeld {
        quiet: Duration,
    },
}

/// The quiet period after a declined or expired offer: no offers until `until`, and whether
/// [`InbandEvent::OfferHeld`] was already sent for it.
#[derive(Debug, Clone, Copy)]
struct Quiet {
    until: Instant,
    told: bool,
}

/// Which control was ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlKind {
    Accept,
    Decline,
    Skip,
    Cancel,
    Start,
}

/// Why a control was ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IgnoreReason {
    /// The id is not the current offer or transfer (it ended, or never existed).
    UnknownId,
    /// `accept` or `decline` for a transfer that is not waiting for an answer (already running).
    NotOffered,
    /// `skip` for something that is not a running transfer.
    NotRunning,
    /// `start` while an offer is pending, a transfer runs or the terminal is being restored.
    Busy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlIgnored {
    pub control: ControlKind,
    /// The id the control named (for `start`: the id it was given).
    pub id: Option<TransferId>,
    pub reason: IgnoreReason,
}

pub struct InbandOptions {
    pub detector: DetectorConfig,
    /// What the pipe carries; `None` asks the session at the time of the accept.
    pub props: Option<PipeProps>,
    pub limits: Limits,
    /// An offer nobody answers expires (output shown, nothing sent) after this long.
    pub offer_timeout: Duration,
    /// After an offer was declined (without aborting the remote) or expired, no new offer is made
    /// until this long has passed without a chunk of output that contains a signature.
    pub quiet_after_decline: Duration,
    /// At most one offer per this long unless the previous one was accepted; signatures that
    /// arrive sooner are shown as ordinary output.
    pub min_offer_interval: Duration,
    /// Whether automatic signature detection starts enabled.
    pub detect_on: bool,
}

impl Default for InbandOptions {
    fn default() -> InbandOptions {
        InbandOptions {
            detector: DetectorConfig::default(),
            props: None,
            limits: Limits::default(),
            offer_timeout: Duration::from_secs(30),
            quiet_after_decline: Duration::from_secs(5),
            min_offer_interval: Duration::from_secs(2),
            detect_on: true,
        }
    }
}

enum Cmd {
    Accept(TransferId, Role),
    Decline(TransferId, bool),
    Skip(TransferId),
    Cancel(TransferId),
    Start {
        id: TransferId,
        protocol: Protocol,
        role: Role,
    },
    Detect(bool),
}

/// Controls for the driver; cheap to clone, usable from any thread.
#[derive(Clone)]
pub struct InbandControl {
    tx: mpsc::UnboundedSender<Cmd>,
    ids: Arc<AtomicU64>,
}

impl InbandControl {
    /// Take part in the offer `id` (from the `Offered` event). False when the driver is gone.
    pub fn accept(&self, id: TransferId, role: Role) -> bool {
        self.tx.send(Cmd::Accept(id, role)).is_ok()
    }
    /// Refuse the offer `id`; `abort_remote` also sends the protocol's abort (see [`Control::Decline`]).
    pub fn decline(&self, id: TransferId, abort_remote: bool) -> bool {
        self.tx.send(Cmd::Decline(id, abort_remote)).is_ok()
    }
    /// Skip the current file of the running transfer `id`.
    pub fn skip(&self, id: TransferId) -> bool {
        self.tx.send(Cmd::Skip(id)).is_ok()
    }
    /// Abort the running transfer `id` (or decline the offer `id`, aborting the remote).
    pub fn cancel(&self, id: TransferId) -> bool {
        self.tx.send(Cmd::Cancel(id)).is_ok()
    }
    /// Start a transfer the remote side is waiting for without a signature (XMODEM, YMODEM: the
    /// user ran `rx`/`sx`/`rb`/`sb` there). The role says which side we are. Returns the id the
    /// transfer's events will carry (`None` when the driver is gone). Refused with
    /// [`IgnoreReason::Busy`] while an offer is pending or a transfer runs; the offer is not
    /// disturbed. A sender waits for the receiver's first `C`/NAK before it sends anything.
    pub fn start(&self, protocol: Protocol, role: Role) -> Option<TransferId> {
        let id = self.ids.fetch_add(1, Ordering::Relaxed);
        self.tx
            .send(Cmd::Start { id, protocol, role })
            .ok()
            .map(|()| id)
    }
    /// Stop making offers for this session (output is passed through untouched). A pending offer
    /// is not affected. Detection is on at the start.
    pub fn pause_detection(&self) -> bool {
        self.tx.send(Cmd::Detect(false)).is_ok()
    }
    /// Make offers again (and forget a quiet period after a declined offer).
    pub fn resume_detection(&self) -> bool {
        self.tx.send(Cmd::Detect(true)).is_ok()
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
    let (ev_tx, events) = mpsc::channel(16);
    let (ctl_tx, ctl_rx) = mpsc::unbounded_channel();
    let ids = Arc::new(AtomicU64::new(1));
    let task_ids = ids.clone();
    let task = rt.spawn(async move {
        Task::new(session, ev_tx, opts, task_ids)
            .run(rx, ctl_rx)
            .await;
    });
    Inband {
        control: InbandControl { tx: ctl_tx, ids },
        events,
        task,
    }
}

const HIGH_WATER: usize = 64 * 1024;
/// Most bytes waiting to be written: a pump burst stays under [`HIGH_WATER`] + one burst; replies
/// to a remote that floods and never reads are cut off here (the transfer fails).
const WRITE_CAP: usize = 1 << 20;
const OFFER_BUFFER_CAP: usize = 256 * 1024;
const DRAIN_QUIET: Duration = Duration::from_millis(250);
const DRAIN_MAX: Duration = Duration::from_secs(3);
/// Held text longer than this was not a message: the drain ends.
const DRAIN_PENDING_MAX: usize = 64 * 1024;

enum St {
    Idle,
    /// An offer is open (or being answered). It is the transfer `id` the events belong to.
    Offered {
        id: TransferId,
        trig: Trigger,
        held: Vec<u8>,
        /// Everything that arrived after the signature, in order (output and other events).
        buffered: Vec<SessionEvent>,
        buffered_len: usize,
        since: Instant,
    },
    /// The transfer `id` is running on `m`.
    Running {
        id: TransferId,
        m: Box<dyn Machine>,
    },
    /// After an abort: protocol leftovers are swallowed. Text-looking bytes after the last
    /// protocol-only byte wait in `pending` and are shown only after a quiet gap (the remote tool
    /// has stopped); more protocol bytes discard them (they were part of the stream).
    Draining {
        since: Instant,
        last: Instant,
        /// What is held, in arrival order: text-looking output and the other events that arrived
        /// behind it (they keep their place; nothing overtakes held text).
        held: Vec<Held>,
        scan: DrainScan,
    },
    Closed,
}

/// One thing the drain holds back.
enum Held {
    Text(Vec<u8>),
    Event(SessionEvent),
}

fn draining(now: Instant) -> St {
    St::Draining {
        since: now,
        last: now,
        held: Vec::new(),
        scan: DrainScan::default(),
    }
}

/// How an offer ends without being accepted.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OfferEnd {
    /// The caller declined, the remote is left alone: output shown.
    Decline,
    /// Nobody answered in time: output shown.
    Expire,
    /// The link went away: output shown.
    LinkLost,
    /// Tell the remote to stop (`announce`: emit the final event).
    Abort { announce: bool },
}

struct Task {
    session: Arc<dyn ByteSession>,
    ev_tx: mpsc::Sender<InbandEvent>,
    opts: InbandOptions,
    det: Detector,
    st: St,
    ids: Arc<AtomicU64>,
    detect_on: bool,
    /// The link is down or starting over: no offer may start until it is up again.
    link_down: bool,
    /// The quiet period (extended by every chunk with a signature in it).
    quiet: Option<Quiet>,
    /// When the last unanswered offer was made.
    last_offer: Option<Instant>,
    wtx: Option<mpsc::UnboundedSender<(u64, u64, Bytes)>>,
    /// Output queued before the epoch changed is dropped by the writer (a transfer ended).
    epoch: Arc<AtomicU64>,
    /// Incremented on every new transfer start (`Cmd::Start` / `Cmd::Accept`) without dropping
    /// trailing bytes of a completed transfer, so a stale failed write from a previous transfer
    /// can never halt pumping of the new transfer.
    wgen: Arc<AtomicU64>,
    queued: Arc<AtomicUsize>,
    /// Write generation (`wgen`) whose write failed (`u64::MAX` = none).
    wfail_gen: Arc<AtomicU64>,
    wnote: Arc<Notify>,
    /// Replies were cut off because the queue was full.
    overflow: bool,
    gone: bool,
}

fn tnow() -> Instant {
    Instant::now()
}

fn to_tokio(i: Instant) -> TInstant {
    TInstant::from_std(i)
}

/// True for a C0 control (or DEL-free ASCII byte) that only a protocol produces: everything below
/// 0x20 except the usual text controls, plus XON, XOFF and `ZDLE`.
fn junk_ctrl(b: u8) -> bool {
    b == 0x18
        || b == 0x11
        || b == 0x13
        || (b < 0x20 && !matches!(b, b'\r' | b'\n' | b'\t' | 0x08 | 0x07 | 0x1b))
}

/// Starts of protocol lines that are printable ASCII (trzsz): a run that contains one is protocol
/// data, not text.
const LEAD_INS: [&[u8]; 4] = [b"::TRZSZ:", b"#DATA:", b"#CFG:", b"#SUCC:"];

/// Classifies the output after an abort, a chunk at a time. Text is what decodes as UTF-8
/// (a sequence may be split across chunks); junk is a C0 control other than the usual text ones,
/// a byte that is not valid UTF-8, and a known protocol lead-in.
#[derive(Default)]
struct DrainScan {
    /// An unfinished UTF-8 sequence at the end of the previous chunk (at most 3 bytes).
    partial: Vec<u8>,
    /// The last bytes of the previous chunk, for lead-ins split across chunks.
    tail: Vec<u8>,
}

impl DrainScan {
    /// The index in `chunk` just after its last junk byte (0 when the junk was in the previous
    /// chunk's unfinished sequence), or `None` when the chunk is all text.
    fn scan(&mut self, chunk: &[u8]) -> Option<usize> {
        let plen = self.partial.len();
        let mut buf = std::mem::take(&mut self.partial);
        buf.extend_from_slice(chunk);
        let mut junk_end: Option<usize> = None;
        let mut i = 0;
        while i < buf.len() {
            let b = buf[i];
            if b < 0x80 {
                if junk_ctrl(b) {
                    junk_end = Some(i + 1);
                }
                i += 1;
                continue;
            }
            let len = match b {
                0xC2..=0xDF => 2,
                0xE0..=0xEF => 3,
                0xF0..=0xF4 => 4,
                _ => 0,
            };
            if len == 0 {
                junk_end = Some(i + 1);
                i += 1;
            } else if i + len > buf.len() {
                match std::str::from_utf8(&buf[i..]) {
                    Err(e) if e.error_len().is_none() => {
                        self.partial = buf[i..].to_vec();
                        break;
                    }
                    _ => {
                        junk_end = Some(i + 1);
                        i += 1;
                    }
                }
            } else if std::str::from_utf8(&buf[i..i + len]).is_ok() {
                i += len;
            } else {
                junk_end = Some(i + 1);
                i += 1;
            }
        }
        let mut junk_end = junk_end.map(|e| e.saturating_sub(plen));
        let mut comb = std::mem::take(&mut self.tail);
        let tlen = comb.len();
        comb.extend_from_slice(chunk);
        for lead in LEAD_INS {
            if let Some(p) = comb.windows(lead.len()).rposition(|w| w == lead) {
                let end = (p + lead.len()).saturating_sub(tlen);
                junk_end = Some(junk_end.map_or(end, |j| j.max(end)));
            }
        }
        let keep = comb.len().saturating_sub(8);
        self.tail = comb[keep..].to_vec();
        junk_end
    }
}

impl Task {
    fn new(
        session: Arc<dyn ByteSession>,
        ev_tx: mpsc::Sender<InbandEvent>,
        opts: InbandOptions,
        ids: Arc<AtomicU64>,
    ) -> Task {
        let detect_on = opts.detect_on;
        Task {
            det: Detector::new(opts.detector.clone()),
            session,
            ev_tx,
            opts,
            st: St::Idle,
            ids,
            detect_on,
            link_down: false,
            quiet: None,
            last_offer: None,
            wtx: None,
            epoch: Arc::new(AtomicU64::new(0)),
            wgen: Arc::new(AtomicU64::new(0)),
            queued: Arc::new(AtomicUsize::new(0)),
            wfail_gen: Arc::new(AtomicU64::new(u64::MAX)),
            wnote: Arc::new(Notify::new()),
            overflow: false,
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

    async fn emit_tev(&mut self, id: TransferId, event: TransferEvent) {
        self.emit(InbandEvent::Transfer { id, event }).await;
    }

    async fn emit_tx(&mut self, id: TransferId, evs: Vec<TransferEvent>) {
        for e in evs {
            self.emit_tev(id, e).await;
        }
    }

    async fn ignore(&mut self, control: ControlKind, id: Option<TransferId>, reason: IgnoreReason) {
        self.emit(InbandEvent::ControlIgnored(ControlIgnored {
            control,
            id,
            reason,
        }))
        .await;
    }

    fn queue(&mut self, out: Vec<u8>) {
        if out.is_empty() {
            return;
        }
        if self.queued.load(Ordering::Acquire) + out.len() > WRITE_CAP {
            // Nobody reads what we write: do not keep it (memory stays flat); the transfer fails.
            self.overflow = true;
            return;
        }
        self.queued.fetch_add(out.len(), Ordering::AcqRel);
        let wtx = self.wtx.get_or_insert_with(|| {
            let (wtx, mut wrx) = mpsc::unbounded_channel::<(u64, u64, Bytes)>();
            let (session, queued, wfail_gen, wnote, epoch, wgen) = (
                self.session.clone(),
                self.queued.clone(),
                self.wfail_gen.clone(),
                self.wnote.clone(),
                self.epoch.clone(),
                self.wgen.clone(),
            );
            tokio::spawn(async move {
                while let Some((e, g, b)) = wrx.recv().await {
                    let n = b.len();
                    // Stale protocol data must not reach the shell after the transfer is over.
                    let ok = e < epoch.load(Ordering::Acquire) || session.write(b).await;
                    queued.fetch_sub(n, Ordering::AcqRel);
                    if !ok && g == wgen.load(Ordering::Acquire) {
                        wfail_gen.store(g, Ordering::Release);
                    }
                    wnote.notify_one();
                }
            });
            wtx
        });
        let _ = wtx.send((
            self.epoch.load(Ordering::Acquire),
            self.wgen.load(Ordering::Acquire),
            Bytes::from(out),
        ));
    }

    fn props(&self) -> PipeProps {
        self.opts
            .props
            .unwrap_or_else(|| PipeProps::of_session(self.session.as_ref()))
    }

    /// The offer or running transfer the events belong to: it lives in the state that has it.
    fn cur_id(&self) -> Option<TransferId> {
        match &self.st {
            St::Offered { id, .. } | St::Running { id, .. } => Some(*id),
            _ => None,
        }
    }

    fn reset_detector(&mut self) {
        self.det = Detector::new(self.opts.detector.clone());
    }

    fn deadline(&self) -> Option<Instant> {
        match &self.st {
            St::Idle => self.det.deadline(),
            St::Offered { since, .. } => Some(*since + self.opts.offer_timeout),
            St::Running { m, .. } => m.deadline(),
            St::Draining { since, last, .. } => Some((*last + DRAIN_QUIET).min(*since + DRAIN_MAX)),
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
            if self.overflow {
                self.overflow = false;
                self.fail_running(FailReason::Stalled, true).await;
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
            let want = matches!(&self.st, St::Running { m, .. } if m.wants_pump());
            if !want
                || self.queued.load(Ordering::Acquire) >= HIGH_WATER
                || self.wfail_gen.load(Ordering::Acquire) == self.wgen.load(Ordering::Acquire)
                || self.overflow
            {
                break;
            }
            self.call(|m, io| m.pump(io)).await;
        }
    }

    /// Run `f` on the machine, then deliver its events and output and act on a phase change.
    async fn call(&mut self, f: impl FnOnce(&mut dyn Machine, &mut Io)) {
        let St::Running { id, mut m } = std::mem::replace(&mut self.st, St::Idle) else {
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
        if phase == Phase::Aborted || m.take_purge() {
            // Whatever was still waiting to be written is protocol data nobody wants any more
            // (the transfer ended, or the sender restarted from an earlier position). What this
            // call produced is queued after the bump and goes out.
            self.epoch.fetch_add(1, Ordering::AcqRel);
        }
        self.queue(out);
        self.emit_tx(id, events).await;
        match phase {
            Phase::Running => self.st = St::Running { id, m },
            Phase::Done => {
                let rest = m.take_rest();
                self.st = St::Idle;
                self.reset_detector();
                if !rest.is_empty() {
                    self.on_idle_data(Bytes::from(rest)).await;
                }
            }
            Phase::Aborted => {
                self.st = draining(tnow());
                // What came after the abort in the same chunk is judged like later chunks (the
                // remote's message and prompt are shown).
                let rest = m.take_rest();
                if !rest.is_empty() {
                    Box::pin(self.on_session(SessionEvent::Data(Bytes::from(rest)))).await;
                }
            }
        }
    }

    /// End a running transfer from our side with `reason` as its final event, without sending
    /// the protocol's abort (the pipe is gone or does not read). `drain`: the pipe is alive, so
    /// protocol leftovers are swallowed for a while.
    async fn fail_running(&mut self, reason: FailReason, drain: bool) {
        let St::Running { id, mut m } = std::mem::replace(&mut self.st, St::Idle) else {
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
            m.control(&mut io, Control::Cancel);
        }
        let events: Vec<_> = events
            .into_iter()
            .map(|e| {
                if matches!(e, TransferEvent::Cancelled { .. }) {
                    TransferEvent::Failed(reason.clone())
                } else {
                    e
                }
            })
            .collect();
        self.epoch.fetch_add(1, Ordering::AcqRel);
        self.emit_tx(id, events).await;
        if drain {
            self.st = draining(tnow());
        } else {
            self.reset_detector();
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
                    buffered.push(SessionEvent::Data(b));
                }
                St::Running { .. } => {
                    self.call(move |m, io| m.input(io, &b)).await;
                }
                St::Draining {
                    since,
                    last,
                    held,
                    scan,
                } => {
                    let now = tnow();
                    let held_len: usize = held
                        .iter()
                        .map(|h| if let Held::Text(t) = h { t.len() } else { 0 })
                        .sum();
                    if now.duration_since(*since) >= DRAIN_MAX || held_len > DRAIN_PENDING_MAX {
                        // The fallback: whatever the remote still sends is shown from here on.
                        let all = std::mem::take(held);
                        self.st = St::Idle;
                        self.reset_detector();
                        self.release_held(all).await;
                        Box::pin(self.on_session(SessionEvent::Data(b))).await;
                        return;
                    }
                    // Protocol leftovers are dropped up to the last byte only a protocol writes.
                    // What follows it (the remote's own message, the shell prompt) is held until
                    // the line has been quiet: if more protocol bytes come, it was binary data
                    // that looked like text, and it is dropped with the rest. Events stay.
                    match scan.scan(&b) {
                        Some(i) => {
                            held.retain(|h| matches!(h, Held::Event(_)));
                            if i < b.len() {
                                held.push(Held::Text(b[i..].to_vec()));
                            }
                        }
                        None => match held.last_mut() {
                            Some(Held::Text(t)) => t.extend_from_slice(&b),
                            _ => held.push(Held::Text(b.to_vec())),
                        },
                    }
                    *last = now;
                    self.release_leading_events().await;
                }
                St::Closed => {}
            },
            SessionEvent::End(e) => {
                self.finish_for_end().await;
                self.emit(InbandEvent::Session(SessionEvent::End(e))).await;
                self.st = St::Closed;
            }
            other => {
                // The link going down or starting over ends what is in flight, first. From then
                // until it is up again nothing starts an offer.
                match &other {
                    SessionEvent::StateChanged(StateChange::Connecting | StateChange::LinkDown) => {
                        self.link_down = true;
                        match &self.st {
                            St::Running { .. } => {
                                self.fail_running(FailReason::LinkLost, false).await
                            }
                            St::Offered { .. } => self.end_offer(OfferEnd::LinkLost).await,
                            _ => {}
                        }
                    }
                    SessionEvent::StateChanged(StateChange::Connected | StateChange::LinkUp) => {
                        self.link_down = false;
                    }
                    _ => {}
                }
                match &mut self.st {
                    // Behind the output that is being held, where it belongs.
                    St::Offered { buffered, .. } => buffered.push(other),
                    St::Idle => {
                        let held = self.det.flush();
                        self.emit_data(Bytes::from(held)).await;
                        self.emit(InbandEvent::Session(other)).await;
                    }
                    // Behind the text the drain holds (it is not shown yet); at once otherwise.
                    St::Draining { held, .. } => {
                        held.push(Held::Event(other));
                        self.release_leading_events().await;
                    }
                    _ => self.emit(InbandEvent::Session(other)).await,
                }
            }
        }
    }

    /// In the drain: events at the front of the held list have no text before them: show them.
    async fn release_leading_events(&mut self) {
        loop {
            let St::Draining { held, .. } = &mut self.st else {
                return;
            };
            if !matches!(held.first(), Some(Held::Event(_))) {
                return;
            }
            let Held::Event(e) = held.remove(0) else {
                return;
            };
            self.emit(InbandEvent::Session(e)).await;
        }
    }

    /// Show what the drain held, in order; text may start an offer (unless the link is down).
    async fn release_held(&mut self, held: Vec<Held>) {
        for h in held {
            let ev = match h {
                Held::Text(t) => SessionEvent::Data(Bytes::from(t)),
                Held::Event(e) => e,
            };
            Box::pin(self.on_session(ev)).await;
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
                id, held, buffered, ..
            } => {
                self.release_raw(held, buffered).await;
                self.emit_tev(id, TransferEvent::Cancelled { by_user: false })
                    .await;
            }
            running @ St::Running { .. } => {
                // The pipe is gone: the abort bytes are not sent; the result is a failure.
                self.st = running;
                self.fail_running(FailReason::SessionEnded, false).await;
            }
            St::Draining { held, .. } => {
                for h in held {
                    match h {
                        Held::Text(t) => self.emit_data(Bytes::from(t)).await,
                        Held::Event(e) => self.emit(InbandEvent::Session(e)).await,
                    }
                }
            }
            St::Closed => {}
        }
    }

    async fn on_idle_data(&mut self, b: Bytes) {
        if !self.detect_on || self.link_down {
            let held = self.det.flush();
            self.emit_data(Bytes::from(held)).await;
            self.emit_data(b).await;
            return;
        }
        let now = tnow();
        let scan = self.det.feed(&b, now);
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
        let suppressed = self.quiet.is_some_and(|q| now < q.until);
        let limited = self
            .last_offer
            .is_some_and(|t| now < t + self.opts.min_offer_interval);
        if suppressed || limited {
            // A storm, or a repeat so soon that nobody could have answered: ordinary output.
            let mut tell = false;
            if let Some(q) = self.quiet.as_mut().filter(|_| suppressed) {
                q.until = now + self.opts.quiet_after_decline;
                tell = !std::mem::replace(&mut q.told, true);
            }
            if tell {
                let quiet = self.opts.quiet_after_decline;
                self.emit(InbandEvent::OfferHeld { quiet }).await;
            }
            self.reset_detector();
            self.emit_data(Bytes::from(held)).await;
            return;
        }
        let offer = Offer {
            direction: trig.direction,
            protocol: trig.protocol,
            files: Vec::new(),
            source: OfferSource::Detected,
        };
        let id = self.ids.fetch_add(1, Ordering::Relaxed);
        self.last_offer = Some(now);
        self.st = St::Offered {
            id,
            trig,
            held,
            buffered: Vec::new(),
            buffered_len: 0,
            since: now,
        };
        self.emit_tev(id, TransferEvent::Offered(offer)).await;
    }

    async fn on_timer(&mut self) {
        match &self.st {
            St::Idle => {
                let held = self.det.flush();
                self.emit_data(Bytes::from(held)).await;
            }
            St::Offered { .. } => self.end_offer(OfferEnd::Expire).await,
            St::Running { .. } => self.call(|m, io| m.tick(io)).await,
            St::Draining { .. } => {
                // Quiet (or out of time): the remote tool is done. Show what it said last.
                let St::Draining { held, .. } = std::mem::replace(&mut self.st, St::Idle) else {
                    return;
                };
                self.reset_detector();
                self.release_held(held).await;
            }
            St::Closed => {}
        }
    }

    /// Leave the offer. Unless the remote is aborted, everything that was kept is shown, in order
    /// and exactly once, and offers are suppressed for the rest of it and for a quiet period.
    async fn end_offer(&mut self, how: OfferEnd) {
        let St::Offered {
            id,
            trig,
            held,
            buffered,
            ..
        } = std::mem::replace(&mut self.st, St::Idle)
        else {
            return;
        };
        self.reset_detector();
        if let OfferEnd::Abort { announce } = how {
            if trig.protocol == Protocol::Trzsz {
                self.queue(trzsz::decline_bytes());
            } else {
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
            }
            let now = tnow();
            if announce {
                self.emit_tev(id, TransferEvent::Cancelled { by_user: true })
                    .await;
            }
            let non_data: Vec<Held> = buffered
                .into_iter()
                .filter(|ev| !matches!(ev, SessionEvent::Data(_)))
                .map(Held::Event)
                .collect();
            self.st = St::Draining {
                since: now,
                last: now,
                held: non_data,
                scan: DrainScan::default(),
            };
            self.release_leading_events().await;
            return;
        }
        if how == OfferEnd::LinkLost {
            // The link is gone: the final event, then what was held, released as it is (no
            // detection: a signature in it must not start an offer on a dead link), in order.
            self.emit_tev(id, TransferEvent::Failed(FailReason::LinkLost))
                .await;
            self.release_raw(held, buffered).await;
            return;
        }
        let ev = match how {
            OfferEnd::Decline => TransferEvent::Cancelled { by_user: true },
            _ => TransferEvent::OfferExpired,
        };
        self.emit_tev(id, ev).await;
        if matches!(how, OfferEnd::Decline | OfferEnd::Expire) {
            self.quiet = Some(Quiet {
                until: tnow() + self.opts.quiet_after_decline,
                told: false,
            });
        }
        let sig_len = if trig.protocol == Protocol::Trzsz {
            19
        } else {
            6
        };
        self.replay(held, buffered, sig_len).await;
    }

    /// Show what an offer held, in order, without looking for signatures.
    async fn release_raw(&mut self, held: Vec<u8>, buffered: Vec<SessionEvent>) {
        self.emit_data(Bytes::from(held)).await;
        for ev in buffered {
            match ev {
                SessionEvent::Data(b) => self.emit_data(b).await,
                other => self.emit(InbandEvent::Session(other)).await,
            }
        }
    }

    /// Ordinary output again. The signature that was declined is shown as it is; what follows
    /// goes through the normal path, in order (a new offer, if one is allowed, keeps the rest
    /// behind it: `on_session` queues events while an offer is pending).
    async fn replay(&mut self, held: Vec<u8>, buffered: Vec<SessionEvent>, sig_len: usize) {
        let split = sig_len.min(held.len());
        self.emit_data(Bytes::copy_from_slice(&held[..split])).await;
        let mut queue = Vec::with_capacity(buffered.len() + 1);
        if split < held.len() {
            queue.push(SessionEvent::Data(Bytes::copy_from_slice(&held[split..])));
        }
        queue.extend(buffered);
        for ev in queue {
            Box::pin(self.on_session(ev)).await;
        }
    }

    async fn on_cmd(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Detect(on) => {
                self.detect_on = on;
                if on {
                    self.quiet = None;
                    self.last_offer = None;
                } else {
                    let held = self.det.flush();
                    self.emit_data(Bytes::from(held)).await;
                }
            }
            Cmd::Start { id, protocol, role } => {
                if !matches!(self.st, St::Idle) {
                    self.ignore(ControlKind::Start, Some(id), IgnoreReason::Busy)
                        .await;
                    return;
                }
                // A sender waits for the receiver's first `C`/NAK: nothing is typed before the
                // remote tool asked for it (the receiver repeats its request, so one that was
                // shown as output before this call is simply asked for again).
                self.wgen.fetch_add(1, Ordering::AcqRel);
                self.wfail_gen.store(u64::MAX, Ordering::Release);
                // Bytes the detector still withholds are the terminal's: show them first.
                let held = self.det.flush();
                self.emit_data(Bytes::from(held)).await;
                let m = build_machine(
                    protocol,
                    role,
                    self.props(),
                    self.opts.limits.clone(),
                    tnow(),
                );
                self.st = St::Running { id, m };
            }
            Cmd::Accept(id, role) => {
                if self.cur_id() != Some(id) {
                    self.ignore(ControlKind::Accept, Some(id), IgnoreReason::UnknownId)
                        .await;
                    return;
                }
                if !matches!(self.st, St::Offered { .. }) {
                    self.ignore(ControlKind::Accept, Some(id), IgnoreReason::NotOffered)
                        .await;
                    return;
                }
                let St::Offered {
                    trig,
                    held,
                    buffered,
                    since,
                    ..
                } = std::mem::replace(&mut self.st, St::Idle)
                else {
                    return;
                };
                if role.direction() != trig.direction {
                    self.emit_tev(
                        id,
                        TransferEvent::Failed(FailReason::Mismatch(
                            "the accepted role does not match the offered direction".into(),
                        )),
                    )
                    .await;
                    // The remote is told to stop: the offer ends here, with this one final event.
                    self.st = St::Offered {
                        id,
                        trig,
                        held,
                        buffered_len: 0,
                        buffered,
                        since,
                    };
                    self.end_offer(OfferEnd::Abort { announce: false }).await;
                    return;
                }
                // An accepted offer was a real one: it does not count against the rate limit.
                self.last_offer = None;
                self.wgen.fetch_add(1, Ordering::AcqRel);
                self.wfail_gen.store(u64::MAX, Ordering::Release);
                let m = build_machine(
                    trig.protocol,
                    role,
                    self.props(),
                    self.opts.limits.clone(),
                    tnow(),
                );
                self.st = St::Running { id, m };
                self.call(move |m, io| m.input(io, &held)).await;
                for ev in buffered {
                    // Input while the transfer runs; if it ended on the first bytes, the rest is
                    // judged like any later output.
                    Box::pin(self.on_session(ev)).await;
                }
            }
            Cmd::Decline(id, abort_remote) => {
                if self.cur_id() != Some(id) {
                    self.ignore(ControlKind::Decline, Some(id), IgnoreReason::UnknownId)
                        .await;
                } else if !matches!(self.st, St::Offered { .. }) {
                    self.ignore(ControlKind::Decline, Some(id), IgnoreReason::NotOffered)
                        .await;
                } else if abort_remote {
                    self.end_offer(OfferEnd::Abort { announce: true }).await;
                } else {
                    self.end_offer(OfferEnd::Decline).await;
                }
            }
            Cmd::Cancel(id) => {
                if self.cur_id() != Some(id) {
                    self.ignore(ControlKind::Cancel, Some(id), IgnoreReason::UnknownId)
                        .await;
                    return;
                }
                match &self.st {
                    St::Offered { .. } => self.end_offer(OfferEnd::Abort { announce: true }).await,
                    St::Running { .. } => self.call(|m, io| m.control(io, Control::Cancel)).await,
                    _ => {
                        self.ignore(ControlKind::Cancel, Some(id), IgnoreReason::UnknownId)
                            .await
                    }
                }
            }
            Cmd::Skip(id) => {
                if self.cur_id() != Some(id) {
                    self.ignore(ControlKind::Skip, Some(id), IgnoreReason::UnknownId)
                        .await;
                } else if matches!(self.st, St::Running { .. }) {
                    self.call(|m, io| m.control(io, Control::Skip)).await;
                } else {
                    self.ignore(ControlKind::Skip, Some(id), IgnoreReason::NotRunning)
                        .await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::{BoxFuture, SessionKind, SessionState};
    use std::any::Any;
    use std::io;
    use std::time::Duration;

    struct DummySession;

    impl ByteSession for DummySession {
        fn kind(&self) -> SessionKind {
            SessionKind::Pty
        }
        fn state(&self) -> SessionState {
            SessionState::Running
        }
        fn try_write(&self, _data: Bytes) -> bool {
            true
        }
        fn write<'a>(&'a self, _data: Bytes) -> BoxFuture<'a, bool> {
            Box::pin(async { true })
        }
        fn write_blocking(&self, _data: Bytes) -> bool {
            true
        }
        fn resize(&self, _cols: u16, _rows: u16) -> io::Result<()> {
            Ok(())
        }
        fn close(&self) {}
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    fn make_task() -> (Task, mpsc::Receiver<InbandEvent>) {
        let (tx, rx) = mpsc::channel(32);
        let task = Task::new(
            Arc::new(DummySession),
            tx,
            InbandOptions::default(),
            Arc::new(AtomicU64::new(1)),
        );
        (task, rx)
    }

    #[tokio::test]
    async fn release_held_routes_items_through_on_session() {
        tokio::time::timeout(Duration::from_secs(5), async {
            // Case 1: LinkDown event before trigger text sets `link_down` so trigger does not start an offer.
            let (mut task, mut rx) = make_task();
            task.release_held(vec![
                Held::Event(SessionEvent::StateChanged(StateChange::LinkDown)),
                Held::Text(b"rz\r**\x18B00000000000000\r\n".to_vec()),
            ])
            .await;
            assert!(task.link_down);
            assert!(matches!(task.st, St::Idle));
            let mut evs = Vec::new();
            while let Ok(ev) = rx.try_recv() {
                evs.push(ev);
            }
            assert!(
                !evs.iter().any(|e| matches!(
                    e,
                    InbandEvent::Transfer {
                        event: TransferEvent::Offered(_),
                        ..
                    }
                )),
                "trigger after LinkDown must not start an offer: {evs:?}"
            );

            // Case 2: Trigger text followed by more text and an event keeps trailing items in St::Offered::buffered.
            let (mut task, mut rx) = make_task();
            task.release_held(vec![
                Held::Text(b"**\x18B00000000000000\r\n".to_vec()),
                Held::Text(b"after-trigger".to_vec()),
                Held::Event(SessionEvent::Echo(Bytes::from_static(b"x"))),
            ])
            .await;
            match &task.st {
                St::Offered { buffered, .. } => {
                    assert_eq!(
                        buffered.len(),
                        2,
                        "trailing text and event must be buffered"
                    );
                    assert!(matches!(buffered[0], SessionEvent::Data(_)));
                    assert!(matches!(&buffered[1], SessionEvent::Echo(b) if b.as_ref() == b"x"));
                }
                _ => panic!("expected St::Offered after trigger"),
            }
            let mut evs = Vec::new();
            while let Ok(ev) = rx.try_recv() {
                evs.push(ev);
            }
            assert!(
                matches!(
                    evs.last(),
                    Some(InbandEvent::Transfer {
                        event: TransferEvent::Offered(_),
                        ..
                    })
                ),
                "expected Offered event, got {evs:?}"
            );
        })
        .await
        .expect("release_held_routes_items_through_on_session timed out");
    }

    #[tokio::test]
    async fn end_offer_abort_preserves_non_data_buffered_events() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (mut task, mut rx) = make_task();
            task.on_session(SessionEvent::Data(Bytes::from_static(
                b"**\x18B00000000000000\r\n",
            )))
            .await;
            assert!(matches!(task.st, St::Offered { .. }));
            // Consume the Offered event (and any leading pass-through bytes).
            while let Ok(ev) = rx.try_recv() {
                if matches!(
                    ev,
                    InbandEvent::Transfer {
                        event: TransferEvent::Offered(_),
                        ..
                    }
                ) {
                    break;
                }
            }

            // Buffer mixed Data and non-Data session events while Offered.
            task.on_session(SessionEvent::Data(Bytes::from_static(b"protocol-junk")))
                .await;
            task.on_session(SessionEvent::Echo(Bytes::from_static(b"x")))
                .await;
            task.on_session(SessionEvent::StateChanged(StateChange::LinkUp))
                .await;

            task.end_offer(OfferEnd::Abort { announce: true }).await;

            let mut evs = Vec::new();
            while let Ok(ev) = rx.try_recv() {
                evs.push(ev);
            }
            assert!(matches!(
                evs.first(),
                Some(InbandEvent::Transfer {
                    event: TransferEvent::Cancelled { by_user: true },
                    ..
                })
            ));
            assert!(evs.contains(&InbandEvent::Session(SessionEvent::Echo(
                Bytes::from_static(b"x")
            ))));
            assert!(
                evs.contains(&InbandEvent::Session(SessionEvent::StateChanged(
                    StateChange::LinkUp
                )))
            );
            assert!(
                !evs.iter()
                    .any(|e| matches!(e, InbandEvent::Session(SessionEvent::Data(_)))),
                "aborted protocol data must stay discarded: {evs:?}"
            );
        })
        .await
        .expect("end_offer_abort_preserves_non_data_buffered_events timed out");
    }

    #[tokio::test]
    async fn drain_overflow_routes_triggering_chunk_through_on_session() {
        tokio::time::timeout(Duration::from_secs(5), async {
            // Case 1: release_held transitions St::Draining -> St::Offered; `b` must be buffered in
            // St::Offered::buffered rather than bypassing through on_idle_data.
            let (mut task, mut rx) = make_task();
            task.st = St::Draining {
                since: tnow(),
                last: tnow(),
                held: vec![
                    Held::Text(b"**\x18B00000000000000\r\n".to_vec()),
                    Held::Text(vec![b'a'; DRAIN_PENDING_MAX + 1]),
                ],
                scan: DrainScan::default(),
            };
            task.on_session(SessionEvent::Data(Bytes::from_static(b"after-overflow")))
                .await;

            match &task.st {
                St::Offered { buffered, .. } => {
                    assert!(
                        buffered.iter().any(|ev| matches!(
                            ev,
                            SessionEvent::Data(d) if d.as_ref() == b"after-overflow"
                        )),
                        "trailing chunk after drain overflow must be buffered in St::Offered: {buffered:?}"
                    );
                }
                _ => panic!("expected St::Offered after trigger in held"),
            }
            let mut evs = Vec::new();
            while let Ok(ev) = rx.try_recv() {
                evs.push(ev);
            }
            assert!(
                !evs.iter().any(|e| matches!(
                    e,
                    InbandEvent::Session(SessionEvent::Data(d)) if d.as_ref() == b"after-overflow"
                )),
                "chunk must not be emitted directly when St::Offered is active: {evs:?}"
            );

            // Case 2: release_held transitions St::Draining -> St::Closed; `b` must be dropped, not
            // emitted after SessionEvent::End.
            let (mut task2, mut rx2) = make_task();
            task2.st = St::Draining {
                since: tnow(),
                last: tnow(),
                held: vec![
                    Held::Text(vec![b'b'; DRAIN_PENDING_MAX + 1]),
                    Held::Event(SessionEvent::End(crate::stream::SessionEnd::ClosedLocally)),
                ],
                scan: DrainScan::default(),
            };
            task2
                .on_session(SessionEvent::Data(Bytes::from_static(b"after-end")))
                .await;
            assert!(matches!(task2.st, St::Closed));
            let mut evs2 = Vec::new();
            while let Ok(ev) = rx2.try_recv() {
                evs2.push(ev);
            }
            assert!(
                !evs2.iter().any(|e| matches!(
                    e,
                    InbandEvent::Session(SessionEvent::Data(d)) if d.as_ref() == b"after-end"
                )),
                "data after SessionEvent::End must not be emitted: {evs2:?}"
            );
        })
        .await
        .expect("drain_overflow_routes_triggering_chunk_through_on_session timed out");
    }
}
