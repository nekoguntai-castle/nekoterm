//! The one place a core `ByteSession` + `SessionEvent` stream becomes what the terminal view
//! drives (`session::Session` + `EventSource`). Local shells, SSH shells, telnet and serial sessions
//! all go through here, so a tab cannot tell them apart.
//!
//! Writes never block the UI thread. Local and SSH sessions try the session's bounded input
//! queue directly first (`try_send`, zero extra threads or hops under normal load) and lazily
//! spawn a single forwarding thread (`session-input`) only on backpressure, keeping strict FIFO
//! order once spawned. Telnet and serial write straight into the engine's queue (see [`Adapter`])
//! so that typing and the login automation share one order.

use super::echo::LocalEcho;
use crate::session::{
    Connected, EventSource, InbandMsg, Session, SessionEnd, SessionEvent, signal_name,
};
use crate::tmux_ui::{
    MAX_ASK_BUFFER_BYTES, TmuxAdapterControl, TmuxAdapterMsg, TmuxCcMode, TmuxGateCmd,
};
use bytes::Bytes;
use nekoterm_core::inband::{InbandControl, InbandEvent, InbandOptions, TransferEvent, TransferId};
use nekoterm_core::stream::{self, ByteSession, SessionState, Signal, StateChange, TryWriteError};
use nekoterm_core::tmux_cc::{DCS_START, Parser as TmuxFrameParser, TmuxError, TmuxEvent};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::ThreadId;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{Receiver, UnboundedReceiver, UnboundedSender, unbounded_channel};

/// Which kind of session this is, for the few places where the wording of an end differs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flavour {
    Local,
    Ssh,
    Telnet,
    Serial,
    /// Typed input goes straight to the session's own bounded queue, which takes it only once the server
    /// answered: a hand-off thread would stop for good at the first refusal.
    Mosh,
    Et,
}

impl Flavour {
    /// The one place that says which streams can carry `tmux -CC` (the stream view of telnet and
    /// serial drops the tmux events, so they never can).
    fn tmux_capable(self) -> bool {
        matches!(self, Flavour::Local | Flavour::Ssh | Flavour::Et)
    }
}

/// What the terminal view drives: the input path plus the unified session.
///
/// Telnet and serial take **one ordered path** for everything written to the session: the app writes
/// straight into the engine's input queue (`try_write`, which never blocks), the same queue the login
/// automation's answers are injected into, so nothing can overtake anything else. When that path
/// cannot take input, the user is told (a notice in the tab's own bar), never silently dropped:
/// * still connecting: keys and paste are refused with a "connecting" notice, once per attempt;
/// * the queue is full (the peer is not draining): refused with a notice, at most every two seconds.
///
/// Local and SSH sessions write directly to the session's bounded input queue (`try_send`) while
/// room exists, lazily spawning a `session-input` hand-off thread only on backpressure (and
/// keeping strict FIFO ordering through it once spawned).
struct Adapter {
    byte: Arc<dyn ByteSession>,
    path: Path,
    inband: Option<InbandControl>,
    tmux: Option<TmuxAdapterControl>,
    close_tx: UnboundedSender<()>,
}

/// Reduced stack size (256 KiB) for the lazy `session-input` forwarding worker thread.
const INPUT_THREAD_STACK: usize = 256 * 1024;

enum LazyState {
    /// No fallback thread needed yet: writes go straight into `byte.try_send`.
    Idle,
    /// Backpressure occurred: all further writes go through this FIFO handoff so nothing can
    /// overtake bytes already queued for `session-input`.
    Running(Sender<Bytes>),
    /// Session closed or ended: drop further writes without spawning a thread.
    Closed,
}

struct LazyInput {
    state: Mutex<LazyState>,
}

impl LazyInput {
    fn new() -> Self {
        Self {
            state: Mutex::new(LazyState::Idle),
        }
    }

    fn write(&self, byte: &Arc<dyn ByteSession>, data: &[u8]) -> bool {
        let bytes = Bytes::copy_from_slice(data);
        let mut st = lock(&self.state);
        match &*st {
            LazyState::Closed => false,
            LazyState::Running(tx) => {
                if tx.send(bytes).is_ok() {
                    true
                } else {
                    *st = LazyState::Closed;
                    false
                }
            }
            LazyState::Idle => match byte.try_send(bytes) {
                Ok(()) => true,
                Err(TryWriteError::Closed) => {
                    *st = LazyState::Closed;
                    false
                }
                Err(TryWriteError::Full(bytes)) => {
                    let (tx, rx) = channel::<Bytes>();
                    // Enqueue before spawning so the worker thread finds the chunk immediately
                    // without a wake/park round-trip.
                    if tx.send(bytes).is_err() {
                        return false;
                    }
                    let fwd = byte.clone();
                    if std::thread::Builder::new()
                        .name("session-input".into())
                        .stack_size(INPUT_THREAD_STACK)
                        .spawn(move || {
                            while let Ok(b) = rx.recv() {
                                if !fwd.write_blocking(b) && fwd.state().is_final() {
                                    break;
                                }
                            }
                        })
                        .is_ok()
                    {
                        *st = LazyState::Running(tx);
                        true
                    } else {
                        false
                    }
                }
            },
        }
    }

    fn close(&self) {
        *lock(&self.state) = LazyState::Closed;
    }
}

enum Path {
    /// Direct `try_send` with lazy hand-off thread on backpressure (local, SSH).
    Queued(LazyInput),
    /// Straight into the engine (telnet, serial).
    Direct(Direct),
}

struct Direct {
    /// Telnet: local echo state (shared with the event side, which feeds it the server's output).
    echo: Option<Arc<Mutex<LocalEcho>>>,
    /// Echo and notices for the parser thread, merged into the event stream by [`Events`].
    local: UnboundedSender<SessionEvent>,
    told: Arc<Told>,
}

/// Which refusals were already announced (so a held key does not produce a notice per repeat).
#[derive(Default)]
struct Told {
    connecting: AtomicBool,
    full_at: Mutex<Option<Instant>>,
}

pub const CONNECTING_NOTICE: &str =
    "Still connecting: keys and paste are ignored until the connection is up.";
pub const FULL_NOTICE: &str =
    "The connection is not accepting input right now: what you typed was not sent.";

impl Direct {
    /// Hand `data` to the engine. False when it was refused (and, for typed input, the user told).
    fn deliver(&self, byte: &Arc<dyn ByteSession>, data: &[u8], typed: bool) -> bool {
        match byte.state() {
            SessionState::Running => {
                if byte.try_write(Bytes::copy_from_slice(data)) {
                    return true;
                }
                if typed {
                    let mut at = self
                        .told
                        .full_at
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if at.is_none_or(|t| t.elapsed() > Duration::from_secs(2)) {
                        *at = Some(Instant::now());
                        let _ = self.local.send(SessionEvent::Notice(FULL_NOTICE.into()));
                    }
                }
                false
            }
            SessionState::Connecting => {
                if typed && !self.told.connecting.swap(true, Ordering::SeqCst) {
                    let _ = self
                        .local
                        .send(SessionEvent::Notice(CONNECTING_NOTICE.into()));
                }
                false
            }
            // Closing or over: the tab says so itself.
            _ => false,
        }
    }
}

impl Session for Adapter {
    fn write(&self, data: &[u8]) {
        match &self.path {
            Path::Queued(q) => {
                let _ = q.write(&self.byte, data);
            }
            Path::Direct(d) => {
                d.deliver(&self.byte, data, false);
            }
        }
    }

    fn typed(&self, data: &[u8]) -> bool {
        let d = match &self.path {
            Path::Queued(q) => return q.write(&self.byte, data),
            Path::Direct(d) => d,
        };
        if !d.deliver(&self.byte, data, true) {
            return false;
        }
        if let Some(echo) = &d.echo {
            let t = lock(echo).typed(data);
            if !t.echo.is_empty() {
                let _ = d.local.send(SessionEvent::Echo(Bytes::from(t.echo)));
            }
            if let Some(n) = t.notice {
                let _ = d.local.send(SessionEvent::Notice(n));
            }
        }
        true
    }

    fn resize(&self, cols: u16, rows: u16) {
        let _ = self.byte.resize(cols, rows);
    }

    fn close(&self) {
        self.byte.close();
        if let Path::Queued(q) = &self.path {
            q.close();
        }
        let _ = self.close_tx.send(());
    }

    fn byte_session(&self) -> Option<Arc<dyn ByteSession>> {
        Some(self.byte.clone())
    }

    fn input_hidden(&self) -> Option<bool> {
        self.byte
            .downcast_ref::<stream::PtySession>()
            .and_then(|p| p.inner().input_hidden())
    }

    fn local_pid(&self) -> Option<u32> {
        let p = self.byte.downcast_ref::<stream::PtySession>()?.inner();
        (!p.state().is_final()).then(|| p.pid())
    }

    fn inband(&self) -> Option<InbandControl> {
        self.inband.clone()
    }

    fn tmux(&self) -> Option<TmuxAdapterControl> {
        self.tmux.clone()
    }
}

impl Drop for Adapter {
    fn drop(&mut self) {
        self.close();
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

enum EventsRx {
    #[cfg(test)]
    Raw(Receiver<stream::SessionEvent>),
    Inband {
        rx: Receiver<InbandEvent>,
        byte: Arc<dyn ByteSession>,
        upstream_ended: Arc<AtomicBool>,
        _forward_task: tokio::task::JoinHandle<()>,
        _task: tokio::task::JoinHandle<()>,
    },
}

/// Maximum control-mode bytes absorbed while draining trailing `%exit` lines after detach.
const MAX_DETACH_DRAIN_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TmuxGatePhase {
    /// Normal terminal output; scanning for `\x1bP1000p` when mode != Off and no in-band transfer owns the stream.
    Passthrough { dcs_matched: usize },
    /// `\x1bP1000p` arrived under `Ask`; holding bounded wire bytes until `Attach` or `KeepRaw`.
    PendingConfirm,
    /// Attached in tmux control mode; forwarding raw wire bytes to `TmuxController`.
    Attached,
    /// Detach requested by user; swallowing remaining control lines until `%exit`/ST (bounded).
    DrainingDetach { drained: usize },
    /// Immediately after `%exit\n`: absorbing at most 2 bytes of optional trailing ST (`\x1b\\`)
    /// across chunk boundaries before returning to `Passthrough`.
    DrainingOptionalSt { saw_esc: bool },
}

/// Outcome of stepping control-mode wire bytes line-by-line through [`TmuxFrameParser`].
enum ControlStepExit {
    /// Entire slice stayed inside control mode.
    StillInControl,
    /// Exited via `%exit\n`; bytes `0..end` belong to control mode, optional `\x1b\\` may follow at `end..`.
    ExitedNeedsOptionalSt { end: usize },
    /// Exited via standalone ST (`\x1b\\`); bytes `0..end` belong to control mode, passthrough resumes at `end..`.
    ExitedAtSt { end: usize },
    /// Aborted due to fatal framing/DoS limit; bytes `0..end` belong to control mode, followed by `tail_passthrough` + `rest_start..`.
    Aborted {
        end: usize,
        tail_passthrough: Vec<u8>,
        rest_start: usize,
    },
}

/// Coordinates `tmux -CC` DCS detection and strict mutual exclusion with in-band file transfers.
struct TmuxStreamGate {
    control: TmuxAdapterControl,
    cmd_rx: UnboundedReceiver<TmuxGateCmd>,
    cmd_open: bool,
    phase: TmuxGatePhase,
    frame_parser: TmuxFrameParser,
    line_at_start: bool,
    prev_saw_esc_at_line_start: bool,
    pending_wire: Vec<u8>,
    inband_active: Option<TransferId>,
    inband_paused_by_tmux: bool,
}

impl TmuxStreamGate {
    fn new(control: TmuxAdapterControl, cmd_rx: UnboundedReceiver<TmuxGateCmd>) -> Self {
        Self {
            control,
            cmd_rx,
            cmd_open: true,
            phase: TmuxGatePhase::Passthrough { dcs_matched: 0 },
            frame_parser: TmuxFrameParser::new(),
            line_at_start: true,
            prev_saw_esc_at_line_start: false,
            pending_wire: Vec::new(),
            inband_active: None,
            inband_paused_by_tmux: false,
        }
    }

    fn is_tmux_owning(&self) -> bool {
        !matches!(
            self.phase,
            TmuxGatePhase::Passthrough { .. } | TmuxGatePhase::DrainingOptionalSt { .. }
        )
    }

    /// True when the `Ask` confirmation buffer has reached [`MAX_ASK_BUFFER_BYTES`] and upstream
    /// reads from `self.rx` must pause (lossless backpressure) until the user answers.
    fn is_ask_buffer_full(&self) -> bool {
        self.phase == TmuxGatePhase::PendingConfirm
            && self.pending_wire.len() >= MAX_ASK_BUFFER_BYTES
    }

    fn reset_frame_parser(&mut self) {
        self.frame_parser.reset();
        self.line_at_start = true;
        self.prev_saw_esc_at_line_start = false;
    }

    /// Feed control-mode bytes one line (or ST prefix) at a time into `self.frame_parser` so
    /// `%exit`, standalone `\x1b\\`, fatal abort, and same-chunk re-entry split at the exact byte.
    fn step_control_bytes(&mut self, data: &[u8]) -> ControlStepExit {
        let mut pos = 0usize;
        while pos < data.len() {
            let step_end = if self.line_at_start && data[pos] == 0x1b {
                if pos + 1 < data.len() && data[pos + 1] == b'\\' {
                    pos + 2
                } else {
                    pos + 1
                }
            } else if self.prev_saw_esc_at_line_start && data[pos] == b'\\' {
                pos + 1
            } else {
                match memchr::memchr(b'\n', &data[pos..]) {
                    Some(off) => pos + off + 1,
                    None => data.len(),
                }
            };
            let slice = &data[pos..step_end];
            let was_line_start = self.line_at_start;
            let was_esc = self.prev_saw_esc_at_line_start;
            if was_line_start && slice == b"\x1b" {
                self.prev_saw_esc_at_line_start = true;
                self.line_at_start = false;
            } else {
                self.prev_saw_esc_at_line_start = false;
                self.line_at_start = slice.ends_with(b"\n");
            }

            let parsed = self.frame_parser.feed(slice);
            let saw_exit = parsed
                .events
                .iter()
                .any(|e| matches!(e, TmuxEvent::Exited { .. }));
            let saw_abort = parsed.events.iter().any(|e| {
                matches!(
                    e,
                    TmuxEvent::ProtocolError(
                        TmuxError::LineTooLong { .. }
                            | TmuxError::ResponseTooLong { .. }
                            | TmuxError::ResponseTooLarge { .. }
                    )
                )
            });

            if saw_abort {
                let end = step_end.saturating_sub(parsed.passthrough.len());
                return ControlStepExit::Aborted {
                    end,
                    tail_passthrough: parsed.passthrough,
                    rest_start: step_end,
                };
            }
            if saw_exit {
                let ended_by_st =
                    (was_line_start && slice == b"\x1b\\") || (was_esc && slice == b"\\");
                return if ended_by_st {
                    ControlStepExit::ExitedAtSt { end: step_end }
                } else {
                    ControlStepExit::ExitedNeedsOptionalSt { end: step_end }
                };
            }
            pos = step_end;
        }
        ControlStepExit::StillInControl
    }

    fn pause_inband_for_tmux(&mut self, inband: Option<&InbandControl>) {
        self.control.set_active(true);
        if !self.inband_paused_by_tmux {
            self.inband_paused_by_tmux = true;
            if let Some(ctl) = inband {
                ctl.pause_detection();
            }
        }
    }

    fn release_inband_from_tmux(&mut self, inband: Option<&InbandControl>) {
        self.control.set_active(false);
        if self.inband_paused_by_tmux {
            self.inband_paused_by_tmux = false;
            if self.control.inband_user_enabled()
                && let Some(ctl) = inband
            {
                ctl.resume_detection();
            }
        }
    }

    fn flush_partial_dcs(&mut self, out: &mut VecDeque<SessionEvent>) {
        if let TmuxGatePhase::Passthrough { dcs_matched } = &mut self.phase
            && *dcs_matched > 0
        {
            let prefix = Bytes::copy_from_slice(&DCS_START[..*dcs_matched]);
            *dcs_matched = 0;
            out.push_back(SessionEvent::Output(prefix));
        }
    }

    fn apply_cmd(
        &mut self,
        cmd: TmuxGateCmd,
        out: &mut VecDeque<SessionEvent>,
        inband: Option<&InbandControl>,
    ) {
        match cmd {
            TmuxGateCmd::Attach => {
                if self.phase == TmuxGatePhase::PendingConfirm {
                    self.phase = TmuxGatePhase::Attached;
                    let wire = std::mem::take(&mut self.pending_wire);
                    if !wire.is_empty() {
                        out.push_back(SessionEvent::Tmux(TmuxAdapterMsg::WireBytes(Bytes::from(
                            wire,
                        ))));
                    }
                }
            }
            TmuxGateCmd::KeepRaw => {
                if self.phase == TmuxGatePhase::PendingConfirm {
                    let raw = std::mem::take(&mut self.pending_wire);
                    self.reset_frame_parser();
                    self.phase = TmuxGatePhase::Passthrough { dcs_matched: 0 };
                    self.release_inband_from_tmux(inband);
                    if !raw.is_empty() {
                        out.push_back(SessionEvent::Output(Bytes::from(raw)));
                    }
                }
            }
            TmuxGateCmd::DetachComplete => match self.phase {
                TmuxGatePhase::Attached => {
                    if self.frame_parser.is_control_mode() {
                        self.phase = TmuxGatePhase::DrainingDetach { drained: 0 };
                    } else {
                        self.reset_frame_parser();
                        self.phase = TmuxGatePhase::Passthrough { dcs_matched: 0 };
                        self.release_inband_from_tmux(inband);
                    }
                }
                TmuxGatePhase::PendingConfirm => {
                    self.pending_wire.clear();
                    self.reset_frame_parser();
                    self.phase = TmuxGatePhase::Passthrough { dcs_matched: 0 };
                    self.release_inband_from_tmux(inband);
                }
                TmuxGatePhase::Passthrough { .. }
                | TmuxGatePhase::DrainingDetach { .. }
                | TmuxGatePhase::DrainingOptionalSt { .. } => {}
            },
        }
    }

    /// Observe an in-band transfer event for mutual exclusion. Returns `false` if the event was
    /// suppressed because `tmux -CC` currently owns the stream.
    fn on_inband_transfer(
        &mut self,
        id: TransferId,
        event: &TransferEvent,
        out: &mut VecDeque<SessionEvent>,
        inband: Option<&InbandControl>,
    ) -> bool {
        if self.is_tmux_owning() {
            // Mutual exclusion: decline any racing in-band offer without aborting the remote
            // so control-mode bytes are released cleanly back to tmux.
            if matches!(event, TransferEvent::Offered(_))
                && let Some(ctl) = inband
            {
                ctl.decline(id, false);
            }
            return false;
        }
        match event {
            TransferEvent::Offered(_)
            | TransferEvent::FileStarted { .. }
            | TransferEvent::Progress { .. }
            | TransferEvent::FileDone { .. }
            | TransferEvent::CarriesDirectories => {
                self.flush_partial_dcs(out);
                self.inband_active = Some(id);
            }
            TransferEvent::Finished { .. }
            | TransferEvent::Failed(_)
            | TransferEvent::Cancelled { .. }
            | TransferEvent::OfferExpired
                if self.inband_active == Some(id) =>
            {
                self.inband_active = None;
            }
            _ => {}
        }
        true
    }

    fn on_state_change(&mut self, sc: &StateChange, out: &mut VecDeque<SessionEvent>) {
        if matches!(sc, StateChange::Connecting | StateChange::LinkDown) {
            self.inband_active = None;
            self.flush_partial_dcs(out);
        }
    }

    fn on_session_end(&mut self, out: &mut VecDeque<SessionEvent>, inband: Option<&InbandControl>) {
        self.inband_active = None;
        self.flush_partial_dcs(out);
        match self.phase {
            TmuxGatePhase::PendingConfirm => {
                self.pending_wire.clear();
                self.reset_frame_parser();
                self.phase = TmuxGatePhase::Passthrough { dcs_matched: 0 };
                self.release_inband_from_tmux(inband);
                out.push_back(SessionEvent::Tmux(TmuxAdapterMsg::OfferDismissed));
            }
            TmuxGatePhase::Attached | TmuxGatePhase::DrainingDetach { .. } => {
                self.reset_frame_parser();
                self.phase = TmuxGatePhase::Passthrough { dcs_matched: 0 };
                self.release_inband_from_tmux(inband);
            }
            TmuxGatePhase::DrainingOptionalSt { saw_esc } => {
                self.reset_frame_parser();
                self.phase = TmuxGatePhase::Passthrough { dcs_matched: 0 };
                self.release_inband_from_tmux(inband);
                if saw_esc {
                    out.push_back(SessionEvent::Output(Bytes::from_static(b"\x1b")));
                }
            }
            TmuxGatePhase::Passthrough { .. } => {}
        }
    }

    /// Process a chunk of raw output bytes through the `tmux -CC` gate.
    fn on_output(
        &mut self,
        data: Bytes,
        out: &mut VecDeque<SessionEvent>,
        inband: Option<&InbandControl>,
    ) {
        if data.is_empty() {
            return;
        }
        match self.phase {
            TmuxGatePhase::Passthrough { .. } => {
                let mode = self.control.mode();
                if mode == TmuxCcMode::Off || self.inband_active.is_some() {
                    self.flush_partial_dcs(out);
                    out.push_back(SessionEvent::Output(data));
                    return;
                }
                self.scan_passthrough(data, mode, out, inband);
            }
            TmuxGatePhase::PendingConfirm => {
                self.feed_pending_confirm(data, out, inband);
            }
            TmuxGatePhase::Attached => {
                self.feed_attached(data, None, out, inband);
            }
            TmuxGatePhase::DrainingDetach { drained } => {
                self.feed_draining_detach(data, drained, out, inband);
            }
            TmuxGatePhase::DrainingOptionalSt { saw_esc } => {
                self.feed_draining_optional_st(data, saw_esc, out, inband);
            }
        }
    }

    fn scan_passthrough(
        &mut self,
        data: Bytes,
        mode: TmuxCcMode,
        out: &mut VecDeque<SessionEvent>,
        inband: Option<&InbandControl>,
    ) {
        let TmuxGatePhase::Passthrough { dcs_matched } = &mut self.phase else {
            return;
        };
        // Zero-copy fast path: no partial DCS prefix and no ESC byte in chunk.
        if *dcs_matched == 0 && memchr::memchr(DCS_START[0], &data).is_none() {
            out.push_back(SessionEvent::Output(data));
            return;
        }
        let mut passthrough = Vec::new();
        let mut rest_offset: Option<usize> = None;
        let mut i = 0usize;
        while i < data.len() {
            if *dcs_matched == 0 {
                match memchr::memchr(DCS_START[0], &data[i..]) {
                    None => {
                        passthrough.extend_from_slice(&data[i..]);
                        break;
                    }
                    Some(off) => {
                        passthrough.extend_from_slice(&data[i..i + off]);
                        i += off + 1;
                        *dcs_matched = 1;
                    }
                }
            } else {
                let b = data[i];
                i += 1;
                if b == DCS_START[*dcs_matched] {
                    *dcs_matched += 1;
                    if *dcs_matched == DCS_START.len() {
                        *dcs_matched = 0;
                        rest_offset = Some(i);
                        break;
                    }
                } else {
                    passthrough.extend_from_slice(&DCS_START[..*dcs_matched]);
                    if b == DCS_START[0] {
                        *dcs_matched = 1;
                    } else {
                        passthrough.push(b);
                        *dcs_matched = 0;
                    }
                }
            }
        }

        if !passthrough.is_empty() {
            out.push_back(SessionEvent::Output(Bytes::from(passthrough)));
        }

        let Some(after_dcs) = rest_offset else {
            return;
        };

        // `\x1bP1000p` matched! Immediately enforce mutual exclusion by pausing in-band detection.
        self.pause_inband_for_tmux(inband);
        self.reset_frame_parser();
        let _ = self.frame_parser.feed(DCS_START);
        let rest = data.slice(after_dcs..);

        match mode {
            TmuxCcMode::Ask => {
                self.pending_wire.clear();
                self.pending_wire.extend_from_slice(DCS_START);
                self.phase = TmuxGatePhase::PendingConfirm;
                out.push_back(SessionEvent::Tmux(TmuxAdapterMsg::Offer));
                if !rest.is_empty() {
                    self.feed_pending_confirm(rest, out, inband);
                }
            }
            TmuxCcMode::Auto => {
                self.phase = TmuxGatePhase::Attached;
                if rest.is_empty() {
                    out.push_back(SessionEvent::Tmux(TmuxAdapterMsg::WireBytes(
                        Bytes::from_static(DCS_START),
                    )));
                } else {
                    self.feed_attached(rest, Some(DCS_START), out, inband);
                }
            }
            TmuxCcMode::Off => {
                self.reset_frame_parser();
                self.phase = TmuxGatePhase::Passthrough { dcs_matched: 0 };
                self.release_inband_from_tmux(inband);
            }
        }
    }

    fn feed_pending_confirm(
        &mut self,
        chunk: Bytes,
        out: &mut VecDeque<SessionEvent>,
        inband: Option<&InbandControl>,
    ) {
        match self.step_control_bytes(&chunk) {
            ControlStepExit::StillInControl => {
                // Backpressure on `Events::recv` prevents reading past `MAX_ASK_BUFFER_BYTES`,
                // so we always preserve the full current chunk losslessly with intact framing.
                self.pending_wire.extend_from_slice(&chunk);
            }
            ControlStepExit::ExitedNeedsOptionalSt { end } => {
                self.pending_wire.clear();
                self.reset_frame_parser();
                self.phase = TmuxGatePhase::DrainingOptionalSt { saw_esc: false };
                self.release_inband_from_tmux(inband);
                out.push_back(SessionEvent::Tmux(TmuxAdapterMsg::OfferDismissed));
                if end < chunk.len() {
                    self.on_output(chunk.slice(end..), out, inband);
                }
            }
            ControlStepExit::ExitedAtSt { end } => {
                self.pending_wire.clear();
                self.reset_frame_parser();
                self.phase = TmuxGatePhase::Passthrough { dcs_matched: 0 };
                self.release_inband_from_tmux(inband);
                out.push_back(SessionEvent::Tmux(TmuxAdapterMsg::OfferDismissed));
                if end < chunk.len() {
                    self.on_output(chunk.slice(end..), out, inband);
                }
            }
            ControlStepExit::Aborted {
                tail_passthrough,
                rest_start,
                ..
            } => {
                self.pending_wire.clear();
                self.reset_frame_parser();
                self.phase = TmuxGatePhase::Passthrough { dcs_matched: 0 };
                self.release_inband_from_tmux(inband);
                out.push_back(SessionEvent::Tmux(TmuxAdapterMsg::OfferDismissed));
                if !tail_passthrough.is_empty() {
                    self.on_output(Bytes::from(tail_passthrough), out, inband);
                }
                if rest_start < chunk.len() {
                    self.on_output(chunk.slice(rest_start..), out, inband);
                }
            }
        }
    }

    fn feed_attached(
        &mut self,
        chunk: Bytes,
        prepend_prefix: Option<&[u8]>,
        out: &mut VecDeque<SessionEvent>,
        inband: Option<&InbandControl>,
    ) {
        let make_wire = |slice: Bytes| -> Bytes {
            if let Some(prefix) = prepend_prefix {
                let mut buf = Vec::with_capacity(prefix.len() + slice.len());
                buf.extend_from_slice(prefix);
                buf.extend_from_slice(&slice);
                Bytes::from(buf)
            } else {
                slice
            }
        };
        match self.step_control_bytes(&chunk) {
            ControlStepExit::StillInControl => {
                out.push_back(SessionEvent::Tmux(TmuxAdapterMsg::WireBytes(make_wire(
                    chunk,
                ))));
            }
            ControlStepExit::ExitedNeedsOptionalSt { end } => {
                if end > 0 || prepend_prefix.is_some() {
                    out.push_back(SessionEvent::Tmux(TmuxAdapterMsg::WireBytes(make_wire(
                        chunk.slice(..end),
                    ))));
                }
                out.push_back(SessionEvent::Tmux(TmuxAdapterMsg::ControlEnded));
                self.reset_frame_parser();
                self.phase = TmuxGatePhase::DrainingOptionalSt { saw_esc: false };
                self.release_inband_from_tmux(inband);
                if end < chunk.len() {
                    self.on_output(chunk.slice(end..), out, inband);
                }
            }
            ControlStepExit::ExitedAtSt { end } => {
                if end > 0 || prepend_prefix.is_some() {
                    out.push_back(SessionEvent::Tmux(TmuxAdapterMsg::WireBytes(make_wire(
                        chunk.slice(..end),
                    ))));
                }
                out.push_back(SessionEvent::Tmux(TmuxAdapterMsg::ControlEnded));
                self.reset_frame_parser();
                self.phase = TmuxGatePhase::Passthrough { dcs_matched: 0 };
                self.release_inband_from_tmux(inband);
                if end < chunk.len() {
                    self.on_output(chunk.slice(end..), out, inband);
                }
            }
            ControlStepExit::Aborted {
                end,
                tail_passthrough,
                rest_start,
            } => {
                if end > 0 || prepend_prefix.is_some() {
                    out.push_back(SessionEvent::Tmux(TmuxAdapterMsg::WireBytes(make_wire(
                        chunk.slice(..end),
                    ))));
                }
                out.push_back(SessionEvent::Tmux(TmuxAdapterMsg::ControlEnded));
                self.reset_frame_parser();
                self.phase = TmuxGatePhase::Passthrough { dcs_matched: 0 };
                self.release_inband_from_tmux(inband);
                if !tail_passthrough.is_empty() {
                    self.on_output(Bytes::from(tail_passthrough), out, inband);
                }
                if rest_start < chunk.len() {
                    self.on_output(chunk.slice(rest_start..), out, inband);
                }
            }
        }
    }

    fn feed_draining_detach(
        &mut self,
        chunk: Bytes,
        drained: usize,
        out: &mut VecDeque<SessionEvent>,
        inband: Option<&InbandControl>,
    ) {
        match self.step_control_bytes(&chunk) {
            ControlStepExit::StillInControl => {
                let next_drained = drained.saturating_add(chunk.len());
                if next_drained >= MAX_DETACH_DRAIN_BYTES {
                    self.reset_frame_parser();
                    self.phase = TmuxGatePhase::Passthrough { dcs_matched: 0 };
                    self.release_inband_from_tmux(inband);
                } else {
                    self.phase = TmuxGatePhase::DrainingDetach {
                        drained: next_drained,
                    };
                }
            }
            ControlStepExit::ExitedNeedsOptionalSt { end } => {
                self.reset_frame_parser();
                self.phase = TmuxGatePhase::DrainingOptionalSt { saw_esc: false };
                self.release_inband_from_tmux(inband);
                if end < chunk.len() {
                    self.on_output(chunk.slice(end..), out, inband);
                }
            }
            ControlStepExit::ExitedAtSt { end } => {
                self.reset_frame_parser();
                self.phase = TmuxGatePhase::Passthrough { dcs_matched: 0 };
                self.release_inband_from_tmux(inband);
                if end < chunk.len() {
                    self.on_output(chunk.slice(end..), out, inband);
                }
            }
            ControlStepExit::Aborted {
                tail_passthrough,
                rest_start,
                ..
            } => {
                self.reset_frame_parser();
                self.phase = TmuxGatePhase::Passthrough { dcs_matched: 0 };
                self.release_inband_from_tmux(inband);
                if !tail_passthrough.is_empty() {
                    self.on_output(Bytes::from(tail_passthrough), out, inband);
                }
                if rest_start < chunk.len() {
                    self.on_output(chunk.slice(rest_start..), out, inband);
                }
            }
        }
    }

    fn feed_draining_optional_st(
        &mut self,
        chunk: Bytes,
        mut saw_esc: bool,
        out: &mut VecDeque<SessionEvent>,
        inband: Option<&InbandControl>,
    ) {
        let mut idx = 0usize;
        while idx < chunk.len() {
            let b = chunk[idx];
            if !saw_esc {
                if b == 0x1b {
                    saw_esc = true;
                    idx += 1;
                } else {
                    self.phase = TmuxGatePhase::Passthrough { dcs_matched: 0 };
                    self.release_inband_from_tmux(inband);
                    self.on_output(chunk.slice(idx..), out, inband);
                    return;
                }
            } else {
                if b == b'\\' {
                    // Cleanly absorbed optional ST `\x1b\\` immediately after `%exit\n`.
                    idx += 1;
                    self.phase = TmuxGatePhase::Passthrough { dcs_matched: 0 };
                    self.release_inband_from_tmux(inband);
                    if idx < chunk.len() {
                        self.on_output(chunk.slice(idx..), out, inband);
                    }
                    return;
                }
                // The `\x1b` was not ST: carry it into Passthrough as `dcs_matched = 1` so both
                // an immediate `\x1bP1000p` re-entry and an ordinary `\x1b[...` escape work losslessly.
                self.phase = TmuxGatePhase::Passthrough { dcs_matched: 1 };
                self.release_inband_from_tmux(inband);
                self.on_output(chunk.slice(idx..), out, inband);
                return;
            }
        }
        self.phase = TmuxGatePhase::DrainingOptionalSt { saw_esc };
    }
}

/// One upstream event peeked while `Ask` backpressure is active so a following `End`/EOF can be
/// observed without dropping or reordering live stream data.
enum StashedEvent {
    #[cfg(test)]
    Raw(stream::SessionEvent),
    Inband(InbandEvent),
}

/// The session's events, plus what the app itself adds to the stream (local echo, notices about
/// refused input), in the order they happen.
struct Events {
    rx: EventsRx,
    flavour: Flavour,
    local_rx: UnboundedReceiver<SessionEvent>,
    local_open: bool,
    close_rx: Option<UnboundedReceiver<()>>,
    end_wake_rx: Option<UnboundedReceiver<()>>,
    closed: bool,
    rx_closed: bool,
    stashed: Option<StashedEvent>,
    pending: VecDeque<SessionEvent>,
    echo: Option<Arc<Mutex<LocalEcho>>>,
    told: Arc<Told>,
    inband: Option<InbandControl>,
    tmux: Option<TmuxStreamGate>,
    waker: Option<(ThreadId, Waker)>,
}

struct Unpark(std::thread::Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

impl Events {
    fn is_upstream_ended(&self) -> bool {
        if self.closed {
            return true;
        }
        match &self.rx {
            #[cfg(test)]
            EventsRx::Raw(rx) => rx.is_closed(),
            EventsRx::Inband {
                rx,
                byte,
                upstream_ended,
                ..
            } => upstream_ended.load(Ordering::SeqCst) || rx.is_closed() || byte.state().is_final(),
        }
    }

    fn is_ask_backpressured(&self) -> bool {
        !self.is_upstream_ended()
            && self
                .tmux
                .as_ref()
                .is_some_and(TmuxStreamGate::is_ask_buffer_full)
    }

    fn push_stashed(&mut self, ev: StashedEvent) {
        match ev {
            #[cfg(test)]
            StashedEvent::Raw(e) => self.push_core(e),
            StashedEvent::Inband(e) => self.push_inband(e),
        }
    }

    fn on_local_close(&mut self) {
        self.closed = true;
        self.close_rx = None;
        self.stashed = None;
        if let Some(tmux) = &mut self.tmux {
            tmux.on_session_end(&mut self.pending, self.inband.as_ref());
        }
    }

    fn on_rx_eof(&mut self) {
        self.rx_closed = true;
        self.stashed = None;
        if let Some(tmux) = &mut self.tmux {
            tmux.on_session_end(&mut self.pending, self.inband.as_ref());
        }
    }

    /// A core event, mapped and routed through the optional `tmux -CC` gate; the echo state and
    /// the "already told" flags follow it.
    fn push_core(&mut self, e: stream::SessionEvent) {
        match e {
            stream::SessionEvent::Data(b) => {
                if self.is_upstream_ended()
                    && self
                        .tmux
                        .as_ref()
                        .is_some_and(TmuxStreamGate::is_ask_buffer_full)
                {
                    return;
                }
                if let Some(echo) = &self.echo {
                    lock(echo).on_output(&b);
                }
                if let Some(tmux) = &mut self.tmux {
                    tmux.on_output(b, &mut self.pending, self.inband.as_ref());
                } else {
                    self.pending.push_back(SessionEvent::Output(b));
                }
            }
            stream::SessionEvent::StateChanged(sc) => {
                if matches!(sc, StateChange::Connecting | StateChange::Connected) {
                    self.told.connecting.store(false, Ordering::SeqCst);
                }
                if let Some(tmux) = &mut self.tmux {
                    tmux.on_state_change(&sc, &mut self.pending);
                }
                let echo_notice = self.echo.as_ref().and_then(|echo| lock(echo).on_state(&sc));
                self.pending.push_back(map_event(
                    self.flavour,
                    stream::SessionEvent::StateChanged(sc),
                ));
                if let Some(n) = echo_notice {
                    self.pending.push_back(SessionEvent::Notice(n));
                }
            }
            stream::SessionEvent::End(end) => {
                if let Some(tmux) = &mut self.tmux {
                    tmux.on_session_end(&mut self.pending, self.inband.as_ref());
                }
                self.pending
                    .push_back(map_event(self.flavour, stream::SessionEvent::End(end)));
            }
            other => {
                self.pending.push_back(map_event(self.flavour, other));
            }
        }
    }

    fn push_inband(&mut self, ev: InbandEvent) {
        match ev {
            InbandEvent::Session(e) => self.push_core(e),
            InbandEvent::Transfer { id, event } => {
                let forward = if let Some(tmux) = &mut self.tmux {
                    tmux.on_inband_transfer(id, &event, &mut self.pending, self.inband.as_ref())
                } else {
                    true
                };
                if forward {
                    self.pending
                        .push_back(SessionEvent::Inband(InbandMsg::Transfer { id, event }));
                }
            }
            InbandEvent::ControlIgnored(ignored) => {
                self.pending
                    .push_back(SessionEvent::Inband(InbandMsg::ControlIgnored(ignored)));
            }
            InbandEvent::OfferHeld { quiet } => {
                self.pending
                    .push_back(SessionEvent::Notice(offer_held_notice(quiet)));
            }
            _ => self.pending.push_back(SessionEvent::Notice(String::new())),
        }
    }
}

impl EventSource for Events {
    fn recv(&mut self) -> Option<SessionEvent> {
        if let Some(e) = self.pending.pop_front() {
            return Some(e);
        }
        if self.rx_closed {
            return self.local_rx.try_recv().ok();
        }
        let tid = std::thread::current().id();
        let waker = if matches!(&self.waker, Some((id, _)) if *id == tid) {
            match &self.waker {
                Some((_, w)) => w.clone(),
                None => return None,
            }
        } else {
            self.waker
                .insert((tid, Waker::from(Arc::new(Unpark(std::thread::current())))))
                .1
                .clone()
        };
        let mut cx = Context::from_waker(&waker);
        loop {
            if let Some(close_rx) = &mut self.close_rx {
                match close_rx.poll_recv(&mut cx) {
                    Poll::Ready(Some(())) | Poll::Ready(None) => {
                        self.on_local_close();
                        if let Some(e) = self.pending.pop_front() {
                            return Some(e);
                        }
                    }
                    Poll::Pending => {}
                }
            }
            if let Some(end_wake_rx) = &mut self.end_wake_rx {
                match end_wake_rx.poll_recv(&mut cx) {
                    Poll::Ready(Some(())) => while end_wake_rx.try_recv().is_ok() {},
                    Poll::Ready(None) => self.end_wake_rx = None,
                    Poll::Pending => {}
                }
            }
            if let Some(tmux) = &mut self.tmux
                && tmux.cmd_open
            {
                match tmux.cmd_rx.poll_recv(&mut cx) {
                    Poll::Ready(Some(cmd)) => {
                        tmux.apply_cmd(cmd, &mut self.pending, self.inband.as_ref());
                        if let Some(e) = self.pending.pop_front() {
                            return Some(e);
                        }
                        continue;
                    }
                    Poll::Ready(None) => tmux.cmd_open = false,
                    Poll::Pending => {}
                }
            }
            let ask_backpressured = self.is_ask_backpressured();
            if !ask_backpressured {
                if let Some(ev) = self.stashed.take() {
                    self.push_stashed(ev);
                    if let Some(ev) = self.pending.pop_front() {
                        return Some(ev);
                    }
                    continue;
                }
                match &mut self.rx {
                    #[cfg(test)]
                    EventsRx::Raw(rx) => match rx.poll_recv(&mut cx) {
                        Poll::Ready(Some(e)) => {
                            self.push_core(e);
                            if let Some(ev) = self.pending.pop_front() {
                                return Some(ev);
                            }
                            continue;
                        }
                        Poll::Ready(None) => {
                            self.on_rx_eof();
                            return self.pending.pop_front();
                        }
                        Poll::Pending => {}
                    },
                    EventsRx::Inband { rx, .. } => match rx.poll_recv(&mut cx) {
                        Poll::Ready(Some(e)) => {
                            self.push_inband(e);
                            if let Some(ev) = self.pending.pop_front() {
                                return Some(ev);
                            }
                            continue;
                        }
                        Poll::Ready(None) => {
                            self.on_rx_eof();
                            return self.pending.pop_front();
                        }
                        Poll::Pending => {}
                    },
                }
            } else if self.stashed.is_none() {
                match &mut self.rx {
                    #[cfg(test)]
                    EventsRx::Raw(rx) => match rx.poll_recv(&mut cx) {
                        Poll::Ready(Some(e @ stream::SessionEvent::End(_))) => {
                            self.push_core(e);
                            if let Some(ev) = self.pending.pop_front() {
                                return Some(ev);
                            }
                            continue;
                        }
                        Poll::Ready(Some(e)) => {
                            self.stashed = Some(StashedEvent::Raw(e));
                            if self.is_upstream_ended() {
                                continue;
                            }
                        }
                        Poll::Ready(None) => {
                            self.on_rx_eof();
                            return self.pending.pop_front();
                        }
                        Poll::Pending => {}
                    },
                    EventsRx::Inband { rx, .. } => match rx.poll_recv(&mut cx) {
                        Poll::Ready(Some(
                            e @ InbandEvent::Session(stream::SessionEvent::End(_)),
                        )) => {
                            self.push_inband(e);
                            if let Some(ev) = self.pending.pop_front() {
                                return Some(ev);
                            }
                            continue;
                        }
                        Poll::Ready(Some(e)) => {
                            self.stashed = Some(StashedEvent::Inband(e));
                            if self.is_upstream_ended() {
                                continue;
                            }
                        }
                        Poll::Ready(None) => {
                            self.on_rx_eof();
                            return self.pending.pop_front();
                        }
                        Poll::Pending => {}
                    },
                }
            }
            if self.local_open {
                match self.local_rx.poll_recv(&mut cx) {
                    Poll::Ready(Some(e)) => return Some(e),
                    Poll::Ready(None) => self.local_open = false,
                    Poll::Pending => {}
                }
            }
            if ask_backpressured && self.stashed.is_some() {
                std::thread::park_timeout(Duration::from_millis(50));
            } else {
                std::thread::park();
            }
        }
    }

    fn try_recv(&mut self) -> Option<SessionEvent> {
        use tokio::sync::mpsc::error::TryRecvError;
        if let Some(e) = self.pending.pop_front() {
            return Some(e);
        }
        if self.rx_closed {
            return self.local_rx.try_recv().ok();
        }
        loop {
            if let Some(close_rx) = &mut self.close_rx {
                match close_rx.try_recv() {
                    Ok(()) | Err(TryRecvError::Disconnected) => {
                        self.on_local_close();
                        if let Some(ev) = self.pending.pop_front() {
                            return Some(ev);
                        }
                    }
                    Err(TryRecvError::Empty) => {}
                }
            }
            if let Some(end_wake_rx) = &mut self.end_wake_rx {
                match end_wake_rx.try_recv() {
                    Ok(()) => while end_wake_rx.try_recv().is_ok() {},
                    Err(TryRecvError::Disconnected) => self.end_wake_rx = None,
                    Err(TryRecvError::Empty) => {}
                }
            }
            if let Some(tmux) = &mut self.tmux
                && tmux.cmd_open
                && let Ok(cmd) = tmux.cmd_rx.try_recv()
            {
                tmux.apply_cmd(cmd, &mut self.pending, self.inband.as_ref());
                if let Some(ev) = self.pending.pop_front() {
                    return Some(ev);
                }
                continue;
            }
            let ask_backpressured = self.is_ask_backpressured();
            let got_rx = if !ask_backpressured {
                if let Some(ev) = self.stashed.take() {
                    self.push_stashed(ev);
                    true
                } else {
                    match &mut self.rx {
                        #[cfg(test)]
                        EventsRx::Raw(rx) => match rx.try_recv() {
                            Ok(e) => {
                                self.push_core(e);
                                true
                            }
                            Err(TryRecvError::Disconnected) => {
                                self.on_rx_eof();
                                return self.pending.pop_front();
                            }
                            Err(TryRecvError::Empty) => false,
                        },
                        EventsRx::Inband { rx, .. } => match rx.try_recv() {
                            Ok(e) => {
                                self.push_inband(e);
                                true
                            }
                            Err(TryRecvError::Disconnected) => {
                                self.on_rx_eof();
                                return self.pending.pop_front();
                            }
                            Err(TryRecvError::Empty) => false,
                        },
                    }
                }
            } else if self.stashed.is_none() {
                match &mut self.rx {
                    #[cfg(test)]
                    EventsRx::Raw(rx) => match rx.try_recv() {
                        Ok(e @ stream::SessionEvent::End(_)) => {
                            self.push_core(e);
                            true
                        }
                        Ok(e) => {
                            self.stashed = Some(StashedEvent::Raw(e));
                            self.is_upstream_ended()
                        }
                        Err(TryRecvError::Disconnected) => {
                            self.on_rx_eof();
                            return self.pending.pop_front();
                        }
                        Err(TryRecvError::Empty) => false,
                    },
                    EventsRx::Inband { rx, .. } => match rx.try_recv() {
                        Ok(e @ InbandEvent::Session(stream::SessionEvent::End(_))) => {
                            self.push_inband(e);
                            true
                        }
                        Ok(e) => {
                            self.stashed = Some(StashedEvent::Inband(e));
                            self.is_upstream_ended()
                        }
                        Err(TryRecvError::Disconnected) => {
                            self.on_rx_eof();
                            return self.pending.pop_front();
                        }
                        Err(TryRecvError::Empty) => false,
                    },
                }
            } else {
                false
            };
            if let Some(ev) = self.pending.pop_front() {
                return Some(ev);
            }
            if !got_rx {
                break;
            }
        }
        self.local_rx.try_recv().ok()
    }
}

/// What the pane says when an in-band transfer started within the quiet period after a declined
/// or expired offer (`InbandEvent::OfferHeld`): its bytes were shown as output, no offer was made.
/// The words follow the core's rule: the quiet period ends only once `quiet` has passed with no
/// transfer signature (each held one starts it again).
fn offer_held_notice(quiet: std::time::Duration) -> String {
    let n = quiet.as_secs().max(1);
    format!(
        "A file transfer started soon after an offer was declined or not answered, so it was shown as output instead of offered. No offer is made until {n} s pass with no transfer starting; then start it again to be asked."
    )
}

/// Core event to app event. `Notice` text is generated by the core (never remote text); control
/// characters are removed anyway.
pub fn map_event(f: Flavour, e: stream::SessionEvent) -> SessionEvent {
    match e {
        stream::SessionEvent::Data(b) => SessionEvent::Output(b),
        stream::SessionEvent::Echo(b) => SessionEvent::Echo(b),
        stream::SessionEvent::Notice(n) => SessionEvent::Notice(n.text),
        stream::SessionEvent::StateChanged(s) => SessionEvent::State(s),
        stream::SessionEvent::End(end) => SessionEvent::End(map_end(f, end)),
        // `SessionEvent` is non-exhaustive: an event kind this build does not know says nothing.
        _ => SessionEvent::Notice(String::new()),
    }
}

/// Core end to app end. An SSH session that broke says "connection lost: ...", as before (the core's
/// text already starts that way for the SSH layer's own error).
pub fn map_end(f: Flavour, e: stream::SessionEnd) -> SessionEnd {
    match e {
        stream::SessionEnd::Exited(c) => SessionEnd::Exited(c),
        stream::SessionEnd::Signaled(Signal::Number(n)) => SessionEnd::Signaled(signal_name(n)),
        stream::SessionEnd::Signaled(Signal::Name(s)) => SessionEnd::Signaled(s),
        stream::SessionEnd::Terminated(c) => SessionEnd::Terminated(c),
        stream::SessionEnd::ClosedLocally => SessionEnd::ClosedLocally,
        stream::SessionEnd::ClosedByRemote => SessionEnd::ClosedByRemote,
        stream::SessionEnd::Failed(m) if f == Flavour::Ssh => SessionEnd::Lost(
            m.strip_prefix("connection lost: ")
                .unwrap_or(&m)
                .to_string(),
        ),
        stream::SessionEnd::Failed(m) => SessionEnd::Failed(m),
        stream::SessionEnd::Faulted { fault, why } => SessionEnd::Faulted { fault, why },
    }
}

fn build_path(
    flavour: Flavour,
    local: UnboundedSender<SessionEvent>,
    told: Arc<Told>,
    echo: Option<Arc<Mutex<LocalEcho>>>,
) -> Path {
    match flavour {
        Flavour::Telnet | Flavour::Serial | Flavour::Mosh | Flavour::Et => {
            Path::Direct(Direct { echo, local, told })
        }
        Flavour::Local | Flavour::Ssh => Path::Queued(LazyInput::new()),
    }
}

/// Wrap a unified session for the terminal view, with the in-band file transfer driver attached.
#[cfg(test)]
pub fn connected(
    byte: Box<dyn ByteSession>,
    rx: Receiver<stream::SessionEvent>,
    flavour: Flavour,
) -> Result<Connected, String> {
    connected_with_detect(byte, rx, flavour, true)
}

/// Like [`connected`], choosing whether automatic in-band signature detection starts enabled.
pub fn connected_with_detect(
    byte: Box<dyn ByteSession>,
    rx: Receiver<stream::SessionEvent>,
    flavour: Flavour,
    detect_on: bool,
) -> Result<Connected, String> {
    let tmux_mode = if flavour.tmux_capable() {
        TmuxCcMode::Ask
    } else {
        TmuxCcMode::Off
    };
    connected_with_options(byte, rx, flavour, detect_on, tmux_mode)
}

/// Wrap a unified session with both in-band file transfer detection and optional `tmux -CC`
/// control-mode gating (strictly mutually exclusive).
pub fn connected_with_options(
    byte: Box<dyn ByteSession>,
    mut rx: Receiver<stream::SessionEvent>,
    flavour: Flavour,
    detect_on: bool,
    tmux_mode: TmuxCcMode,
) -> Result<Connected, String> {
    let byte: Arc<dyn ByteSession> = Arc::from(byte);
    let rt = nekoterm_core::ssh::runtime::handle()
        .map_err(|e| format!("could not start in-band transfer runtime: {e}"))?;
    let (local, local_rx) = unbounded_channel::<SessionEvent>();
    let (close_tx, close_rx) = unbounded_channel::<()>();
    let (end_wake_tx, end_wake_rx) = unbounded_channel::<()>();
    let told = Arc::new(Told::default());
    let echo = (flavour == Flavour::Telnet).then(|| Arc::new(Mutex::new(LocalEcho::default())));
    let path = build_path(flavour, local, told.clone(), echo.clone());
    let upstream_ended = Arc::new(AtomicBool::new(false));
    let (inband_tx, inband_rx) = tokio::sync::mpsc::channel(32);
    let fwd_ended = upstream_ended.clone();
    let forward_task = rt.spawn(async move {
        use futures::future::{Either, select};
        use std::pin::pin;
        loop {
            let ev = {
                let recv = pin!(rx.recv());
                let closed = pin!(inband_tx.closed());
                match select(recv, closed).await {
                    Either::Left((ev, _)) => ev,
                    Either::Right(((), _)) => return,
                }
            };
            match ev {
                Some(ev) => {
                    let is_end = matches!(ev, stream::SessionEvent::End(_));
                    if is_end {
                        fwd_ended.store(true, Ordering::SeqCst);
                        let _ = end_wake_tx.send(());
                    }
                    if inband_tx.send(ev).await.is_err() {
                        return;
                    }
                    if is_end {
                        return;
                    }
                }
                None => {
                    fwd_ended.store(true, Ordering::SeqCst);
                    let _ = end_wake_tx.send(());
                    return;
                }
            }
        }
    });
    let opts = InbandOptions {
        detect_on,
        ..InbandOptions::default()
    };
    let ib = nekoterm_core::inband::attach_on(&rt, byte.clone(), inband_rx, opts);
    let (tmux_ctl, tmux_cmd_rx) =
        TmuxAdapterControl::new(flavour.tmux_capable(), tmux_mode, detect_on);
    let tmux_gate = TmuxStreamGate::new(tmux_ctl.clone(), tmux_cmd_rx);
    Ok(Connected {
        session: Arc::new(Adapter {
            byte: byte.clone(),
            path,
            inband: Some(ib.control.clone()),
            tmux: Some(tmux_ctl),
            close_tx,
        }),
        events: Box::new(Events {
            rx: EventsRx::Inband {
                rx: ib.events,
                byte,
                upstream_ended,
                _forward_task: forward_task,
                _task: ib.task,
            },
            flavour,
            local_rx,
            local_open: true,
            close_rx: Some(close_rx),
            end_wake_rx: Some(end_wake_rx),
            closed: false,
            rx_closed: false,
            stashed: None,
            pending: VecDeque::new(),
            echo,
            told,
            inband: Some(ib.control),
            tmux: Some(tmux_gate),
            waker: None,
        }),
    })
}

/// Direct adapter without the async in-band driver task, for synchronous input-path unit tests.
#[cfg(test)]
fn connected_raw(
    byte: Box<dyn ByteSession>,
    rx: Receiver<stream::SessionEvent>,
    flavour: Flavour,
) -> Result<Connected, String> {
    let byte: Arc<dyn ByteSession> = Arc::from(byte);
    let (local, local_rx) = unbounded_channel::<SessionEvent>();
    let (close_tx, close_rx) = unbounded_channel::<()>();
    let told = Arc::new(Told::default());
    let echo = (flavour == Flavour::Telnet).then(|| Arc::new(Mutex::new(LocalEcho::default())));
    let path = build_path(flavour, local, told.clone(), echo.clone());
    Ok(Connected {
        session: Arc::new(Adapter {
            byte,
            path,
            inband: None,
            tmux: None,
            close_tx,
        }),
        events: Box::new(Events {
            rx: EventsRx::Raw(rx),
            flavour,
            local_rx,
            local_open: true,
            close_rx: Some(close_rx),
            end_wake_rx: None,
            closed: false,
            rx_closed: false,
            stashed: None,
            pending: VecDeque::new(),
            echo,
            told,
            inband: None,
            tmux: None,
            waker: None,
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_core::stream::{Notice, NoticeKind};

    #[test]
    fn a_held_offer_becomes_a_notice_that_says_why() {
        // E10: the core tells that a transfer within the quiet period was shown as output; the
        // pane shows NekoTerm's own line about it (before, no event existed and nothing was said).
        let (_core, rx) = tokio::sync::mpsc::channel(1);
        let (_local, local_rx) = tokio::sync::mpsc::unbounded_channel::<SessionEvent>();
        let mut ev = Events {
            rx: EventsRx::Raw(rx),
            flavour: Flavour::Ssh,
            local_rx,
            local_open: true,
            close_rx: None,
            end_wake_rx: None,
            closed: false,
            rx_closed: false,
            stashed: None,
            pending: VecDeque::new(),
            echo: None,
            told: Arc::new(Told::default()),
            inband: None,
            tmux: None,
            waker: None,
        };
        ev.push_inband(InbandEvent::OfferHeld {
            quiet: std::time::Duration::from_secs(5),
        });
        match ev.pending.pop_front() {
            Some(SessionEvent::Notice(t)) => {
                // The quiet period is extended by every held signature: the text says that rule
                // (5 s with no transfer starting), not "within 5 s of the offer" (audit E10 review).
                assert!(!t.contains("of the offer"), "{t}");
                assert!(
                    t.contains("until 5 s pass with no transfer starting"),
                    "{t}"
                );
                assert!(t.contains("shown as output"), "{t}");
            }
            other => panic!("expected a notice, got {other:?}"),
        }
    }

    #[test]
    fn ends_keep_their_reason() {
        assert_eq!(
            map_end(Flavour::Local, stream::SessionEnd::Exited(127)),
            SessionEnd::Exited(127)
        );
        // Signal numbers are named only on Unix; Windows has no signals (the core never reports a
        // local signal death there), so `signal_name` keeps the number.
        let term = if cfg!(unix) { "TERM" } else { "15" };
        assert_eq!(
            map_end(
                Flavour::Local,
                stream::SessionEnd::Signaled(Signal::Number(15))
            ),
            SessionEnd::Signaled(term.into())
        );
        assert_eq!(
            map_end(
                Flavour::Local,
                stream::SessionEnd::Signaled(Signal::Number(40))
            ),
            SessionEnd::Signaled("40".into())
        );
        assert_eq!(
            map_end(
                Flavour::Ssh,
                stream::SessionEnd::Signaled(Signal::Name("KILL".into()))
            ),
            SessionEnd::Signaled("KILL".into())
        );
        assert_eq!(
            map_end(Flavour::Local, stream::SessionEnd::Terminated(0xC000_013A)),
            SessionEnd::Terminated(0xC000_013A)
        );
        assert_eq!(
            map_end(Flavour::Local, stream::SessionEnd::Failed("x".into())),
            SessionEnd::Failed("x".into())
        );
        assert_eq!(
            map_end(
                Flavour::Ssh,
                stream::SessionEnd::Failed("connection lost: early eof".into())
            ),
            SessionEnd::Lost("early eof".into())
        );
        assert_eq!(
            map_end(Flavour::Telnet, stream::SessionEnd::ClosedByRemote),
            SessionEnd::ClosedByRemote
        );
        assert!(map_end(Flavour::Ssh, stream::SessionEnd::Exited(0)).is_clean());
        assert!(map_end(Flavour::Local, stream::SessionEnd::ClosedLocally).is_clean());
        assert!(!map_end(Flavour::Ssh, stream::SessionEnd::Exited(1)).is_clean());
    }

    #[test]
    fn echo_and_notices_are_not_output() {
        let e = map_event(
            Flavour::Serial,
            stream::SessionEvent::Echo(Bytes::from_static(b"ls")),
        );
        assert_eq!(e, SessionEvent::Echo(Bytes::from_static(b"ls")));
        let n = map_event(
            Flavour::Serial,
            stream::SessionEvent::Notice(Notice {
                kind: NoticeKind::LinkDown,
                text: "link lost".into(),
            }),
        );
        assert_eq!(n, SessionEvent::Notice("link lost".into()));
    }
}

#[cfg(test)]
mod input_path_tests {
    use super::*;
    use nekoterm_core::stream::{BoxFuture, SessionKind};
    use nekoterm_core::telnet::Negotiated;
    use std::any::Any;

    /// A session that records what was written, in order, and can be made to refuse.
    struct Inner {
        state: Mutex<SessionState>,
        got: Mutex<Vec<u8>>,
        accept: AtomicBool,
    }

    struct Fake(Arc<Inner>);

    impl ByteSession for Fake {
        fn kind(&self) -> SessionKind {
            SessionKind::Telnet
        }
        fn state(&self) -> SessionState {
            lock(&self.0.state).clone()
        }
        fn try_write(&self, data: Bytes) -> bool {
            if !self.0.accept.load(Ordering::SeqCst) {
                return false;
            }
            lock(&self.0.got).extend_from_slice(&data);
            true
        }
        fn try_send(&self, data: Bytes) -> Result<(), TryWriteError> {
            if !matches!(self.state(), SessionState::Running) {
                return Err(TryWriteError::Closed);
            }
            if self.try_write(data.clone()) {
                Ok(())
            } else {
                Err(TryWriteError::Full(data))
            }
        }
        fn write<'a>(&'a self, data: Bytes) -> BoxFuture<'a, bool> {
            let ok = self.try_write(data);
            Box::pin(async move { ok })
        }
        fn write_blocking(&self, data: Bytes) -> bool {
            self.try_write(data)
        }
        fn resize(&self, _c: u16, _r: u16) -> std::io::Result<()> {
            Ok(())
        }
        fn close(&self) {}
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    struct Rig {
        inner: Arc<Inner>,
        c: Connected,
        core: tokio::sync::mpsc::Sender<stream::SessionEvent>,
    }

    fn rig(state: SessionState, flavour: Flavour) -> Rig {
        let inner = Arc::new(Inner {
            state: Mutex::new(state),
            got: Mutex::new(Vec::new()),
            accept: AtomicBool::new(true),
        });
        let (core, rx) = tokio::sync::mpsc::channel(16);
        let c = connected_raw(Box::new(Fake(inner.clone())), rx, flavour).expect("adapter");
        Rig { inner, c, core }
    }

    impl Rig {
        fn drain(&mut self) -> Vec<SessionEvent> {
            let mut v = Vec::new();
            while let Some(e) = self.c.events.try_recv() {
                v.push(e);
            }
            v
        }
        fn core(&self, e: stream::SessionEvent) {
            self.core.try_send(e).expect("core channel");
        }
        fn got(&self) -> Vec<u8> {
            lock(&self.inner.got).clone()
        }
    }

    fn notices(v: &[SessionEvent]) -> Vec<&str> {
        v.iter()
            .filter_map(|e| match e {
                SessionEvent::Notice(n) => Some(n.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn typing_while_connecting_is_refused_visibly_once_and_works_after_connect() {
        let mut r = rig(SessionState::Connecting, Flavour::Telnet);
        r.c.session.typed(b"abc");
        r.c.session.typed(b"def");
        r.c.session.typed(b"pasted text");
        assert!(r.got().is_empty(), "nothing is queued behind the connect");
        let ev = r.drain();
        assert_eq!(
            notices(&ev),
            [CONNECTING_NOTICE],
            "one notice, not one per key"
        );
        assert!(!ev.iter().any(|e| matches!(e, SessionEvent::Echo(_))));
        // Connected: the engine says so, and the next keys are sent and drawn.
        *lock(&r.inner.state) = SessionState::Running;
        r.core(stream::SessionEvent::StateChanged(StateChange::Connected));
        r.drain();
        r.c.session.typed(b"x");
        assert_eq!(r.got(), b"x");
        assert!(
            r.drain()
                .iter()
                .any(|e| *e == SessionEvent::Echo(Bytes::from_static(b"x")))
        );
    }

    #[test]
    fn serial_is_refused_visibly_while_connecting_too() {
        let mut r = rig(SessionState::Connecting, Flavour::Serial);
        r.c.session.typed(b"a");
        assert!(r.got().is_empty());
        assert_eq!(notices(&r.drain()), [CONNECTING_NOTICE]);
    }

    #[test]
    fn a_full_queue_says_so_instead_of_dropping_silently() {
        let mut r = rig(SessionState::Running, Flavour::Serial);
        r.inner.accept.store(false, Ordering::SeqCst);
        r.c.session.typed(b"a");
        r.c.session.typed(b"b");
        assert!(r.got().is_empty());
        assert_eq!(notices(&r.drain()), [FULL_NOTICE], "once per burst");
    }

    #[test]
    fn everything_written_goes_to_the_engine_at_once_and_in_order() {
        // The login answer is injected into the engine's own queue; anything the app still held back
        // in a queue of its own could arrive after it. There is no such queue: every write is handed
        // to the engine before the call returns, in call order.
        let r = rig(SessionState::Running, Flavour::Telnet);
        r.c.session.typed(b"1");
        r.c.session.write(b"2");
        r.c.session.typed(b"3");
        r.c.session.write(b"4");
        assert_eq!(r.got(), b"1234");
    }

    #[test]
    fn local_echo_follows_what_the_server_negotiated() {
        let mut r = rig(SessionState::Running, Flavour::Telnet);
        r.c.session.typed(b"hi");
        assert!(
            r.drain()
                .contains(&SessionEvent::Echo(Bytes::from_static(b"hi")))
        );
        let neg = |remote| {
            stream::SessionEvent::StateChanged(StateChange::Negotiated(Negotiated {
                remote_echo: remote,
                binary_rx: false,
                binary_tx: false,
                naws: false,
                ttype: false,
                sga: false,
                negotiation_dropped: 0,
                negotiation_timeouts: 0,
            }))
        };
        r.core(neg(true));
        r.drain();
        r.c.session.typed(b"quiet");
        assert!(
            !r.drain().iter().any(|e| matches!(e, SessionEvent::Echo(_))),
            "the server echoes: nothing is drawn locally"
        );
        assert_eq!(r.got(), b"hiquiet", "and it all still reaches the server");
        r.core(neg(false));
        r.drain();
        r.c.session.typed(b"x");
        assert!(
            r.drain()
                .contains(&SessionEvent::Echo(Bytes::from_static(b"x")))
        );
    }

    #[test]
    fn a_password_prompt_without_server_echo_is_not_drawn_and_is_announced() {
        let mut r = rig(SessionState::Running, Flavour::Telnet);
        r.core(stream::SessionEvent::Data(Bytes::from_static(
            b"Password: ",
        )));
        r.drain();
        r.c.session.typed(b"hunter2");
        let ev = r.drain();
        assert!(
            !ev.iter().any(|e| matches!(e, SessionEvent::Echo(_))),
            "{ev:?}"
        );
        assert_eq!(notices(&ev), [super::super::echo::NOT_HIDING]);
        assert_eq!(
            r.got(),
            b"hunter2",
            "it is still sent: the user asked for it"
        );
    }

    #[test]
    fn the_login_answer_is_never_echoed_and_unhidden_sending_is_announced() {
        use nekoterm_core::telnet::LoginState;
        let mut r = rig(SessionState::Running, Flavour::Telnet);
        // The user-name step: nothing to warn about.
        r.core(stream::SessionEvent::Data(Bytes::from_static(b"login: ")));
        r.core(stream::SessionEvent::StateChanged(StateChange::Login(
            LoginState::Sending,
        )));
        assert!(notices(&r.drain()).is_empty());
        r.core(stream::SessionEvent::StateChanged(StateChange::Login(
            LoginState::Waiting,
        )));
        r.core(stream::SessionEvent::Data(Bytes::from_static(
            b"\r\nPassword: ",
        )));
        r.core(stream::SessionEvent::StateChanged(StateChange::Login(
            LoginState::Sending,
        )));
        let ev = r.drain();
        assert_eq!(notices(&ev), [super::super::echo::NOT_HIDING_LOGIN]);
        r.c.session.typed(b"typed meanwhile");
        assert!(!r.drain().iter().any(|e| matches!(e, SessionEvent::Echo(_))));
    }

    #[test]
    fn a_blocked_reader_wakes_for_engine_events_and_for_local_ones() {
        let mut r = rig(SessionState::Running, Flavour::Telnet);
        let core = r.core.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            core.try_send(stream::SessionEvent::Data(Bytes::from_static(b"out")))
                .expect("send");
        });
        assert_eq!(
            r.c.events.recv(),
            Some(SessionEvent::Output(Bytes::from_static(b"out")))
        );
        t.join().expect("thread");
        let session = r.c.session.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            session.typed(b"k");
        });
        assert_eq!(
            r.c.events.recv(),
            Some(SessionEvent::Echo(Bytes::from_static(b"k")))
        );
        t.join().expect("thread");
    }

    #[test]
    fn emulator_replies_and_mouse_reports_are_never_echoed() {
        let mut r = rig(SessionState::Running, Flavour::Telnet);
        r.c.session.write(b"\x1b[1;1R");
        assert_eq!(r.got(), b"\x1b[1;1R");
        assert!(r.drain().is_empty());
    }

    #[test]
    fn events_recv_reuses_cached_waker_on_same_thread() {
        let (core, rx) = tokio::sync::mpsc::channel(8);
        let (_local, local_rx) = unbounded_channel::<SessionEvent>();
        let mut events = Events {
            rx: EventsRx::Raw(rx),
            flavour: Flavour::Local,
            local_rx,
            local_open: true,
            close_rx: None,
            end_wake_rx: None,
            closed: false,
            rx_closed: false,
            stashed: None,
            pending: VecDeque::new(),
            echo: None,
            told: Arc::new(Told::default()),
            inband: None,
            tmux: None,
            waker: None,
        };

        core.try_send(stream::SessionEvent::Data(Bytes::from_static(b"a")))
            .unwrap();
        assert_eq!(
            events.recv(),
            Some(SessionEvent::Output(Bytes::from_static(b"a")))
        );
        let first_waker = events.waker.as_ref().expect("cached waker").1.clone();

        core.try_send(stream::SessionEvent::Data(Bytes::from_static(b"b")))
            .unwrap();
        assert_eq!(
            events.recv(),
            Some(SessionEvent::Output(Bytes::from_static(b"b")))
        );
        let second_waker = &events.waker.as_ref().expect("cached waker").1;
        assert!(
            second_waker.will_wake(&first_waker),
            "recv() on the same thread must reuse the cached Waker allocation"
        );

        // Calling from a different thread replaces the cached waker with one for that thread.
        let moved = std::thread::spawn(move || {
            core.try_send(stream::SessionEvent::Data(Bytes::from_static(b"c")))
                .unwrap();
            assert_eq!(
                events.recv(),
                Some(SessionEvent::Output(Bytes::from_static(b"c")))
            );
            events
        })
        .join()
        .expect("thread");
        let third_waker = &moved.waker.as_ref().expect("cached waker").1;
        assert!(
            !third_waker.will_wake(&first_waker),
            "recv() on a new thread must build a waker for that thread"
        );
    }

    #[test]
    fn lazy_session_input_preserves_fifo_across_backpressure_and_closes_cleanly() {
        use nekoterm_core::stream::SessionKind;
        use std::sync::Condvar;
        use std::sync::atomic::AtomicUsize;

        struct BoundedState {
            queue: VecDeque<Bytes>,
            closed: bool,
        }

        struct BackpressureSession {
            cap: usize,
            state: Mutex<BoundedState>,
            cv: Condvar,
            blocking_calls: AtomicUsize,
        }

        impl BackpressureSession {
            fn pop(&self) -> Option<Bytes> {
                let mut g = lock(&self.state);
                let item = g.queue.pop_front();
                if item.is_some() {
                    self.cv.notify_all();
                }
                item
            }

            fn drain_n(&self, n: usize) -> Vec<Bytes> {
                let deadline = Instant::now() + Duration::from_secs(2);
                let mut out = Vec::with_capacity(n);
                let mut g = lock(&self.state);
                while out.len() < n {
                    if let Some(b) = g.queue.pop_front() {
                        out.push(b);
                        self.cv.notify_all();
                    } else {
                        let rem = deadline.saturating_duration_since(Instant::now());
                        assert!(!rem.is_zero(), "timed out waiting for queued writes");
                        let (ng, _) = self
                            .cv
                            .wait_timeout(g, rem)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        g = ng;
                    }
                }
                out
            }
        }

        impl ByteSession for BackpressureSession {
            fn kind(&self) -> SessionKind {
                SessionKind::Pty
            }
            fn state(&self) -> SessionState {
                if lock(&self.state).closed {
                    SessionState::Ended(stream::SessionEnd::ClosedLocally)
                } else {
                    SessionState::Running
                }
            }
            fn try_write(&self, data: Bytes) -> bool {
                self.try_send(data).is_ok()
            }
            fn try_send(&self, data: Bytes) -> Result<(), TryWriteError> {
                let mut g = lock(&self.state);
                if g.closed {
                    return Err(TryWriteError::Closed);
                }
                if g.queue.len() >= self.cap {
                    return Err(TryWriteError::Full(data));
                }
                g.queue.push_back(data);
                self.cv.notify_all();
                Ok(())
            }
            fn write<'a>(&'a self, data: Bytes) -> BoxFuture<'a, bool> {
                let ok = self.write_blocking(data);
                Box::pin(async move { ok })
            }
            fn write_blocking(&self, data: Bytes) -> bool {
                self.blocking_calls.fetch_add(1, Ordering::SeqCst);
                let mut g = lock(&self.state);
                while g.queue.len() >= self.cap && !g.closed {
                    g = self
                        .cv
                        .wait(g)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                if g.closed {
                    return false;
                }
                g.queue.push_back(data);
                self.cv.notify_all();
                true
            }
            fn resize(&self, _c: u16, _r: u16) -> std::io::Result<()> {
                Ok(())
            }
            fn close(&self) {
                lock(&self.state).closed = true;
                self.cv.notify_all();
            }
            fn as_any(&self) -> &dyn Any {
                self
            }
        }

        let bp = Arc::new(BackpressureSession {
            cap: 2,
            state: Mutex::new(BoundedState {
                queue: VecDeque::new(),
                closed: false,
            }),
            cv: Condvar::new(),
            blocking_calls: AtomicUsize::new(0),
        });
        struct ArcWrap(Arc<BackpressureSession>);
        impl ByteSession for ArcWrap {
            fn kind(&self) -> SessionKind {
                self.0.kind()
            }
            fn state(&self) -> SessionState {
                self.0.state()
            }
            fn try_write(&self, d: Bytes) -> bool {
                self.0.try_write(d)
            }
            fn try_send(&self, d: Bytes) -> Result<(), TryWriteError> {
                self.0.try_send(d)
            }
            fn write<'a>(&'a self, d: Bytes) -> BoxFuture<'a, bool> {
                self.0.write(d)
            }
            fn write_blocking(&self, d: Bytes) -> bool {
                self.0.write_blocking(d)
            }
            fn resize(&self, c: u16, r: u16) -> std::io::Result<()> {
                self.0.resize(c, r)
            }
            fn close(&self) {
                self.0.close();
            }
            fn as_any(&self) -> &dyn Any {
                self
            }
        }

        let (_core, rx) = tokio::sync::mpsc::channel(4);
        let c = connected(Box::new(ArcWrap(bp.clone())), rx, Flavour::Local).expect("adapter");

        // Fast path: writes while room exists never spawn the fallback thread.
        c.session.write(b"1");
        c.session.write(b"2");
        assert_eq!(bp.blocking_calls.load(Ordering::SeqCst), 0);

        // Queue is full (cap=2): write 3 triggers lazy fallback thread, write 4 queues behind it.
        c.session.write(b"3");
        c.session.write(b"4");

        // Drain 1 and 2 so room opens in the bounded queue, then immediately write 5 and 6.
        // Because the fallback thread exists, 5 and 6 MUST still route through it so they
        // cannot overtake 3 and 4.
        assert_eq!(bp.pop(), Some(Bytes::from_static(b"1")));
        assert_eq!(bp.pop(), Some(Bytes::from_static(b"2")));
        c.session.write(b"5");
        c.session.write(b"6");

        let rest = bp.drain_n(4);
        assert_eq!(
            rest,
            vec![
                Bytes::from_static(b"3"),
                Bytes::from_static(b"4"),
                Bytes::from_static(b"5"),
                Bytes::from_static(b"6"),
            ],
            "FIFO order must be preserved across fast path -> fallback thread transition"
        );
        assert!(bp.blocking_calls.load(Ordering::SeqCst) >= 4);

        c.session.close();
        c.session.write(b"7");
        assert_eq!(bp.pop(), None);
    }

    #[test]
    fn typed_returns_false_when_queued_session_is_closed() {
        // 1. After Adapter::close(), typed() must return false (so callers never log unsent input).
        let r = rig(SessionState::Running, Flavour::Local);
        assert!(r.c.session.typed(b"ok"));
        assert_eq!(r.got(), b"ok");
        r.c.session.close();
        assert!(!r.c.session.typed(b"after-close"));
        assert_eq!(r.got(), b"ok");

        // 2. When the underlying ByteSession reports Ended/Closed (TryWriteError::Closed) before
        //    Adapter::close() was called, typed() must also return false.
        let r2 = rig(
            SessionState::Ended(stream::SessionEnd::ClosedByRemote),
            Flavour::Ssh,
        );
        assert!(!r2.c.session.typed(b"refused"));
        assert!(!r2.c.session.typed(b"still-closed"));
        assert!(r2.got().is_empty());
    }
}

#[cfg(test)]
mod inband_tests {
    use super::*;
    use nekoterm_core::inband::{Direction, Protocol, TransferEvent};
    use nekoterm_core::stream::{BoxFuture, SessionKind};
    use std::any::Any;

    struct MockByte {
        written: Mutex<Vec<u8>>,
        state: Mutex<SessionState>,
    }

    impl ByteSession for MockByte {
        fn kind(&self) -> SessionKind {
            SessionKind::Pty
        }
        fn state(&self) -> SessionState {
            lock(&self.state).clone()
        }
        fn try_write(&self, data: Bytes) -> bool {
            lock(&self.written).extend_from_slice(&data);
            true
        }
        fn write<'a>(&'a self, data: Bytes) -> BoxFuture<'a, bool> {
            self.try_write(data);
            Box::pin(async { true })
        }
        fn write_blocking(&self, data: Bytes) -> bool {
            self.try_write(data)
        }
        fn resize(&self, _c: u16, _r: u16) -> std::io::Result<()> {
            Ok(())
        }
        fn close(&self) {
            *lock(&self.state) = SessionState::Ended(stream::SessionEnd::ClosedLocally);
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[test]
    fn connected_attaches_inband_driver_offers_signature_and_restores_on_decline() {
        let byte = Arc::new(MockByte {
            written: Mutex::new(Vec::new()),
            state: Mutex::new(SessionState::Running),
        });
        struct Wrap(Arc<MockByte>);
        impl ByteSession for Wrap {
            fn kind(&self) -> SessionKind {
                self.0.kind()
            }
            fn state(&self) -> SessionState {
                self.0.state()
            }
            fn try_write(&self, data: Bytes) -> bool {
                self.0.try_write(data)
            }
            fn write<'a>(&'a self, data: Bytes) -> BoxFuture<'a, bool> {
                self.0.write(data)
            }
            fn write_blocking(&self, data: Bytes) -> bool {
                self.0.write_blocking(data)
            }
            fn resize(&self, c: u16, r: u16) -> std::io::Result<()> {
                self.0.resize(c, r)
            }
            fn close(&self) {
                self.0.close()
            }
            fn as_any(&self) -> &dyn Any {
                self
            }
        }
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let mut c = connected(Box::new(Wrap(byte.clone())), rx, Flavour::Local).expect("connected");
        assert!(c.session.inband().is_some(), "inband control attached");

        // Normal text passes through untouched.
        tx.try_send(stream::SessionEvent::Data(Bytes::from_static(b"hello\n")))
            .expect("send");
        assert_eq!(
            c.events.recv(),
            Some(SessionEvent::Output(Bytes::from_static(b"hello\n")))
        );

        // ZMODEM ZRQINIT signature raises an Offer without writing anything to the pipe.
        tx.try_send(stream::SessionEvent::Data(Bytes::from_static(
            b"rz\r**\x18B00000000000000\r\n",
        )))
        .expect("send sig");
        let mut offer_id = None;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match c.events.recv() {
                Some(SessionEvent::Inband(InbandMsg::Transfer {
                    id,
                    event: TransferEvent::Offered(o),
                })) => {
                    assert_eq!(o.direction, Direction::Download);
                    assert_eq!(o.protocol, Protocol::Zmodem);
                    offer_id = Some(id);
                    break;
                }
                Some(SessionEvent::Output(_)) => {}
                other => panic!("unexpected event: {other:?}"),
            }
        }
        let id = offer_id.expect("offer received");
        assert!(
            lock(&byte.written).is_empty(),
            "nothing written before accept/decline"
        );

        // Declining without aborting releases held bytes cleanly; declining with abort sends CAN.
        c.session.inband().expect("ctl").decline(id, false);
        let mut saw_cancelled = false;
        let mut restored = Vec::new();
        while Instant::now() < deadline && (!saw_cancelled || restored.is_empty()) {
            match c.events.recv() {
                Some(SessionEvent::Inband(InbandMsg::Transfer {
                    id: eid,
                    event: TransferEvent::Cancelled { by_user: true },
                })) if eid == id => saw_cancelled = true,
                Some(SessionEvent::Output(b)) => restored.extend_from_slice(&b),
                other => panic!("unexpected event: {other:?}"),
            }
        }
        assert!(saw_cancelled);
        assert!(!restored.is_empty(), "held bytes released after decline");
        drop(tx);
    }

    fn make_mock_connected(
        tmux_mode: TmuxCcMode,
        detect_inband: bool,
    ) -> (
        Arc<MockByte>,
        tokio::sync::mpsc::Sender<stream::SessionEvent>,
        Connected,
    ) {
        make_mock_connected_for(Flavour::Ssh, tmux_mode, detect_inband)
    }

    fn make_mock_connected_for(
        flavour: Flavour,
        tmux_mode: TmuxCcMode,
        detect_inband: bool,
    ) -> (
        Arc<MockByte>,
        tokio::sync::mpsc::Sender<stream::SessionEvent>,
        Connected,
    ) {
        let byte = Arc::new(MockByte {
            written: Mutex::new(Vec::new()),
            state: Mutex::new(SessionState::Running),
        });
        struct Wrap(Arc<MockByte>);
        impl ByteSession for Wrap {
            fn kind(&self) -> SessionKind {
                self.0.kind()
            }
            fn state(&self) -> SessionState {
                self.0.state()
            }
            fn try_write(&self, data: Bytes) -> bool {
                self.0.try_write(data)
            }
            fn write<'a>(&'a self, data: Bytes) -> BoxFuture<'a, bool> {
                self.0.write(data)
            }
            fn write_blocking(&self, data: Bytes) -> bool {
                self.0.write_blocking(data)
            }
            fn resize(&self, c: u16, r: u16) -> std::io::Result<()> {
                self.0.resize(c, r)
            }
            fn close(&self) {
                self.0.close()
            }
            fn as_any(&self) -> &dyn Any {
                self
            }
        }
        let (tx, rx) = tokio::sync::mpsc::channel(32);
        let c = connected_with_options(
            Box::new(Wrap(byte.clone())),
            rx,
            flavour,
            detect_inband,
            tmux_mode,
        )
        .expect("connected");
        (byte, tx, c)
    }

    #[test]
    fn telnet_adapter_ignores_set_mode_ask() {
        for flavour in [Flavour::Telnet, Flavour::Serial] {
            for mode in [TmuxCcMode::Ask, TmuxCcMode::Auto] {
                let (_byte, tx, mut c) = make_mock_connected_for(flavour, TmuxCcMode::Off, true);
                let ctl = c.session.tmux().expect("ctl");
                // The view calls this on install and on every settings change.
                ctl.set_mode(mode);
                assert_eq!(
                    ctl.mode(),
                    TmuxCcMode::Off,
                    "{flavour:?} cannot do tmux -CC"
                );
                for piece in [&b"hi "[..], &b"\x1bP1000p%begin 1 1 0\n"[..], &b"tail"[..]] {
                    tx.try_send(stream::SessionEvent::Data(Bytes::copy_from_slice(piece)))
                        .expect("send");
                }
                drop(tx);
                let mut out = Vec::new();
                while let Some(ev) = c.events.recv() {
                    if let SessionEvent::Output(b) = ev {
                        out.extend_from_slice(&b);
                    }
                }
                assert_eq!(
                    out, b"hi \x1bP1000p%begin 1 1 0\ntail",
                    "{flavour:?} {mode:?}"
                );
                assert!(!ctl.is_active());
            }
        }
    }

    #[test]
    fn ssh_and_local_controls_honour_set_mode() {
        for flavour in [Flavour::Ssh, Flavour::Local] {
            let (_byte, _tx, c) = make_mock_connected_for(flavour, TmuxCcMode::Off, true);
            let ctl = c.session.tmux().expect("ctl");
            ctl.set_mode(TmuxCcMode::Ask);
            assert_eq!(ctl.mode(), TmuxCcMode::Ask);
            ctl.set_mode(TmuxCcMode::Auto);
            assert_eq!(ctl.mode(), TmuxCcMode::Auto);
        }
    }

    #[test]
    fn tmux_off_passes_dcs_straight_through_untouched() {
        let (_byte, tx, mut c) = make_mock_connected(TmuxCcMode::Off, true);
        let payload = b"before\x1bP1000p%begin 1 1 0\n%end 1 1 0\n";
        tx.try_send(stream::SessionEvent::Data(Bytes::from_static(payload)))
            .expect("send");
        assert_eq!(
            c.events.recv(),
            Some(SessionEvent::Output(Bytes::from_static(payload)))
        );
        assert!(!c.session.tmux().expect("tmux ctl").is_active());
    }

    #[test]
    fn tmux_ask_buffers_and_attaches_or_keeps_raw_without_remote_writes() {
        // 1. Ask -> Attach flushes buffered bytes starting with `\x1bP1000p`.
        let (byte, tx, mut c) = make_mock_connected(TmuxCcMode::Ask, true);
        let ctl = c.session.tmux().expect("tmux ctl");
        tx.try_send(stream::SessionEvent::Data(Bytes::from_static(
            b"pre\x1bP1000p%begin 1 1 0\n%end 1 1 0\n",
        )))
        .expect("send");
        assert_eq!(
            c.events.recv(),
            Some(SessionEvent::Output(Bytes::from_static(b"pre")))
        );
        assert_eq!(
            c.events.recv(),
            Some(SessionEvent::Tmux(TmuxAdapterMsg::Offer))
        );
        assert!(ctl.is_active());
        assert!(lock(&byte.written).is_empty());

        assert!(ctl.attach());
        assert_eq!(
            c.events.recv(),
            Some(SessionEvent::Tmux(TmuxAdapterMsg::WireBytes(
                Bytes::from_static(b"\x1bP1000p%begin 1 1 0\n%end 1 1 0\n")
            )))
        );

        // 2. Ask -> KeepRaw releases buffered bytes back to raw output and sends ZERO bytes remote.
        let (byte2, tx2, mut c2) = make_mock_connected(TmuxCcMode::Ask, true);
        let ctl2 = c2.session.tmux().expect("tmux ctl");
        tx2.try_send(stream::SessionEvent::Data(Bytes::from_static(
            b"\x1bP1000p%output %0 spoofed\n",
        )))
        .expect("send");
        assert_eq!(
            c2.events.recv(),
            Some(SessionEvent::Tmux(TmuxAdapterMsg::Offer))
        );
        assert!(ctl2.keep_raw());
        assert_eq!(
            c2.events.recv(),
            Some(SessionEvent::Output(Bytes::from_static(
                b"\x1bP1000p%output %0 spoofed\n"
            )))
        );
        assert!(!ctl2.is_active());
        assert!(
            lock(&byte2.written).is_empty(),
            "KeepRaw must never inject commands into a possibly spoofed stream"
        );
    }

    #[test]
    fn tmux_auto_attaches_across_split_chunks_and_exits_to_passthrough() {
        let (_byte, tx, mut c) = make_mock_connected(TmuxCcMode::Auto, true);
        // Feed `\x1bP1000p` split across multiple tiny chunks.
        for piece in [
            &b"hi"[..],
            &b"\x1bP"[..],
            &b"100"[..],
            &b"0p%exit\n\x1b\\prompt$ "[..],
        ] {
            tx.try_send(stream::SessionEvent::Data(Bytes::copy_from_slice(piece)))
                .expect("send");
        }
        let mut got = Vec::new();
        for _ in 0..4 {
            if let Some(ev) = c.events.recv() {
                got.push(ev);
            }
        }
        assert_eq!(
            got,
            vec![
                SessionEvent::Output(Bytes::from_static(b"hi")),
                SessionEvent::Tmux(TmuxAdapterMsg::WireBytes(Bytes::from_static(
                    b"\x1bP1000p%exit\n"
                ))),
                SessionEvent::Tmux(TmuxAdapterMsg::ControlEnded),
                SessionEvent::Output(Bytes::from_static(b"prompt$ ")),
            ]
        );
        assert!(!c.session.tmux().expect("ctl").is_active());
    }

    #[test]
    fn mutual_exclusion_blocks_tmux_during_inband_and_pauses_inband_during_tmux() {
        // Part A: Pure gate check — in-band offer/transfer owns the stream, so `\x1bP1000p` must NOT activate tmux.
        let (ctl, rx) = TmuxAdapterControl::new(true, TmuxCcMode::Auto, true);
        let mut gate = TmuxStreamGate::new(ctl.clone(), rx);
        let mut out = VecDeque::new();
        let offer = TransferEvent::Offered(nekoterm_core::inband::Offer {
            direction: Direction::Download,
            protocol: Protocol::Zmodem,
            files: Vec::new(),
            source: nekoterm_core::inband::OfferSource::Detected,
        });
        assert!(gate.on_inband_transfer(1, &offer, &mut out, None));
        gate.on_output(
            Bytes::from_static(b"\x1bP1000p%output %0 hi\n"),
            &mut out,
            None,
        );
        assert!(
            !ctl.is_active(),
            "tmux must never activate while an in-band transfer owns the stream"
        );
        assert_eq!(
            out.pop_front(),
            Some(SessionEvent::Output(Bytes::from_static(
                b"\x1bP1000p%output %0 hi\n"
            )))
        );

        // Once in-band ends, tmux detection works again.
        let done = TransferEvent::Finished {
            files_ok: 1,
            files_skipped: 0,
            files_failed: 0,
            bytes: 0,
            confirmed: true,
        };
        assert!(gate.on_inband_transfer(1, &done, &mut out, None));
        gate.on_output(Bytes::from_static(b"\x1bP1000p"), &mut out, None);
        assert!(ctl.is_active());
        assert_eq!(
            out.pop_front(),
            Some(SessionEvent::Tmux(TmuxAdapterMsg::WireBytes(
                Bytes::from_static(b"\x1bP1000p")
            )))
        );

        // Part B: While tmux owns the stream, any racing in-band TransferEvent is suppressed.
        assert!(
            !gate.on_inband_transfer(2, &offer, &mut out, None),
            "in-band offers must be suppressed while tmux control mode is active"
        );
        assert!(out.is_empty());

        // Part C: Integration with live inband driver — tmux active pauses inband detection so
        // trzsz/ZMODEM signatures inside tmux never raise an in-band Offer, and once tmux exits
        // inband detection resumes cleanly!
        let (_byte, tx, mut c) = make_mock_connected(TmuxCcMode::Auto, true);
        let tmux_ctl = c.session.tmux().expect("tmux ctl");
        tx.try_send(stream::SessionEvent::Data(Bytes::from_static(
            b"\x1bP1000p%begin 1 1 0\n%end 1 1 0\n",
        )))
        .expect("enter tmux");
        assert!(matches!(
            c.events.recv(),
            Some(SessionEvent::Tmux(TmuxAdapterMsg::WireBytes(_)))
        ));
        assert!(tmux_ctl.is_active());

        // Give the async inband task a brief moment to process `pause_detection()`.
        std::thread::sleep(Duration::from_millis(30));

        // Send a ZMODEM signature inside tmux control mode -> forwarded as WireBytes, NEVER an in-band Offer.
        tx.try_send(stream::SessionEvent::Data(Bytes::from_static(
            b"%output %0 rz\\015**\\030B00000000000000\\015\\012\n",
        )))
        .expect("send sig in tmux");
        assert!(matches!(
            c.events.recv(),
            Some(SessionEvent::Tmux(TmuxAdapterMsg::WireBytes(_)))
        ));

        // Exit tmux -> inband detection resumes and recognizes a subsequent ZMODEM signature.
        tx.try_send(stream::SessionEvent::Data(Bytes::from_static(
            b"%exit\n\x1b\\",
        )))
        .expect("exit tmux");
        let mut saw_ended = false;
        for _ in 0..4 {
            match c.events.recv() {
                Some(SessionEvent::Tmux(TmuxAdapterMsg::ControlEnded)) => {
                    saw_ended = true;
                    break;
                }
                Some(SessionEvent::Tmux(TmuxAdapterMsg::WireBytes(_))) => {}
                other => panic!("unexpected event on exit: {other:?}"),
            }
        }
        assert!(saw_ended);
        assert!(!tmux_ctl.is_active());
        std::thread::sleep(Duration::from_millis(30));

        tx.try_send(stream::SessionEvent::Data(Bytes::from_static(
            b"rz\r**\x18B00000000000000\r\n",
        )))
        .expect("send zmodem after tmux exit");
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_offer = false;
        while Instant::now() < deadline {
            match c.events.recv() {
                Some(SessionEvent::Inband(InbandMsg::Transfer {
                    event: TransferEvent::Offered(_),
                    ..
                })) => {
                    saw_offer = true;
                    break;
                }
                Some(SessionEvent::Output(_)) => {}
                other => panic!("unexpected event after tmux exit: {other:?}"),
            }
        }
        assert!(saw_offer, "in-band detection must resume after tmux exits");
    }

    #[test]
    fn ask_buffer_applies_lossless_backpressure_above_cap_and_preserves_framing() {
        let (_byte, tx, mut c) = make_mock_connected(TmuxCcMode::Ask, true);
        let ctl = c.session.tmux().expect("tmux ctl");

        // Enter Ask mode with initial DCS + attach header.
        tx.blocking_send(stream::SessionEvent::Data(Bytes::from_static(
            b"\x1bP1000p%begin 1 1 0\n%end 1 1 0\n",
        )))
        .expect("send dcs");
        assert_eq!(
            c.events.recv(),
            Some(SessionEvent::Tmux(TmuxAdapterMsg::Offer))
        );

        // Push > 320 KiB (well above MAX_ASK_BUFFER_BYTES = 256 KiB) from a background producer.
        // Because `Events` pauses `rx` reads while the Ask buffer is full, every single frame must
        // survive intact once the user clicks Attach.
        const LINE_COUNT: usize = 3500;
        let line_payload = "x".repeat(90);
        let producer_payload = line_payload.clone();
        let producer = std::thread::spawn(move || {
            for i in 0..LINE_COUNT {
                let line = format!("%output %0 {i:04}:{producer_payload}\n");
                tx.blocking_send(stream::SessionEvent::Data(Bytes::from(line)))
                    .expect("send line");
            }
            tx.blocking_send(stream::SessionEvent::Data(Bytes::from_static(
                b"%exit\n\x1b\\",
            )))
            .expect("send exit");
        });

        // Drain via `try_recv` until backpressure stops reads (so pending_wire is at/above cap).
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            assert!(
                c.events.try_recv().is_none(),
                "no events should emit while waiting in PendingConfirm"
            );
            std::thread::sleep(Duration::from_millis(5));
            // Give the inband driver + channel time to fill up to the Ask buffer cap.
            if Instant::now() > deadline - Duration::from_millis(2850) {
                break;
            }
        }

        // User clicks Attach -> all buffered + backpressured wire bytes must stream with zero framing corruption.
        assert!(ctl.attach());
        let mut parser = nekoterm_core::tmux_cc::Parser::new();
        let mut received_outputs = 0usize;
        let mut saw_ended = false;
        while !saw_ended {
            match c.events.recv() {
                Some(SessionEvent::Tmux(TmuxAdapterMsg::WireBytes(bytes))) => {
                    let parsed = parser.feed(&bytes);
                    for ev in parsed.events {
                        match ev {
                            nekoterm_core::tmux_cc::TmuxEvent::ProtocolError(err) => {
                                panic!("framing corrupted after Ask backpressure: {err:?}");
                            }
                            nekoterm_core::tmux_cc::TmuxEvent::Output { data, .. } => {
                                let expected = format!("{received_outputs:04}:{line_payload}");
                                assert_eq!(
                                    data,
                                    expected.as_bytes(),
                                    "output line {received_outputs} lost or corrupted"
                                );
                                received_outputs += 1;
                            }
                            _ => {}
                        }
                    }
                }
                Some(SessionEvent::Tmux(TmuxAdapterMsg::ControlEnded)) => {
                    saw_ended = true;
                }
                other => panic!("unexpected event while draining attached stream: {other:?}"),
            }
        }
        producer.join().expect("producer finished cleanly");
        assert_eq!(
            received_outputs, LINE_COUNT,
            "every single line across > 300 KiB Ask backpressure must arrive intact"
        );
    }

    #[test]
    fn split_st_and_same_chunk_reentry_and_partial_dcs_tail() {
        // Case A: Split `\x1b` | `\\` across chunks after `%exit\n` never leaks to Output,
        // and `ctl.is_active()` clears immediately on `%exit\n` even before `\x1b\\` arrives.
        let (_byte, tx, mut c) = make_mock_connected(TmuxCcMode::Auto, true);
        let ctl = c.session.tmux().expect("tmux ctl");
        tx.blocking_send(stream::SessionEvent::Data(Bytes::from_static(
            b"\x1bP1000p%exit\n",
        )))
        .expect("send exit");
        assert_eq!(
            c.events.recv(),
            Some(SessionEvent::Tmux(TmuxAdapterMsg::WireBytes(
                Bytes::from_static(b"\x1bP1000p%exit\n")
            )))
        );
        assert_eq!(
            c.events.recv(),
            Some(SessionEvent::Tmux(TmuxAdapterMsg::ControlEnded))
        );
        assert!(
            !ctl.is_active(),
            "control mode must unblock input immediately after %exit without waiting for ST"
        );
        tx.blocking_send(stream::SessionEvent::Data(Bytes::from_static(b"\x1b")))
            .expect("send esc");
        tx.blocking_send(stream::SessionEvent::Data(Bytes::from_static(
            b"\\prompt$ ",
        )))
        .expect("send backslash + prompt");
        assert_eq!(
            c.events.recv(),
            Some(SessionEvent::Output(Bytes::from_static(b"prompt$ ")))
        );

        // Case B: Same-chunk exit + passthrough + immediate DCS re-entry.
        tx.blocking_send(stream::SessionEvent::Data(Bytes::from_static(
            b"\x1bP1000p%exit\n\x1b\\mid$ \x1bP1000p%output %0 hi\n",
        )))
        .expect("send reentry chunk");
        assert_eq!(
            c.events.recv(),
            Some(SessionEvent::Tmux(TmuxAdapterMsg::WireBytes(
                Bytes::from_static(b"\x1bP1000p%exit\n")
            )))
        );
        assert_eq!(
            c.events.recv(),
            Some(SessionEvent::Tmux(TmuxAdapterMsg::ControlEnded))
        );
        assert_eq!(
            c.events.recv(),
            Some(SessionEvent::Output(Bytes::from_static(b"mid$ ")))
        );
        assert_eq!(
            c.events.recv(),
            Some(SessionEvent::Tmux(TmuxAdapterMsg::WireBytes(
                Bytes::from_static(b"\x1bP1000p%output %0 hi\n")
            )))
        );
        assert!(ctl.is_active());

        // Case C: Exit followed by passthrough and a trailing partial DCS prefix `\x1bP10`,
        // completed by the next chunk `00p%output %0 ok\n`.
        tx.blocking_send(stream::SessionEvent::Data(Bytes::from_static(
            b"%exit\n\x1b\\tail$ \x1bP10",
        )))
        .expect("send exit + partial dcs");
        assert_eq!(
            c.events.recv(),
            Some(SessionEvent::Tmux(TmuxAdapterMsg::WireBytes(
                Bytes::from_static(b"%exit\n")
            )))
        );
        assert_eq!(
            c.events.recv(),
            Some(SessionEvent::Tmux(TmuxAdapterMsg::ControlEnded))
        );
        assert_eq!(
            c.events.recv(),
            Some(SessionEvent::Output(Bytes::from_static(b"tail$ ")))
        );
        assert!(!ctl.is_active());

        tx.blocking_send(stream::SessionEvent::Data(Bytes::from_static(
            b"00p%output %0 ok\n",
        )))
        .expect("complete dcs");
        assert_eq!(
            c.events.recv(),
            Some(SessionEvent::Tmux(TmuxAdapterMsg::WireBytes(
                Bytes::from_static(b"\x1bP1000p%output %0 ok\n")
            )))
        );
        assert!(ctl.is_active());
    }

    #[test]
    fn ask_backpressure_local_close_does_not_deadlock_recv() {
        let (_byte, tx, mut c) = make_mock_connected(TmuxCcMode::Ask, true);
        let ctl = c.session.tmux().expect("tmux ctl");
        let session = c.session.clone();

        // Enter Ask mode and fill pending_wire past MAX_ASK_BUFFER_BYTES so ask_backpressured is active.
        tx.blocking_send(stream::SessionEvent::Data(Bytes::from_static(
            b"\x1bP1000p%begin 1 1 0\n%end 1 1 0\n",
        )))
        .expect("send dcs");
        assert_eq!(
            c.events.recv(),
            Some(SessionEvent::Tmux(TmuxAdapterMsg::Offer))
        );
        let chunk = Bytes::from(format!("%output %0 {}\n", "a".repeat(16 * 1024)));
        let chunks_needed = (MAX_ASK_BUFFER_BYTES / chunk.len()) + 3;
        for _ in 0..chunks_needed {
            tx.blocking_send(stream::SessionEvent::Data(chunk.clone()))
                .expect("fill ask buffer");
            while c.events.try_recv().is_some() {}
        }
        // Let the inband task forward the remaining chunks so pending_wire hits the cap.
        let fill_deadline = Instant::now() + Duration::from_millis(150);
        while Instant::now() < fill_deadline {
            assert!(c.events.try_recv().is_none());
            std::thread::sleep(Duration::from_millis(5));
        }

        // Park Events::recv() on a reader thread while backpressured.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut got = Vec::new();
            while let Some(ev) = c.events.recv() {
                got.push(ev);
            }
            let _ = done_tx.send(got);
        });
        std::thread::sleep(Duration::from_millis(25));

        // Closing the adapter (and dropping the upstream sender like a real ByteSession::close)
        // must wake Events::recv() cleanly without deadlocking.
        session.close();
        drop(tx);

        let got = done_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("Adapter::close() must wake parked Events::recv() under Ask backpressure");
        reader.join().expect("reader thread exited");
        assert!(
            got.contains(&SessionEvent::Tmux(TmuxAdapterMsg::OfferDismissed)),
            "expected OfferDismissed on close, got {got:?}"
        );
        assert!(!ctl.is_active());
    }

    #[test]
    fn ask_backpressure_remote_disconnect_dismisses_offer_and_delivers_end() {
        let (_byte, tx, mut c) = make_mock_connected(TmuxCcMode::Ask, true);
        let ctl = c.session.tmux().expect("tmux ctl");

        tx.blocking_send(stream::SessionEvent::Data(Bytes::from_static(
            b"\x1bP1000p%begin 1 1 0\n%end 1 1 0\n",
        )))
        .expect("send dcs");
        assert_eq!(
            c.events.recv(),
            Some(SessionEvent::Tmux(TmuxAdapterMsg::Offer))
        );

        let chunk = Bytes::from(format!("%output %0 {}\n", "b".repeat(16 * 1024)));
        let chunks_needed = (MAX_ASK_BUFFER_BYTES / chunk.len()) + 3;
        for _ in 0..chunks_needed {
            tx.blocking_send(stream::SessionEvent::Data(chunk.clone()))
                .expect("fill ask buffer");
            while c.events.try_recv().is_some() {}
        }
        let fill_deadline = Instant::now() + Duration::from_millis(150);
        while Instant::now() < fill_deadline {
            assert!(c.events.try_recv().is_none());
            std::thread::sleep(Duration::from_millis(5));
        }

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut got = Vec::new();
            while let Some(ev) = c.events.recv() {
                let ended = matches!(ev, SessionEvent::End(_));
                got.push(ev);
                if ended {
                    break;
                }
            }
            let _ = done_tx.send(got);
        });
        std::thread::sleep(Duration::from_millis(25));

        // Remote disconnects while Ask buffer is full.
        tx.blocking_send(stream::SessionEvent::End(
            stream::SessionEnd::ClosedByRemote,
        ))
        .expect("send remote end");

        let got = done_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("remote disconnect must unblock Ask backpressure without hanging");
        reader.join().expect("reader thread exited");
        assert_eq!(
            got,
            vec![
                SessionEvent::Tmux(TmuxAdapterMsg::OfferDismissed),
                SessionEvent::End(SessionEnd::ClosedByRemote),
            ]
        );
        assert!(!ctl.is_active());
    }
}
