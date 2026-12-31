//! Native `tmux -CC` workspace integration controller, virtual pane `Session`/`EventSource`,
//! flow control, resize oscillation guard, and settings helpers.
//!
//! Pure protocol framing and parsing live in `nekoterm_core::tmux_cc`; this module bridges
//! `TmuxClient` to NekoTerm's `Workspace` (`PaneId` / tab ids) and `TerminalView` (`Session` /
//! `EventSource`) with zero GPUI dependencies so every invariant is unit tested directly.

use crate::session::{Connected, EventSource, Session, SessionEnd, SessionEvent};
use crate::ui::display::{message_text, tab_title_text};
use crate::ui::panes::{self, Axis, Layout, PaneId};
use bytes::Bytes;
use nekoterm_core::tmux_cc::codec::WINDOW_ORDER_SUBSCRIPTION;
use nekoterm_core::tmux_cc::{
    CommandId, MAX_INFLIGHT_COMMANDS, MAX_SEND_KEYS_CHUNK_BYTES, MAX_TMUX_PANES, MAX_TMUX_WINDOWS,
    TmuxClient, TmuxError, TmuxEvent, TmuxLayout, TmuxLayoutNode, TmuxPaneId, TmuxPhase,
    TmuxSessionId, TmuxSplitAxis, TmuxWindowId, parse_layout, unescape_octal,
};
use nekoterm_store::settings::AppSettings;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Generic `ui.*` settings key for `tmux -CC` handling (`off` | `ask` | `auto`; absent = `ask`).
pub const SETTING_KEY: &str = "ui.tmux_cc_mode";

/// The help line under the "tmux control mode" setting.
pub const MODE_HELP: &str = "How to handle tmux -CC control mode sequences. Ask confirms before opening native tabs; Off passes bytes straight through; Auto attaches immediately. A change applies to new sessions: one already attached keeps running until you detach it";

/// Bounded per-pane output chunk queue capacity (chunks) so one noisy pane cannot starve siblings.
pub const PANE_CHANNEL_CAP: usize = 64;

/// Maximum queued output bytes per virtual pane channel before coalesced chunks stop growing.
pub const PANE_CHANNEL_MAX_BYTES: usize = 256 * 1024;

/// Drain watermark at which a server-paused pane triggers `refresh-client -A %id:continue`.
pub const DRAIN_LOW_WATER: usize = 16;

/// Maximum buffered output bytes per pane arriving before `%layout-change` introduces that pane.
pub const MAX_PRE_LAYOUT_BYTES_PER_PANE: usize = 64 * 1024;

/// Maximum distinct unknown panes buffered before `%layout-change` introduces them.
pub const MAX_PRE_LAYOUT_PANES: usize = MAX_TMUX_PANES;

/// Maximum buffered raw bytes held while waiting for the user to answer an `Ask` confirmation banner.
pub const MAX_ASK_BUFFER_BYTES: usize = 256 * 1024;

/// Debounce window for outbound `refresh-client -C` resizes to prevent resize oscillation.
pub const RESIZE_DEBOUNCE: Duration = Duration::from_millis(150);

/// Number of scrollback lines requested during initial `capture-pane -p -e -C` hydration.
pub const CAPTURE_HISTORY_LINES: u32 = 500;

/// Maximum unescaped bytes hydrated from a single `capture-pane` response (matches
/// [`PANE_CHANNEL_MAX_BYTES`] so hydrated scrollback is never silently dropped).
pub const MAX_CAPTURE_BYTES: usize = PANE_CHANNEL_MAX_BYTES;

/// Maximum chunk size written to [`PaneChannel`] when flushing hydrated capture or buffered tails.
pub const CAPTURE_CHUNK_BYTES: usize = 16 * 1024;

/// `pause-after` flow-control threshold in seconds sent on attach (`refresh-client -f pause-after=2`).
pub const PAUSE_AFTER_SECS: u32 = 2;

/// Bound on typed/pasted bytes waiting for a free in-flight slot, across all panes of one gateway.
pub const MAX_PENDING_INPUT_BYTES: usize = 4 * 1024 * 1024;

/// How many `%error` replies to `list-windows` in a row are retried.
const MAX_LISTING_RETRIES: u8 = 3;

/// Why [`TmuxController::reset_session`] runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionReset {
    /// Control mode (re)entered.
    Attach,
    /// `%session-changed` to another session: the old one's typed input is reported as dropped,
    /// and the flow-control request stays in flight (it is per client, not per session).
    SessionSwitch,
    /// Detach, exit, abort or gateway loss: the client is reset too.
    Teardown,
}

/// In-flight command slots typed input never takes, so user commands and flow-control `continue`
/// always find room even while a large paste is draining.
const INPUT_RESERVED_SLOTS: usize = 16;

/// How NekoTerm handles `\x1bP1000p` (`tmux -CC`) control-mode entry in terminal output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TmuxCcMode {
    /// Ignore `\x1bP1000p` completely and pass all bytes straight through untouched.
    Off,
    /// Pause gateway output, buffer bounded control bytes, and ask before opening native tabs.
    #[default]
    Ask,
    /// Attach native tabs and splits immediately when `\x1bP1000p` arrives.
    Auto,
}

impl TmuxCcMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Ask => "ask",
            Self::Auto => "auto",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "off" => Self::Off,
            "auto" => Self::Auto,
            _ => Self::Ask,
        }
    }

    const fn to_u8(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::Ask => 1,
            Self::Auto => 2,
        }
    }

    const fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Off,
            2 => Self::Auto,
            _ => Self::Ask,
        }
    }
}

/// Read `ui.tmux_cc_mode` from `AppSettings` (absent defaults to `Ask`).
pub fn mode(s: &AppSettings) -> TmuxCcMode {
    s.extra
        .get(SETTING_KEY)
        .and_then(|v| v.as_str())
        .map_or(TmuxCcMode::Ask, TmuxCcMode::parse)
}

/// Write `ui.tmux_cc_mode` into `AppSettings` (`Ask` removes the key so absent stays default).
pub fn set_mode(s: &mut AppSettings, m: TmuxCcMode) {
    if m == TmuxCcMode::Ask {
        s.extra.remove(SETTING_KEY);
    } else {
        s.extra.insert(SETTING_KEY.to_string(), m.as_str().into());
    }
}

/// Adapter-level events emitted by `streams::adapter` to `Terminal` / `TerminalView` / `Root`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TmuxAdapterMsg {
    /// `\x1bP1000p` arrived under `TmuxCcMode::Ask`; waiting for user confirmation.
    Offer,
    /// Control-mode wire bytes (starting with `\x1bP1000p` on attach) ready for `TmuxController`.
    WireBytes(Bytes),
    /// A pending `Ask` offer ended before the user answered (`%exit`, ST, abort, or disconnect).
    OfferDismissed,
    /// The stream framing layer exited control mode (after `%exit`, ST, or fatal framing error).
    ControlEnded,
}

/// Commands sent from UI (`Root` / `TerminalView`) to the stream adapter's `TmuxStreamGate`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TmuxGateCmd {
    /// User accepted the `Ask` offer ("Attach native tabs").
    Attach,
    /// User declined the `Ask` offer ("Detach / Keep raw"): flush buffered bytes without writing remote commands.
    KeepRaw,
    /// Controller detached or tore down; return gate to passthrough and resume in-band if user enabled it.
    DetachComplete,
}

/// Shared atomic/channel control handle between `Session::tmux()` and `streams::adapter::Events`.
#[derive(Clone)]
pub struct TmuxAdapterControl {
    /// Fixed when the stream is built (only the stream flavour decides it). A stream that cannot carry
    /// `tmux -CC` (telnet, serial) stays Off whatever the settings say.
    capable: bool,
    mode: Arc<AtomicU8>,
    active: Arc<AtomicBool>,
    inband_user_enabled: Arc<AtomicBool>,
    cmd_tx: tokio::sync::mpsc::UnboundedSender<TmuxGateCmd>,
}

impl TmuxAdapterControl {
    pub(crate) fn new(
        capable: bool,
        initial_mode: TmuxCcMode,
        inband_user_enabled: bool,
    ) -> (Self, tokio::sync::mpsc::UnboundedReceiver<TmuxGateCmd>) {
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        (
            Self {
                capable,
                mode: Arc::new(AtomicU8::new(Self::clamp(capable, initial_mode).to_u8())),
                active: Arc::new(AtomicBool::new(false)),
                inband_user_enabled: Arc::new(AtomicBool::new(inband_user_enabled)),
                cmd_tx,
            },
            cmd_rx,
        )
    }

    fn clamp(capable: bool, m: TmuxCcMode) -> TmuxCcMode {
        if capable { m } else { TmuxCcMode::Off }
    }

    /// Update the configured `ui.tmux_cc_mode` live. Ignored (stays Off) on an incapable stream.
    /// Open question: a live SSH gateway keeps running when this changes to Off; not decided here.
    pub fn set_mode(&self, m: TmuxCcMode) {
        self.mode
            .store(Self::clamp(self.capable, m).to_u8(), Ordering::SeqCst);
    }

    /// Read the configured `ui.tmux_cc_mode`.
    pub fn mode(&self) -> TmuxCcMode {
        TmuxCcMode::from_u8(self.mode.load(Ordering::SeqCst))
    }

    /// Record whether the user has `ui.inband_transfers` enabled so exiting tmux restores it accurately.
    pub fn set_inband_user_enabled(&self, enabled: bool) {
        self.inband_user_enabled.store(enabled, Ordering::SeqCst);
    }

    /// Whether the user's `ui.inband_transfers` preference is currently enabled.
    pub fn inband_user_enabled(&self) -> bool {
        self.inband_user_enabled.load(Ordering::SeqCst)
    }

    /// True while `tmux -CC` is awaiting confirmation or attached on this stream.
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }

    pub(crate) fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::SeqCst);
    }

    /// Accept a pending `Ask` offer and start forwarding control bytes.
    pub fn attach(&self) -> bool {
        self.cmd_tx.send(TmuxGateCmd::Attach).is_ok()
    }

    /// Decline a pending `Ask` offer and pass buffered bytes through to the raw terminal.
    pub fn keep_raw(&self) -> bool {
        self.cmd_tx.send(TmuxGateCmd::KeepRaw).is_ok()
    }

    /// Notify the adapter that tmux detached / tore down so it resumes passthrough & in-band detection.
    pub fn detach_complete(&self) -> bool {
        self.cmd_tx.send(TmuxGateCmd::DetachComplete).is_ok()
    }
}

/// Outbound command or flow-control notification originating from a virtual `TmuxPaneSession` or
/// `TmuxPaneEventSource`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TmuxPaneCmd {
    /// Raw terminal input bytes to encode with `send-keys -H -t %id`.
    SendKeys { pane: TmuxPaneId, data: Vec<u8> },
    /// A server-paused virtual pane's bounded channel drained below [`DRAIN_LOW_WATER`].
    PaneDrained(TmuxPaneId),
}

/// Thread-safe command producer shared by all virtual panes belonging to one `TmuxController`.
#[derive(Clone)]
pub struct TmuxPaneCmdTx {
    tx: Sender<TmuxPaneCmd>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl TmuxPaneCmdTx {
    fn send(&self, cmd: TmuxPaneCmd) -> bool {
        let ok = self.tx.send(cmd).is_ok();
        if ok && let Some(w) = &self.wake {
            w();
        }
        ok
    }
}

/// Outcome of attempting to push output bytes into a virtual pane's bounded channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushOutcome {
    /// Chunk was pushed (or coalesced) into the channel.
    Queued,
    /// Channel hit its chunk and byte caps; output was dropped to protect sibling panes.
    FullDropped,
    /// Channel is already closed.
    Closed,
}

struct PaneChannelInner {
    events: VecDeque<SessionEvent>,
    queued_bytes: usize,
    closed: bool,
    server_paused: bool,
    continue_pending: bool,
}

/// Bounded per-pane output channel with backpressure-safe non-blocking pushes and drain-triggered
/// tmux 3.2+ `%pause` / `continue` signaling.
pub struct PaneChannel {
    pane_id: TmuxPaneId,
    cap: usize,
    max_bytes: usize,
    low_water: usize,
    inner: Mutex<PaneChannelInner>,
    cv: Condvar,
    cmd_tx: TmuxPaneCmdTx,
}

impl PaneChannel {
    fn new(pane_id: TmuxPaneId, cmd_tx: TmuxPaneCmdTx) -> Arc<Self> {
        Self::with_limits(
            pane_id,
            PANE_CHANNEL_CAP,
            PANE_CHANNEL_MAX_BYTES,
            DRAIN_LOW_WATER,
            cmd_tx,
        )
    }

    fn with_limits(
        pane_id: TmuxPaneId,
        cap: usize,
        max_bytes: usize,
        low_water: usize,
        cmd_tx: TmuxPaneCmdTx,
    ) -> Arc<Self> {
        Arc::new(Self {
            pane_id,
            cap: cap.max(1),
            max_bytes: max_bytes.max(1024),
            low_water,
            inner: Mutex::new(PaneChannelInner {
                events: VecDeque::with_capacity(cap.min(64)),
                queued_bytes: 0,
                closed: false,
                server_paused: false,
                continue_pending: false,
            }),
            cv: Condvar::new(),
            cmd_tx,
        })
    }

    /// Push output bytes without ever blocking the caller.
    pub fn try_push_output(&self, data: Bytes) -> PushOutcome {
        if data.is_empty() {
            return PushOutcome::Queued;
        }
        let mut g = lock(&self.inner);
        if g.closed {
            return PushOutcome::Closed;
        }
        let len = data.len();
        if g.events.len() < self.cap && g.queued_bytes.saturating_add(len) <= self.max_bytes {
            g.queued_bytes = g.queued_bytes.saturating_add(len);
            g.events.push_back(SessionEvent::Output(data));
            self.cv.notify_one();
            return PushOutcome::Queued;
        }
        // Coalesce into the tail Output chunk when chunk slots are full but byte budget allows.
        if g.queued_bytes.saturating_add(len) <= self.max_bytes
            && let Some(SessionEvent::Output(tail)) = g.events.back_mut()
        {
            let mut merged = Vec::with_capacity(tail.len() + len);
            merged.extend_from_slice(tail);
            merged.extend_from_slice(&data);
            *tail = Bytes::from(merged);
            g.queued_bytes = g.queued_bytes.saturating_add(len);
            self.cv.notify_one();
            return PushOutcome::Queued;
        }
        PushOutcome::FullDropped
    }

    /// Drop the output still queued (not the end of the session): a copy of the screen follows
    /// that makes it stale.
    fn discard_output(&self) {
        let mut g = lock(&self.inner);
        g.events.retain(|e| !matches!(e, SessionEvent::Output(_)));
        g.queued_bytes = 0;
    }

    /// Mark that tmux sent `%pause %id`. Returns `true` if the channel is already drained enough
    /// to send `refresh-client -A %id:continue` immediately; otherwise arms a drain callback.
    pub fn mark_server_paused(&self) -> bool {
        let mut g = lock(&self.inner);
        if g.closed {
            return false;
        }
        g.server_paused = true;
        if g.events.len() <= self.low_water {
            g.continue_pending = false;
            true
        } else {
            g.continue_pending = true;
            false
        }
    }

    /// Clear server pause state when tmux sends `%continue %id`.
    pub fn clear_server_paused(&self) {
        let mut g = lock(&self.inner);
        g.server_paused = false;
        g.continue_pending = false;
    }

    /// Close the channel and deliver `end` once, waking any waiting reader.
    pub fn close_with(&self, end: SessionEnd) {
        let mut g = lock(&self.inner);
        if g.closed {
            return;
        }
        g.closed = true;
        g.server_paused = false;
        g.continue_pending = false;
        g.events.push_back(SessionEvent::End(end));
        self.cv.notify_all();
    }

    pub fn is_closed(&self) -> bool {
        lock(&self.inner).closed
    }

    fn pop_locked(&self, g: &mut PaneChannelInner) -> (Option<SessionEvent>, bool) {
        let ev = g.events.pop_front();
        if let Some(SessionEvent::Output(ref b)) = ev {
            g.queued_bytes = g.queued_bytes.saturating_sub(b.len());
        }
        let notify_drained =
            g.server_paused && g.continue_pending && g.events.len() <= self.low_water;
        if notify_drained {
            g.continue_pending = false;
        }
        (ev, notify_drained)
    }

    fn recv(&self) -> Option<SessionEvent> {
        let (ev, notify_drained) = {
            let mut g = lock(&self.inner);
            while g.events.is_empty() && !g.closed {
                g = self
                    .cv
                    .wait(g)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            if g.events.is_empty() {
                return None;
            }
            self.pop_locked(&mut g)
        };
        if notify_drained {
            let _ = self.cmd_tx.send(TmuxPaneCmd::PaneDrained(self.pane_id));
        }
        ev
    }

    fn try_recv(&self) -> Option<SessionEvent> {
        let (ev, notify_drained) = {
            let mut g = lock(&self.inner);
            if g.events.is_empty() {
                return None;
            }
            self.pop_locked(&mut g)
        };
        if notify_drained {
            let _ = self.cmd_tx.send(TmuxPaneCmd::PaneDrained(self.pane_id));
        }
        ev
    }
}

/// Virtual `Session` backing one tmux pane inside a native NekoTerm tab/split.
///
/// Typing/pasting queues `TmuxPaneCmd::SendKeys` for hex-safe encoding via `TmuxClient::send_keys`.
/// Closing the local virtual session closes only its local event channel (never sends `kill-pane`
/// implicitly, so detaching from tmux or closing the gateway tab never kills remote tmux panes).
pub struct TmuxPaneSession {
    pane_id: TmuxPaneId,
    cmd_tx: TmuxPaneCmdTx,
    channel: Arc<PaneChannel>,
    closed: AtomicBool,
}

impl Session for TmuxPaneSession {
    fn write(&self, data: &[u8]) {
        if data.is_empty() || self.closed.load(Ordering::Acquire) || self.channel.is_closed() {
            return;
        }
        let _ = self.cmd_tx.send(TmuxPaneCmd::SendKeys {
            pane: self.pane_id,
            data: data.to_vec(),
        });
    }

    fn typed(&self, data: &[u8]) -> bool {
        if self.closed.load(Ordering::Acquire) || self.channel.is_closed() {
            return false;
        }
        if !data.is_empty() {
            return self.cmd_tx.send(TmuxPaneCmd::SendKeys {
                pane: self.pane_id,
                data: data.to_vec(),
            });
        }
        true
    }

    fn resize(&self, _cols: u16, _rows: u16) {
        // Window-level resizing is coordinated by `TmuxController::request_resize` (debounced and
        // suppressed during inbound `%layout-change`) rather than per-pane terminal resize echoes.
    }

    fn close(&self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            self.channel.close_with(SessionEnd::ClosedLocally);
        }
    }
}

/// Virtual `EventSource` feeding a `Terminal` parser thread from a tmux pane's bounded [`PaneChannel`].
pub struct TmuxPaneEventSource {
    channel: Arc<PaneChannel>,
}

impl EventSource for TmuxPaneEventSource {
    fn recv(&mut self) -> Option<SessionEvent> {
        self.channel.recv()
    }

    fn try_recv(&mut self) -> Option<SessionEvent> {
        self.channel.try_recv()
    }
}

/// Bounded FIFO byte buffer for `%output` chunks arriving for a pane before `%layout-change`
/// introduces that pane. Caps both distinct panes ([`MAX_PRE_LAYOUT_PANES`]) and bytes per pane
/// ([`MAX_PRE_LAYOUT_BYTES_PER_PANE`]).
#[derive(Debug, Default)]
pub struct PreLayoutBuffer {
    order: VecDeque<TmuxPaneId>,
    bufs: HashMap<TmuxPaneId, VecDeque<u8>>,
    max_panes: usize,
    max_bytes_per_pane: usize,
}

impl PreLayoutBuffer {
    pub fn new() -> Self {
        Self::with_limits(MAX_PRE_LAYOUT_PANES, MAX_PRE_LAYOUT_BYTES_PER_PANE)
    }

    pub fn with_limits(max_panes: usize, max_bytes_per_pane: usize) -> Self {
        Self {
            order: VecDeque::new(),
            bufs: HashMap::new(),
            max_panes: max_panes.max(1),
            max_bytes_per_pane: max_bytes_per_pane.max(1),
        }
    }

    /// Append bytes for an unknown pane, evicting the oldest pane or oldest bytes if caps are hit.
    pub fn push(&mut self, pane: TmuxPaneId, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if !self.bufs.contains_key(&pane) {
            while self.bufs.len() >= self.max_panes {
                if let Some(oldest) = self.order.pop_front() {
                    self.bufs.remove(&oldest);
                } else {
                    break;
                }
            }
            self.order.push_back(pane);
            self.bufs.insert(pane, VecDeque::new());
        }
        let Some(buf) = self.bufs.get_mut(&pane) else {
            return;
        };
        if data.len() >= self.max_bytes_per_pane {
            buf.clear();
            let start = data.len() - self.max_bytes_per_pane;
            buf.extend(&data[start..]);
        } else {
            let overflow = buf
                .len()
                .saturating_add(data.len())
                .saturating_sub(self.max_bytes_per_pane);
            if overflow > 0 {
                buf.drain(..overflow);
            }
            buf.extend(data);
        }
    }

    /// Take and remove any buffered pre-layout bytes for `pane`.
    pub fn take(&mut self, pane: TmuxPaneId) -> Option<Bytes> {
        let buf = self.bufs.remove(&pane)?;
        if let Some(pos) = self.order.iter().position(|&id| id == pane) {
            self.order.remove(pos);
        }
        if buf.is_empty() {
            None
        } else {
            let (a, b) = buf.as_slices();
            let mut out = Vec::with_capacity(a.len() + b.len());
            out.extend_from_slice(a);
            out.extend_from_slice(b);
            Some(Bytes::from(out))
        }
    }

    pub fn clear(&mut self) {
        self.order.clear();
        self.bufs.clear();
    }

    #[cfg(test)]
    pub fn pane_count(&self) -> usize {
        self.bufs.len()
    }
}

/// Convert a parsed [`TmuxLayoutNode`] AST into a normalized NekoTerm [`Layout`].
///
/// Returns `None` if no leaf pane in `node` is present in `pane_map`.
pub fn tmux_layout_to_panes_layout(
    node: &TmuxLayoutNode,
    pane_map: &HashMap<TmuxPaneId, PaneId>,
) -> Option<Layout> {
    let mut layout = convert_node(node, pane_map)?;
    layout.normalize();
    Some(layout)
}

fn convert_node(node: &TmuxLayoutNode, pane_map: &HashMap<TmuxPaneId, PaneId>) -> Option<Layout> {
    match node {
        TmuxLayoutNode::Pane { id, .. } => pane_map.get(id).copied().map(Layout::Leaf),
        TmuxLayoutNode::Split { axis, children, .. } => {
            let ratios = node.split_ratios().unwrap_or_default();
            let mut out = Vec::with_capacity(children.len());
            for (idx, child) in children.iter().enumerate() {
                if let Some(sub) = convert_node(child, pane_map) {
                    let r = ratios.get(idx).copied().unwrap_or(1.0);
                    out.push((sub, if r.is_finite() && r > 0.0 { r } else { 0.01 }));
                }
            }
            if out.is_empty() {
                return None;
            }
            if out.len() == 1 {
                return Some(out.remove(0).0);
            }
            let panes_axis = match axis {
                TmuxSplitAxis::Horizontal => Axis::Horizontal,
                TmuxSplitAxis::Vertical => Axis::Vertical,
            };
            Some(Layout::Split {
                axis: panes_axis,
                children: out,
            })
        }
    }
}

/// One parsed line from `list-windows -F "#{window_id} #{window_active} #{window_index} #{window_layout} #{window_name}"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedWindow {
    pub window: TmuxWindowId,
    pub active: bool,
    pub layout: TmuxLayout,
    /// The window's place in its session (`window_index`).
    pub index: u32,
    pub name: String,
}

/// Parse one output line from `codec::encode_list_windows()`.
pub fn parse_list_windows_line(line: &str) -> Option<ListedWindow> {
    let mut parts = line.splitn(5, ' ');
    let win_tok = parts.next()?;
    let active_tok = parts.next()?;
    let index: u32 = parts.next()?.parse().ok()?;
    let layout_tok = parts.next()?;
    let raw_name = parts.next().unwrap_or("");

    let window = TmuxWindowId::parse(win_tok)?;
    let active = active_tok == "1";
    let layout = parse_layout(layout_tok).ok()?;
    // Kept whole, like the name of `%window-renamed`: the tab's cut is `shown_window_name`.
    let name = prompt_text(raw_name);
    Some(ListedWindow {
        window,
        active,
        layout,
        index,
        name,
    })
}

/// Unescape octal `capture-pane -p -e -C` response lines into terminal output bytes, trimming
/// trailing empty lines and keeping the most recent (trailing) lines within `max_bytes`.
pub fn unescape_capture_lines(lines: &[String], max_bytes: usize) -> Vec<u8> {
    if max_bytes == 0 {
        return Vec::new();
    }
    let last_non_empty = lines.iter().rposition(|l| !l.is_empty());
    let Some(end_idx) = last_non_empty else {
        return Vec::new();
    };
    // Walk backwards from the live bottom line so oversized scrollback trims the oldest history
    // rather than dropping the active screen.
    let mut kept_rev: Vec<Vec<u8>> = Vec::new();
    let mut total_bytes = 0usize;
    for line in lines[..=end_idx].iter().rev() {
        let sep = if kept_rev.is_empty() { 0 } else { 2 };
        let decoded = unescape_octal(line.as_bytes());
        let need = decoded.len().saturating_add(sep);
        if total_bytes.saturating_add(need) <= max_bytes {
            total_bytes = total_bytes.saturating_add(need);
            kept_rev.push(decoded);
        } else {
            if kept_rev.is_empty() {
                let start = decoded.len().saturating_sub(max_bytes);
                kept_rev.push(decoded[start..].to_vec());
                total_bytes = kept_rev[0].len();
            }
            break;
        }
    }
    let mut out = Vec::with_capacity(total_bytes);
    for (idx, line_bytes) in kept_rev.into_iter().rev().enumerate() {
        if idx > 0 {
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(&line_bytes);
    }
    out
}

fn push_chunked(ch: &PaneChannel, bytes: &[u8]) {
    for chunk in bytes.chunks(CAPTURE_CHUNK_BYTES) {
        if ch.try_push_output(Bytes::copy_from_slice(chunk)) == PushOutcome::Closed {
            break;
        }
    }
}

/// A tmux name as the controller keeps it and a rename prompt starts with it: whole (never cut to
/// the tab title's length), minus control and bidi/invisible format characters.
fn prompt_text(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control() && !crate::ui::display::is_hidden_format_char(*c))
        .collect()
}

/// A tmux window's name as a tab shows it. The controller keeps the name tmux gave (the one
/// owner of it); this is its only cut.
fn shown_window_name(window: TmuxWindowId, raw: &str) -> String {
    tab_title_text(raw, &window.to_string())
}

/// Keep the last `cap` bytes; true when bytes were dropped to do so.
fn push_bounded_tail(buf: &mut VecDeque<u8>, data: &[u8], cap: usize) -> bool {
    if data.is_empty() || cap == 0 {
        return !data.is_empty();
    }
    if data.len() >= cap {
        let dropped = !buf.is_empty() || data.len() > cap;
        buf.clear();
        buf.extend(&data[data.len() - cap..]);
        dropped
    } else {
        let overflow = buf.len().saturating_add(data.len()).saturating_sub(cap);
        if overflow > 0 {
            buf.drain(..overflow);
        }
        buf.extend(data);
        overflow > 0
    }
}

fn deque_to_vec(buf: VecDeque<u8>) -> Vec<u8> {
    let (a, b) = buf.as_slices();
    let mut out = Vec::with_capacity(a.len() + b.len());
    out.extend_from_slice(a);
    out.extend_from_slice(b);
    out
}

/// Newly created virtual tmux pane ready for `Root` to wrap in a `TerminalView`.
pub struct NewTmuxPane {
    pub pane_id: PaneId,
    pub connected: Connected,
}

/// Snapshot of a window torn down when tmux detaches, exits, aborts, or disconnects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmuxTeardownWindow {
    pub window: TmuxWindowId,
    pub tab_id: u64,
    pub pane_ids: Vec<PaneId>,
}

/// Summary of one tmux window for the gateway tab's status view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayWindowInfo {
    pub window: TmuxWindowId,
    pub tab_id: u64,
    pub name: String,
    /// tmux's `window_index`, once a `list-windows` reply has said it.
    pub index: Option<u32>,
    pub pane_count: usize,
    pub active: bool,
}

/// Health and window snapshot for the gateway tab UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewaySummary {
    pub session_name: Option<String>,
    pub windows: Vec<GatewayWindowInfo>,
    pub total_panes: usize,
    pub paused_panes: usize,
}

/// Inherited security & privacy policy copied from a gateway pane to every virtual tmux pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmuxInheritedSecurity {
    pub private: bool,
    pub env_label: Option<String>,
    pub is_production: bool,
    pub observe: bool,
}

impl TmuxInheritedSecurity {
    /// Derive the security policy a virtual tmux pane must inherit from its gateway pane.
    pub fn from_gateway(
        gateway_private: bool,
        gateway_env: &crate::prod_shield::PaneEnv,
        gateway_observe: bool,
    ) -> Self {
        Self {
            private: gateway_private,
            env_label: gateway_env.label_id.clone(),
            is_production: gateway_env.is_production,
            observe: gateway_observe,
        }
    }
}

/// High-level workspace actions emitted by [`TmuxController`] for `Root` to apply.
pub enum TmuxUiAction {
    /// Control mode entered (`\x1bP1000p`).
    Entered,
    /// Session metadata updated (`%session-changed`). When switching to a different tmux session,
    /// `torn_down` carries the old session's windows/panes for `Root` to close before the new
    /// session's `list-windows` reply arrives.
    SessionChanged { torn_down: Vec<TmuxTeardownWindow> },
    /// A tmux window was added or its layout changed; `Root` creates or updates its native tab.
    /// Panes that left the window are the tab's leaves not in `layout`; the controller has
    /// already dropped their mirror (it is the only owner of it).
    WindowSynced {
        window: TmuxWindowId,
        tab_id: u64,
        name: String,
        layout: Layout,
        active: bool,
        added_panes: Vec<NewTmuxPane>,
    },
    /// A tmux window was renamed (`%window-renamed`).
    WindowRenamed { tab_id: u64, name: String },
    /// A tmux window was closed (`%window-close`).
    WindowClosed { tab_id: u64, pane_ids: Vec<PaneId> },
    /// Active tmux window changed (`%session-window-changed`).
    ActiveWindowChanged,
    /// The attached session was renamed (`%session-renamed`): what shows its name must repaint.
    SessionRenamed,
    /// Control mode exited cleanly (`%exit` or ST `\x1b\\`).
    Exited {
        reason: Option<String>,
        torn_down: Vec<TmuxTeardownWindow>,
    },
    /// Control mode aborted due to a fatal framing/DoS protocol error.
    Aborted {
        error: String,
        torn_down: Vec<TmuxTeardownWindow>,
    },
    /// Serialized tmux control-mode commands to write to the gateway session.
    Outbound(Vec<u8>),
    /// Typed or pasted bytes for `pane` were discarded because the pending-input queue was full.
    InputDropped { pane: TmuxPaneId, bytes: usize },
    /// A user-started tmux command failed (tmux `%error` reply, or it could not be queued).
    CommandFailed { what: &'static str, message: String },
    /// The session ended before tmux was asked to close panes the user closed here: `windows`
    /// tmux windows were not closed on the server (they show again on the next attach).
    UnsentCloses { windows: usize, switched: bool },
    /// Output for tmux pane `pane` did not fit its channel and was dropped: the pane is being
    /// drawn again from `capture-pane`.
    /// `window` is the name of the tmux window the pane is in, when it has one, cut as a tab cuts
    /// it: the user knows their windows by name, not tmux's pane numbers.
    OutputOverflow {
        pane: TmuxPaneId,
        window: Option<String>,
        redrawn: bool,
    },
}

/// What the controller knows about a local pane of its gateway (it is the only owner of this).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalTmuxPane {
    /// Mirrors tmux pane `pane` of tmux window `window`.
    Live {
        window: TmuxWindowId,
        pane: TmuxPaneId,
    },
    /// Its tmux pane moved to another window (which has its own local pane for it); this one
    /// leaves when its old window next syncs. It still belongs to tmux: no local split or move.
    Orphaned,
}

/// A tmux pane whose local pane the user closed here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UserKill {
    /// `kill-pane` could not be queued yet (in-flight queue full); sent when a slot frees.
    Owed,
    /// `kill-pane` is in flight.
    Sent,
    /// tmux ran the kill. Kept (tmux never reuses a pane id) until no report of its window lists
    /// it, so a report tmux made before the kill cannot bring it back.
    Done,
}

/// The controller's `list-windows` request: at most one is in flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Listing {
    #[default]
    Idle,
    /// In flight; `again` when something asked for a listing after it was sent.
    InFlight { again: bool },
    /// Asked for but could not be queued; sent when a slot frees.
    Owed,
}

/// A pane's cursor (0-based, within its visible screen) and height, as tmux reports them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaneCursor {
    pub x: u16,
    pub y: u16,
    pub height: u16,
}

impl PaneCursor {
    /// Parse the one-line answer to the cursor query (`TmuxClient::pane_cursor`).
    pub fn parse(lines: &[String]) -> Option<Self> {
        let mut it = lines.first()?.split_ascii_whitespace();
        let x = it.next()?.parse().ok()?;
        let y = it.next()?.parse().ok()?;
        let height = it.next()?.parse().ok()?;
        if it.next().is_some() || y >= height {
            return None;
        }
        Some(Self { x, y, height })
    }
}

/// The bytes that put the cursor where tmux has it, written after the hydrated copy of
/// `capture-pane`'s `lines` (see [`unescape_capture_lines`]). Without them the cursor stays where
/// the captured text ends: `capture-pane` drops trailing blanks, so after a `$ ` prompt it sat one
/// column left of tmux's and typed text showed as `$echo`.
pub fn capture_cursor_fix(lines: &[String], cursor: PaneCursor) -> Vec<u8> {
    let col = u32::from(cursor.x) + 1;
    let y = usize::from(cursor.y);
    let Some(end) = lines.iter().rposition(|l| !l.is_empty()) else {
        // Nothing was written: the copy starts on a blank screen, as tmux's does.
        return format!("\x1b[{};{col}H", y + 1).into_bytes();
    };
    // The capture ends with the visible screen; the copy's last line is the last non-blank one.
    let row = lines.len().saturating_sub(usize::from(cursor.height)) + y;
    let mut out = Vec::new();
    if row > end {
        // A newline, not a cursor-down, so a copy that is already at its bottom row scrolls.
        for _ in end..row {
            out.extend_from_slice(b"\r\n");
        }
    } else if row < end {
        out.extend_from_slice(format!("\x1b[{}A", end - row).as_bytes());
    }
    out.extend_from_slice(format!("\x1b[{col}G").as_bytes());
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InflightKind {
    FlowControl,
    ListWindows,
    /// `kill-pane` for a pane the user closed here; `%error` shows it again with a notice.
    UserKill(TmuxPaneId),
    /// `capture-pane` for a pane being shown here; `cursor` is filled by the answer to the
    /// [`InflightKind::PaneCursor`] query sent just before it.
    CapturePane {
        pane: TmuxPaneId,
        cursor: Option<PaneCursor>,
        /// Redraws a pane that already shows output (its output overflowed the channel): the
        /// screen is reset before the copy is written.
        repair: bool,
    },
    /// The cursor query sent ahead of the `capture-pane` with id `capture`.
    PaneCursor {
        capture: CommandId,
    },
    /// `refresh-client -A %id:continue` sent for a paused pane; `%error` means the pane no longer
    /// exists in tmux, so drop its pause tracking.
    ContinuePane(TmuxPaneId),
    /// A query whose answer is no longer wanted (its capture could not be sent).
    Unused,
    /// A command the user started (split, kill, new/select window, resize); a `%error` reply is
    /// reported as [`TmuxUiAction::CommandFailed`].
    User {
        what: &'static str,
    },
    /// A `send-keys` chunk of typed/pasted input for this pane; an `%error` reply drops the pane's
    /// queued input and is reported once.
    Input(TmuxPaneId),
    /// The `refresh-client -B` window-order subscription. tmux older than 3.2 answers `%error`:
    /// harmless, the order then follows the window events only.
    SubscribeOrder,
    /// The automatic `refresh-client -C :CxR` after a viewport change. Needs tmux 3.2+, so a
    /// failure is reported once per gateway rather than per resize.
    Resize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingResize {
    cols: u16,
    rows: u16,
    due_at: Instant,
}

/// Coordinates `TmuxClient`, virtual pane channels, window/tab & pane mappings, pre-layout output
/// buffering, flow control (`%pause`/`continue`), initial hydration, resize debouncing, and clean
/// teardown for one tmux gateway session.
pub struct TmuxController {
    client: TmuxClient,
    cmd_tx: TmuxPaneCmdTx,
    cmd_rx: Receiver<TmuxPaneCmd>,
    current_session: Option<TmuxSessionId>,
    window_to_tab: HashMap<TmuxWindowId, u64>,
    tab_to_window: HashMap<u64, TmuxWindowId>,
    window_names: HashMap<TmuxWindowId, String>,
    /// Each window's tmux index, as the last `list-windows` reply gave it.
    window_indexes: HashMap<TmuxWindowId, u32>,
    /// The window the last `list-windows` reply marked active (used until tmux says otherwise).
    listed_active: Option<TmuxWindowId>,
    /// Windows tmux closed in this session (`%window-close`). tmux never reuses a window id on a
    /// server, so a listing answered before the close reached us never makes a tab for one again.
    closed_windows: HashSet<TmuxWindowId>,
    window_panes: HashMap<TmuxWindowId, Vec<TmuxPaneId>>,
    /// Local `PaneId`s whose tmux pane moved to another window before the old window's own
    /// `%layout-change` / `%window-close` arrived; drained on the old window's next update/close.
    orphaned_panes: HashMap<TmuxWindowId, Vec<PaneId>>,
    pane_to_local: HashMap<TmuxPaneId, PaneId>,
    local_to_pane: HashMap<PaneId, (TmuxWindowId, TmuxPaneId)>,
    /// Windows whose tab the user closed here. Reports from tmux for them never make a tab; the
    /// entry goes when tmux closes the window, or when it turns out to have panes the user did not
    /// close (a kill failed, or another client added one), and then the window shows again.
    user_closed_windows: HashSet<TmuxWindowId>,
    /// tmux panes the user closed here, until tmux confirms (reply or report) or refuses the kill.
    /// Their output is dropped and no report brings them back meanwhile.
    user_killed: HashMap<TmuxPaneId, UserKill>,
    /// Panes whose local pane `Root` could not place (see [`Self::forget_tab`]): their output is
    /// dropped and their next local pane starts from `capture-pane`, not a partial byte tail.
    rehydrate: HashSet<TmuxPaneId>,
    listing: Listing,
    /// `list-windows` replies that were `%error` since the last good one; bounded retries.
    listing_errors: u8,
    /// The failed listings of the current run were reported (cleared by a good listing).
    listing_failure_reported: bool,
    /// Panes whose lost output was reported and that no redraw has completed cleanly for since:
    /// they are not reported again meanwhile.
    overflow_reported: HashSet<TmuxPaneId>,
    /// Panes whose held output (while a capture was out) passed the hold limit.
    tail_dropped: HashSet<TmuxPaneId>,
    /// The last layout applied for each window, from a `%layout-change` or a listing, and whether
    /// it was tmux's active window then. Used to show a window again after a refused kill (the
    /// core client keeps layouts only from `%layout-change`).
    window_layouts: HashMap<TmuxWindowId, (TmuxLayout, bool)>,
    /// Windows `Root` could not place that already had one listing asked for them; cleared when
    /// `Root` places the window, so a layout that keeps failing cannot loop listings.
    relisted_unplaced: HashSet<TmuxWindowId>,
    channels: HashMap<TmuxPaneId, Arc<PaneChannel>>,
    pre_layout: PreLayoutBuffer,
    inflight: HashMap<CommandId, InflightKind>,
    hydrated_panes: HashSet<TmuxPaneId>,
    /// Live `%output` buffered while `InflightKind::CapturePane(pane)` is in flight so it flushes
    /// strictly after captured scrollback (never out of order).
    hydrating_tails: HashMap<TmuxPaneId, VecDeque<u8>>,
    /// Pre-layout bytes held as fallback only if `CapturePane(pane)` fails (`%error`).
    hydrating_pre_fallback: HashMap<TmuxPaneId, Bytes>,
    paused_panes: BTreeSet<TmuxPaneId>,
    continue_sent: HashSet<TmuxPaneId>,
    /// Paused panes whose `refresh-client -A %id:continue` hit `TooManyInflightCommands` and must
    /// be retried as soon as any `CommandResponse` frees an in-flight slot.
    retry_continue: BTreeSet<TmuxPaneId>,
    /// Typed/pasted bytes not yet turned into `send-keys` commands, in the order they were typed
    /// (adjacent writes to the same pane are merged). Drained as in-flight slots free up.
    input_queue: VecDeque<(TmuxPaneId, Vec<u8>)>,
    /// Sum of the byte lengths in `input_queue`; bounded by [`MAX_PENDING_INPUT_BYTES`].
    input_queued_bytes: usize,
    /// Typed bytes that were still queued when the session ended (said by the end toast, taken
    /// by [`Self::take_lost_input`]).
    lost_input: usize,
    /// Notices (dropped input, user commands that could not be queued) for `Root` to show; taken
    /// by `feed_wire_bytes` (as actions) or [`Self::take_notices`].
    notices: Vec<TmuxUiAction>,
    /// Set once a resize `%error` has been reported (reset on attach).
    resize_failure_reported: bool,
    applying_inbound_layout: bool,
    last_sent_size: HashMap<TmuxWindowId, (u16, u16)>,
    pending_resizes: HashMap<TmuxWindowId, PendingResize>,
    /// Optional custom channel cap override for unit testing backpressure deterministically.
    channel_cap_override: Option<(usize, usize, usize)>,
}

impl TmuxController {
    /// Create a new controller with an optional wake callback fired whenever a virtual pane queues
    /// keystrokes or drains below the flow-control watermark.
    pub fn new(wake: Option<Arc<dyn Fn() + Send + Sync>>) -> Self {
        let (tx, cmd_rx) = channel();
        Self {
            client: TmuxClient::new(),
            cmd_tx: TmuxPaneCmdTx { tx, wake },
            cmd_rx,
            current_session: None,
            window_to_tab: HashMap::new(),
            tab_to_window: HashMap::new(),
            window_names: HashMap::new(),
            window_indexes: HashMap::new(),
            listed_active: None,
            closed_windows: HashSet::new(),
            window_panes: HashMap::new(),
            orphaned_panes: HashMap::new(),
            pane_to_local: HashMap::new(),
            local_to_pane: HashMap::new(),
            user_closed_windows: HashSet::new(),
            user_killed: HashMap::new(),
            rehydrate: HashSet::new(),
            listing: Listing::Idle,
            listing_errors: 0,
            listing_failure_reported: false,
            overflow_reported: HashSet::new(),
            tail_dropped: HashSet::new(),
            window_layouts: HashMap::new(),
            relisted_unplaced: HashSet::new(),
            channels: HashMap::new(),
            pre_layout: PreLayoutBuffer::new(),
            inflight: HashMap::new(),
            hydrated_panes: HashSet::new(),
            hydrating_tails: HashMap::new(),
            hydrating_pre_fallback: HashMap::new(),
            paused_panes: BTreeSet::new(),
            continue_sent: HashSet::new(),
            retry_continue: BTreeSet::new(),
            input_queue: VecDeque::new(),
            input_queued_bytes: 0,
            lost_input: 0,
            notices: Vec::new(),
            resize_failure_reported: false,
            applying_inbound_layout: false,
            last_sent_size: HashMap::new(),
            pending_resizes: HashMap::new(),
            channel_cap_override: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn set_channel_limits_for_test(&mut self, cap: usize, max_bytes: usize, low: usize) {
        self.channel_cap_override = Some((cap, max_bytes, low));
    }

    pub fn is_active(&self) -> bool {
        self.client.is_active()
    }

    #[cfg(test)]
    pub fn all_virtual_tab_ids(&self) -> Vec<u64> {
        self.tab_ids().collect()
    }

    /// The native tabs this gateway shows its tmux windows in (any order).
    pub fn tab_ids(&self) -> impl Iterator<Item = u64> + '_ {
        self.window_to_tab.values().copied()
    }

    /// How many tmux windows this gateway shows as tabs.
    pub fn tab_count(&self) -> usize {
        self.window_to_tab.len()
    }

    /// The tmux window mirrored by native tab `tab_id`, if this gateway owns that tab. The
    /// controller is the only owner of the tab/window mirror; `Root` reads it through here.
    pub fn window_for_tab(&self, tab_id: u64) -> Option<TmuxWindowId> {
        self.tab_to_window.get(&tab_id).copied()
    }

    #[cfg(test)]
    fn tmux_pane_for(&self, pane_id: PaneId) -> Option<(TmuxWindowId, TmuxPaneId)> {
        match self.local_pane(pane_id) {
            Some(LocalTmuxPane::Live { window, pane }) => Some((window, pane)),
            _ => None,
        }
    }

    #[cfg(test)]
    fn owns_local_pane(&self, pane_id: PaneId) -> bool {
        self.local_pane(pane_id).is_some()
    }

    /// What local pane `pane_id` is to this gateway, if it is one of its panes.
    pub fn local_pane(&self, pane_id: PaneId) -> Option<LocalTmuxPane> {
        if let Some(&(window, pane)) = self.local_to_pane.get(&pane_id) {
            return Some(LocalTmuxPane::Live { window, pane });
        }
        self.orphaned_panes
            .values()
            .any(|l| l.contains(&pane_id))
            .then_some(LocalTmuxPane::Orphaned)
    }

    /// The user closed native tab `tab_id` here. Its window becomes user-closed: every pane of it
    /// gets `kill-pane` (now, or as soon as a slot frees), no report brings the tab back, and if
    /// tmux refuses a kill the window shows again. Returns outbound bytes to write.
    pub fn close_tab_by_user(&mut self, tab_id: u64) -> Vec<u8> {
        if let Some(window) = self.tab_to_window.remove(&tab_id) {
            self.window_to_tab.remove(&window);
            self.pending_resizes.remove(&window);
            self.orphaned_panes.remove(&window);
            self.user_closed_windows.insert(window);
            // `window_panes` keeps the window's tmux panes: later reports are matched against it.
            for tp in self.window_panes.get(&window).cloned().unwrap_or_default() {
                self.kill_by_user(tp);
            }
        }
        self.flush_owed_kills();
        self.take_outbound_now()
    }

    /// The user closed local pane `pane_id` here (its tab may stay). A live pane gets `kill-pane`
    /// (now, or as soon as a slot frees) and no report brings it back; if tmux refuses, it shows
    /// again. An orphaned pane only leaves: its tmux pane lives on in another window's tab.
    pub fn close_pane_by_user(&mut self, pane_id: PaneId) -> Vec<u8> {
        self.drop_orphan(pane_id);
        if let Some(&(_, tp)) = self.local_to_pane.get(&pane_id) {
            self.kill_by_user(tp);
        }
        self.flush_owed_kills();
        self.take_outbound_now()
    }

    /// `Root` could not place window `tab_id`'s tab (its workspace refused the layout). Forget
    /// the window's local mirror: the next report for it builds a fresh tab whose panes start from
    /// `capture-pane`. Returns outbound bytes to write.
    pub fn forget_tab(&mut self, tab_id: u64) -> Vec<u8> {
        if let Some(window) = self.tab_to_window.remove(&tab_id) {
            self.window_to_tab.remove(&window);
            self.last_sent_size.remove(&window);
            self.pending_resizes.remove(&window);
            self.orphaned_panes.remove(&window);
            // The window's name and tmux panes stay: tmux still has the window, and a later
            // `%window-close` cleans them up through `window_panes`.
            for tp in self.window_panes.get(&window).cloned().unwrap_or_default() {
                self.forget_pane_mirror(tp);
            }
            // Ask tmux for it once, so it is rebuilt soon; once per failure until it is placed.
            if self.relisted_unplaced.insert(window) {
                self.request_listing();
            }
        }
        self.take_outbound_now()
    }

    /// `Root` placed window `window`'s tab (made or synced it): a later failure may list again.
    pub fn window_placed(&mut self, window: TmuxWindowId) {
        self.relisted_unplaced.remove(&window);
    }

    fn drop_orphan(&mut self, pane_id: PaneId) {
        for list in self.orphaned_panes.values_mut() {
            list.retain(|&p| p != pane_id);
        }
        self.orphaned_panes.retain(|_, l| !l.is_empty());
    }

    /// Drop the local side of tmux pane `tp` (local id, channel, hydration, queued input, bytes
    /// held for it). The server-side flow-control state stays; a paused pane is resumed.
    fn drop_local_side(&mut self, tp: TmuxPaneId) {
        if let Some(local) = self.pane_to_local.remove(&tp) {
            self.local_to_pane.remove(&local);
        }
        if let Some(ch) = self.channels.remove(&tp) {
            ch.close_with(SessionEnd::ClosedLocally);
        }
        self.hydrated_panes.remove(&tp);
        self.hydrating_tails.remove(&tp);
        self.tail_dropped.remove(&tp);
        self.overflow_reported.remove(&tp);
        self.hydrating_pre_fallback.remove(&tp);
        let _ = self.pre_layout.take(tp);
        self.drop_pane_input(tp);
        self.try_send_continue(tp);
    }

    /// Unplaced pane: drop its local side; it comes back from `capture-pane`.
    fn forget_pane_mirror(&mut self, tp: TmuxPaneId) {
        self.drop_local_side(tp);
        self.rehydrate.insert(tp);
    }

    /// User-closed pane: drop its local side and owe tmux a `kill-pane` for it.
    fn kill_by_user(&mut self, tp: TmuxPaneId) {
        self.drop_local_side(tp);
        self.rehydrate.remove(&tp);
        self.user_killed.entry(tp).or_insert(UserKill::Owed);
    }

    /// Send every owed `kill-pane` that fits in the in-flight queue.
    fn flush_owed_kills(&mut self) {
        if !self.client.is_active() {
            return;
        }
        let mut owed: Vec<TmuxPaneId> = self
            .user_killed
            .iter()
            .filter(|(_, k)| **k == UserKill::Owed)
            .map(|(&tp, _)| tp)
            .collect();
        owed.sort();
        for tp in owed {
            match self.client.kill_pane(tp) {
                Ok(id) => {
                    self.inflight.insert(id, InflightKind::UserKill(tp));
                    self.user_killed.insert(tp, UserKill::Sent);
                }
                Err(_) => return,
            }
        }
    }

    /// Ask tmux for its windows: at most one listing in flight; a request while one is in flight
    /// sends one more after it, and one that cannot be queued is sent when a slot frees.
    fn request_listing(&mut self) {
        if let Listing::InFlight { .. } = self.listing {
            self.listing = Listing::InFlight { again: true };
            return;
        }
        self.listing = match self.client.list_windows() {
            Ok(id) => {
                self.inflight.insert(id, InflightKind::ListWindows);
                Listing::InFlight { again: false }
            }
            Err(_) => Listing::Owed,
        };
    }

    /// Whether a window-order report (`@id.index @id.index `) differs from what this controller
    /// last had listed: a window with another index, a window it has no index for, or a listed
    /// window the report leaves out (a link, move or swap across sessions need not send a window
    /// event). Closed windows do not count. Before the first listing has answered (no indexes
    /// yet) the report is left to that listing. A report that does not parse, names no window,
    /// or names more windows than tmux is tracked for, is ignored.
    fn window_order_changed(&self, value: &str) -> bool {
        if self.window_indexes.is_empty() {
            return false;
        }
        let mut seen = 0usize;
        let mut named: Vec<TmuxWindowId> = Vec::new();
        let mut changed = false;
        for token in value.split_ascii_whitespace() {
            seen += 1;
            if seen > MAX_TMUX_WINDOWS {
                return false;
            }
            let Some((window, index)) = token.split_once('.') else {
                return false;
            };
            let (Some(window), Ok(index)) = (TmuxWindowId::parse(window), index.parse::<u32>())
            else {
                return false;
            };
            named.push(window);
            if self.closed_windows.contains(&window) {
                continue;
            }
            match self.window_indexes.get(&window) {
                Some(known) if *known == index => {}
                _ => changed = true,
            }
        }
        if named.is_empty() {
            return false;
        }
        changed
            || self
                .window_indexes
                .keys()
                .any(|w| !self.closed_windows.contains(w) && !named.contains(w))
    }

    /// The window `tp` is in (as tmux last reported it), if any.
    fn window_of(&self, tp: TmuxPaneId) -> Option<TmuxWindowId> {
        self.window_panes
            .iter()
            .find(|(_, l)| l.contains(&tp))
            .map(|(&w, _)| w)
    }

    /// Drop all closing and naming state of `window` after tmux closed it while it had no tab.
    fn drop_untabbed_window(&mut self, window: TmuxWindowId) {
        self.user_closed_windows.remove(&window);
        self.window_layouts.remove(&window);
        self.relisted_unplaced.remove(&window);
        self.window_names.remove(&window);
        self.window_indexes.remove(&window);
        if self.listed_active == Some(window) {
            self.listed_active = None;
        }
        self.last_sent_size.remove(&window);
        self.pending_resizes.remove(&window);
        self.orphaned_panes.remove(&window);
        for tp in self.window_panes.remove(&window).unwrap_or_default() {
            self.user_killed.remove(&tp);
            self.rehydrate.remove(&tp);
            let _ = self.pre_layout.take(tp);
            self.paused_panes.remove(&tp);
            self.continue_sent.remove(&tp);
            self.retry_continue.remove(&tp);
        }
    }

    fn take_outbound_now(&mut self) -> Vec<u8> {
        if self.client.has_outbound() {
            self.client.take_outbound()
        } else {
            Vec::new()
        }
    }

    /// Suppress outbound resize requests while `Root` applies an inbound `%layout-change`.
    pub fn set_applying_inbound_layout(&mut self, applying: bool) {
        self.applying_inbound_layout = applying;
    }

    /// The window tmux has current.
    pub fn active_window(&self) -> Option<TmuxWindowId> {
        self.client.state().active_window.or(self.listed_active)
    }

    /// How many commands wait for tmux's reply (the Root tests, which do not build on Windows, answer
    /// them the way tmux does).
    #[cfg(all(test, not(windows)))]
    pub fn pending_commands_for_test(&self) -> usize {
        self.client.pending_command_count()
    }

    /// The id of the attached session, once tmux has said it.
    pub fn session_id(&self) -> Option<TmuxSessionId> {
        self.client.state().session.as_ref().map(|(id, _)| *id)
    }

    /// The attached session's name (as shown), once tmux has said it.
    pub fn session_name(&self) -> Option<String> {
        self.client
            .state()
            .session
            .as_ref()
            .map(|(_, name)| tab_title_text(name, "tmux"))
    }

    /// The attached session's name as tmux has it (for a rename prompt).
    pub fn session_raw_name(&self) -> Option<String> {
        self.client
            .state()
            .session
            .as_ref()
            .map(|(_, name)| prompt_text(name))
    }

    /// Snapshot of gateway health and active windows for rendering the gateway status view.
    pub fn gateway_summary(&self) -> GatewaySummary {
        let active_win = self.active_window();
        let session_name = self.session_name();
        let mut windows: Vec<GatewayWindowInfo> = self
            .window_to_tab
            .iter()
            .map(|(&window, &tab_id)| {
                let name = shown_window_name(
                    window,
                    self.window_names.get(&window).map_or("", String::as_str),
                );
                let pane_count = self.window_panes.get(&window).map_or(0, Vec::len);
                GatewayWindowInfo {
                    window,
                    tab_id,
                    name,
                    index: self.window_indexes.get(&window).copied(),
                    pane_count,
                    active: active_win == Some(window),
                }
            })
            .collect();
        windows.sort_by_key(|w| (w.index.unwrap_or(u32::MAX), w.window));
        GatewaySummary {
            session_name,
            windows,
            total_panes: self.pane_to_local.len(),
            paused_panes: self.paused_panes.len(),
        }
    }

    /// Whether `window` is one of this session's windows as far as this controller knows: it has
    /// a tab, a name or an index from a listing, panes, or a tab the user closed.
    fn knows_window(&self, window: TmuxWindowId) -> bool {
        self.window_to_tab.contains_key(&window)
            || self.window_names.contains_key(&window)
            || self.window_indexes.contains_key(&window)
            || self.window_panes.contains_key(&window)
            || self.user_closed_windows.contains(&window)
    }

    /// Feed raw wire bytes from the gateway stream into `TmuxClient` and produce workspace actions.
    pub fn feed_wire_bytes(&mut self, data: &[u8]) -> Vec<TmuxUiAction> {
        let mut actions = Vec::new();
        let out = self.client.feed(data);

        for ev in out.events {
            // The protocol client turns `%unlinked-window-close` into a close only for windows it
            // has a layout for; a background window known only from a `list-windows` reply has a
            // tab here but no entry there. tmux reports closing such a window (`kill-window`, its
            // shell exiting) as unlinked too, so a window this controller knows is closed.
            let ev = match ev {
                TmuxEvent::UnlinkedWindowClose(window) if self.knows_window(window) => {
                    TmuxEvent::WindowClose(window)
                }
                other => other,
            };
            match ev {
                TmuxEvent::Entered => {
                    // Normally empty here (an exit tore everything down); if not, `Root` closes
                    // what was left.
                    let torn_down = self.reset_session(SessionReset::Attach, SessionEnd::Exited(0));
                    if !torn_down.is_empty() {
                        actions.push(TmuxUiAction::SessionChanged { torn_down });
                    }
                    // Enable tmux 3.2+ flow control (`pause-after=2`) and query initial windows.
                    if let Ok(id) = self
                        .client
                        .refresh_client_flags(Some(PAUSE_AFTER_SECS), false)
                    {
                        self.inflight.insert(id, InflightKind::FlowControl);
                    }
                    self.request_listing();
                    // tmux sends no notice for `swap-window`: have it report the window order.
                    // After the listing, so the attach replies keep their order.
                    if let Ok(id) = self.client.subscribe_window_order() {
                        self.inflight.insert(id, InflightKind::SubscribeOrder);
                    }
                    actions.push(TmuxUiAction::Entered);
                }
                TmuxEvent::SessionChanged { session, .. } => {
                    let torn_down = if self.current_session.is_some()
                        && self.current_session != Some(session)
                    {
                        let torn =
                            self.reset_session(SessionReset::SessionSwitch, SessionEnd::Exited(0));
                        self.request_listing();
                        torn
                    } else {
                        Vec::new()
                    };
                    self.current_session = Some(session);
                    actions.push(TmuxUiAction::SessionChanged { torn_down });
                }
                TmuxEvent::Output { pane, data } | TmuxEvent::ExtendedOutput { pane, data, .. } => {
                    if self.user_killed.contains_key(&pane) || self.rehydrate.contains(&pane) {
                        // Closed here, or coming back from `capture-pane`: nothing to keep.
                    } else if let Some(tail) = self.hydrating_tails.get_mut(&pane) {
                        if push_bounded_tail(tail, &data, MAX_PRE_LAYOUT_BYTES_PER_PANE) {
                            self.tail_dropped.insert(pane);
                        }
                    } else if let Some(ch) = self.channels.get(&pane) {
                        if ch.try_push_output(Bytes::from(data)) == PushOutcome::FullDropped {
                            self.repair_overflowed_pane(pane);
                        }
                    } else {
                        self.pre_layout.push(pane, &data);
                    }
                }
                TmuxEvent::WindowAdd(window) => {
                    // A window that left the session and is back (moved or linked again) is open
                    // again: this add is newer than its close.
                    self.closed_windows.remove(&window);
                    self.window_names
                        .entry(window)
                        .or_insert_with(|| window.to_string());
                    // tmux need not follow `%window-add` with a `%layout-change` (a window made by
                    // another client, or `new-window` at the client's size): list the windows so
                    // the new one gets its layout and tab, and every window its tmux index. A
                    // listing already in flight may predate the window, so one more follows it.
                    self.request_listing();
                }
                TmuxEvent::WindowRenamed { window, name } => {
                    let name = prompt_text(&name);
                    let clean = shown_window_name(window, &name);
                    self.window_names.insert(window, name);
                    if let Some(&tab_id) = self.window_to_tab.get(&window) {
                        actions.push(TmuxUiAction::WindowRenamed {
                            tab_id,
                            name: clean,
                        });
                    }
                }
                TmuxEvent::WindowClose(window) => {
                    self.closed_windows.insert(window);
                    // tmux may renumber the windows left (`renumber-windows`).
                    self.request_listing();
                    if let Some(closed) = self.close_window_mapping(window, SessionEnd::Exited(0)) {
                        actions.push(TmuxUiAction::WindowClosed {
                            tab_id: closed.tab_id,
                            pane_ids: closed.pane_ids,
                        });
                    } else {
                        self.drop_untabbed_window(window);
                    }
                }
                TmuxEvent::LayoutChange { window, .. } => {
                    if let Some(parsed) = self
                        .client
                        .state()
                        .windows
                        .get(&window)
                        .and_then(|w| w.layout.clone())
                    {
                        let active = self.client.state().active_window == Some(window);
                        if let Some(sync) = self.apply_window_layout(window, &parsed, active, false)
                        {
                            actions.push(sync);
                        }
                    }
                }
                TmuxEvent::SessionWindowChanged { window, .. } => {
                    self.request_listing();
                    if self.window_to_tab.contains_key(&window) {
                        actions.push(TmuxUiAction::ActiveWindowChanged);
                    }
                }
                TmuxEvent::Pause(pane) => {
                    self.paused_panes.insert(pane);
                    let ready_now = self
                        .channels
                        .get(&pane)
                        .is_none_or(|ch| ch.mark_server_paused());
                    if ready_now {
                        self.try_send_continue(pane);
                    }
                }
                TmuxEvent::Continue(pane) => {
                    self.paused_panes.remove(&pane);
                    self.continue_sent.remove(&pane);
                    self.retry_continue.remove(&pane);
                    if let Some(ch) = self.channels.get(&pane) {
                        ch.clear_server_paused();
                    }
                }
                TmuxEvent::CommandResponse { id, ok, lines } => {
                    if let Some(cmd_id) = id
                        && let Some(kind) = self.inflight.remove(&cmd_id)
                    {
                        match kind {
                            InflightKind::FlowControl
                            | InflightKind::Unused
                            | InflightKind::SubscribeOrder => {}
                            InflightKind::ContinuePane(pane) => {
                                if !ok {
                                    self.paused_panes.remove(&pane);
                                    self.continue_sent.remove(&pane);
                                    self.retry_continue.remove(&pane);
                                }
                            }
                            InflightKind::Input(pane) => {
                                if !ok {
                                    // Later chunks of this pane's input would be out of order
                                    // now: forget their tags (one notice) and drop what is queued.
                                    self.inflight.retain(|_, k| *k != InflightKind::Input(pane));
                                    let dropped = self.drop_pane_input(pane);
                                    let mut message = error_reply_text(&lines);
                                    if dropped > 0 {
                                        message.push_str(&format!(
                                            "; dropped {dropped} queued bytes for {pane}"
                                        ));
                                    }
                                    actions.push(TmuxUiAction::CommandFailed {
                                        what: "send keys",
                                        message,
                                    });
                                }
                            }
                            InflightKind::Resize => {
                                if !ok && !self.resize_failure_reported {
                                    self.resize_failure_reported = true;
                                    actions.push(TmuxUiAction::CommandFailed {
                                        what: "resize",
                                        message: error_reply_text(&lines),
                                    });
                                }
                            }
                            InflightKind::User { what } => {
                                if !ok {
                                    actions.push(TmuxUiAction::CommandFailed {
                                        what,
                                        message: error_reply_text(&lines),
                                    });
                                }
                            }
                            InflightKind::UserKill(tp) => {
                                if ok && self.window_of(tp).is_some() {
                                    self.user_killed.insert(tp, UserKill::Done);
                                } else {
                                    self.user_killed.remove(&tp);
                                }
                                // tmux kept the pane: say so and show it again (its window too,
                                // if the user closed the whole tab), from the last layout applied.
                                // A pane in no window died meanwhile: nothing failed, nothing
                                // to show.
                                if !ok
                                    && let Some(window) = self.window_of(tp)
                                    && let Some((layout, was_active)) =
                                        self.window_layouts.get(&window).cloned()
                                {
                                    actions.push(TmuxUiAction::CommandFailed {
                                        what: "close pane",
                                        message: error_reply_text(&lines),
                                    });
                                    self.rehydrate.insert(tp);
                                    let active = self
                                        .client
                                        .state()
                                        .active_window
                                        .map_or(was_active, |a| a == window);
                                    if let Some(sync) =
                                        self.apply_window_layout(window, &layout, active, false)
                                    {
                                        actions.push(sync);
                                    }
                                }
                            }
                            InflightKind::ListWindows => {
                                let again = self.listing == Listing::InFlight { again: true };
                                self.listing = Listing::Idle;
                                if ok {
                                    self.listing_errors = 0;
                                    self.listing_failure_reported = false;
                                } else if self.listing_errors < MAX_LISTING_RETRIES {
                                    // Retried when a slot frees (at the end of this reply).
                                    self.listing_errors += 1;
                                    self.listing = Listing::Owed;
                                } else if !self.listing_failure_reported {
                                    // The last retry failed too: no more are made, so the windows
                                    // may be out of date until tmux next reports a change. Said
                                    // once per run of failures (a good listing ends the run).
                                    self.listing_failure_reported = true;
                                    actions.push(TmuxUiAction::CommandFailed {
                                        what: "list windows",
                                        message: error_reply_text(&lines),
                                    });
                                }
                                if again {
                                    self.request_listing();
                                }
                                if ok {
                                    // A listing is good when every line is a window.
                                    let mut good = true;
                                    let mut listed_all = Vec::new();
                                    for line in lines.iter().filter(|l| !l.trim().is_empty()) {
                                        match parse_list_windows_line(line) {
                                            Some(listed) => listed_all.push(listed),
                                            None => good = false,
                                        }
                                    }
                                    let named: HashSet<TmuxWindowId> =
                                        listed_all.iter().map(|l| l.window).collect();
                                    for listed in listed_all {
                                        // A window tmux has closed since the listing was
                                        // sent never comes back, and leaves nothing behind.
                                        if self.closed_windows.contains(&listed.window) {
                                            continue;
                                        }
                                        // The tab shows the name the listing gives: a tab made
                                        // before its window was named shows the id until now.
                                        let renamed = self
                                            .window_names
                                            .get(&listed.window)
                                            .is_none_or(|n| *n != listed.name);
                                        let shown = shown_window_name(listed.window, &listed.name);
                                        self.window_names.insert(listed.window, listed.name);
                                        self.window_indexes.insert(listed.window, listed.index);
                                        if listed.active {
                                            self.listed_active = Some(listed.window);
                                        }
                                        // A window with a tab has its layout from
                                        // `%layout-change`; the list only gives it its index
                                        // and name. A window with no tab gets it here: tmux
                                        // sends no `%layout-change` for a `new-window` that
                                        // already has the client's size.
                                        if let Some(&tab_id) =
                                            self.window_to_tab.get(&listed.window)
                                        {
                                            if renamed {
                                                actions.push(TmuxUiAction::WindowRenamed {
                                                    tab_id,
                                                    name: shown,
                                                });
                                            }
                                            continue;
                                        }
                                        if let Some(sync) = self.apply_window_layout(
                                            listed.window,
                                            &listed.layout,
                                            listed.active,
                                            true,
                                        ) {
                                            actions.push(sync);
                                        }
                                    }
                                    // A good listing is every window the session has: a window
                                    // with a tab that it leaves out is gone (tmux does not send a
                                    // close for every way a window goes). Only a window an
                                    // earlier listing named counts: replies come in the order
                                    // tmux ran the commands, so no later reply predates that
                                    // listing, while a window that came by `%layout-change`
                                    // since the last listing may not be in a reply that ran
                                    // before it.
                                    if good && !named.is_empty() {
                                        let mut gone: Vec<TmuxWindowId> = self
                                            .window_to_tab
                                            .keys()
                                            .filter(|w| {
                                                !named.contains(w)
                                                    && self.window_indexes.contains_key(w)
                                            })
                                            .copied()
                                            .collect();
                                        gone.sort();
                                        for window in gone {
                                            if let Some(closed) = self
                                                .close_window_mapping(window, SessionEnd::Exited(0))
                                            {
                                                actions.push(TmuxUiAction::WindowClosed {
                                                    tab_id: closed.tab_id,
                                                    pane_ids: closed.pane_ids,
                                                });
                                            }
                                        }
                                    }
                                    // The order, the index labels or the current window may have
                                    // changed: what shows them repaints.
                                    actions.push(TmuxUiAction::ActiveWindowChanged);
                                }
                            }
                            InflightKind::PaneCursor { capture } => {
                                let found = if ok { PaneCursor::parse(&lines) } else { None };
                                if let Some(InflightKind::CapturePane { cursor, .. }) =
                                    self.inflight.get_mut(&capture)
                                {
                                    *cursor = found;
                                }
                            }
                            InflightKind::CapturePane {
                                pane,
                                cursor,
                                repair,
                            } => {
                                let tail = self.hydrating_tails.remove(&pane);
                                let pre_fallback = self.hydrating_pre_fallback.remove(&pane);
                                if let Some(ch) = self.channels.get(&pane) {
                                    let tail_bytes = tail.map(deque_to_vec).unwrap_or_default();
                                    if ok {
                                        if repair {
                                            // What is on screen is stale and may end inside an
                                            // escape sequence: reset it, and drop what queued.
                                            ch.discard_output();
                                            push_chunked(ch, b"\x1bc");
                                        }
                                        let fix = cursor
                                            .map(|c| capture_cursor_fix(&lines, c))
                                            .unwrap_or_default();
                                        // Cap captured scrollback so capture + live tail always fit
                                        // inside the pane channel's byte budget without drops.
                                        let capture_budget = MAX_CAPTURE_BYTES
                                            .saturating_sub(tail_bytes.len())
                                            .saturating_sub(fix.len());
                                        let capture_bytes =
                                            unescape_capture_lines(&lines, capture_budget);
                                        if !capture_bytes.is_empty() {
                                            push_chunked(ch, &capture_bytes);
                                        }
                                        // The fix is relative to the last captured line written;
                                        // with nothing of a non-blank capture written it is not.
                                        let blank = lines.iter().all(String::is_empty);
                                        if !fix.is_empty() && (blank || !capture_bytes.is_empty()) {
                                            push_chunked(ch, &fix);
                                        }
                                    } else if let Some(pre) = pre_fallback {
                                        push_chunked(ch, &pre);
                                    }
                                    if !tail_bytes.is_empty() {
                                        push_chunked(ch, &tail_bytes);
                                    }
                                }
                                // Output lost while the copy was out (or a redraw that failed)
                                // is said once; a clean redraw ends the pane's run of notices.
                                let cut = self.tail_dropped.remove(&pane);
                                if repair || cut {
                                    self.report_overflow(pane, ok && !cut);
                                }
                            }
                        }
                    }
                    self.flush_retry_continue();
                    self.flush_owed_kills();
                    if self.listing == Listing::Owed {
                        self.request_listing();
                    }
                    self.flush_input_queue();
                }
                TmuxEvent::Exited { reason } => {
                    let torn_down = self.teardown(SessionEnd::Exited(0));
                    actions.push(TmuxUiAction::Exited { reason, torn_down });
                }
                TmuxEvent::ProtocolError(err) => {
                    if self.client.phase() == TmuxPhase::Aborted {
                        let msg = err.to_string();
                        let torn_down =
                            self.teardown(SessionEnd::Lost(format!("tmux protocol error: {msg}")));
                        actions.push(TmuxUiAction::Aborted {
                            error: msg,
                            torn_down,
                        });
                    }
                }
                TmuxEvent::UnlinkedWindowAdd(_)
                | TmuxEvent::UnlinkedWindowClose(_)
                | TmuxEvent::UnlinkedWindowRenamed { .. }
                | TmuxEvent::SessionsChanged => {}
                TmuxEvent::SubscriptionChanged {
                    name,
                    session,
                    value,
                } => {
                    if name == WINDOW_ORDER_SUBSCRIPTION
                        && session.is_some()
                        && session == self.current_session
                        && self.window_order_changed(&value)
                    {
                        self.request_listing();
                    }
                }
                TmuxEvent::SessionRenamed { session, .. } => {
                    // The notification covers every session on the server; only ours is shown.
                    if self.session_id() == Some(session) {
                        actions.push(TmuxUiAction::SessionRenamed);
                    }
                }
            }
        }

        actions.append(&mut self.notices);
        if self.client.has_outbound() {
            actions.push(TmuxUiAction::Outbound(self.client.take_outbound()));
        }
        actions
    }

    /// The bytes of typed input that were still queued when the session ended, once.
    pub fn take_lost_input(&mut self) -> usize {
        std::mem::take(&mut self.lost_input)
    }

    /// Take notices (dropped input, failed user commands) raised outside `feed_wire_bytes`.
    pub fn take_notices(&mut self) -> Vec<TmuxUiAction> {
        std::mem::take(&mut self.notices)
    }

    /// Drain queued commands from virtual panes (`SendKeys` and `PaneDrained`) and return outbound
    /// bytes to write to the gateway session (empty if nothing queued).
    pub fn drain_pane_cmds(&mut self) -> Vec<u8> {
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            match cmd {
                TmuxPaneCmd::SendKeys { pane, data } => {
                    if self.client.is_active() && self.pane_to_local.contains_key(&pane) {
                        self.enqueue_input(pane, data);
                    }
                }
                TmuxPaneCmd::PaneDrained(pane) => {
                    self.try_send_continue(pane);
                }
            }
        }
        self.flush_input_queue();
        if self.client.has_outbound() {
            self.client.take_outbound()
        } else {
            Vec::new()
        }
    }

    /// Queue a debounced window resize (`refresh-client -C @window:colsxrows`).
    ///
    /// Suppressed while [`Self::applying_inbound_layout`] is `true` and deduplicated against
    /// `last_sent_size` so identical dimensions are never re-sent. Returns `true` if a debounce
    /// timer should be scheduled.
    pub fn request_resize(
        &mut self,
        window: TmuxWindowId,
        cols: u16,
        rows: u16,
        now: Instant,
    ) -> bool {
        if self.applying_inbound_layout
            || !self.client.is_active()
            || !self.window_to_tab.contains_key(&window)
        {
            return false;
        }
        let dims = (cols.max(1), rows.max(1));
        if self.last_sent_size.get(&window) == Some(&dims) {
            self.pending_resizes.remove(&window);
            return false;
        }
        self.pending_resizes.insert(
            window,
            PendingResize {
                cols: dims.0,
                rows: dims.1,
                due_at: now + RESIZE_DEBOUNCE,
            },
        );
        true
    }

    /// Return the earliest deadline among pending debounced resizes, if any.
    pub fn next_resize_deadline(&self) -> Option<Instant> {
        self.pending_resizes.values().map(|p| p.due_at).min()
    }

    /// Flush all pending window resizes whose debounce deadline has elapsed and return outbound wire bytes.
    pub fn flush_due_resizes(&mut self, now: Instant) -> Vec<u8> {
        if self.applying_inbound_layout || !self.client.is_active() {
            return Vec::new();
        }
        let due: Vec<(TmuxWindowId, u16, u16)> = self
            .pending_resizes
            .iter()
            .filter(|(_, p)| now >= p.due_at)
            .map(|(&w, p)| (w, p.cols, p.rows))
            .collect();
        for (window, cols, rows) in due {
            self.pending_resizes.remove(&window);
            if !self.window_to_tab.contains_key(&window) {
                continue;
            }
            if self.last_sent_size.get(&window) == Some(&(cols, rows)) {
                continue;
            }
            let res = self.client.refresh_window_size(window, cols, rows);
            if res.is_ok() {
                self.last_sent_size.insert(window, (cols, rows));
            }
            if let Ok(id) = res {
                self.inflight.insert(id, InflightKind::Resize);
            }
        }
        if self.client.has_outbound() {
            self.client.take_outbound()
        } else {
            Vec::new()
        }
    }

    /// Request tmux to split `pane` along `axis` (`split-window -h/-v -t %id`).
    pub fn split_window(&mut self, pane: TmuxPaneId, axis: TmuxSplitAxis) -> Vec<u8> {
        if !self.client.is_active() {
            return Vec::new();
        }
        let res = self.client.split_window(pane, axis);
        self.track_user_command("split pane", res);
        self.client.take_outbound()
    }

    /// Request tmux to open a new window (`new-window`).
    pub fn new_window(&mut self) -> Vec<u8> {
        if !self.client.is_active() {
            return Vec::new();
        }
        let res = self.client.new_window();
        self.track_user_command("new window", res);
        self.client.take_outbound()
    }

    /// Request tmux to select `window` (`select-window -t @id`).
    pub fn select_window(&mut self, window: TmuxWindowId) -> Vec<u8> {
        if !self.client.is_active() {
            return Vec::new();
        }
        let res = self.client.select_window(window);
        self.track_user_command("select window", res);
        self.client.take_outbound()
    }

    /// Rename the tmux window `window`, shown by tab `tab_id` when the prompt opened
    /// (`rename-window`). An empty `name` gives the window its automatic name back
    /// (`automatic-rename on`: named after its running program). The tab follows tmux's
    /// `%window-renamed`, so a rename from the tmux command line and one from here show the same
    /// way. None (nothing sent) when control mode has ended or the tab no longer shows that
    /// window (it closed, or the session switched): the caller says so.
    pub fn rename_window(
        &mut self,
        tab_id: u64,
        window: TmuxWindowId,
        name: &str,
    ) -> Option<Vec<u8>> {
        if !self.client.is_active() || self.window_for_tab(tab_id) != Some(window) {
            return None;
        }
        let res = self.client.rename_window(window, name);
        self.track_user_command("rename window", res);
        Some(self.client.take_outbound())
    }

    /// Rename the attached session `session` (`rename-session`). The title follows tmux's
    /// `%session-renamed`. None (nothing sent) when control mode has ended or another session is
    /// attached now; an empty Vec for a name with nothing printable (a session keeps a name).
    pub fn rename_session(&mut self, session: TmuxSessionId, name: &str) -> Option<Vec<u8>> {
        if !self.client.is_active() || self.session_id() != Some(session) {
            return None;
        }
        let Some(res) = self.client.rename_session(session, name) else {
            return Some(Vec::new());
        };
        self.track_user_command("rename session", res);
        Some(self.client.take_outbound())
    }

    /// The name of the tmux window that holds tmux pane `pane`, when it has a real one, cut as a
    /// tab cuts it (a toast is no place for a whole long name).
    fn window_name_of_pane(&self, pane: TmuxPaneId) -> Option<String> {
        let (window, _) = self
            .window_panes
            .iter()
            .find(|(_, panes)| panes.contains(&pane))?;
        self.window_names
            .get(window)
            .filter(|n| !n.is_empty() && **n != window.to_string())
            .map(|n| shown_window_name(*window, n))
    }

    /// The tmux name of the window behind tab `tab_id` as a rename prompt starts with: the whole
    /// name tmux has, never the cut one a tab shows. None while only its id is known (before the
    /// listing names it).
    pub fn window_name_for_tab(&self, tab_id: u64) -> Option<String> {
        let window = self.window_for_tab(tab_id)?;
        self.window_names
            .get(&window)
            .filter(|n| !n.is_empty() && **n != window.to_string())
            .cloned()
    }

    /// Detach cleanly from tmux (`detach-client`) without killing the remote tmux session, and
    /// tear down all local virtual panes immediately.
    pub fn detach(&mut self) -> (Vec<u8>, Vec<TmuxTeardownWindow>) {
        let outbound = if self.client.is_active() {
            let _ = self.client.detach();
            self.client.take_outbound()
        } else {
            Vec::new()
        };
        let torn_down = self.teardown(SessionEnd::Exited(0));
        (outbound, torn_down)
    }

    /// Handle an abrupt gateway SSH/PTY disconnect (no `%exit` received): close every virtual pane
    /// cleanly with `end` (or `SessionEnd::Lost`) and clear all maps.
    pub fn on_gateway_disconnected(&mut self, end: &SessionEnd) -> Vec<TmuxTeardownWindow> {
        let mapped_end = match end {
            SessionEnd::Exited(0) | SessionEnd::ClosedLocally => SessionEnd::Exited(0),
            SessionEnd::Lost(why) => SessionEnd::Lost(why.clone()),
            other => SessionEnd::Lost(other.describe()),
        };
        self.teardown(mapped_end)
    }

    /// Report dropped input; several drops for one pane before the next toast fold into one.
    fn note_input_dropped(&mut self, pane: TmuxPaneId, bytes: usize) {
        for a in &mut self.notices {
            if let TmuxUiAction::InputDropped { pane: p, bytes: b } = a
                && *p == pane
            {
                *b += bytes;
                return;
            }
        }
        self.notices
            .push(TmuxUiAction::InputDropped { pane, bytes });
    }

    /// Remove every queued entry of `pane`; returns the bytes removed.
    fn drop_pane_input(&mut self, pane: TmuxPaneId) -> usize {
        let mut removed = 0;
        self.input_queue.retain(|(p, buf)| {
            if *p == pane {
                removed += buf.len();
                false
            } else {
                true
            }
        });
        self.input_queued_bytes -= removed;
        removed
    }

    /// Record a user-started command: remember it so a `%error` reply is reported, or report at
    /// once that it could not even be queued.
    fn track_user_command(&mut self, what: &'static str, res: Result<CommandId, TmuxError>) {
        match res {
            Ok(id) => {
                self.inflight.insert(id, InflightKind::User { what });
            }
            Err(e) => self.notices.push(TmuxUiAction::CommandFailed {
                what,
                message: message_text(&e.to_string()),
            }),
        }
    }

    /// Append typed/pasted bytes to the pending-input queue (merging with the last entry when it
    /// is the same pane). Over [`MAX_PENDING_INPUT_BYTES`] the write is dropped whole and reported.
    fn enqueue_input(&mut self, pane: TmuxPaneId, data: Vec<u8>) {
        if data.is_empty() {
            return;
        }
        if self.input_queued_bytes.saturating_add(data.len()) > MAX_PENDING_INPUT_BYTES {
            self.note_input_dropped(pane, data.len());
            return;
        }
        self.input_queued_bytes += data.len();
        match self.input_queue.back_mut() {
            Some((p, buf)) if *p == pane => buf.extend_from_slice(&data),
            _ => self.input_queue.push_back((pane, data)),
        }
    }

    /// Turn queued input into `send-keys` commands for as many free in-flight slots as there are
    /// (keeping [`INPUT_RESERVED_SLOTS`] free for user commands and flow control), front first so
    /// byte order across and within panes is exactly the typing order. A partly sent entry keeps its
    /// remainder at the front.
    fn flush_input_queue(&mut self) {
        while self.client.is_active() {
            let used = self.client.pending_command_count();
            let free = MAX_INFLIGHT_COMMANDS
                .saturating_sub(INPUT_RESERVED_SLOTS)
                .saturating_sub(used);
            if free == 0 {
                return;
            }
            let Some((pane, mut buf)) = self.input_queue.pop_front() else {
                return;
            };
            if !self.pane_to_local.contains_key(&pane) {
                // The pane is gone: its pending bytes have nowhere to go.
                self.input_queued_bytes -= buf.len();
                self.note_input_dropped(pane, buf.len());
                continue;
            }
            let take = escape_safe_split(&buf, free * MAX_SEND_KEYS_CHUNK_BYTES);
            let rest = buf.split_off(take);
            let Ok(ids) = self.client.send_keys(pane, &buf) else {
                buf.extend_from_slice(&rest);
                self.input_queue.push_front((pane, buf));
                return;
            };
            for id in ids {
                self.inflight.insert(id, InflightKind::Input(pane));
            }
            self.input_queued_bytes -= take;
            if !rest.is_empty() {
                self.input_queue.push_front((pane, rest));
            }
        }
    }

    fn try_send_continue(&mut self, pane: TmuxPaneId) {
        if !self.client.is_active()
            || !self.paused_panes.contains(&pane)
            || self.continue_sent.contains(&pane)
        {
            return;
        }
        match self.client.continue_pane(pane) {
            Ok(cmd_id) => {
                self.inflight
                    .insert(cmd_id, InflightKind::ContinuePane(pane));
                self.continue_sent.insert(pane);
                self.retry_continue.remove(&pane);
            }
            Err(TmuxError::TooManyInflightCommands { .. }) => {
                self.retry_continue.insert(pane);
            }
            Err(_) => {}
        }
    }

    fn flush_retry_continue(&mut self) {
        if self.retry_continue.is_empty() || !self.client.is_active() {
            return;
        }
        let pending: Vec<TmuxPaneId> = self.retry_continue.iter().copied().collect();
        for pane in pending {
            if !self.paused_panes.contains(&pane) || self.continue_sent.contains(&pane) {
                self.retry_continue.remove(&pane);
                continue;
            }
            match self.client.continue_pane(pane) {
                Ok(_) => {
                    self.continue_sent.insert(pane);
                    self.retry_continue.remove(&pane);
                }
                Err(TmuxError::TooManyInflightCommands { .. }) => {
                    break;
                }
                Err(_) => {
                    self.retry_continue.remove(&pane);
                }
            }
        }
    }

    /// The one place that clears everything belonging to a tmux session (attach, session switch
    /// and teardown all call it). Every field is named below, so a new one must be placed here.
    /// Kept on purpose: `client` (reset only on teardown), `cmd_tx`/`cmd_rx` and
    /// `channel_cap_override` (they belong to the gateway), `notices` (queued for `Root` to
    /// show), and on a session switch the flow-control request in flight.
    fn reset_session(&mut self, why: SessionReset, end: SessionEnd) -> Vec<TmuxTeardownWindow> {
        // Typed bytes still waiting belonged to the old session: say so on a switch (attach and
        // teardown stay silent).
        if why == SessionReset::SessionSwitch {
            for (pane, buf) in std::mem::take(&mut self.input_queue) {
                self.note_input_dropped(pane, buf.len());
            }
        } else if why == SessionReset::Teardown {
            self.lost_input += self.input_queued_bytes;
        }
        // Kills the user asked for that never reached tmux: those windows were not closed there.
        let mut unsent: Vec<TmuxWindowId> = self
            .user_killed
            .iter()
            .filter(|(_, k)| **k == UserKill::Owed)
            .filter_map(|(&tp, _)| self.window_of(tp))
            .collect();
        unsent.sort();
        unsent.dedup();
        if !unsent.is_empty() {
            self.notices.push(TmuxUiAction::UnsentCloses {
                windows: unsent.len(),
                switched: why == SessionReset::SessionSwitch,
            });
        }
        let Self {
            client,
            cmd_tx: _,
            cmd_rx: _,
            current_session,
            window_to_tab,
            tab_to_window,
            window_names,
            window_indexes,
            listed_active,
            closed_windows,
            window_panes,
            orphaned_panes,
            pane_to_local,
            local_to_pane,
            user_closed_windows,
            user_killed,
            rehydrate,
            listing,
            listing_errors,
            listing_failure_reported,
            overflow_reported,
            tail_dropped,
            window_layouts,
            relisted_unplaced,
            channels,
            pre_layout,
            inflight,
            hydrated_panes,
            hydrating_tails,
            hydrating_pre_fallback,
            paused_panes,
            continue_sent,
            retry_continue,
            input_queue,
            input_queued_bytes,
            lost_input: _,
            notices: _,
            resize_failure_reported,
            applying_inbound_layout,
            last_sent_size,
            pending_resizes,
            channel_cap_override: _,
        } = self;
        for ch in channels.values() {
            ch.close_with(end.clone());
        }
        let mut torn_down = Vec::with_capacity(window_to_tab.len());
        for (window, tab_id) in window_to_tab.drain() {
            let mut pane_ids: Vec<PaneId> = window_panes
                .remove(&window)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|tp| pane_to_local.get(&tp).copied())
                .collect();
            if let Some(orphans) = orphaned_panes.remove(&window) {
                pane_ids.extend(orphans);
            }
            torn_down.push(TmuxTeardownWindow {
                window,
                tab_id,
                pane_ids,
            });
        }
        *current_session = None;
        tab_to_window.clear();
        window_names.clear();
        window_indexes.clear();
        *listed_active = None;
        closed_windows.clear();
        window_panes.clear();
        orphaned_panes.clear();
        pane_to_local.clear();
        local_to_pane.clear();
        user_closed_windows.clear();
        user_killed.clear();
        rehydrate.clear();
        // Old in-flight commands are forgotten below; the caller asks for a fresh listing.
        *listing = Listing::Idle;
        *listing_errors = 0;
        *listing_failure_reported = false;
        overflow_reported.clear();
        tail_dropped.clear();
        window_layouts.clear();
        relisted_unplaced.clear();
        channels.clear();
        pre_layout.clear();
        if why == SessionReset::SessionSwitch {
            inflight.retain(|_, kind| matches!(kind, InflightKind::FlowControl));
        } else {
            inflight.clear();
        }
        hydrated_panes.clear();
        hydrating_tails.clear();
        hydrating_pre_fallback.clear();
        paused_panes.clear();
        continue_sent.clear();
        retry_continue.clear();
        input_queue.clear();
        *input_queued_bytes = 0;
        *resize_failure_reported = false;
        *applying_inbound_layout = false;
        last_sent_size.clear();
        pending_resizes.clear();
        if why == SessionReset::Teardown {
            client.reset();
        }
        torn_down
    }

    /// Close every virtual `PaneChannel` with `end` and clear all controller maps so zero zombie
    /// panes or dangling `PaneId`s remain. Owed kills that never reached tmux are reported as an
    /// [`TmuxUiAction::UnsentCloses`] notice (take it with [`Self::take_notices`]).
    pub fn teardown(&mut self, end: SessionEnd) -> Vec<TmuxTeardownWindow> {
        self.reset_session(SessionReset::Teardown, end)
    }

    /// Ask tmux for the screen and history of pane `tp` (`capture-pane`), after a cursor query.
    /// The pane's live output is held (`hydrating_tails`) from the caller's side until the
    /// reply comes. False when the capture could not be queued.
    fn start_capture(&mut self, tp: TmuxPaneId, repair: bool) -> bool {
        // The cursor query goes first, so its answer is in when the capture's comes.
        // Without it (no slot) the copy is shown with the cursor where its text ends.
        // It never takes the last free slot: the capture matters more.
        let room = MAX_INFLIGHT_COMMANDS.saturating_sub(self.client.pending_command_count()) >= 2;
        let cursor_id = if room {
            self.client.pane_cursor(tp).ok()
        } else {
            None
        };
        match self.client.capture_pane(tp, CAPTURE_HISTORY_LINES) {
            Ok(cmd_id) => {
                self.inflight.insert(
                    cmd_id,
                    InflightKind::CapturePane {
                        pane: tp,
                        cursor: None,
                        repair,
                    },
                );
                if let Some(id) = cursor_id {
                    self.inflight
                        .insert(id, InflightKind::PaneCursor { capture: cmd_id });
                }
                true
            }
            Err(_) => {
                if let Some(id) = cursor_id {
                    self.inflight.insert(id, InflightKind::Unused);
                }
                false
            }
        }
    }

    /// Output of pane `tp` did not fit its channel and was dropped: what is on screen no longer
    /// matches tmux (and may end inside an escape sequence). Draw the pane again from
    /// `capture-pane` and say so, once per redraw. Output arriving meanwhile is held like a
    /// new pane's, so another overflow while the capture is out asks for nothing more.
    fn repair_overflowed_pane(&mut self, tp: TmuxPaneId) {
        if self.hydrating_tails.contains_key(&tp) {
            return;
        }
        if self.client.is_active() && self.start_capture(tp, true) {
            // Said when the capture's answer is known (`report_overflow`).
            self.hydrating_tails.insert(tp, VecDeque::new());
        } else {
            self.report_overflow(tp, false);
        }
    }

    /// Say that output of `pane` was lost, or drawn again (`clean`): once per pane until a redraw
    /// completes cleanly, which clears it.
    fn report_overflow(&mut self, pane: TmuxPaneId, clean: bool) {
        let latched = self.overflow_reported.contains(&pane);
        if clean {
            self.overflow_reported.remove(&pane);
        } else {
            self.overflow_reported.insert(pane);
        }
        if latched {
            return;
        }
        let window = self.window_name_of_pane(pane);
        self.notices.push(TmuxUiAction::OutputOverflow {
            pane,
            window,
            redrawn: clean,
        });
    }

    fn apply_window_layout(
        &mut self,
        window: TmuxWindowId,
        parsed: &TmuxLayout,
        active: bool,
        mut hydrate_new_panes: bool,
    ) -> Option<TmuxUiAction> {
        let new_tmux_panes = parsed.pane_ids();
        let new_set: HashSet<TmuxPaneId> = new_tmux_panes.iter().copied().collect();
        self.window_layouts.insert(window, (parsed.clone(), active));
        // A pane that left this window and is in no other window tmux reported is gone: a done
        // kill needs no more guarding and an unplaced pane will not come back. An owed or sent
        // kill waits for its own outcome (the user asked to kill that pane, wherever it moved).
        for tp in self.window_panes.get(&window).cloned().unwrap_or_default() {
            if new_set.contains(&tp)
                || self
                    .window_panes
                    .iter()
                    .any(|(w, l)| *w != window && l.contains(&tp))
            {
                continue;
            }
            if self.user_killed.get(&tp) == Some(&UserKill::Done) {
                self.user_killed.remove(&tp);
            }
            self.rehydrate.remove(&tp);
        }
        if self.user_closed_windows.contains(&window) {
            if new_tmux_panes
                .iter()
                .all(|tp| self.user_killed.contains_key(tp))
            {
                // The user closed this window's tab and tmux has not finished: no tab for it.
                self.window_panes.insert(window, new_tmux_panes);
                return None;
            }
            // tmux kept a pane the user did not close (a kill failed, or another client added
            // one): the window shows again, its panes starting from `capture-pane`.
            self.user_closed_windows.remove(&window);
            hydrate_new_panes = true;
        }
        // Remove panes that left this window's layout (including any orphaned local ids whose tmux
        // pane already moved to another window before this window's `%layout-change` arrived).
        let old_panes = self.window_panes.get(&window).cloned().unwrap_or_default();
        self.orphaned_panes.remove(&window);
        for old_tp in old_panes {
            if !new_set.contains(&old_tp) {
                if let Some(ch) = self.channels.remove(&old_tp) {
                    ch.close_with(SessionEnd::Exited(0));
                }
                if let Some(local_id) = self.pane_to_local.remove(&old_tp) {
                    self.local_to_pane.remove(&local_id);
                }
                self.hydrated_panes.remove(&old_tp);
                self.hydrating_tails.remove(&old_tp);
                self.tail_dropped.remove(&old_tp);
                self.overflow_reported.remove(&old_tp);
                self.hydrating_pre_fallback.remove(&old_tp);
                self.try_send_continue(old_tp);
            }
        }

        // Create channels and virtual sessions for newly introduced panes.
        let mut added_panes = Vec::new();
        for &tp in &new_tmux_panes {
            if self.user_killed.contains_key(&tp) {
                // Closed here; tmux has not confirmed yet. It gets no local pane.
                continue;
            }
            let rehydrate = self.rehydrate.remove(&tp);
            let mut moved_from_other_window = false;
            if let Some(&existing_local) = self.pane_to_local.get(&tp)
                && let Some(&(old_win, _)) = self.local_to_pane.get(&existing_local)
                && old_win != window
            {
                // Cross-window pane move (`join-pane`/`move-pane`): detach the old local pane so
                // this window allocates a fresh unique `PaneId` and two tabs never share a leaf.
                moved_from_other_window = true;
                if let Some(ch) = self.channels.remove(&tp) {
                    ch.close_with(SessionEnd::Exited(0));
                }
                self.pane_to_local.remove(&tp);
                self.local_to_pane.remove(&existing_local);
                self.hydrated_panes.remove(&tp);
                self.hydrating_tails.remove(&tp);
                self.tail_dropped.remove(&tp);
                self.overflow_reported.remove(&tp);
                self.hydrating_pre_fallback.remove(&tp);
                self.try_send_continue(tp);
                if let Some(old_list) = self.window_panes.get_mut(&old_win) {
                    old_list.retain(|&p| p != tp);
                }
                self.orphaned_panes
                    .entry(old_win)
                    .or_default()
                    .push(existing_local);
            }

            if !self.pane_to_local.contains_key(&tp) {
                let local_id = PaneId::alloc();
                let ch = match self.channel_cap_override {
                    Some((cap, max_bytes, low)) => {
                        PaneChannel::with_limits(tp, cap, max_bytes, low, self.cmd_tx.clone())
                    }
                    None => PaneChannel::new(tp, self.cmd_tx.clone()),
                };
                let pre = self.pre_layout.take(tp);
                let mut started_capture = false;
                if (hydrate_new_panes || moved_from_other_window || rehydrate)
                    && self.hydrated_panes.insert(tp)
                {
                    started_capture = self.start_capture(tp, false);
                }
                if started_capture {
                    self.hydrating_tails.insert(tp, VecDeque::new());
                    if let Some(pre_bytes) = pre.clone() {
                        self.hydrating_pre_fallback.insert(tp, pre_bytes);
                    }
                }
                if !started_capture && let Some(pre_bytes) = pre {
                    push_chunked(&ch, &pre_bytes);
                }
                let session = Arc::new(TmuxPaneSession {
                    pane_id: tp,
                    cmd_tx: self.cmd_tx.clone(),
                    channel: ch.clone(),
                    closed: AtomicBool::new(false),
                });
                let events = Box::new(TmuxPaneEventSource {
                    channel: ch.clone(),
                });
                self.channels.insert(tp, ch);
                self.pane_to_local.insert(tp, local_id);
                self.local_to_pane.insert(local_id, (window, tp));
                added_panes.push(NewTmuxPane {
                    pane_id: local_id,
                    connected: Connected { session, events },
                });
            } else if let Some(&local_id) = self.pane_to_local.get(&tp) {
                self.local_to_pane.insert(local_id, (window, tp));
            }
        }

        self.window_panes.insert(window, new_tmux_panes);

        let layout = tmux_layout_to_panes_layout(&parsed.root, &self.pane_to_local)?;
        let tab_id = *self.window_to_tab.entry(window).or_insert_with(|| {
            let id = panes::alloc_tab_id();
            self.tab_to_window.insert(id, window);
            id
        });

        // Seed `last_sent_size` on first layout only so server-clamped `%layout-change` echoes
        // never overwrite a user-requested dimension and trigger resize oscillation loops.
        self.last_sent_size
            .entry(window)
            .or_insert((parsed.root.width(), parsed.root.height()));

        let name = shown_window_name(
            window,
            self.window_names.get(&window).map_or("", String::as_str),
        );

        Some(TmuxUiAction::WindowSynced {
            window,
            tab_id,
            name,
            layout,
            active,
            added_panes,
        })
    }

    fn close_window_mapping(
        &mut self,
        window: TmuxWindowId,
        end: SessionEnd,
    ) -> Option<TmuxTeardownWindow> {
        let tab_id = self.window_to_tab.remove(&window)?;
        self.tab_to_window.remove(&tab_id);
        self.window_names.remove(&window);
        self.window_indexes.remove(&window);
        if self.listed_active == Some(window) {
            self.listed_active = None;
        }
        self.last_sent_size.remove(&window);
        self.pending_resizes.remove(&window);
        let tpanes = self.window_panes.remove(&window).unwrap_or_default();
        let mut pane_ids = self.orphaned_panes.remove(&window).unwrap_or_default();
        pane_ids.reserve(tpanes.len());
        self.user_closed_windows.remove(&window);
        self.window_layouts.remove(&window);
        self.relisted_unplaced.remove(&window);
        for tp in tpanes {
            self.user_killed.remove(&tp);
            self.rehydrate.remove(&tp);
            if let Some(ch) = self.channels.remove(&tp) {
                ch.close_with(end.clone());
            }
            if let Some(local_id) = self.pane_to_local.remove(&tp) {
                self.local_to_pane.remove(&local_id);
                pane_ids.push(local_id);
            }
            self.paused_panes.remove(&tp);
            self.continue_sent.remove(&tp);
            self.retry_continue.remove(&tp);
            self.hydrated_panes.remove(&tp);
            self.hydrating_tails.remove(&tp);
            self.hydrating_pre_fallback.remove(&tp);
        }
        Some(TmuxTeardownWindow {
            window,
            tab_id,
            pane_ids,
        })
    }
}

/// How many of the first `max` bytes of `buf` to send now. A whole buffer that fits goes as is;
/// otherwise the cut backs off to before a trailing ESC or unfinished CSI (`ESC [` + parameter
/// bytes), so an escape sequence such as a bracketed-paste marker is not split across round trips.
fn escape_safe_split(buf: &[u8], max: usize) -> usize {
    if buf.len() <= max {
        return buf.len();
    }
    let head = &buf[..max];
    let from = head.len().saturating_sub(32);
    if let Some(esc) = head[from..].iter().rposition(|&b| b == 0x1b) {
        let esc = from + esc;
        let tail = &head[esc + 1..];
        let unfinished = match tail.first() {
            None => true,
            Some(b'[') => tail[1..].iter().all(|b| (0x20..=0x3f).contains(b)),
            _ => false,
        };
        if unfinished && esc > 0 {
            return esc;
        }
    }
    max
}

/// Text of a `%error` reply for display: tmux's lines joined, control characters and bidi marks
/// stripped and the length capped (server text is untrusted).
fn error_reply_text(lines: &[String]) -> String {
    let clean = message_text(&lines.join(" "));
    if clean.is_empty() {
        "tmux returned an error".to_string()
    } else {
        clean
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_core::tmux_cc::tmux_layout_checksum;

    fn with_checksum(body: &str) -> String {
        format!("{:04x},{body}", tmux_layout_checksum(body))
    }

    #[test]
    fn a_burst_of_window_changes_asks_for_one_list_and_waits_for_its_answer() {
        let mut ctl = TmuxController::new(None);
        let _ = ctl.feed_wire_bytes(b"\x1bP1000p");
        let lay = with_checksum("80x24,0,0,5");
        let reply = format!(
            "%begin 1 1 0\n%end 1 1 0\n%begin 2 2 1\n%end 2 2 1\n%begin 3 3 1\n@1 1 0 {lay} a\n%end 3 3 1\n"
        );
        let _ = ctl.feed_wire_bytes(reply.as_bytes());
        let lists = |actions: Vec<TmuxUiAction>| -> usize {
            actions
                .into_iter()
                .filter_map(|a| match a {
                    TmuxUiAction::Outbound(b) => Some(
                        String::from_utf8_lossy(&b)
                            .matches("list-windows -F")
                            .count(),
                    ),
                    _ => None,
                })
                .sum()
        };
        // Two windows added in one burst (the "+" button, a script): one list, so the new
        // windows' tmux indexes are known and the order stays tmux's.
        assert_eq!(
            lists(ctl.feed_wire_bytes(b"%window-add @2\n%window-add @3\n")),
            1
        );
        // Its answer has not come: a further change does not ask again until it does.
        assert_eq!(lists(ctl.feed_wire_bytes(b"%window-add @4\n")), 0);
    }
    /// A controller attached to session `$0 work` with window `@1` (current, index 0) listed and
    /// every attach-time command answered.
    fn attached_with_one_window() -> TmuxController {
        let mut ctl = TmuxController::new(None);
        let lay = with_checksum("80x24,0,0,5");
        let _ = ctl.feed_wire_bytes(b"\x1bP1000p");
        let init = format!(
            "%begin 1 1 0\n%end 1 1 0\n%session-changed $0 work\n%begin 2 2 1\n%end 2 2 1\n%begin 3 3 1\n@1 1 0 {lay} a\n%end 3 3 1\n"
        );
        let _ = ctl.feed_wire_bytes(init.as_bytes());
        assert_eq!(ctl.all_virtual_tab_ids().len(), 1);
        // The capture-pane for the listed window's pane is still unanswered: answer it.
        let mut replies = String::new();
        for n in 10..10 + ctl.client.pending_command_count() {
            replies.push_str(&format!("%begin {n} {n} 1\n%end {n} {n} 1\n"));
        }
        let _ = ctl.feed_wire_bytes(replies.as_bytes());
        assert_eq!(ctl.client.pending_command_count(), 0);
        ctl
    }

    /// A controller attached to session `$0 sess<k>` listing `n` windows, every command answered.
    fn attached_with_windows(k: usize, n: usize) -> TmuxController {
        let mut ctl = TmuxController::new(None);
        let _ = ctl.feed_wire_bytes(b"\x1bP1000p");
        let mut list = String::new();
        for i in 0..n {
            let id = 1000 * k + i + 1;
            let lay = with_checksum(&format!("80x24,0,0,{id}"));
            list.push_str(&format!("@{id} {i} {} {lay} w{i}\n", u8::from(i == 0)));
        }
        let init = format!(
            "%begin 1 1 0\n%end 1 1 0\n%session-changed $0 sess{k}\n%begin 2 2 1\n%end 2 2 1\n%begin 3 3 1\n{list}%end 3 3 1\n"
        );
        let _ = ctl.feed_wire_bytes(init.as_bytes());
        let mut replies = String::new();
        for c in 10..10 + ctl.client.pending_command_count() {
            replies.push_str(&format!("%begin {c} {c} 1\n%end {c} {c} 1\n"));
        }
        let _ = ctl.feed_wire_bytes(replies.as_bytes());
        ctl
    }

    fn pct(sorted: &[f64], p: f64) -> f64 {
        sorted[((sorted.len() as f64 * p) as usize).min(sorted.len() - 1)]
    }

    /// Times what `Root::tmux_row_height` does on every call, piece by piece (`Root` itself is not
    /// buildable in a unit test). Run: `cargo test --release -p nekoterm --lib tmux_rows_cost --
    /// --ignored --nocapture`.
    #[test]
    #[ignore = "timing table; run by hand in release mode"]
    fn tmux_rows_cost_table() {
        use crate::ui::tmux_rows;
        use std::hint::black_box;
        use std::time::Instant;
        println!(
            "scenario | gateway_summary | order+label | session_title+pick | build_rows | whole tmux_rows (us, median / p99)"
        );
        for (name, sessions, windows, plain) in [
            ("1x5 + 20 plain", 1usize, 5usize, 20usize),
            ("1x30 + 20 plain", 1, 30, 20),
            ("4x50 + 20 plain", 4, 50, 20),
        ] {
            let ctls: Vec<TmuxController> = (0..sessions)
                .map(|k| attached_with_windows(k, windows))
                .collect();
            // Workspace tabs: plain tabs, then per session a gateway tab and its window tabs.
            let mut tabs: Vec<(u64, String)> = (1..=plain as u64)
                .map(|i| (i, format!("plain tab {i}")))
                .collect();
            let mut gateways = Vec::new();
            for (k, c) in ctls.iter().enumerate() {
                let gid = 9_000_000 + k as u64;
                tabs.push((gid, format!("gateway {k}")));
                gateways.push(gid);
                for t in c.tab_ids() {
                    tabs.push((t, format!("window title of tab {t}")));
                }
            }
            let ids: Vec<u64> = tabs.iter().map(|t| t.0).collect();
            assert_eq!(ids.len(), plain + sessions * (windows + 1));
            let active = ids.len() - 1;
            const N: usize = 3000;
            let mut t_sum = Vec::with_capacity(N);
            let mut t_ord = Vec::with_capacity(N);
            let mut t_tit = Vec::with_capacity(N);
            let mut t_bld = Vec::with_capacity(N);
            let mut t_all = Vec::with_capacity(N);
            for _ in 0..N {
                let t0 = Instant::now();
                let mut cands = Vec::new();
                let (mut a, mut b, mut c2) = (0.0, 0.0, 0.0);
                for (k, ctl) in ctls.iter().enumerate() {
                    let s0 = Instant::now();
                    let summary = ctl.gateway_summary();
                    a += s0.elapsed().as_secs_f64();
                    let s1 = Instant::now();
                    let owned: Vec<u64> = ctl.tab_ids().collect();
                    let listed: Vec<u64> = summary.windows.iter().map(|w| w.tab_id).collect();
                    let items: Vec<tmux_rows::WindowItem> =
                        tmux_rows::order_window_tabs(&owned, &listed)
                            .into_iter()
                            .filter_map(|tab_id| {
                                let idx = tabs.iter().position(|t| t.0 == tab_id)?;
                                let index = summary
                                    .windows
                                    .iter()
                                    .find(|w| w.tab_id == tab_id)
                                    .and_then(|w| w.index);
                                Some(tmux_rows::WindowItem {
                                    tab_id,
                                    label: tmux_rows::window_label(index, &tabs[idx].1),
                                    attention: false,
                                    activity: crate::tab_activity::Activity::None,
                                })
                            })
                            .collect();
                    b += s1.elapsed().as_secs_f64();
                    let s2 = Instant::now();
                    let title = tmux_rows::session_title(
                        "host.example",
                        summary.session_name.as_deref(),
                        false,
                    );
                    c2 += s2.elapsed().as_secs_f64();
                    cands.push((
                        k as u64,
                        tmux_rows::Session {
                            gateway_tab: gateways[k],
                            gateway_pane: PaneId::alloc(),
                            title,
                            color_index: k,
                            windows: items,
                        },
                    ));
                }
                let s3 = Instant::now();
                let picked = tmux_rows::pick_sessions(cands);
                c2 += s3.elapsed().as_secs_f64();
                let s4 = Instant::now();
                let rows = tmux_rows::build_rows(&ids, active, &picked);
                t_bld.push(s4.elapsed().as_secs_f64());
                black_box(rows.second.is_some());
                t_all.push(t0.elapsed().as_secs_f64());
                t_sum.push(a);
                t_ord.push(b);
                t_tit.push(c2);
            }
            let row = |v: &mut Vec<f64>| {
                v.sort_by(|x, y| x.total_cmp(y));
                format!("{:.1} / {:.1}", pct(v, 0.5) * 1e6, pct(v, 0.99) * 1e6)
            };
            println!(
                "{name} | {} | {} | {} | {} | {}",
                row(&mut t_sum),
                row(&mut t_ord),
                row(&mut t_tit),
                row(&mut t_bld),
                row(&mut t_all)
            );
        }
    }

    fn synced_windows(actions: &[TmuxUiAction]) -> Vec<TmuxWindowId> {
        actions
            .iter()
            .filter_map(|a| match a {
                TmuxUiAction::WindowSynced { window, .. } => Some(*window),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_window_added_by_tmux_gets_its_tab_from_the_refresh_reply() {
        let mut ctl = attached_with_one_window();
        let (lay1, lay2) = (with_checksum("80x24,0,0,5"), with_checksum("80x24,0,0,6"));
        // `new-window` announces only `%window-add` (no `%layout-change` follows).
        let _ = ctl.feed_wire_bytes(b"%window-add @2\n");
        let reply = format!("%begin 4 4 1\n@1 0 0 {lay1} a\n@2 1 1 {lay2} b\n%end 4 4 1\n");
        let actions = ctl.feed_wire_bytes(reply.as_bytes());
        assert_eq!(synced_windows(&actions), vec![TmuxWindowId(2)]);
        assert_eq!(ctl.all_virtual_tab_ids().len(), 2);
        // A later layout-change for the same window reuses its tab.
        let before = ctl.all_virtual_tab_ids();
        let _ = ctl.feed_wire_bytes(format!("%layout-change @2 {lay2} {lay2} *\n").as_bytes());
        assert_eq!(ctl.all_virtual_tab_ids(), before);
    }

    #[test]
    fn the_refresh_reply_updates_indexes_and_order_without_duplicating_tabs() {
        let mut ctl = attached_with_one_window();
        let (lay1, lay2) = (with_checksum("80x24,0,0,5"), with_checksum("80x24,0,0,6"));
        let _ = ctl.feed_wire_bytes(b"%window-add @2\n");
        // @2 was created first in index order (tmux renumbered), @1 moved to index 1.
        let reply = format!("%begin 4 4 1\n@2 0 0 {lay2} b\n@1 1 1 {lay1} a\n%end 4 4 1\n");
        let actions = ctl.feed_wire_bytes(reply.as_bytes());
        assert_eq!(synced_windows(&actions), vec![TmuxWindowId(2)]);
        let order: Vec<(u64, Option<u32>)> = ctl
            .gateway_summary()
            .windows
            .iter()
            .map(|w| (w.window.as_u64(), w.index))
            .collect();
        assert_eq!(order, vec![(2, Some(0)), (1, Some(1))]);
        assert_eq!(ctl.all_virtual_tab_ids().len(), 2);
    }

    #[test]
    fn a_stale_refresh_reply_after_a_session_switch_is_ignored() {
        let mut ctl = attached_with_one_window();
        let lay2 = with_checksum("80x24,0,0,6");
        let out = ctl.feed_wire_bytes(b"%window-add @2\n");
        assert!(out.iter().any(|a| matches!(a, TmuxUiAction::Outbound(_))));
        // The session switches before the refresh is answered.
        let _ = ctl.feed_wire_bytes(b"%session-changed $1 other\n");
        assert!(ctl.all_virtual_tab_ids().is_empty());
        let reply = format!("%begin 4 4 1\n@2 1 0 {lay2} b\n%end 4 4 1\n");
        let actions = ctl.feed_wire_bytes(reply.as_bytes());
        assert!(synced_windows(&actions).is_empty());
        assert!(ctl.all_virtual_tab_ids().is_empty());
    }

    #[test]
    fn a_refresh_reply_for_a_window_tmux_already_closed_makes_no_tab() {
        let mut ctl = attached_with_one_window();
        let lay2 = with_checksum("80x24,0,0,6");
        let _ = ctl.feed_wire_bytes(b"%window-add @2\n%window-close @2\n");
        let lay1 = with_checksum("80x24,0,0,5");
        let reply = format!("%begin 4 4 1\n@1 0 0 {lay1} a\n@2 1 0 {lay2} b\n%end 4 4 1\n");
        let actions = ctl.feed_wire_bytes(reply.as_bytes());
        assert!(synced_windows(&actions).is_empty());
        assert_eq!(ctl.all_virtual_tab_ids().len(), 1);
    }

    #[test]
    fn the_summary_follows_a_session_rename_of_the_attached_session_only() {
        let mut ctl = attached_with_one_window();
        assert_eq!(ctl.gateway_summary().session_name.as_deref(), Some("work"));
        let _ = ctl.feed_wire_bytes(b"%session-renamed $5 other\n");
        assert_eq!(ctl.gateway_summary().session_name.as_deref(), Some("work"));
        let _ = ctl.feed_wire_bytes(b"%session-renamed $0 build\n");
        assert_eq!(ctl.gateway_summary().session_name.as_deref(), Some("build"));
        let _ = ctl.feed_wire_bytes(b"%session-renamed $0\n%session-renamed zz yy\n");
        assert_eq!(ctl.gateway_summary().session_name.as_deref(), Some("build"));
    }

    #[test]
    fn renaming_the_attached_session_asks_for_a_repaint_and_another_one_does_not() {
        let mut ctl = attached_with_one_window();
        let renamed = |a: &[TmuxUiAction]| {
            a.iter()
                .filter(|a| matches!(a, TmuxUiAction::SessionRenamed))
                .count()
        };
        assert_eq!(renamed(&ctl.feed_wire_bytes(b"%session-renamed $0 x\n")), 1);
        assert_eq!(ctl.session_name().as_deref(), Some("x"));
        assert_eq!(renamed(&ctl.feed_wire_bytes(b"%session-renamed $5 y\n")), 0);
    }

    /// A rename from NekoTerm goes to tmux; the tab changes only when tmux says so
    /// (`%window-renamed`), the same way a rename typed on the tmux command line shows.
    #[test]
    fn renaming_a_window_or_the_session_goes_to_tmux_and_comes_back_as_its_report() {
        let mut ctl = attached_with_one_window();
        let tab = ctl.all_virtual_tab_ids()[0];
        let w1 = TmuxWindowId(1);
        let text = |o: Option<Vec<u8>>| o.map(|b| String::from_utf8_lossy(&b).into_owned());
        assert_eq!(ctl.window_name_for_tab(tab).as_deref(), Some("a"));
        let out = text(ctl.rename_window(tab, w1, "logs 'x'"));
        assert_eq!(
            out.as_deref(),
            Some("rename-window -t @1 -- 'logs '\"'\"'x'\"'\"''\n")
        );
        assert_eq!(
            ctl.window_name_for_tab(tab).as_deref(),
            Some("a"),
            "the name changes when tmux reports it, not before"
        );
        let _ = ctl.feed_wire_bytes(b"%begin 20 20 1\n%end 20 20 1\n");
        let actions = ctl.feed_wire_bytes(b"%window-renamed @1 logs 'x'\n");
        assert!(actions.iter().any(|a| matches!(
            a,
            TmuxUiAction::WindowRenamed { tab_id, name } if *tab_id == tab && name == "logs 'x'"
        )));
        // An empty name hands the window back to automatic naming.
        let out = text(ctl.rename_window(tab, w1, "  "));
        assert_eq!(
            out.as_deref(),
            Some("set-window-option -t @1 automatic-rename on\n")
        );
        // tmux refusing a rename says so.
        let mut actions = ctl.feed_wire_bytes(b"%begin 21 21 1\nno such window\n%error 21 21 1\n");
        actions.extend(ctl.take_notices());
        assert!(
            actions.iter().any(|a| matches!(
                a,
                TmuxUiAction::CommandFailed {
                    what: "rename window",
                    ..
                }
            )),
            "the refused rename is reported"
        );
        // The tab no longer shows that window (or never did): nothing is sent, the caller says so.
        assert_eq!(ctl.rename_window(tab, TmuxWindowId(9), "x"), None);
        assert_eq!(ctl.rename_window(tab + 1000, w1, "x"), None);

        let s0 = TmuxSessionId(0);
        let out = text(ctl.rename_session(s0, "build #1"));
        assert_eq!(
            out.as_deref(),
            Some("rename-session -t '$0' -- 'build ##1'\n")
        );
        assert_eq!(
            ctl.rename_session(s0, "\n"),
            Some(Vec::new()),
            "a session keeps a name"
        );
        let _ = ctl.feed_wire_bytes(b"%begin 22 22 1\n%end 22 22 1\n");
        let _ = ctl.feed_wire_bytes(b"%session-renamed $0 build #1\n");
        assert_eq!(ctl.session_name().as_deref(), Some("build #1"));
        // A prompt opened for another session renames nothing.
        assert_eq!(ctl.rename_session(TmuxSessionId(4), "x"), None);
    }

    /// The window name a toast uses is cut like a tab's (audit 5 F8), and a window that is only
    /// known by its id has no name to give.
    #[test]
    fn the_window_name_in_a_toast_is_cut_like_a_tab_title() {
        let mut ctl = attached_with_one_window();
        let pane = TmuxPaneId(5);
        assert_eq!(ctl.window_name_of_pane(pane).as_deref(), Some("a"));
        let long = "n".repeat(200);
        let _ = ctl.feed_wire_bytes(format!("%window-renamed @1 {long}\n").as_bytes());
        let shown = ctl.window_name_of_pane(pane).expect("named");
        assert!(shown.chars().count() <= 80 && shown.chars().count() < long.len());
        assert_eq!(ctl.window_name_of_pane(TmuxPaneId(99)), None);
    }
    /// The rename prompts start with the name tmux has (T7): a long name is shown cut, but the
    /// prompt gets it whole, so confirming it unchanged sends nothing. Only a window known by its
    /// id alone (before the listing names it) starts empty.
    #[test]
    fn a_rename_prompt_starts_with_the_raw_tmux_name() {
        let mut ctl = attached_with_one_window();
        let tab = ctl.all_virtual_tab_ids()[0];
        let long = "n".repeat(200);
        let actions = ctl.feed_wire_bytes(format!("%window-renamed @1 {long}\n").as_bytes());
        assert_eq!(ctl.window_name_for_tab(tab).as_deref(), Some(long.as_str()));
        assert!(
            actions.iter().any(|a| matches!(
                a,
                TmuxUiAction::WindowRenamed { name, .. } if name.chars().count() <= 80
            )),
            "what the tab shows is still cut"
        );
        assert!(
            ctl.gateway_summary().windows[0].name.chars().count() <= 80,
            "so is the summary"
        );
        ctl.window_names.insert(TmuxWindowId(1), "@1".into());
        assert_eq!(ctl.window_name_for_tab(tab), None);
        // The session's prompt too.
        let long = "s".repeat(200);
        let _ = ctl.feed_wire_bytes(format!("%session-renamed $0 {long}\n").as_bytes());
        assert_eq!(ctl.session_raw_name().as_deref(), Some(long.as_str()));
        assert!(ctl.session_name().is_some_and(|n| n.chars().count() <= 80));
    }

    fn renamed_tabs(actions: &[TmuxUiAction]) -> Vec<(u64, String)> {
        actions
            .iter()
            .filter_map(|a| match a {
                TmuxUiAction::WindowRenamed { tab_id, name } => Some((*tab_id, name.clone())),
                _ => None,
            })
            .collect()
    }

    fn closed_tabs(actions: &[TmuxUiAction]) -> Vec<u64> {
        actions
            .iter()
            .filter_map(|a| match a {
                TmuxUiAction::WindowClosed { tab_id, .. } => Some(*tab_id),
                _ => None,
            })
            .collect()
    }

    /// T3: a listing whose name for a window differs from what its tab shows renames the tab.
    #[test]
    fn a_listing_with_another_name_renames_the_tab() {
        let mut ctl = attached_with_one_window();
        let tab = ctl.all_virtual_tab_ids()[0];
        let (lay1, lay2) = (with_checksum("80x24,0,0,5"), with_checksum("80x24,0,0,6"));
        let _ = ctl.feed_wire_bytes(b"%window-add @2\n");
        let reply = format!("%begin 4 4 1\n@1 0 0 {lay1} renamed\n@2 1 1 {lay2} b\n%end 4 4 1\n");
        let actions = ctl.feed_wire_bytes(reply.as_bytes());
        assert_eq!(renamed_tabs(&actions), vec![(tab, "renamed".to_string())]);
        // The same names again: nothing to rename.
        let _ = ctl.feed_wire_bytes(b"%window-add @3\n");
        let lay3 = with_checksum("80x24,0,0,7");
        let reply = format!(
            "%begin 5 5 1\n@1 0 0 {lay1} renamed\n@2 1 1 {lay2} b\n@3 2 0 {lay3} c\n%end 5 5 1\n"
        );
        let actions = ctl.feed_wire_bytes(reply.as_bytes());
        assert!(renamed_tabs(&actions).is_empty());
    }

    /// T3: a tab made from a `%layout-change` before the listing named its window shows the id;
    /// the listing's name replaces it.
    #[test]
    fn a_tab_made_before_its_window_was_named_gets_the_name_from_the_listing() {
        let mut ctl = attached_with_one_window();
        let (lay1, lay2) = (with_checksum("80x24,0,0,5"), with_checksum("80x24,0,0,6"));
        let actions = ctl.feed_wire_bytes(
            format!("%window-add @2\n%layout-change @2 {lay2} {lay2} *\n").as_bytes(),
        );
        let name_at_birth = actions.iter().find_map(|a| match a {
            TmuxUiAction::WindowSynced { window, name, .. } if *window == TmuxWindowId(2) => {
                Some(name.clone())
            }
            _ => None,
        });
        assert_eq!(name_at_birth.as_deref(), Some("@2"));
        let tab2 = ctl.window_to_tab[&TmuxWindowId(2)];
        let reply = format!("%begin 4 4 1\n@1 0 0 {lay1} a\n@2 1 1 {lay2} build\n%end 4 4 1\n");
        let actions = ctl.feed_wire_bytes(reply.as_bytes());
        assert_eq!(renamed_tabs(&actions), vec![(tab2, "build".to_string())]);
    }

    /// T4: a window with a tab that a good listing leaves out is closed, with its tab.
    #[test]
    fn a_window_a_good_listing_leaves_out_is_closed() {
        let mut ctl = attached_with_windows(0, 2);
        let (w1, w2) = (TmuxWindowId(1), TmuxWindowId(2));
        let tab2 = ctl.window_to_tab[&w2];
        let (lay1, lay3) = (with_checksum("80x24,0,0,1"), with_checksum("80x24,0,0,6"));
        let _ = ctl.feed_wire_bytes(b"%window-add @3\n");
        let reply = format!("%begin 4 4 1\n@1 0 1 {lay1} w0\n@3 1 0 {lay3} c\n%end 4 4 1\n");
        let actions = ctl.feed_wire_bytes(reply.as_bytes());
        assert_eq!(closed_tabs(&actions), vec![tab2]);
        assert!(!ctl.window_to_tab.contains_key(&w2));
        assert!(ctl.window_to_tab.contains_key(&w1));
        assert!(ctl.window_to_tab.contains_key(&TmuxWindowId(3)));
        // Replies come in order: a window that left and is added again gets its tab again.
        let lay2 = with_checksum("80x24,0,0,2");
        let _ = ctl.feed_wire_bytes(b"%window-add @2\n");
        // The commands asked before the listing (the new window's capture) are answered first.
        while ctl.client.pending_command_count() > 1 {
            let _ = answer_one(&mut ctl);
        }
        let reply = format!(
            "%begin 5 5 1\n@1 0 2 {lay1} w0\n@2 1 1 {lay2} w1\n@3 2 0 {lay3} c\n%end 5 5 1\n"
        );
        let actions = ctl.feed_wire_bytes(reply.as_bytes());
        assert!(ctl.window_to_tab.contains_key(&w2));
        assert!(actions.iter().any(|a| matches!(
            a,
            TmuxUiAction::WindowSynced { window, .. } if *window == w2
        )));
    }

    /// T4: a listing that failed, or has a line that does not parse, or names nothing, says
    /// nothing about which windows exist.
    #[test]
    fn a_listing_that_is_not_good_closes_nothing() {
        let lay1 = with_checksum("80x24,0,0,1");
        // An error reply.
        let mut ctl = attached_with_windows(0, 2);
        let _ = ctl.feed_wire_bytes(b"%window-add @3\n");
        let actions = ctl.feed_wire_bytes(b"%begin 4 4 1\nnope\n%error 4 4 1\n");
        assert!(closed_tabs(&actions).is_empty());
        // A line that does not parse.
        let mut ctl = attached_with_windows(0, 2);
        let _ = ctl.feed_wire_bytes(b"%window-add @3\n");
        let reply = format!("%begin 4 4 1\n@1 0 1 {lay1} w0\nsurprise\n%end 4 4 1\n");
        let actions = ctl.feed_wire_bytes(reply.as_bytes());
        assert!(closed_tabs(&actions).is_empty());
        // A reply with no window in it.
        let mut ctl = attached_with_windows(0, 2);
        let _ = ctl.feed_wire_bytes(b"%window-add @3\n");
        let actions = ctl.feed_wire_bytes(b"%begin 4 4 1\n%end 4 4 1\n");
        assert!(closed_tabs(&actions).is_empty());
        assert_eq!(ctl.all_virtual_tab_ids().len(), 2);
    }

    #[test]
    fn a_listed_window_carries_its_tmux_index() {
        let lay = with_checksum("80x24,0,0,5");
        let listed = parse_list_windows_line(&format!("@3 0 7 {lay} my win")).expect("parsed");
        assert_eq!(listed.window, TmuxWindowId(3));
        assert_eq!(listed.index, 7);
        assert_eq!(listed.name, "my win");
        // The old four-field line (no index) is not a line of this format.
        assert!(parse_list_windows_line(&format!("@3 0 {lay} my win")).is_none());
    }

    #[test]
    fn the_summary_lists_windows_in_tmux_order_with_their_index() {
        let mut ctl = TmuxController::new(None);
        let _ = ctl.feed_wire_bytes(b"\x1bP1000p");
        let (lay_a, lay_b) = (with_checksum("80x24,0,0,5"), with_checksum("80x24,0,0,6"));
        // Window @9 is tmux window 0 and @2 is window 1: the order is the index, not the id.
        let response = format!(
            "%begin 1 1 0\n%end 1 1 0\n%begin 2 2 1\n%end 2 2 1\n%begin 3 3 1\n@9 1 0 {lay_a} first\n@2 0 1 {lay_b} second\n%end 3 3 1\n"
        );
        let _ = ctl.feed_wire_bytes(response.as_bytes());
        let s = ctl.gateway_summary();
        let order: Vec<(u64, Option<u32>)> = s
            .windows
            .iter()
            .map(|w| (w.window.as_u64(), w.index))
            .collect();
        assert_eq!(order, vec![(9, Some(0)), (2, Some(1))]);
        // The list says which window is current until tmux says otherwise with an event.
        assert_eq!(ctl.active_window(), Some(TmuxWindowId(9)));
        let _ = ctl.feed_wire_bytes(format!("%layout-change @2 {lay_b} {lay_b} *\n").as_bytes());
        assert_eq!(ctl.active_window(), Some(TmuxWindowId(2)));
    }

    /// The subscription tmux is asked for on attach (tmux sends no notice for `swap-window`).
    const ORDER_SUBSCRIPTION: &str =
        "refresh-client -B \"nekoterm-order::#{W:#{window_id}.#{window_index} }\"\n";

    /// Answer every command still in flight with an empty `%end` reply.
    fn answer_all(ctl: &mut TmuxController) -> Vec<TmuxUiAction> {
        let mut out = Vec::new();
        for n in 100..100 + ctl.client.pending_command_count() {
            out.extend(
                ctl.feed_wire_bytes(format!("%begin {n} {n} 1\n%end {n} {n} 1\n").as_bytes()),
            );
        }
        out
    }

    /// `attached_with_one_window` plus window `@2` (index 1), listed and answered.
    fn attached_with_two_windows() -> TmuxController {
        let mut ctl = attached_with_one_window();
        let (lay1, lay2) = (with_checksum("80x24,0,0,5"), with_checksum("80x24,0,0,6"));
        let _ = ctl.feed_wire_bytes(b"%window-add @2\n");
        let reply = format!("%begin 4 4 1\n@1 1 0 {lay1} a\n@2 0 1 {lay2} b\n%end 4 4 1\n");
        let _ = ctl.feed_wire_bytes(reply.as_bytes());
        let _ = answer_all(&mut ctl);
        assert_eq!(ctl.client.pending_command_count(), 0);
        ctl
    }

    fn summary_order(ctl: &TmuxController) -> Vec<(u64, Option<u32>)> {
        ctl.gateway_summary()
            .windows
            .iter()
            .map(|w| (w.window.as_u64(), w.index))
            .collect()
    }

    #[test]
    fn attach_subscribes_to_the_window_order() {
        let mut ctl = TmuxController::new(None);
        let wire = wire_of(&ctl.feed_wire_bytes(b"\x1bP1000p"));
        assert!(wire.contains(ORDER_SUBSCRIPTION), "{wire:?}");
        // A second attach on the same controller subscribes again (a new tmux client).
        let _ = ctl.feed_wire_bytes(b"%exit\n");
        let wire = wire_of(&ctl.feed_wire_bytes(b"\x1bP1000p"));
        assert!(wire.contains(ORDER_SUBSCRIPTION), "{wire:?}");
    }

    #[test]
    fn an_error_reply_to_the_subscription_leaves_later_replies_matched() {
        // tmux older than 3.2 has no `refresh-client -B`: it answers `%error`.
        let mut ctl = TmuxController::new(None);
        let _ = ctl.feed_wire_bytes(b"\x1bP1000p");
        let lay = with_checksum("80x24,0,0,5");
        // Replies in the order the commands were sent: attach block, flow control, then every
        // command after it; the subscription fails and the listing still lands on its own reply.
        let wire = ctl.client.pending_command_count();
        assert!(wire >= 3, "flow control, listing and subscription: {wire}");
        let mut replies = String::from("%begin 1 1 0\n%end 1 1 0\n%begin 2 2 1\n%end 2 2 1\n");
        replies.push_str(&format!("%begin 3 3 1\n@1 1 0 {lay} a\n%end 3 3 1\n"));
        replies.push_str("%begin 4 4 1\nunknown flag -B\n%error 4 4 1\n");
        let actions = ctl.feed_wire_bytes(replies.as_bytes());
        assert_eq!(
            ctl.all_virtual_tab_ids().len(),
            1,
            "the listing reply applied"
        );
        assert!(
            !actions.iter().any(|a| matches!(
                a,
                TmuxUiAction::CommandFailed { .. } | TmuxUiAction::Aborted { .. }
            )),
            "a refused subscription is harmless"
        );
        let _ = answer_all(&mut ctl);
        assert_eq!(ctl.client.pending_command_count(), 0);
    }

    #[test]
    fn a_new_window_order_from_tmux_is_listed_and_reorders_the_summary() {
        let mut ctl = attached_with_two_windows();
        assert_eq!(summary_order(&ctl), vec![(1, Some(0)), (2, Some(1))]);
        // `swap-window` sends no notice; the subscription reports the new order.
        let actions =
            ctl.feed_wire_bytes(b"%subscription-changed nekoterm-order $0 - - - : @2.0 @1.1 \n");
        assert!(wire_of(&actions).contains("list-windows -F"));
        let (lay1, lay2) = (with_checksum("80x24,0,0,5"), with_checksum("80x24,0,0,6"));
        let reply = format!("%begin 5 5 1\n@2 0 0 {lay2} b\n@1 1 1 {lay1} a\n%end 5 5 1\n");
        let actions = ctl.feed_wire_bytes(reply.as_bytes());
        assert_eq!(summary_order(&ctl), vec![(2, Some(0)), (1, Some(1))]);
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, TmuxUiAction::ActiveWindowChanged)),
            "the tab row repaints"
        );
        assert_eq!(ctl.all_virtual_tab_ids().len(), 2, "no tab is duplicated");
    }

    #[test]
    fn an_unchanged_or_unrelated_subscription_notice_asks_for_nothing() {
        let mut ctl = attached_with_two_windows();
        for line in [
            // The order the controller already has (the first notice after subscribing).
            "%subscription-changed nekoterm-order $0 - - - : @1.0 @2.1 \n",
            // Another name, another session, a window-scoped notice: not ours.
            "%subscription-changed other $0 - - - : @2.0 @1.1 \n",
            "%subscription-changed nekoterm-order $7 - - - : @2.0 @1.1 \n",
            // Garbage and oversized values never panic and never list.
            "%subscription-changed\n",
            "%subscription-changed nekoterm-order\n",
            "%subscription-changed nekoterm-order $0 - - - :\n",
            "%subscription-changed nekoterm-order $0 - - - : @x.y @1 .2 @3.-1 zz\n",
        ] {
            let actions = ctl.feed_wire_bytes(line.as_bytes());
            assert!(!wire_of(&actions).contains("list-windows"), "{line:?}");
            assert!(
                !actions
                    .iter()
                    .any(|a| matches!(a, TmuxUiAction::Aborted { .. })),
                "{line:?}"
            );
        }
        let long = format!(
            "%subscription-changed nekoterm-order $0 - - - : {}\n",
            "@1.0 ".repeat(20_000)
        );
        let actions = ctl.feed_wire_bytes(long.as_bytes());
        assert!(!wire_of(&actions).contains("list-windows"));
        assert_eq!(summary_order(&ctl), vec![(1, Some(0)), (2, Some(1))]);
    }

    #[test]
    fn a_window_order_with_a_window_more_or_less_is_listed() {
        // A window the controller has not heard of (a link or move that sent no window event).
        let mut ctl = attached_with_two_windows();
        let actions = ctl
            .feed_wire_bytes(b"%subscription-changed nekoterm-order $0 - - - : @1.0 @2.1 @9.2 \n");
        assert_eq!(wire_of(&actions).matches("list-windows").count(), 1);
        // A window it knows that the order no longer names.
        let mut ctl = attached_with_two_windows();
        let actions =
            ctl.feed_wire_bytes(b"%subscription-changed nekoterm-order $0 - - - : @1.0 \n");
        assert_eq!(wire_of(&actions).matches("list-windows").count(), 1);
    }

    #[test]
    fn a_burst_of_order_notices_shares_one_listing() {
        let mut ctl = attached_with_two_windows();
        let first =
            ctl.feed_wire_bytes(b"%subscription-changed nekoterm-order $0 - - - : @2.0 @1.1 \n");
        assert_eq!(wire_of(&first).matches("list-windows").count(), 1);
        // Its reply has not come: a further change waits for it (one more listing follows).
        let again =
            ctl.feed_wire_bytes(b"%subscription-changed nekoterm-order $0 - - - : @1.0 @2.1 \n");
        assert_eq!(wire_of(&again).matches("list-windows").count(), 0);
    }

    #[test]
    fn settings_mode_defaults_to_ask_and_round_trips() {
        let mut s = AppSettings::default();
        assert_eq!(mode(&s), TmuxCcMode::Ask);

        set_mode(&mut s, TmuxCcMode::Off);
        assert_eq!(mode(&s), TmuxCcMode::Off);
        assert_eq!(s.extra.get(SETTING_KEY), Some(&serde_json::json!("off")));

        set_mode(&mut s, TmuxCcMode::Auto);
        assert_eq!(mode(&s), TmuxCcMode::Auto);
        assert_eq!(s.extra.get(SETTING_KEY), Some(&serde_json::json!("auto")));

        set_mode(&mut s, TmuxCcMode::Ask);
        assert_eq!(mode(&s), TmuxCcMode::Ask);
        assert!(!s.extra.contains_key(SETTING_KEY));
    }

    #[test]
    fn layout_ast_converts_to_normalized_panes_layout() {
        let p0 = PaneId::alloc();
        let p1 = PaneId::alloc();
        let p2 = PaneId::alloc();
        let p3 = PaneId::alloc();
        let map: HashMap<TmuxPaneId, PaneId> = [
            (TmuxPaneId(0), p0),
            (TmuxPaneId(1), p1),
            (TmuxPaneId(2), p2),
            (TmuxPaneId(3), p3),
        ]
        .into_iter()
        .collect();

        // Single pane.
        let single = parse_layout("b25d,80x24,0,0,0").expect("single");
        let l = tmux_layout_to_panes_layout(&single.root, &map).expect("converted");
        assert_eq!(l, Layout::Leaf(p0));
        assert!(l.check().is_ok());

        // Nested H -> (p0, V -> (p1, p2)).
        let nested =
            parse_layout("adc3,159x48,0,0{79x48,0,0,0,79x48,80,0[79x24,80,0,1,79x23,80,25,2]}")
                .expect("nested");
        let l = tmux_layout_to_panes_layout(&nested.root, &map).expect("converted");
        assert!(l.check().is_ok(), "layout invariants must hold: {l:?}");
        assert_eq!(l.leaves(), vec![p0, p1, p2]);
        let Layout::Split { axis, children } = &l else {
            panic!("expected root split");
        };
        assert_eq!(*axis, Axis::Horizontal);
        assert_eq!(children.len(), 2);
        assert!((children[0].1 - 0.5).abs() < 1e-4);
        assert!((children[1].1 - 0.5).abs() < 1e-4);

        // Same-axis nested split in tmux gets merged cleanly by `Layout::normalize()`.
        let same_axis_body = "120x24,0,0{40x24,0,0,0,79x24,41,0{39x24,41,0,1,39x24,81,0,2}}";
        let same_axis = parse_layout(&with_checksum(same_axis_body)).expect("same axis");
        let l = tmux_layout_to_panes_layout(&same_axis.root, &map).expect("converted");
        assert!(l.check().is_ok(), "same-axis splits must normalize: {l:?}");
        let Layout::Split { axis, children } = &l else {
            panic!("expected merged horizontal split");
        };
        assert_eq!(*axis, Axis::Horizontal);
        assert_eq!(children.len(), 3);
        let sum: f32 = children.iter().map(|(_, r)| *r).sum();
        assert!((sum - 1.0).abs() < 1e-4);

        // 4-pane grid.
        let grid_body = "100x40,0,0[100x20,0,0{50x20,0,0,0,49x20,51,0,1},100x19,0,21{50x19,0,21,2,49x19,51,21,3}]";
        let grid = parse_layout(&with_checksum(grid_body)).expect("grid");
        let l = tmux_layout_to_panes_layout(&grid.root, &map).expect("converted");
        assert!(l.check().is_ok());
        assert_eq!(l.leaves(), vec![p0, p1, p2, p3]);
    }

    #[test]
    fn pre_layout_output_buffers_with_per_pane_and_pane_count_bounds() {
        // 1. Per-pane byte cap keeps newest bytes and evicts oldest.
        let mut buf = PreLayoutBuffer::with_limits(2, 8);
        buf.push(TmuxPaneId(1), b"abcd");
        buf.push(TmuxPaneId(1), b"efghij"); // total 10 > 8 -> keeps "cdefghij"
        assert_eq!(
            buf.take(TmuxPaneId(1)).as_deref(),
            Some(b"cdefghij".as_slice())
        );
        assert_eq!(buf.take(TmuxPaneId(1)), None);

        // 2. Pane count cap evicts oldest unknown pane.
        buf.push(TmuxPaneId(1), b"one");
        buf.push(TmuxPaneId(2), b"two");
        buf.push(TmuxPaneId(3), b"three"); // evicts pane 1
        assert_eq!(buf.pane_count(), 2);
        assert_eq!(buf.take(TmuxPaneId(1)), None);
        assert_eq!(buf.take(TmuxPaneId(2)).as_deref(), Some(b"two".as_slice()));
        assert_eq!(
            buf.take(TmuxPaneId(3)).as_deref(),
            Some(b"three".as_slice())
        );

        // 3. End-to-end through TmuxController: %output before %layout-change is delivered once introduced.
        let mut ctl = TmuxController::new(None);
        let lay7 = with_checksum("80x24,0,0,7");
        let wire = format!(
            "\x1bP1000p%output %7 early-hello\\015\\012\n%layout-change @1 {lay7} {lay7} *\n"
        );
        let actions = ctl.feed_wire_bytes(wire.as_bytes());
        let mut added = actions.into_iter().find_map(|a| match a {
            TmuxUiAction::WindowSynced { added_panes, .. } => Some(added_panes),
            _ => None,
        });
        let mut pane = added.take().expect("synced").pop().expect("pane %7");
        assert_eq!(
            ctl.tmux_pane_for(pane.pane_id).map(|(_, p)| p),
            Some(TmuxPaneId(7))
        );
        assert_eq!(
            pane.connected.events.try_recv(),
            Some(SessionEvent::Output(Bytes::from_static(b"early-hello\r\n")))
        );
    }

    #[test]
    fn resize_debounces_deduplicates_and_suppresses_during_inbound_layout_apply() {
        let mut ctl = TmuxController::new(None);
        let t0 = Instant::now();
        let wire = "\x1bP1000p%layout-change @1 b25d,80x24,0,0,0 b25d,80x24,0,0,0 *\n";
        let _ = ctl.feed_wire_bytes(wire.as_bytes());

        // Same size tmux just reported (80x24) is deduplicated -> no resize queued.
        assert!(!ctl.request_resize(TmuxWindowId(1), 80, 24, t0));
        assert!(ctl.flush_due_resizes(t0 + RESIZE_DEBOUNCE).is_empty());

        // While applying an inbound layout, even a different size is suppressed.
        ctl.set_applying_inbound_layout(true);
        assert!(!ctl.request_resize(TmuxWindowId(1), 120, 40, t0));
        ctl.set_applying_inbound_layout(false);

        // User resizes to 100x30 then 120x40 within debounce window -> only 120x40 sent after 150ms.
        assert!(ctl.request_resize(TmuxWindowId(1), 100, 30, t0));
        assert!(ctl.request_resize(TmuxWindowId(1), 120, 40, t0 + Duration::from_millis(50)));
        // Before 150ms from last resize: nothing sent yet.
        assert!(
            ctl.flush_due_resizes(t0 + Duration::from_millis(180))
                .is_empty()
        );
        // After 150ms from last resize: sent once.
        let out = ctl.flush_due_resizes(t0 + Duration::from_millis(200));
        assert_eq!(
            String::from_utf8_lossy(&out),
            "refresh-client -C @1:120x40\n"
        );

        // Requesting the same 120x40 again is deduplicated -> nothing sent.
        assert!(!ctl.request_resize(TmuxWindowId(1), 120, 40, t0 + Duration::from_millis(210)));
        assert!(
            ctl.flush_due_resizes(t0 + Duration::from_millis(400))
                .is_empty()
        );
    }

    #[test]
    fn noisy_pane_pause_continue_flow_control_never_starves_sibling_pane() {
        let mut ctl = TmuxController::new(None);
        // Tight per-pane limits for deterministic backpressure testing: cap=4 chunks, low_water=1.
        ctl.set_channel_limits_for_test(4, 2048, 1);

        let body = "160x24,0,0{80x24,0,0,1,79x24,81,0,2}";
        let layout_str = with_checksum(body);
        let init = format!("\x1bP1000p%layout-change @1 {layout_str} {layout_str} *\n");
        let actions = ctl.feed_wire_bytes(init.as_bytes());
        let mut panes = actions
            .into_iter()
            .find_map(|a| match a {
                TmuxUiAction::WindowSynced { added_panes, .. } => Some(added_panes),
                _ => None,
            })
            .expect("synced");
        let mut pane2 = panes.pop().expect("pane %2");
        let mut pane1 = panes.pop().expect("pane %1");
        assert_eq!(
            ctl.tmux_pane_for(pane1.pane_id).map(|(_, p)| p),
            Some(TmuxPaneId(1))
        );
        assert_eq!(
            ctl.tmux_pane_for(pane2.pane_id).map(|(_, p)| p),
            Some(TmuxPaneId(2))
        );

        // Flood pane %1 past its 4-chunk / 2048-byte limit.
        let chunk = "x".repeat(600);
        let mut flood = String::new();
        for _ in 0..10 {
            flood.push_str(&format!("%output %1 {chunk}\n"));
        }
        // Sibling pane %2 still receives its message immediately without blocking or drops!
        flood.push_str("%output %2 sibling-ok\n");
        // Server pauses noisy pane %1.
        flood.push_str("%pause %1\n");

        let actions = ctl.feed_wire_bytes(flood.as_bytes());
        // No continue sent yet because pane %1's queue is above low_water (=1).
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, TmuxUiAction::Outbound(b) if String::from_utf8_lossy(b).contains("continue"))),
            "continue must wait until noisy pane drains"
        );

        // Sibling pane %2 received its data unstarved.
        assert_eq!(
            pane2.connected.events.try_recv(),
            Some(SessionEvent::Output(Bytes::from_static(b"sibling-ok")))
        );

        // Drain pane %1 down to low_water -> triggers `refresh-client -A %1:continue`.
        let mut drained = 0;
        while pane1.connected.events.try_recv().is_some() {
            drained += 1;
        }
        assert!(drained > 0);
        let out = ctl.drain_pane_cmds();
        assert_eq!(
            String::from_utf8_lossy(&out),
            "refresh-client -A %1:continue\n"
        );

        // Server sends %continue %1 -> pause state clears cleanly.
        let _ = ctl.feed_wire_bytes(b"%continue %1\n");
        assert_eq!(ctl.gateway_summary().paused_panes, 0);
    }

    #[test]
    fn initial_attach_hydrates_windows_and_octal_capture_pane() {
        let mut ctl = TmuxController::new(None);
        // Step 1: Enter control mode -> queues pause-after=2 and list-windows.
        let actions = ctl.feed_wire_bytes(b"\x1bP1000p");
        let outbound = actions
            .into_iter()
            .find_map(|a| match a {
                TmuxUiAction::Outbound(b) => Some(String::from_utf8_lossy(&b).into_owned()),
                _ => None,
            })
            .expect("initial outbound commands");
        assert!(outbound.contains("refresh-client -f pause-after=2,!read-only\n"));
        assert!(outbound.contains("list-windows -F"));

        // Step 2: Implicit initial attach block (flags=0), then flow-control reply (flags=1),
        // then list-windows reply (flags=1).
        let lay5 = with_checksum("80x24,0,0,5");
        let response = format!(
            "%begin 1 1 0\n%end 1 1 0\n%begin 2 2 1\n%end 2 2 1\n%begin 3 3 1\n@1 1 0 {lay5} main shell\n%end 3 3 1\n%begin 9 9 1\n%end 9 9 1\n"
        );
        let actions = ctl.feed_wire_bytes(response.as_bytes());
        let mut pane5 = None;
        let mut capture_sent = false;
        for a in actions {
            match a {
                TmuxUiAction::WindowSynced {
                    window,
                    name,
                    mut added_panes,
                    active,
                    ..
                } => {
                    assert_eq!(window, TmuxWindowId(1));
                    assert_eq!(name, "main shell");
                    assert!(active);
                    pane5 = added_panes.pop();
                }
                TmuxUiAction::Outbound(b) => {
                    let s = String::from_utf8_lossy(&b);
                    if s.contains("capture-pane -p -e -C -t %5 -S -500") {
                        capture_sent = true;
                    }
                }
                _ => {}
            }
        }
        assert!(capture_sent, "must request bounded capture-pane for %5");
        let mut pane5 = pane5.expect("pane %5 created");

        // Step 3: the cursor query's reply, then the capture-pane reply with octal-escaped ANSI
        // SGR colour. The cursor is on the second line, past its end: tmux's capture drops the
        // trailing blank a prompt ends with.
        let cap = "%begin 4 4 1\n6 1 3\n%end 4 4 1\n\
                   %begin 5 5 1\n\\033[32mhello\\033[0m\nworld\n\n%end 5 5 1\n";
        let _ = ctl.feed_wire_bytes(cap.as_bytes());
        assert_eq!(
            pane5.connected.events.try_recv(),
            Some(SessionEvent::Output(Bytes::from_static(
                b"\x1b[32mhello\x1b[0m\r\nworld"
            )))
        );
        assert_eq!(
            pane5.connected.events.try_recv(),
            Some(SessionEvent::Output(Bytes::from_static(b"\x1b[7G"))),
            "the cursor goes to tmux's column, one past the captured text"
        );
    }

    #[test]
    fn the_hydrated_cursor_follows_tmux_and_not_the_end_of_the_captured_text() {
        let lines = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let at = |x, y, height| PaneCursor { x, y, height };
        // `~$ ` captured as `~$`, cursor at column 3 of row 0 of a 3-row pane.
        assert_eq!(
            capture_cursor_fix(&lines(&["~$", "", ""]), at(3, 0, 3)),
            b"\x1b[4G"
        );
        // Two history lines above a 2-row screen; the cursor on the blank row under the text.
        assert_eq!(
            capture_cursor_fix(&lines(&["h1", "h2", "out", ""]), at(0, 1, 2)),
            b"\r\n\x1b[1G"
        );
        // The cursor above the last written line (a full-screen program's status line).
        assert_eq!(
            capture_cursor_fix(&lines(&["a", "b", "status"]), at(2, 0, 3)),
            b"\x1b[2A\x1b[3G"
        );
        // A blank screen: nothing was written, so the position is absolute.
        assert_eq!(
            capture_cursor_fix(&lines(&["", ""]), at(4, 1, 2)),
            b"\x1b[2;5H"
        );
        assert_eq!(PaneCursor::parse(&lines(&["3 0 24"])), Some(at(3, 0, 24)));
        assert_eq!(PaneCursor::parse(&lines(&["3 24 24"])), None);
        assert_eq!(PaneCursor::parse(&lines(&["x 0 24"])), None);
        assert_eq!(PaneCursor::parse(&[]), None);
    }

    #[test]
    fn abrupt_gateway_disconnect_closes_every_virtual_pane_and_clears_maps() {
        let mut ctl = TmuxController::new(None);
        let body = "160x24,0,0{80x24,0,0,1,79x24,81,0,2}";
        let layout_str = with_checksum(body);
        let init = format!("\x1bP1000p%layout-change @1 {layout_str} {layout_str} *\n");
        let actions = ctl.feed_wire_bytes(init.as_bytes());
        let mut panes = actions
            .into_iter()
            .find_map(|a| match a {
                TmuxUiAction::WindowSynced { added_panes, .. } => Some(added_panes),
                _ => None,
            })
            .expect("synced");
        let mut p2 = panes.pop().expect("p2");
        let mut p1 = panes.pop().expect("p1");

        // Typing into p1 encodes send-keys -H.
        assert!(p1.connected.session.typed(b"ls\r"));
        let typed_wire = ctl.drain_pane_cmds();
        assert_eq!(
            String::from_utf8_lossy(&typed_wire),
            "send-keys -H -t %1 6c 73 0d\n"
        );

        // Abrupt SSH disconnect (no %exit arrived).
        let torn = ctl.on_gateway_disconnected(&SessionEnd::Lost("network reset".into()));
        assert_eq!(torn.len(), 1);
        assert_eq!(torn[0].pane_ids.len(), 2);

        // Both virtual EventSources receive SessionEnd::Lost and then None.
        assert_eq!(
            p1.connected.events.recv(),
            Some(SessionEvent::End(SessionEnd::Lost("network reset".into())))
        );
        assert_eq!(p1.connected.events.recv(), None);
        assert_eq!(
            p2.connected.events.recv(),
            Some(SessionEvent::End(SessionEnd::Lost("network reset".into())))
        );
        assert_eq!(p2.connected.events.recv(), None);

        // Further writes are refused cleanly and all controller maps are empty.
        assert!(!p1.connected.session.typed(b"after"));
        assert!(ctl.all_virtual_tab_ids().is_empty());
        assert_eq!(ctl.gateway_summary().total_panes, 0);
        assert!(!ctl.is_active());
    }

    #[test]
    fn detach_sends_detach_client_and_never_kills_remote_panes() {
        let mut ctl = TmuxController::new(None);
        let _ = ctl
            .feed_wire_bytes(b"\x1bP1000p%layout-change @1 b25d,80x24,0,0,0 b25d,80x24,0,0,0 *\n");
        let (wire, torn) = ctl.detach();
        assert_eq!(String::from_utf8_lossy(&wire), "detach-client\n");
        assert!(!String::from_utf8_lossy(&wire).contains("kill-pane"));
        assert_eq!(torn.len(), 1);
        assert!(ctl.all_virtual_tab_ids().is_empty());
    }

    #[test]
    fn inherited_security_preserves_private_prod_env_and_observe() {
        let prod_env = crate::prod_shield::PaneEnv {
            is_production: true,
            label_id: Some("production".into()),
            label_name: Some("Production".into()),
        };
        let sec = TmuxInheritedSecurity::from_gateway(true, &prod_env, true);
        assert!(sec.private);
        assert!(sec.is_production);
        assert_eq!(sec.env_label.as_deref(), Some("production"));
        assert!(sec.observe);
    }

    #[test]
    fn large_capture_pane_never_drops_and_live_output_during_capture_flushes_in_order() {
        let mut ctl = TmuxController::new(None);
        let _ = ctl.feed_wire_bytes(b"\x1bP1000p");

        // Pre-layout output arrives before list-windows creates %5; on ok capture it must be
        // superseded by capture-pane rather than duplicated ahead of scrollback.
        let lay5 = with_checksum("80x24,0,0,5");
        let list_reply = format!(
            "%output %5 stale-pre\n%begin 1 1 0\n%end 1 1 0\n%begin 2 2 1\n%end 2 2 1\n%begin 3 3 1\n@1 1 0 {lay5} work\n%end 3 3 1\n%begin 9 9 1\n%end 9 9 1\n"
        );
        let actions = ctl.feed_wire_bytes(list_reply.as_bytes());
        let mut pane5 = actions
            .into_iter()
            .find_map(|a| match a {
                TmuxUiAction::WindowSynced {
                    mut added_panes, ..
                } => added_panes.pop(),
                _ => None,
            })
            .expect("pane %5");

        // Live %output arrives WHILE capture-pane is still in flight -> must buffer, NOT deliver yet.
        let _ = ctl.feed_wire_bytes(b"%output %5 LIVE_AFTER_CAPTURE\n");
        assert_eq!(
            pane5.connected.events.try_recv(),
            None,
            "live %output must wait for in-flight capture-pane so screen order is preserved"
        );

        // Send a > 300 KiB capture-pane response (exceeding PANE_CHANNEL_MAX_BYTES = 256 KiB).
        // The cursor query's reply comes first.
        let mut cap = String::from("%begin 4 4 1\n0 0 24\n%end 4 4 1\n%begin 5 5 1\n");
        for i in 0..3500 {
            cap.push_str(&format!("line-{i:04}-"));
            cap.push_str(&"a".repeat(90));
            cap.push('\n');
        }
        cap.push_str("BOTTOM_PROMPT$\n%end 5 5 1\n");
        let _ = ctl.feed_wire_bytes(cap.as_bytes());

        // Drain all chunks from pane5 and verify:
        // 1. Captured bytes fit inside PANE_CHANNEL_MAX_BYTES without silent 100% drop.
        // 2. Trailing live screen ("BOTTOM_PROMPT$") is preserved, NOT truncated away.
        // 3. Stale pre-layout bytes were discarded on successful capture.
        // 4. Live output ("LIVE_AFTER_CAPTURE") appears strictly AFTER "BOTTOM_PROMPT$".
        let mut received = Vec::new();
        while let Some(SessionEvent::Output(b)) = pane5.connected.events.try_recv() {
            received.extend_from_slice(&b);
        }
        let text = String::from_utf8_lossy(&received);
        assert!(
            !text.is_empty(),
            "oversized capture-pane must never drop 100%"
        );
        assert!(
            received.len() <= PANE_CHANNEL_MAX_BYTES,
            "capture + tail must stay within channel byte budget"
        );
        assert!(
            !text.contains("stale-pre"),
            "pre-layout bytes must be discarded when capture-pane succeeds"
        );
        let prompt_pos = text
            .find("BOTTOM_PROMPT$")
            .expect("trailing live screen must be preserved");
        let live_pos = text
            .find("LIVE_AFTER_CAPTURE")
            .expect("live %output arriving during capture RTT must be delivered");
        assert!(
            live_pos > prompt_pos,
            "live %output must flush strictly AFTER captured scrollback"
        );
    }

    #[test]
    fn failed_capture_pane_falls_back_to_pre_layout_and_live_tail() {
        let mut ctl = TmuxController::new(None);
        let _ = ctl.feed_wire_bytes(b"\x1bP1000p");
        let lay5 = with_checksum("80x24,0,0,5");
        let list_reply = format!(
            "%output %5 pre-buf\n%begin 1 1 0\n%end 1 1 0\n%begin 2 2 1\n%end 2 2 1\n%begin 3 3 1\n@1 1 0 {lay5} work\n%end 3 3 1\n%begin 9 9 1\n%end 9 9 1\n"
        );
        let actions = ctl.feed_wire_bytes(list_reply.as_bytes());
        let mut pane5 = actions
            .into_iter()
            .find_map(|a| match a {
                TmuxUiAction::WindowSynced {
                    mut added_panes, ..
                } => added_panes.pop(),
                _ => None,
            })
            .expect("pane %5");

        let _ = ctl.feed_wire_bytes(b"%output %5 -live-tail\n");
        let _ = ctl.feed_wire_bytes(
            b"%begin 4 4 1\n3 0 24\n%end 4 4 1\n%begin 5 5 1\ncapture failed\n%error 5 5 1\n",
        );

        let mut received = Vec::new();
        while let Some(SessionEvent::Output(b)) = pane5.connected.events.try_recv() {
            received.extend_from_slice(&b);
        }
        assert_eq!(received, b"pre-buf-live-tail");

        // Subsequent live output flows directly again (hydrating_tails entry was removed).
        let _ = ctl.feed_wire_bytes(b"%output %5 -next\n");
        assert_eq!(
            pane5.connected.events.try_recv(),
            Some(SessionEvent::Output(Bytes::from_static(b"-next")))
        );
    }

    #[test]
    fn flow_control_retries_continue_after_too_many_inflight_commands() {
        let mut ctl = TmuxController::new(None);
        let lay1 = with_checksum("80x24,0,0,1");
        let init = format!("\x1bP1000p%layout-change @1 {lay1} {lay1} *\n");
        let _ = ctl.feed_wire_bytes(init.as_bytes());

        // Fill the client's 256 in-flight command queue completely (2 commands already queued on attach).
        for _ in 0..260 {
            let _ = ctl.client.send_keys(TmuxPaneId(1), b"a");
        }
        let _ = ctl.client.take_outbound();
        assert_eq!(
            ctl.client.continue_pane(TmuxPaneId(1)),
            Err(TmuxError::TooManyInflightCommands { limit: 256 })
        );

        // Server sends %pause %1 while in-flight queue is full -> must queue retry, NOT mark continue_sent!
        let actions = ctl.feed_wire_bytes(b"%pause %1\n");
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, TmuxUiAction::Outbound(_))),
            "cannot emit continue while in-flight queue is full"
        );
        assert!(!ctl.continue_sent.contains(&TmuxPaneId(1)));
        assert!(ctl.retry_continue.contains(&TmuxPaneId(1)));

        // One CommandResponse frees an in-flight slot -> retry_continue flushes `refresh-client -A %1:continue`.
        let actions = ctl.feed_wire_bytes(b"%begin 1 1 0\n%end 1 1 0\n%begin 2 2 1\n%end 2 2 1\n");
        let outbound = actions
            .into_iter()
            .find_map(|a| match a {
                TmuxUiAction::Outbound(b) => Some(String::from_utf8_lossy(&b).into_owned()),
                _ => None,
            })
            .expect("continue must flush once an in-flight command completes");
        assert_eq!(outbound, "refresh-client -A %1:continue\n");
        assert!(ctl.continue_sent.contains(&TmuxPaneId(1)));
        assert!(!ctl.retry_continue.contains(&TmuxPaneId(1)));
    }

    #[test]
    fn clamped_layout_echo_does_not_oscillate_and_staggered_multi_window_resizes_keep_deadline() {
        let mut ctl = TmuxController::new(None);
        let t0 = Instant::now();
        let lay1 = with_checksum("80x24,0,0,1");
        let lay2 = with_checksum("80x24,0,0,2");
        let init = format!(
            "\x1bP1000p%layout-change @1 {lay1} {lay1} *\n%layout-change @2 {lay2} {lay2} -\n"
        );
        let _ = ctl.feed_wire_bytes(init.as_bytes());

        // User resizes @1 to 120x40 at t0, and @2 to 100x30 at t0 + 80ms.
        assert!(ctl.request_resize(TmuxWindowId(1), 120, 40, t0));
        assert!(ctl.request_resize(TmuxWindowId(2), 100, 30, t0 + Duration::from_millis(80)));

        // At t0 + 150ms, @1 flushes while @2's deadline remains pending in `next_resize_deadline`.
        let out1 = ctl.flush_due_resizes(t0 + RESIZE_DEBOUNCE);
        assert_eq!(
            String::from_utf8_lossy(&out1),
            "refresh-client -C @1:120x40\n"
        );
        assert_eq!(
            ctl.next_resize_deadline(),
            Some(t0 + Duration::from_millis(80) + RESIZE_DEBOUNCE),
            "later window's deadline must stay scheduled for timer re-arming"
        );

        // Server clamps @1 to 80x40 (e.g. smaller co-attached client) and echoes %layout-change.
        let clamped = with_checksum("80x40,0,0,1");
        let _ =
            ctl.feed_wire_bytes(format!("%layout-change @1 {clamped} {clamped} *\n").as_bytes());
        // Next layout pass still sees our viewport is 120x40 -> must NOT re-send 120x40!
        assert!(
            !ctl.request_resize(TmuxWindowId(1), 120, 40, t0 + Duration::from_millis(200)),
            "clamped server echo must not overwrite last_sent_size and cause resize oscillation"
        );

        // At t0 + 230ms, @2 flushes cleanly and no deadline remains.
        let out2 = ctl.flush_due_resizes(t0 + Duration::from_millis(230));
        assert_eq!(
            String::from_utf8_lossy(&out2),
            "refresh-client -C @2:100x30\n"
        );
        assert_eq!(ctl.next_resize_deadline(), None);
    }

    #[test]
    fn session_changed_switch_tears_down_old_windows_and_lists_new_session() {
        let mut ctl = TmuxController::new(None);
        let lay1 = with_checksum("80x24,0,0,1");
        let init =
            format!("\x1bP1000p%session-changed $0 alpha\n%layout-change @1 {lay1} {lay1} *\n");
        let _ = ctl.feed_wire_bytes(init.as_bytes());
        assert_eq!(ctl.all_virtual_tab_ids().len(), 1);

        // Switching to session $1 tears down @1 cleanly and sends list-windows for $1.
        let actions = ctl.feed_wire_bytes(b"%session-changed $1 beta\n");
        let mut torn_count = 0;
        let mut listed = false;
        for a in actions {
            match a {
                TmuxUiAction::SessionChanged { torn_down } => torn_count = torn_down.len(),
                TmuxUiAction::Outbound(b)
                    if String::from_utf8_lossy(&b).contains("list-windows -F") =>
                {
                    listed = true;
                }
                _ => {}
            }
        }
        assert_eq!(torn_count, 1, "old session windows must be torn down");
        assert!(listed, "session switch must re-query list-windows");
        assert!(ctl.all_virtual_tab_ids().is_empty());
        assert!(ctl.is_active(), "session switch keeps control mode active");
    }

    #[test]
    fn cross_window_pane_move_allocates_unique_local_pane_and_cleans_old_window() {
        let mut ctl = TmuxController::new(None);
        let lay1 = with_checksum("160x24,0,0{80x24,0,0,1,79x24,81,0,2}");
        let lay2 = with_checksum("80x24,0,0,3");
        let init = format!(
            "\x1bP1000p%layout-change @1 {lay1} {lay1} *\n%layout-change @2 {lay2} {lay2} -\n"
        );
        let _ = ctl.feed_wire_bytes(init.as_bytes());
        let old_p2 = ctl.pane_to_local[&TmuxPaneId(2)];

        // `%2` moves from `@1` into `@2` (`join-pane`) and `@2`'s layout-change arrives BEFORE `@1`'s.
        let lay2_moved = with_checksum("160x24,0,0{80x24,0,0,3,79x24,81,0,2}");
        let actions2 = ctl
            .feed_wire_bytes(format!("%layout-change @2 {lay2_moved} {lay2_moved} -\n").as_bytes());
        let mut new_p2 = None;
        for a in actions2 {
            if let TmuxUiAction::WindowSynced {
                layout,
                added_panes,
                ..
            } = a
            {
                assert!(layout.check().is_ok());
                assert!(
                    !layout.leaves().contains(&old_p2),
                    "must not duplicate old PaneId"
                );
                new_p2 = added_panes.first().map(|p| p.pane_id);
            }
        }
        let new_p2 = new_p2.expect("moved pane must allocate a fresh local PaneId");
        assert_ne!(new_p2, old_p2);

        // Now `@1`'s layout-change arrives without `%2` -> `@1` removes `old_p2` cleanly.
        let lay1_after = with_checksum("80x24,0,0,1");
        let actions1 = ctl
            .feed_wire_bytes(format!("%layout-change @1 {lay1_after} {lay1_after} *\n").as_bytes());
        let leaves = actions1
            .into_iter()
            .find_map(|a| match a {
                TmuxUiAction::WindowSynced { layout, .. } => Some(layout.leaves()),
                _ => None,
            })
            .expect("window @1 synced");
        assert!(!leaves.contains(&old_p2), "the moved pane leaves @1's tab");
        assert!(
            !ctl.owns_local_pane(old_p2),
            "no mirror of the old pane is kept"
        );
    }

    /// Attach a one-pane window `%1` and return its `NewTmuxPane` (the attach replies are consumed
    /// so the in-flight queue starts empty).
    fn attach_one_pane() -> (TmuxController, NewTmuxPane) {
        let mut ctl = TmuxController::new(None);
        let lay1 = with_checksum("80x24,0,0,1");
        let init = format!("\x1bP1000p%layout-change @1 {lay1} {lay1} *\n");
        let actions = ctl.feed_wire_bytes(init.as_bytes());
        let pane = actions
            .into_iter()
            .find_map(|a| match a {
                TmuxUiAction::WindowSynced { added_panes, .. } => Some(added_panes),
                _ => None,
            })
            .expect("synced")
            .pop()
            .expect("pane %1");
        // Answer every attach-time command (refresh-client, list-windows, capture-pane).
        let mut replies = String::new();
        for n in 0..ctl.client.pending_command_count() {
            replies.push_str(&format!("%begin {n} {n} 1\n%end {n} {n} 1\n"));
        }
        let _ = ctl.feed_wire_bytes(replies.as_bytes());
        assert_eq!(ctl.client.pending_command_count(), 0);
        (ctl, pane)
    }

    /// Decode the bytes carried by every `send-keys -H -t %<pane>` line in `wire`, in order.
    fn decode_send_keys(wire: &str, pane: &str) -> Vec<u8> {
        let prefix = format!("send-keys -H -t {pane}");
        let mut out = Vec::new();
        for line in wire.lines() {
            if let Some(rest) = line.strip_prefix(&prefix) {
                for hex in rest.split_whitespace() {
                    out.push(u8::from_str_radix(hex, 16).expect("hex byte"));
                }
            }
        }
        out
    }

    /// Answer every in-flight command with `%begin/%end` until the controller goes idle, and
    /// collect all send-keys bytes emitted along the way (starting with `first`).
    fn pump_until_idle(ctl: &mut TmuxController, first: Vec<u8>, pane: &str) -> Vec<u8> {
        let mut got = decode_send_keys(&String::from_utf8_lossy(&first), pane);
        let mut n = 1000u32;
        for _ in 0..10_000 {
            let pending = ctl.client.pending_command_count();
            if pending == 0 {
                break;
            }
            let mut replies = String::new();
            for _ in 0..pending {
                n += 1;
                replies.push_str(&format!("%begin {n} {n} 1\n%end {n} {n} 1\n"));
            }
            let mut wire = Vec::new();
            for a in ctl.feed_wire_bytes(replies.as_bytes()) {
                if let TmuxUiAction::Outbound(b) = a {
                    wire.extend_from_slice(&b);
                }
            }
            got.extend(decode_send_keys(&String::from_utf8_lossy(&wire), pane));
        }
        got
    }

    #[test]
    fn large_paste_beyond_inflight_cap_is_queued_not_dropped() {
        let (mut ctl, pane) = attach_one_pane();
        // 80 KiB needs 320 send-keys chunks, more than MAX_INFLIGHT_COMMANDS (256).
        let paste: Vec<u8> = (0..80 * 1024).map(|i| (i % 251) as u8).collect();
        pane.connected.session.write(&paste);
        let first = ctl.drain_pane_cmds();
        assert!(!first.is_empty());
        let got = pump_until_idle(&mut ctl, first, "%1");
        assert_eq!(got.len(), paste.len(), "every byte must go out");
        assert!(got == paste, "bytes must go out in order");
        assert!(ctl.take_notices().is_empty());
    }

    #[test]
    fn typing_while_queue_is_backed_up_keeps_byte_order() {
        let (mut ctl, pane) = attach_one_pane();
        let mut want = Vec::new();
        for i in 0..40u8 {
            let chunk = vec![i; 4000];
            pane.connected.session.write(&chunk);
            want.extend_from_slice(&chunk);
        }
        let first = ctl.drain_pane_cmds();
        let got = pump_until_idle(&mut ctl, first, "%1");
        assert!(got == want, "typed bytes must keep their order");
    }

    #[test]
    fn input_beyond_queue_bound_is_dropped_with_explicit_action() {
        let (mut ctl, pane) = attach_one_pane();
        let big = vec![b'x'; MAX_PENDING_INPUT_BYTES / 2 + 1];
        pane.connected.session.write(&big);
        pane.connected.session.write(&big);
        let _ = ctl.drain_pane_cmds();
        let dropped: Vec<_> = ctl
            .take_notices()
            .iter()
            .filter_map(|a| match a {
                TmuxUiAction::InputDropped { pane, bytes } => Some((*pane, *bytes)),
                _ => None,
            })
            .collect();
        assert_eq!(dropped, vec![(TmuxPaneId(1), big.len())]);
    }

    #[test]
    fn split_window_error_reply_surfaces_command_failed() {
        let (mut ctl, _pane) = attach_one_pane();
        let out = ctl.split_window(TmuxPaneId(1), TmuxSplitAxis::Horizontal);
        assert!(String::from_utf8_lossy(&out).starts_with("split-window"));
        let actions = ctl.feed_wire_bytes(
            b"%begin 9 9 1\ncreate pane failed: \x1b[31mno space\x07 for new pane\n%error 9 9 1\n",
        );
        let failed: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                TmuxUiAction::CommandFailed { what, message } => Some((*what, message.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(failed.len(), 1, "one CommandFailed expected");
        assert_eq!(failed[0].0, "split pane");
        assert!(failed[0].1.contains("no space"));
        assert!(
            !failed[0].1.chars().any(char::is_control),
            "{:?}",
            failed[0].1
        );
    }

    #[test]
    fn user_command_ok_reply_is_silent_and_unqueueable_command_is_reported() {
        let (mut ctl, _pane) = attach_one_pane();
        let _ = ctl.select_window(TmuxWindowId(1));
        let actions = ctl.feed_wire_bytes(b"%begin 9 9 1\n%end 9 9 1\n");
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, TmuxUiAction::CommandFailed { .. }))
        );
        // Fill the in-flight queue so the next command cannot even be queued.
        for _ in 0..MAX_INFLIGHT_COMMANDS {
            let _ = ctl.client.send_keys(TmuxPaneId(1), b"a");
        }
        let _ = ctl.client.take_outbound();
        let out = ctl.new_window();
        assert!(out.is_empty());
        assert!(ctl.take_notices().iter().any(|a| matches!(
            a,
            TmuxUiAction::CommandFailed {
                what: "new window",
                ..
            }
        )));
    }

    fn outbound_text(actions: &[TmuxUiAction]) -> String {
        actions
            .iter()
            .filter_map(|a| match a {
                TmuxUiAction::Outbound(b) => Some(String::from_utf8_lossy(b).into_owned()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_window_list_that_could_not_be_queued_is_asked_for_again_when_a_slot_frees() {
        let (mut ctl, _pane) = attach_one_pane();
        for _ in 0..MAX_INFLIGHT_COMMANDS {
            let _ = ctl.client.send_keys(TmuxPaneId(1), b"a");
        }
        let _ = ctl.client.take_outbound();
        let actions = ctl.feed_wire_bytes(b"%window-add @2\n");
        assert!(
            !outbound_text(&actions).contains("list-windows"),
            "the table is full: nothing could be sent"
        );
        assert_eq!(
            ctl.listing,
            Listing::Owed,
            "the request is kept for the next opportunity"
        );
        // One command is answered; the next thing the controller processes asks again.
        let actions = ctl.feed_wire_bytes(b"%begin 7 7 1\n%end 7 7 1\n");
        assert!(
            outbound_text(&actions).contains("list-windows"),
            "freed slot, list asked for"
        );
        assert!(matches!(ctl.listing, Listing::InFlight { .. }));
    }

    #[test]
    fn send_keys_error_reply_reports_once_and_clears_that_panes_queue() {
        let (mut ctl, pane) = attach_one_pane();
        let paste = vec![b'p'; 80 * 1024];
        pane.connected.session.write(&paste);
        let _ = ctl.drain_pane_cmds();
        assert!(ctl.input_queued_bytes > 0, "a remainder must be queued");
        // The first send-keys is the oldest in-flight command; fail it, then the next one too.
        let actions = ctl.feed_wire_bytes(
            b"%begin 1 1 1\ncan't find pane: %1\n%error 1 1 1\n%begin 2 2 1\nagain\n%error 2 2 1\n",
        );
        let failed: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                TmuxUiAction::CommandFailed { what, message } => Some((*what, message.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(failed.len(), 1, "one notice per pane: {failed:?}");
        assert_eq!(failed[0].0, "send keys");
        assert!(failed[0].1.contains("dropped"), "{:?}", failed[0].1);
        assert_eq!(ctl.input_queued_bytes, 0);
        assert!(ctl.input_queue.is_empty());
    }

    #[test]
    fn resize_error_replies_report_once_per_gateway() {
        let (mut ctl, _pane) = attach_one_pane();
        let t0 = Instant::now();
        for (cols, t) in [(100u16, 0u64), (110, 1), (120, 2)] {
            assert!(ctl.request_resize(TmuxWindowId(1), cols, 30, t0));
            let due = t0 + RESIZE_DEBOUNCE + Duration::from_millis(t);
            assert!(!ctl.flush_due_resizes(due).is_empty());
        }
        let mut failures = 0;
        for n in 20..23 {
            let wire = format!("%begin {n} {n} 1\nunknown flag\n%error {n} {n} 1\n");
            failures += ctl
                .feed_wire_bytes(wire.as_bytes())
                .iter()
                .filter(|a| matches!(a, TmuxUiAction::CommandFailed { what: "resize", .. }))
                .count();
        }
        assert_eq!(failures, 1, "resize failures toast once per gateway");
    }

    #[test]
    fn queued_input_lost_to_a_dead_pane_or_session_switch_is_reported() {
        // Dead pane: the window closes while input is still queued.
        let (mut ctl, pane) = attach_one_pane();
        let paste = vec![b'd'; 80 * 1024];
        pane.connected.session.write(&paste);
        let first = ctl.drain_pane_cmds();
        let sent = decode_send_keys(&String::from_utf8_lossy(&first), "%1").len();
        let _ = ctl.feed_wire_bytes(b"%window-close @1\n");
        let mut dropped = 0;
        let mut sent_after = 0;
        let mut replies = String::new();
        for n in 0..300 {
            replies.push_str(&format!("%begin {n} {n} 1\n%end {n} {n} 1\n"));
        }
        for a in ctl.feed_wire_bytes(replies.as_bytes()) {
            match a {
                TmuxUiAction::InputDropped { bytes, .. } => dropped += bytes,
                TmuxUiAction::Outbound(b) => {
                    sent_after += decode_send_keys(&String::from_utf8_lossy(&b), "%1").len()
                }
                _ => {}
            }
        }
        assert!(dropped > 0, "dead-pane drop must be reported");
        assert_eq!(sent + sent_after + dropped, paste.len());

        // Session switch.
        let (mut ctl, pane) = attach_one_pane();
        let _ = ctl.feed_wire_bytes(b"%session-changed $1 one\n");
        pane.connected.session.write(&paste);
        let first = ctl.drain_pane_cmds();
        let sent = decode_send_keys(&String::from_utf8_lossy(&first), "%1").len();
        let actions = ctl.feed_wire_bytes(b"%session-changed $2 two\n");
        let dropped: usize = actions
            .iter()
            .filter_map(|a| match a {
                TmuxUiAction::InputDropped { bytes, .. } => Some(*bytes),
                _ => None,
            })
            .sum();
        assert_eq!(sent + dropped, paste.len());
    }

    #[test]
    fn repeated_drops_for_one_pane_fold_into_one_notice() {
        let (mut ctl, pane) = attach_one_pane();
        let big = vec![b'x'; MAX_PENDING_INPUT_BYTES];
        pane.connected.session.write(&big);
        pane.connected.session.write(b"a");
        pane.connected.session.write(b"bc");
        let _ = ctl.drain_pane_cmds();
        let dropped: Vec<_> = ctl
            .take_notices()
            .into_iter()
            .filter_map(|a| match a {
                TmuxUiAction::InputDropped { bytes, .. } => Some(bytes),
                _ => None,
            })
            .collect();
        assert_eq!(dropped, vec![3]);
    }

    #[test]
    fn reserved_slots_keep_user_commands_and_continue_working_during_a_paste() {
        let (mut ctl, pane) = attach_one_pane();
        pane.connected.session.write(&vec![b'z'; 80 * 1024]);
        let _ = ctl.drain_pane_cmds();
        // The paste has used every slot input may take.
        assert_eq!(
            ctl.client.pending_command_count(),
            MAX_INFLIGHT_COMMANDS - INPUT_RESERVED_SLOTS
        );
        let split = ctl.split_window(TmuxPaneId(1), TmuxSplitAxis::Horizontal);
        assert!(String::from_utf8_lossy(&split).starts_with("split-window"));
        let actions = ctl.feed_wire_bytes(b"%pause %1\n");
        let out: String = actions
            .iter()
            .filter_map(|a| match a {
                TmuxUiAction::Outbound(b) => Some(String::from_utf8_lossy(b).into_owned()),
                _ => None,
            })
            .collect();
        assert!(out.contains("refresh-client -A %1:continue"), "{out:?}");
        assert!(ctl.take_notices().is_empty());
        assert!(ctl.retry_continue.is_empty());
    }

    #[test]
    fn escape_sequence_is_not_cut_across_a_round_trip() {
        let (mut ctl, pane) = attach_one_pane();
        let room = (MAX_INFLIGHT_COMMANDS - INPUT_RESERVED_SLOTS) * MAX_SEND_KEYS_CHUNK_BYTES;
        // A bracketed-paste start marker straddling the first flush boundary.
        let mut paste = vec![b'a'; room - 3];
        paste.extend_from_slice(b"\x1b[200~");
        paste.extend_from_slice(&[b'b'; 100]);
        pane.connected.session.write(&paste);
        let first = ctl.drain_pane_cmds();
        let first_bytes = decode_send_keys(&String::from_utf8_lossy(&first), "%1");
        assert_eq!(first_bytes.len(), room - 3, "cut backs off to before ESC");
        assert!(first_bytes.iter().all(|&b| b == b'a'));
        let rest = pump_until_idle(&mut ctl, Vec::new(), "%1");
        let mut all = first_bytes;
        all.extend(rest);
        assert!(all == paste);
    }

    #[test]
    fn escape_safe_split_cases() {
        assert_eq!(escape_safe_split(b"abcdef", 10), 6);
        assert_eq!(escape_safe_split(b"abc\x1bdef", 4), 3);
        assert_eq!(escape_safe_split(b"abc\x1b[2;0def", 7), 3);
        assert_eq!(escape_safe_split(b"abc\x1b[200~def", 9), 9);
        assert_eq!(
            escape_safe_split(b"\x1b[20abc", 3),
            3,
            "always makes progress"
        );
    }

    /// The `WindowSynced` actions in `actions`, as `(window, tab_id, layout leaves, added ids)`.
    fn synced(actions: Vec<TmuxUiAction>) -> Vec<(TmuxWindowId, u64, Vec<PaneId>, Vec<PaneId>)> {
        actions
            .into_iter()
            .filter_map(|a| match a {
                TmuxUiAction::WindowSynced {
                    window,
                    tab_id,
                    layout,
                    added_panes,
                    ..
                } => Some((
                    window,
                    tab_id,
                    layout.leaves(),
                    added_panes.iter().map(|p| p.pane_id).collect(),
                )),
                _ => None,
            })
            .collect()
    }

    /// Every outbound byte in `actions`, as text.
    fn wire_of(actions: &[TmuxUiAction]) -> String {
        actions
            .iter()
            .filter_map(|a| match a {
                TmuxUiAction::Outbound(b) => Some(String::from_utf8_lossy(b).into_owned()),
                _ => None,
            })
            .collect()
    }

    /// Answer the oldest in-flight command with an empty `%end` reply.
    fn answer_one(ctl: &mut TmuxController) -> Vec<TmuxUiAction> {
        ctl.feed_wire_bytes(b"%begin 1 1 1\n%end 1 1 1\n")
    }

    /// Fill the in-flight queue to the brim with `send-keys` commands tmux has not answered.
    fn fill_queue(ctl: &mut TmuxController) {
        while ctl.client.pending_command_count() < MAX_INFLIGHT_COMMANDS {
            let _ = ctl.client.send_keys(TmuxPaneId(1), b"a");
        }
        let _ = ctl.client.take_outbound();
    }

    fn lay(body: &str) -> String {
        with_checksum(body)
    }

    #[test]
    fn unplaced_tab_comes_back_whole_from_capture_on_the_next_layout_change() {
        let (mut ctl, pane) = attach_one_pane();
        let old_tab = ctl.all_virtual_tab_ids()[0];
        // `Root` could not place the tab: the controller forgets the window's local mirror.
        pane.connected.session.close();
        let _ = ctl.forget_tab(old_tab);
        assert_eq!(ctl.window_for_tab(old_tab), None);
        assert!(!ctl.owns_local_pane(pane.pane_id));
        // Output meanwhile is not kept as a partial tail (it could start mid escape sequence).
        let _ = ctl.feed_wire_bytes(b"%output %1 \\033[31mhalf\n");
        assert_eq!(ctl.pre_layout.pane_count(), 0);

        let lay1 = lay("80x24,0,0,1");
        let actions =
            ctl.feed_wire_bytes(format!("%layout-change @1 {lay1} {lay1} *\n").as_bytes());
        assert!(
            wire_of(&actions).contains("capture-pane"),
            "the pane comes back from capture-pane"
        );
        let got = synced(actions);
        assert_eq!(got.len(), 1, "window @1 must sync again");
        let (window, tab_id, leaves, added) = &got[0];
        assert_eq!(*window, TmuxWindowId(1));
        assert_ne!(*tab_id, old_tab, "a new native tab, not the closed one");
        assert_eq!(
            leaves, added,
            "every leaf of the layout must come with a new pane"
        );
        assert!(!leaves.contains(&pane.pane_id));
    }

    #[test]
    fn unplaced_window_closed_by_tmux_leaves_no_name_or_state() {
        let (mut ctl, _pane) = attach_one_pane();
        let _ = ctl.feed_wire_bytes(b"%window-renamed @1 work\n");
        let tab = ctl.all_virtual_tab_ids()[0];
        let _ = ctl.forget_tab(tab);
        let actions = ctl.feed_wire_bytes(b"%window-close @1\n");
        assert!(synced(actions).is_empty());
        assert!(ctl.window_names.is_empty(), "{:?}", ctl.window_names);
        assert!(ctl.window_panes.is_empty());
        assert!(ctl.rehydrate.is_empty());
        assert!(ctl.gateway_summary().windows.is_empty());
    }

    /// K5 / review item 2: the user closes a tmux tab while tmux's in-flight queue is full. The
    /// tab stays closed through a later `%layout-change` and a listing reply, the kill goes out as
    /// soon as a slot frees, and tmux closing the window clears every trace of it.
    #[test]
    fn user_closed_tab_stays_closed_until_tmux_closes_the_window() {
        let (mut ctl, _pane) = attach_one_pane();
        let _ = ctl.feed_wire_bytes(b"%window-renamed @1 work\n");
        let tab = ctl.all_virtual_tab_ids()[0];
        fill_queue(&mut ctl);
        let out = ctl.close_tab_by_user(tab);
        assert!(out.is_empty(), "no slot: the kill is owed");
        assert_eq!(ctl.window_for_tab(tab), None);
        assert_eq!(ctl.user_killed.get(&TmuxPaneId(1)), Some(&UserKill::Owed));

        let lay1 = lay("80x24,0,0,1");
        let lay2 = lay("80x24,0,0,2");
        let got =
            synced(ctl.feed_wire_bytes(format!("%layout-change @1 {lay1} {lay1} *\n").as_bytes()));
        assert!(
            got.is_empty(),
            "a report must not bring the closed tab back: {got:?}"
        );
        // Output of the closed pane is dropped, not held for a later tab.
        let _ = ctl.feed_wire_bytes(b"%output %1 bye\n");
        assert_eq!(ctl.pre_layout.pane_count(), 0);
        // A window made elsewhere asks for a listing, which cannot be queued yet either.
        let _ = ctl.feed_wire_bytes(b"%window-add @2\n");
        assert_eq!(ctl.listing, Listing::Owed);

        // One slot frees: the owed kill goes first.
        let wire = wire_of(&answer_one(&mut ctl));
        assert!(wire.contains("kill-pane -t %1"), "{wire:?}");
        assert_eq!(ctl.user_killed.get(&TmuxPaneId(1)), Some(&UserKill::Sent));
        // The next slot: the owed listing.
        let wire = wire_of(&answer_one(&mut ctl));
        assert!(wire.contains("list-windows"), "{wire:?}");
        // Answer the rest of the send-keys, then the kill (ok), then the listing.
        while ctl.client.pending_command_count() > 2 {
            let _ = answer_one(&mut ctl);
        }
        let _ = answer_one(&mut ctl);
        assert_eq!(
            ctl.user_killed.get(&TmuxPaneId(1)),
            Some(&UserKill::Done),
            "the kill was confirmed"
        );
        let reply = format!("%begin 2 2 1\n@1 1 0 {lay1} work\n@2 0 1 {lay2} two\n%end 2 2 1\n");
        let got = synced(ctl.feed_wire_bytes(reply.as_bytes()));
        assert!(
            got.iter().all(|(w, ..)| *w != TmuxWindowId(1)),
            "a listing must not bring the closed tab back: {got:?}"
        );
        assert!(got.iter().any(|(w, ..)| *w == TmuxWindowId(2)));

        let _ = ctl.feed_wire_bytes(b"%window-close @1\n");
        assert!(ctl.user_closed_windows.is_empty());
        assert!(ctl.user_killed.is_empty());
        assert!(!ctl.window_names.contains_key(&TmuxWindowId(1)));
        assert!(!ctl.window_panes.contains_key(&TmuxWindowId(1)));
    }

    #[test]
    fn refused_kill_shows_the_closed_tab_again_with_a_notice() {
        let (mut ctl, _pane) = attach_one_pane();
        let tab = ctl.all_virtual_tab_ids()[0];
        let out = String::from_utf8_lossy(&ctl.close_tab_by_user(tab)).into_owned();
        assert!(
            out.contains("kill-pane -t %1"),
            "a free slot: the kill goes now"
        );
        let actions = ctl.feed_wire_bytes(b"%begin 1 1 1\ncan't kill\n%error 1 1 1\n");
        assert!(actions.iter().any(|a| matches!(
            a,
            TmuxUiAction::CommandFailed {
                what: "close pane",
                ..
            }
        )));
        assert!(
            wire_of(&actions).contains("capture-pane"),
            "shown from capture-pane"
        );
        let got = synced(actions);
        assert_eq!(got.len(), 1, "window @1 shows again");
        assert_eq!(got[0].0, TmuxWindowId(1));
        assert_ne!(got[0].1, tab);
        assert_eq!(got[0].3.len(), 1);
        assert!(ctl.user_closed_windows.is_empty() && ctl.user_killed.is_empty());
    }

    #[test]
    fn user_closed_pane_stays_closed_and_a_refused_kill_brings_it_back() {
        let mut ctl = TmuxController::new(None);
        let lay12 = lay("160x24,0,0{80x24,0,0,1,79x24,81,0,2}");
        let init = format!("\x1bP1000p%layout-change @1 {lay12} {lay12} *\n");
        let mut panes = ctl
            .feed_wire_bytes(init.as_bytes())
            .into_iter()
            .find_map(|a| match a {
                TmuxUiAction::WindowSynced { added_panes, .. } => Some(added_panes),
                _ => None,
            })
            .expect("synced");
        let p2 = panes.pop().expect("p2");
        let p1 = panes.pop().expect("p1");
        let tab = ctl.all_virtual_tab_ids()[0];
        while ctl.client.pending_command_count() > 0 {
            let _ = answer_one(&mut ctl);
        }

        let out = String::from_utf8_lossy(&ctl.close_pane_by_user(p1.pane_id)).into_owned();
        assert!(out.contains("kill-pane -t %1"));
        assert!(!ctl.owns_local_pane(p1.pane_id));
        assert_eq!(
            ctl.window_for_tab(tab),
            Some(TmuxWindowId(1)),
            "the tab stays"
        );
        // A report that still lists %1 (sent before tmux ran the kill) does not bring it back.
        let got = synced(
            ctl.feed_wire_bytes(format!("%layout-change @1 {lay12} {lay12} *\n").as_bytes()),
        );
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].2, vec![p2.pane_id], "only %2 is shown");
        assert!(got[0].3.is_empty());

        // tmux refuses the kill: %1 comes back in the same tab, from capture-pane.
        let actions = ctl.feed_wire_bytes(b"%begin 1 1 1\nno\n%error 1 1 1\n");
        assert!(wire_of(&actions).contains("capture-pane -p -e -C -t %1"));
        let got = synced(actions);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].1, tab, "the same tab");
        assert_eq!(got[0].3.len(), 1);
        assert_eq!(
            ctl.tmux_pane_for(got[0].3[0]),
            Some((TmuxWindowId(1), TmuxPaneId(1)))
        );
    }

    #[test]
    fn teardown_and_session_switch_clear_user_closed_state() {
        for switch in [false, true] {
            let (mut ctl, _pane) = attach_one_pane();
            let _ = ctl.feed_wire_bytes(b"%session-changed $1 one\n");
            let tab = ctl.all_virtual_tab_ids()[0];
            fill_queue(&mut ctl);
            let _ = ctl.close_tab_by_user(tab);
            let _ = ctl.feed_wire_bytes(b"%window-add @2\n");
            assert!(!ctl.user_killed.is_empty() && !ctl.user_closed_windows.is_empty());
            if switch {
                let _ = ctl.feed_wire_bytes(b"%session-changed $2 two\n");
            } else {
                let _ = ctl.teardown(SessionEnd::Exited(0));
            }
            assert!(ctl.user_killed.is_empty(), "switch={switch}");
            assert!(ctl.user_closed_windows.is_empty(), "switch={switch}");
            assert!(ctl.rehydrate.is_empty(), "switch={switch}");
            if switch {
                // The new session's listing is the only one asked for.
                assert!(matches!(
                    ctl.listing,
                    Listing::InFlight { again: false } | Listing::Owed
                ));
            } else {
                assert_eq!(ctl.listing, Listing::Idle);
            }
        }
    }

    #[test]
    fn a_window_tmux_reports_as_unlinked_on_close_loses_its_tab() {
        // tmux (3.5a, seen on the test host) reports `kill-window` on the attached session, or a
        // background window's shell exiting, as `%unlinked-window-close`: by the time the
        // notification is written the window is no longer linked to the session. The tab must
        // still go.
        let (mut ctl, _pane) = attach_one_pane();
        // A window known only from a `list-windows` reply (as every background window is right
        // after an attach: tmux sends a layout only for the active one) has a tab but no entry in
        // the protocol client's state.
        let wire = wire_of(&ctl.feed_wire_bytes(b"%session-window-changed $0 @3\n"));
        assert!(wire.contains("list-windows -F"));
        let (lay1, lay3) = (lay("80x24,0,0,1"), lay("80x24,0,0,3"));
        let reply =
            format!("%begin 60 60 1\n@1 0 0 {lay1} one\n@3 1 1 {lay3} three\n%end 60 60 1\n");
        let _ = ctl.feed_wire_bytes(reply.as_bytes());
        assert!(ctl.window_to_tab.contains_key(&TmuxWindowId(3)));
        assert!(!ctl.client.state().windows.contains_key(&TmuxWindowId(3)));
        for window in [3, 1] {
            let line = format!("%unlinked-window-close @{window}\n");
            let closed = ctl.feed_wire_bytes(line.as_bytes());
            assert!(
                closed
                    .iter()
                    .any(|a| matches!(a, TmuxUiAction::WindowClosed { .. })),
                "@{window}"
            );
            assert!(!ctl.window_to_tab.contains_key(&TmuxWindowId(window)));
            assert!(
                !ctl.client
                    .state()
                    .windows
                    .contains_key(&TmuxWindowId(window))
            );
        }
        // A window whose tab the user closed, with no name or index yet and no layout in the
        // protocol client, still has its pane bookkeeping: an unlinked close clears it.
        ctl.window_panes.insert(TmuxWindowId(7), Vec::new());
        ctl.user_closed_windows.insert(TmuxWindowId(7));
        let _ = ctl.feed_wire_bytes(b"%unlinked-window-close @7\n");
        assert!(!ctl.window_panes.contains_key(&TmuxWindowId(7)));
        assert!(!ctl.user_closed_windows.contains(&TmuxWindowId(7)));
        // A window this client never knew (another session's) is still ignored.
        let other = ctl.feed_wire_bytes(b"%unlinked-window-close @9\n");
        assert!(
            !other
                .iter()
                .any(|a| matches!(a, TmuxUiAction::WindowClosed { .. }))
        );
    }

    #[test]
    fn a_listing_sent_before_tmux_closed_a_window_does_not_bring_its_tab_back() {
        let (mut ctl, _pane) = attach_one_pane();
        // A listing is asked for (a new window), and before its answer tmux closes window @1,
        // which has a tab.
        let wire = wire_of(&ctl.feed_wire_bytes(b"%window-add @2\n"));
        assert!(wire.contains("list-windows -F"));
        let closed = ctl.feed_wire_bytes(b"%window-close @1\n");
        assert!(
            closed
                .iter()
                .any(|a| matches!(a, TmuxUiAction::WindowClosed { .. }))
        );
        // The answer still lists @1 (tmux ran the command before the close).
        let (lay1, lay2) = (lay("80x24,0,0,1"), lay("80x24,0,0,2"));
        let reply = format!("%begin 60 60 1\n@1 1 0 {lay1} one\n@2 0 1 {lay2} two\n%end 60 60 1\n");
        let got = synced(ctl.feed_wire_bytes(reply.as_bytes()));
        let windows: Vec<TmuxWindowId> = got.iter().map(|(w, ..)| *w).collect();
        assert_eq!(
            windows,
            vec![TmuxWindowId(2)],
            "only the open window gets a tab"
        );
        assert_eq!(ctl.tab_count(), 1);
        assert!(
            !ctl.window_indexes.contains_key(&TmuxWindowId(1)),
            "the stale answer leaves nothing behind for the closed window"
        );
    }

    #[test]
    fn a_window_that_left_the_session_and_came_back_gets_its_tab_again() {
        let (mut ctl, _pane) = attach_one_pane();
        let (lay1, lay2) = (lay("80x24,0,0,1"), lay("80x24,0,0,2"));
        // Window @2 arrives and gets its tab.
        ctl.feed_wire_bytes(b"%window-add @2\n");
        let both = format!("%begin 70 70 1\n@1 1 0 {lay1} one\n@2 0 1 {lay2} two\n%end 70 70 1\n");
        ctl.feed_wire_bytes(both.as_bytes());
        assert_eq!(ctl.tab_count(), 2);
        // Its pane's cursor query and capture are answered.
        ctl.feed_wire_bytes(
            b"%begin 80 80 1\n0 0 24\n%end 80 80 1\n%begin 81 81 1\n%end 81 81 1\n",
        );
        // It is moved to another session: closed here.
        ctl.feed_wire_bytes(b"%window-close @2\n");
        let one = format!("%begin 71 71 1\n@1 1 0 {lay1} one\n%end 71 71 1\n");
        ctl.feed_wire_bytes(one.as_bytes());
        assert_eq!(ctl.tab_count(), 1);
        // A stale answer must not leave anything behind for the closed window.
        assert!(!ctl.window_names.contains_key(&TmuxWindowId(2)));
        // It is moved back: the same window id is added again, at a size that brings no
        // `%layout-change`, so only the listing can give it its tab.
        ctl.feed_wire_bytes(b"%window-add @2\n");
        let both = format!("%begin 72 72 1\n@1 1 0 {lay1} one\n@2 0 1 {lay2} two\n%end 72 72 1\n");
        let got = synced(ctl.feed_wire_bytes(both.as_bytes()));
        assert!(
            got.iter().any(|(w, ..)| *w == TmuxWindowId(2)),
            "the window that came back gets a tab"
        );
        assert_eq!(ctl.tab_count(), 2);
    }

    #[test]
    fn window_added_outside_nekoterm_is_listed_and_gets_a_tab() {
        let (mut ctl, _pane) = attach_one_pane();
        let wire = wire_of(&ctl.feed_wire_bytes(b"%window-add @2\n"));
        assert!(
            wire.contains("list-windows -F"),
            "a new window must be listed to learn its layout"
        );
        let lay1 = lay("80x24,0,0,1");
        let lay2 = lay("80x24,0,0,2");
        let reply = format!("%begin 50 50 1\n@1 1 0 {lay1} one\n@2 0 1 {lay2} two\n%end 50 50 1\n");
        let got = synced(ctl.feed_wire_bytes(reply.as_bytes()));
        let w2 = got
            .iter()
            .find(|(w, ..)| *w == TmuxWindowId(2))
            .expect("window @2 synced");
        assert_eq!(w2.3.len(), 1, "pane %2 gets a local pane");
        assert_eq!(ctl.window_for_tab(w2.1), Some(TmuxWindowId(2)));
    }

    #[test]
    fn window_adds_share_one_listing_and_an_owed_one_is_sent_when_a_slot_frees() {
        let (mut ctl, _pane) = attach_one_pane();
        let wire =
            wire_of(&ctl.feed_wire_bytes(b"%window-add @2\n%window-add @3\n%window-add @4\n"));
        assert_eq!(wire.matches("list-windows").count(), 1, "{wire:?}");
        // Adds that came after the listing was sent get one more listing after its reply.
        let wire = wire_of(&answer_one(&mut ctl));
        assert_eq!(wire.matches("list-windows").count(), 1, "{wire:?}");
        let wire = wire_of(&answer_one(&mut ctl));
        assert_eq!(wire.matches("list-windows").count(), 0, "{wire:?}");
        assert_eq!(ctl.listing, Listing::Idle);

        // No slot: the listing is owed and goes out when one frees.
        fill_queue(&mut ctl);
        let wire = wire_of(&ctl.feed_wire_bytes(b"%window-add @5\n"));
        assert!(!wire.contains("list-windows"));
        assert_eq!(ctl.listing, Listing::Owed);
        let wire = wire_of(&answer_one(&mut ctl));
        assert!(wire.contains("list-windows"), "{wire:?}");
    }

    /// K4: tmux may or may not follow `%window-add` with `%layout-change` (not checked against
    /// tmux). Every order of the add (A), the layout change (L) and the reply (R) to the listing
    /// in flight gives window `@2` exactly one tab and one local pane, and an add for a window
    /// without a tab always asks for a listing.
    #[test]
    fn window_add_layout_change_and_listing_in_every_order_give_one_tab() {
        let lay1 = lay("80x24,0,0,1");
        let lay2 = lay("80x24,0,0,2");
        let both = format!("@1 1 0 {lay1} one\n@2 0 1 {lay2} two\n");
        let orders = ["ALR", "ARL", "LAR", "LRA", "RAL", "RLA"];
        for order in orders {
            // Attached with the attach listing still in flight (its flow-control reply answered).
            let mut ctl = TmuxController::new(None);
            let init = format!("\x1bP1000p%layout-change @1 {lay1} {lay1} *\n");
            let _ = ctl.feed_wire_bytes(init.as_bytes());
            let _ = answer_one(&mut ctl);
            assert!(matches!(ctl.listing, Listing::InFlight { .. }));

            let mut tabs = HashSet::new();
            let mut added = 0;
            let mut seen_add = false;
            let mut note = |got: Vec<(TmuxWindowId, u64, Vec<PaneId>, Vec<PaneId>)>| {
                for (window, tab_id, _, new) in got {
                    if window == TmuxWindowId(2) {
                        tabs.insert(tab_id);
                        added += new.len();
                    }
                }
            };
            for step in order.chars() {
                let actions = match step {
                    'A' => {
                        let had_tab = ctl.window_to_tab.contains_key(&TmuxWindowId(2));
                        let before = ctl.listing;
                        let actions = ctl.feed_wire_bytes(b"%window-add @2\n");
                        if !had_tab {
                            // A listing in flight may predate the window: one more is due after
                            // it; with none in flight, one goes now.
                            let want = match before {
                                Listing::InFlight { .. } => Listing::InFlight { again: true },
                                _ => Listing::InFlight { again: false },
                            };
                            assert_eq!(
                                ctl.listing, want,
                                "{order}: an add without a tab must ask for a listing"
                            );
                        }
                        seen_add = true;
                        actions
                    }
                    'L' => ctl
                        .feed_wire_bytes(format!("%layout-change @2 {lay2} {lay2} -\n").as_bytes()),
                    // A listing tmux ran before the add does not show the window yet.
                    _ => {
                        let lines = if seen_add {
                            both.clone()
                        } else {
                            format!("@1 1 0 {lay1} one\n")
                        };
                        ctl.feed_wire_bytes(format!("%begin 3 3 1\n{lines}%end 3 3 1\n").as_bytes())
                    }
                };
                note(synced(actions));
            }
            // Answer every listing still owed (with the window there by now).
            for _ in 0..4 {
                if ctl.listing == Listing::Idle {
                    break;
                }
                while ctl.client.pending_command_count() > 1 {
                    let _ = answer_one(&mut ctl);
                }
                note(synced(ctl.feed_wire_bytes(
                    format!("%begin 4 4 1\n{both}%end 4 4 1\n").as_bytes(),
                )));
            }
            assert_eq!(ctl.listing, Listing::Idle, "{order}");
            assert_eq!(
                tabs.len(),
                1,
                "{order}: window @2 must have exactly one tab"
            );
            assert_eq!(added, 1, "{order}: pane %2 must get exactly one local pane");
            let tab = tabs.into_iter().next().unwrap_or_default();
            assert_eq!(ctl.window_for_tab(tab), Some(TmuxWindowId(2)), "{order}");
            assert_eq!(ctl.gateway_summary().windows.len(), 2, "{order}");
        }
    }

    #[test]
    fn orphaned_pane_is_reported_as_such_and_closing_it_kills_nothing() {
        let mut ctl = TmuxController::new(None);
        let lay1 = lay("160x24,0,0{80x24,0,0,1,79x24,81,0,2}");
        let lay2 = lay("80x24,0,0,3");
        let init = format!(
            "\x1bP1000p%layout-change @1 {lay1} {lay1} *\n%layout-change @2 {lay2} {lay2} -\n"
        );
        let _ = ctl.feed_wire_bytes(init.as_bytes());
        let old_p2 = ctl.pane_to_local[&TmuxPaneId(2)];
        let moved = lay("160x24,0,0{80x24,0,0,3,79x24,81,0,2}");
        let _ = ctl.feed_wire_bytes(format!("%layout-change @2 {moved} {moved} -\n").as_bytes());
        assert_eq!(ctl.local_pane(old_p2), Some(LocalTmuxPane::Orphaned));
        let out = ctl.close_pane_by_user(old_p2);
        assert!(!String::from_utf8_lossy(&out).contains("kill-pane"));
        assert_eq!(ctl.local_pane(old_p2), None);
        assert!(ctl.user_killed.is_empty());
    }

    // ---- Second review of item 13 ----

    /// Attach through the attach listing only (no `%layout-change`), answering everything.
    fn attach_by_listing(body: &str) -> (TmuxController, Vec<NewTmuxPane>) {
        let mut ctl = TmuxController::new(None);
        let _ = ctl.feed_wire_bytes(b"\x1bP1000p");
        let _ = answer_one(&mut ctl); // refresh-client
        let l = lay(body);
        let actions =
            ctl.feed_wire_bytes(format!("%begin 2 2 1\n@1 1 0 {l} one\n%end 2 2 1\n").as_bytes());
        let panes = actions
            .into_iter()
            .find_map(|a| match a {
                TmuxUiAction::WindowSynced { added_panes, .. } => Some(added_panes),
                _ => None,
            })
            .expect("listed window synced");
        while ctl.client.pending_command_count() > 0 {
            let _ = answer_one(&mut ctl); // capture-pane
        }
        assert!(
            ctl.client
                .state()
                .windows
                .get(&TmuxWindowId(1))
                .and_then(|w| w.layout.as_ref())
                .is_none(),
            "the core client has no layout for a window known only from a listing"
        );
        (ctl, panes)
    }

    /// Finding 1: a refused kill shows the tab (and a pane) again for a window tmux only listed.
    #[test]
    fn refused_kill_shows_again_a_window_known_only_from_the_listing() {
        let (mut ctl, _) = attach_by_listing("80x24,0,0,1");
        let tab = ctl.all_virtual_tab_ids()[0];
        let _ = ctl.close_tab_by_user(tab);
        let actions = ctl.feed_wire_bytes(b"%begin 1 1 1\nno\n%error 1 1 1\n");
        assert!(wire_of(&actions).contains("capture-pane -p -e -C -t %1"));
        let got = synced(actions);
        assert_eq!(got.len(), 1, "the closed tab shows again");
        assert_eq!(got[0].0, TmuxWindowId(1));
        assert!(ctl.user_closed_windows.is_empty() && ctl.user_killed.is_empty());

        let (mut ctl, panes) = attach_by_listing("160x24,0,0{80x24,0,0,1,79x24,81,0,2}");
        let tab = ctl.all_virtual_tab_ids()[0];
        let _ = ctl.close_pane_by_user(panes[0].pane_id);
        let got = synced(ctl.feed_wire_bytes(b"%begin 1 1 1\nno\n%error 1 1 1\n"));
        assert_eq!(got.len(), 1, "the closed pane shows again");
        assert_eq!(got[0].1, tab);
        assert_eq!(got[0].3.len(), 1);
    }

    /// Finding 2: a window `Root` could not place asks for one listing, and no more until it is
    /// placed (a layout that keeps failing cannot loop listings).
    #[test]
    fn forgetting_an_unplaced_window_lists_once_until_it_is_placed() {
        let (mut ctl, _) = attach_one_pane();
        let tab = ctl.all_virtual_tab_ids()[0];
        let out = String::from_utf8_lossy(&ctl.forget_tab(tab)).into_owned();
        assert_eq!(out.matches("list-windows").count(), 1, "{out:?}");
        let l = lay("80x24,0,0,1");
        let reply = format!("%begin 1 1 1\n@1 1 0 {l} one\n%end 1 1 1\n");
        let got = synced(ctl.feed_wire_bytes(reply.as_bytes()));
        assert_eq!(got.len(), 1);
        // `Root` fails to place it again: no second listing.
        let out = String::from_utf8_lossy(&ctl.forget_tab(got[0].1)).into_owned();
        assert!(!out.contains("list-windows"), "{out:?}");
        // Once placed, a later failure may list again.
        let got = synced(ctl.feed_wire_bytes(format!("%layout-change @1 {l} {l} *\n").as_bytes()));
        ctl.window_placed(TmuxWindowId(1));
        let out = String::from_utf8_lossy(&ctl.forget_tab(got[0].1)).into_owned();
        assert!(out.contains("list-windows"), "{out:?}");
    }

    /// Finding 3: kills still owed when the session ends are reported, once, with a count.
    #[test]
    fn owed_kills_dropped_by_teardown_or_session_switch_are_reported() {
        for path in ["teardown", "switch", "disconnect"] {
            let (mut ctl, _) = attach_one_pane();
            let _ = ctl.feed_wire_bytes(b"%session-changed $1 one\n");
            let tab = ctl.all_virtual_tab_ids()[0];
            fill_queue(&mut ctl);
            let _ = ctl.close_tab_by_user(tab);
            let mut notices = match path {
                "teardown" => {
                    let _ = ctl.teardown(SessionEnd::Exited(0));
                    ctl.take_notices()
                }
                "disconnect" => {
                    let _ = ctl.on_gateway_disconnected(&SessionEnd::Lost("gone".into()));
                    ctl.take_notices()
                }
                _ => ctl.feed_wire_bytes(b"%session-changed $2 two\n"),
            };
            notices.retain(|a| matches!(a, TmuxUiAction::UnsentCloses { .. }));
            assert_eq!(notices.len(), 1, "{path}");
            assert!(
                matches!(
                    notices[0],
                    TmuxUiAction::UnsentCloses { windows: 1, switched } if switched == (path == "switch")
                ),
                "{path}"
            );
        }
        // Nothing owed: nothing said.
        let (mut ctl, _) = attach_one_pane();
        let _ = ctl.teardown(SessionEnd::Exited(0));
        assert!(ctl.take_notices().is_empty());
    }

    /// Finding 4: a pane closed here (kill owed) that another client moves stays hidden and is
    /// still killed, whichever window's report comes first.
    #[test]
    fn owed_kill_of_a_moved_pane_still_goes_out_in_either_report_order() {
        let l12 = lay("160x24,0,0{80x24,0,0,1,79x24,81,0,2}");
        let l1 = lay("80x24,0,0,1");
        let l3 = lay("80x24,0,0,3");
        let l32 = lay("160x24,0,0{80x24,0,0,3,79x24,81,0,2}");
        for new_window_first in [true, false] {
            let mut ctl = TmuxController::new(None);
            let init = format!(
                "\x1bP1000p%layout-change @1 {l12} {l12} *\n%layout-change @2 {l3} {l3} -\n"
            );
            let _ = ctl.feed_wire_bytes(init.as_bytes());
            while ctl.client.pending_command_count() > 0 {
                let _ = answer_one(&mut ctl);
            }
            let p2 = ctl.pane_to_local[&TmuxPaneId(2)];
            fill_queue(&mut ctl);
            let _ = ctl.close_pane_by_user(p2);
            let old = format!("%layout-change @1 {l1} {l1} *\n");
            let new = format!("%layout-change @2 {l32} {l32} -\n");
            let order = if new_window_first {
                [new, old]
            } else {
                [old, new]
            };
            for report in order {
                for (window, _, leaves, added) in synced(ctl.feed_wire_bytes(report.as_bytes())) {
                    assert!(added.is_empty(), "{window}: %2 must stay hidden");
                    assert!(leaves.len() == 1, "{window}: {leaves:?}");
                }
            }
            assert_eq!(
                ctl.user_killed.get(&TmuxPaneId(2)),
                Some(&UserKill::Owed),
                "new_window_first={new_window_first}"
            );
            let wire = wire_of(&answer_one(&mut ctl));
            assert!(wire.contains("kill-pane -t %2"), "{wire:?}");
        }
    }

    /// Finding 5: tmux answers the kill with `%error` because the pane died at the same moment:
    /// nothing failed for the user, and there is nothing to show again.
    #[test]
    fn kill_error_for_a_pane_that_died_meanwhile_is_silent() {
        let mut ctl = TmuxController::new(None);
        let l12 = lay("160x24,0,0{80x24,0,0,1,79x24,81,0,2}");
        let l2 = lay("80x24,0,0,2");
        let _ =
            ctl.feed_wire_bytes(format!("\x1bP1000p%layout-change @1 {l12} {l12} *\n").as_bytes());
        while ctl.client.pending_command_count() > 0 {
            let _ = answer_one(&mut ctl);
        }
        let p1 = ctl.pane_to_local[&TmuxPaneId(1)];
        let _ = ctl.close_pane_by_user(p1);
        let _ = ctl.feed_wire_bytes(format!("%layout-change @1 {l2} {l2} *\n").as_bytes());
        let actions = ctl.feed_wire_bytes(b"%begin 1 1 1\ncan't find pane: %1\n%error 1 1 1\n");
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, TmuxUiAction::CommandFailed { .. })),
            "no false warning"
        );
        assert!(synced(actions).is_empty());
        assert!(ctl.user_killed.is_empty());
    }

    /// Finding 7: a failed listing is retried, a bounded number of times.
    #[test]
    fn failed_listing_is_retried_a_bounded_number_of_times() {
        let (mut ctl, _) = attach_one_pane();
        let wire = wire_of(&ctl.feed_wire_bytes(b"%window-add @2\n"));
        assert!(wire.contains("list-windows"));
        let mut retries = 0;
        for _ in 0..10 {
            let wire = wire_of(&ctl.feed_wire_bytes(b"%begin 1 1 1\nbusy\n%error 1 1 1\n"));
            if !wire.contains("list-windows") {
                break;
            }
            retries += 1;
        }
        assert_eq!(retries, usize::from(MAX_LISTING_RETRIES));
        assert_eq!(ctl.listing, Listing::Idle);
        // A later good listing resets the count.
        let _ = ctl.feed_wire_bytes(b"%window-add @3\n");
        let _ = answer_one(&mut ctl);
        assert_eq!(ctl.listing_errors, 0);
    }

    /// T13: after the last retry of a failed `list-windows` the controller stops asking, and says
    /// so, once.
    #[test]
    fn listing_retries_that_run_out_say_so_once() {
        let (mut ctl, _) = attach_one_pane();
        let _ = ctl.feed_wire_bytes(b"%window-add @2\n");
        let mut reports = 0;
        for _ in 0..10 {
            let mut actions = ctl.feed_wire_bytes(b"%begin 1 1 1\nbusy\n%error 1 1 1\n");
            actions.extend(ctl.take_notices());
            reports += actions
                .iter()
                .filter(|a| {
                    matches!(
                        a,
                        TmuxUiAction::CommandFailed {
                            what: "list windows",
                            ..
                        }
                    )
                })
                .count();
            if ctl.listing == Listing::Idle {
                break;
            }
        }
        assert_eq!(ctl.listing, Listing::Idle);
        assert_eq!(reports, 1, "the retries ran out: said once");
    }

    /// T9: typed input still queued when the session ends is counted for the end toast.
    #[test]
    fn input_still_queued_at_an_end_is_counted_once() {
        for path in ["teardown", "disconnect"] {
            let (mut ctl, pane) = attach_one_pane();
            pane.connected.session.write(&vec![b'p'; 80 * 1024]);
            let _ = ctl.drain_pane_cmds();
            let queued = ctl.input_queued_bytes;
            assert!(queued > 0, "a remainder must be queued");
            if path == "teardown" {
                let _ = ctl.teardown(SessionEnd::Exited(0));
            } else {
                let _ = ctl.on_gateway_disconnected(&SessionEnd::Lost("gone".into()));
            }
            assert_eq!(ctl.take_lost_input(), queued, "{path}");
            assert_eq!(ctl.take_lost_input(), 0, "{path}: said once");
        }
        // Nothing queued: nothing lost.
        let (mut ctl, _) = attach_one_pane();
        let _ = ctl.teardown(SessionEnd::Exited(0));
        assert_eq!(ctl.take_lost_input(), 0);
    }

    /// T6: output that does not fit a pane's channel is not just dropped: the pane is drawn again
    /// from `capture-pane` (screen reset first), with one notice however much more arrives.
    #[test]
    fn output_that_does_not_fit_a_pane_channel_is_drawn_again_from_capture_pane() {
        let mut ctl = TmuxController::new(None);
        ctl.set_channel_limits_for_test(2, 1024, 0);
        let lay1 = with_checksum("80x24,0,0,1");
        let init = format!("\x1bP1000p%layout-change @1 {lay1} {lay1} *\n");
        let actions = ctl.feed_wire_bytes(init.as_bytes());
        let mut pane = actions
            .into_iter()
            .find_map(|a| match a {
                TmuxUiAction::WindowSynced { added_panes, .. } => Some(added_panes),
                _ => None,
            })
            .expect("synced")
            .pop()
            .expect("pane %1");
        let mut replies = String::new();
        for n in 0..ctl.client.pending_command_count() {
            replies.push_str(&format!("%begin {n} {n} 1\n%end {n} {n} 1\n"));
        }
        let _ = ctl.feed_wire_bytes(replies.as_bytes());
        while pane.connected.events.try_recv().is_some() {}
        let chunk = "x".repeat(600);
        let flood = format!("%output %1 {chunk}\n%output %1 {chunk}\n%output %1 {chunk}\n");
        let overflows = |a: &[TmuxUiAction]| {
            a.iter()
                .filter(|a| matches!(a, TmuxUiAction::OutputOverflow { pane, .. } if *pane == TmuxPaneId(1)))
                .count()
        };
        let actions = ctl.feed_wire_bytes(flood.as_bytes());
        assert_eq!(wire_of(&actions).matches("capture-pane").count(), 1);
        assert_eq!(overflows(&actions), 0, "said when the redraw is known");
        // More while the capture is out: no second capture, no second notice.
        let actions = ctl.feed_wire_bytes(flood.as_bytes());
        assert!(!wire_of(&actions).contains("capture-pane"));
        assert_eq!(overflows(&actions), 0);
        // tmux answers the cursor query, then the capture.
        let _ = ctl.feed_wire_bytes(b"%begin 1 1 1\n0 0 24\n%end 1 1 1\n");
        let done = ctl.feed_wire_bytes(b"%begin 2 2 1\nrepaired text\n%end 2 2 1\n");
        assert_eq!(overflows(&done), 1);
        assert!(
            done.iter()
                .any(|a| matches!(a, TmuxUiAction::OutputOverflow { redrawn: true, .. }))
        );
        let mut seen = Vec::new();
        while let Some(ev) = pane.connected.events.try_recv() {
            if let SessionEvent::Output(b) = ev {
                seen.extend_from_slice(&b);
            }
        }
        let text = String::from_utf8_lossy(&seen).into_owned();
        let reset = text.find("\x1bc").expect("the screen is reset");
        assert!(text[reset..].contains("repaired text"), "{text:?}");
        assert!(!text.contains("xxxx"), "stale output is gone: {text:?}");
        // A later overflow repairs again, and says so again (the first redraw was clean).
        let actions = ctl.feed_wire_bytes(flood.as_bytes());
        assert_eq!(wire_of(&actions).matches("capture-pane").count(), 1);
        let _ = ctl.feed_wire_bytes(b"%begin 3 3 1\n0 0 24\n%end 3 3 1\n");
        let done = ctl.feed_wire_bytes(b"%begin 4 4 1\nagain\n%end 4 4 1\n");
        assert_eq!(overflows(&done), 1);
    }

    /// A redraw that fails says output is missing, once; later redraws say nothing more until one
    /// completes cleanly. Tail output past the hold limit is missing too.
    #[test]
    fn a_failed_or_cut_short_redraw_says_output_is_missing_once() {
        let mut ctl = TmuxController::new(None);
        ctl.set_channel_limits_for_test(2, 1024, 0);
        let lay1 = with_checksum("80x24,0,0,1");
        let init = format!("\x1bP1000p%layout-change @1 {lay1} {lay1} *\n");
        let _ = ctl.feed_wire_bytes(init.as_bytes());
        let mut replies = String::new();
        for n in 0..ctl.client.pending_command_count() {
            replies.push_str(&format!("%begin {n} {n} 1\n%end {n} {n} 1\n"));
        }
        let _ = ctl.feed_wire_bytes(replies.as_bytes());
        let chunk = "x".repeat(600);
        let flood = format!("%output %1 {chunk}\n%output %1 {chunk}\n%output %1 {chunk}\n");
        let missing = |a: &[TmuxUiAction]| {
            a.iter()
                .filter(|a| matches!(a, TmuxUiAction::OutputOverflow { redrawn: false, .. }))
                .count()
        };
        let any = |a: &[TmuxUiAction]| {
            a.iter()
                .filter(|a| matches!(a, TmuxUiAction::OutputOverflow { .. }))
                .count()
        };
        // The capture is refused.
        let _ = ctl.feed_wire_bytes(flood.as_bytes());
        let _ = ctl.feed_wire_bytes(b"%begin 1 1 1\n0 0 24\n%end 1 1 1\n");
        let done = ctl.feed_wire_bytes(b"%begin 2 2 1\nno\n%error 2 2 1\n");
        assert_eq!(missing(&done), 1);
        // Again: no second notice while the pane has not been drawn cleanly.
        let _ = ctl.feed_wire_bytes(flood.as_bytes());
        let _ = ctl.feed_wire_bytes(b"%begin 3 3 1\n0 0 24\n%end 3 3 1\n");
        let done = ctl.feed_wire_bytes(b"%begin 4 4 1\nno\n%error 4 4 1\n");
        assert_eq!(any(&done), 0);
        // A clean one says nothing and clears the latch.
        let _ = ctl.feed_wire_bytes(flood.as_bytes());
        let _ = ctl.feed_wire_bytes(b"%begin 5 5 1\n0 0 24\n%end 5 5 1\n");
        let done = ctl.feed_wire_bytes(b"%begin 6 6 1\nok\n%end 6 6 1\n");
        assert_eq!(any(&done), 0);
        // Output held while a capture is out is bounded: what passes the bound is missing.
        let _ = ctl.feed_wire_bytes(flood.as_bytes());
        let big = "y".repeat(4000);
        let mut many = String::new();
        for _ in 0..24 {
            many.push_str(&format!("%output %1 {big}\n"));
        }
        let _ = ctl.feed_wire_bytes(many.as_bytes());
        let _ = ctl.feed_wire_bytes(b"%begin 7 7 1\n0 0 24\n%end 7 7 1\n");
        let done = ctl.feed_wire_bytes(b"%begin 8 8 1\nok\n%end 8 8 1\n");
        assert_eq!(missing(&done), 1);
    }

    /// A listed long name is kept whole for the rename prompt (T7), whatever the tab shows, and a
    /// listing that repeats a name the tab already has renames nothing.
    #[test]
    fn a_listed_long_name_is_kept_whole_and_does_not_rename_on_every_listing() {
        let mut ctl = attached_with_one_window();
        let tab = ctl.all_virtual_tab_ids()[0];
        let lay1 = with_checksum("80x24,0,0,5");
        let long = format!("MINGW64:/c/{}", "n".repeat(200));
        let list = |ctl: &mut TmuxController, id: u32| {
            let _ = ctl.feed_wire_bytes(b"%window-add @2\n");
            let lay2 = with_checksum("80x24,0,0,6");
            let reply = format!(
                "%begin {id} {id} 1\n@1 0 0 {lay1} {long}\n@2 1 1 {lay2} b\n%end {id} {id} 1\n"
            );
            ctl.feed_wire_bytes(reply.as_bytes())
        };
        let first = list(&mut ctl, 4);
        assert_eq!(renamed_tabs(&first).len(), 1);
        assert_eq!(ctl.window_name_for_tab(tab).as_deref(), Some(long.as_str()));
        let again = list(&mut ctl, 5);
        assert!(
            renamed_tabs(&again).is_empty(),
            "same name: nothing to rename"
        );
        // The same name from `%window-renamed`, then a listing: still nothing.
        let _ = ctl.feed_wire_bytes(format!("%window-renamed @1 {long}\n").as_bytes());
        let again = list(&mut ctl, 6);
        assert!(renamed_tabs(&again).is_empty());
    }

    /// A tmux name with bidi controls reaches a prompt without them.
    #[test]
    fn a_prompt_name_has_no_control_or_bidi_characters() {
        assert_eq!(prompt_text("a\u{202e}b\u{2066}c\u{200f}d\u{7}e"), "abcde");
    }

    /// A run of failed listings is reported once; a good listing starts a new run.
    #[test]
    fn failed_listings_are_reported_once_per_run_of_failures() {
        let (mut ctl, _) = attach_one_pane();
        let fail_run = |ctl: &mut TmuxController| {
            let _ = ctl.feed_wire_bytes(b"%window-add @2\n");
            let mut reports = 0;
            for _ in 0..10 {
                let mut actions = ctl.feed_wire_bytes(b"%begin 1 1 1\nbusy\n%error 1 1 1\n");
                actions.extend(ctl.take_notices());
                reports += actions
                    .iter()
                    .filter(|a| {
                        matches!(
                            a,
                            TmuxUiAction::CommandFailed {
                                what: "list windows",
                                ..
                            }
                        )
                    })
                    .count();
                if ctl.listing == Listing::Idle {
                    break;
                }
            }
            reports
        };
        assert_eq!(fail_run(&mut ctl), 1);
        assert_eq!(fail_run(&mut ctl), 0, "same run of failures");
        let _ = ctl.feed_wire_bytes(b"%window-add @3\n");
        let _ = answer_one(&mut ctl);
        assert_eq!(fail_run(&mut ctl), 1, "a good listing ended the run");
    }

    /// T10: the setting says a change applies to new sessions (an attached one keeps running).
    #[test]
    fn the_mode_setting_says_it_applies_to_new_sessions() {
        assert!(MODE_HELP.contains("new sessions"), "{MODE_HELP}");
        assert!(MODE_HELP.contains("Off"), "{MODE_HELP}");
    }

    /// Finding 8: an unplaced pane that dies leaves no `rehydrate` entry behind.
    #[test]
    fn unplaced_pane_that_dies_leaves_no_rehydrate_entry() {
        let mut ctl = TmuxController::new(None);
        let l12 = lay("160x24,0,0{80x24,0,0,1,79x24,81,0,2}");
        let l2 = lay("80x24,0,0,2");
        let _ =
            ctl.feed_wire_bytes(format!("\x1bP1000p%layout-change @1 {l12} {l12} *\n").as_bytes());
        let tab = ctl.all_virtual_tab_ids()[0];
        let _ = ctl.forget_tab(tab);
        assert!(ctl.rehydrate.contains(&TmuxPaneId(1)));
        let _ = ctl.feed_wire_bytes(format!("%layout-change @1 {l2} {l2} *\n").as_bytes());
        assert!(!ctl.rehydrate.contains(&TmuxPaneId(1)), "%1 died");
    }

    /// Every field of the controller that belongs to a session, by name, with its size. The
    /// destructuring names every field, so a new one must be placed here too.
    fn session_state(ctl: &TmuxController) -> Vec<(&'static str, String)> {
        let TmuxController {
            client: _,
            cmd_tx: _,
            cmd_rx: _,
            current_session,
            window_to_tab,
            tab_to_window,
            window_names,
            window_indexes,
            listed_active,
            closed_windows,
            window_panes,
            orphaned_panes,
            pane_to_local,
            local_to_pane,
            user_closed_windows,
            user_killed,
            rehydrate,
            listing,
            listing_errors,
            listing_failure_reported,
            overflow_reported,
            tail_dropped,
            window_layouts,
            relisted_unplaced,
            channels,
            pre_layout,
            inflight,
            hydrated_panes,
            hydrating_tails,
            hydrating_pre_fallback,
            paused_panes,
            continue_sent,
            retry_continue,
            input_queue,
            input_queued_bytes,
            lost_input: _,
            notices: _,
            resize_failure_reported,
            applying_inbound_layout,
            last_sent_size,
            pending_resizes,
            channel_cap_override: _,
        } = ctl;
        let mut kinds: Vec<String> = inflight.values().map(|k| format!("{k:?}")).collect();
        kinds.sort();
        vec![
            ("current_session", format!("{current_session:?}")),
            ("window_to_tab", window_to_tab.len().to_string()),
            ("tab_to_window", tab_to_window.len().to_string()),
            ("window_names", window_names.len().to_string()),
            ("window_indexes", window_indexes.len().to_string()),
            ("listed_active", format!("{listed_active:?}")),
            ("closed_windows", closed_windows.len().to_string()),
            ("window_panes", window_panes.len().to_string()),
            ("orphaned_panes", orphaned_panes.len().to_string()),
            ("pane_to_local", pane_to_local.len().to_string()),
            ("local_to_pane", local_to_pane.len().to_string()),
            ("user_closed_windows", user_closed_windows.len().to_string()),
            ("user_killed", user_killed.len().to_string()),
            ("rehydrate", rehydrate.len().to_string()),
            ("listing", format!("{listing:?}")),
            ("listing_errors", listing_errors.to_string()),
            (
                "listing_failure_reported",
                listing_failure_reported.to_string(),
            ),
            ("overflow_reported", overflow_reported.len().to_string()),
            ("tail_dropped", tail_dropped.len().to_string()),
            ("window_layouts", window_layouts.len().to_string()),
            ("relisted_unplaced", relisted_unplaced.len().to_string()),
            ("channels", channels.len().to_string()),
            ("pre_layout", pre_layout.pane_count().to_string()),
            ("inflight", kinds.join(",")),
            ("hydrated_panes", hydrated_panes.len().to_string()),
            ("hydrating_tails", hydrating_tails.len().to_string()),
            (
                "hydrating_pre_fallback",
                hydrating_pre_fallback.len().to_string(),
            ),
            ("paused_panes", paused_panes.len().to_string()),
            ("continue_sent", continue_sent.len().to_string()),
            ("retry_continue", retry_continue.len().to_string()),
            ("input_queue", input_queue.len().to_string()),
            ("input_queued_bytes", input_queued_bytes.to_string()),
            (
                "resize_failure_reported",
                resize_failure_reported.to_string(),
            ),
            (
                "applying_inbound_layout",
                applying_inbound_layout.to_string(),
            ),
            ("last_sent_size", last_sent_size.len().to_string()),
            ("pending_resizes", pending_resizes.len().to_string()),
        ]
    }

    /// Put something in every session field (names every field, like [`session_state`]).
    fn dirty(ctl: &mut TmuxController) {
        let w = TmuxWindowId(9);
        let tp = TmuxPaneId(9);
        let local = PaneId::alloc();
        let l = nekoterm_core::tmux_cc::parse_layout(&lay("80x24,0,0,9")).expect("layout");
        let ch = PaneChannel::new(tp, ctl.cmd_tx.clone());
        let TmuxController {
            client: _,
            cmd_tx: _,
            cmd_rx: _,
            current_session,
            window_to_tab,
            tab_to_window,
            window_names,
            window_indexes,
            listed_active,
            closed_windows,
            window_panes,
            orphaned_panes,
            pane_to_local,
            local_to_pane,
            user_closed_windows,
            user_killed,
            rehydrate,
            listing,
            listing_errors,
            listing_failure_reported: _,
            overflow_reported: _,
            tail_dropped: _,
            window_layouts,
            relisted_unplaced,
            channels,
            pre_layout,
            inflight,
            hydrated_panes,
            hydrating_tails,
            hydrating_pre_fallback,
            paused_panes,
            continue_sent,
            retry_continue,
            input_queue,
            input_queued_bytes,
            lost_input: _,
            notices: _,
            resize_failure_reported,
            applying_inbound_layout,
            last_sent_size,
            pending_resizes,
            channel_cap_override: _,
        } = ctl;
        *current_session = Some(TmuxSessionId(9));
        window_to_tab.insert(w, 9);
        tab_to_window.insert(9, w);
        window_names.insert(w, "x".into());
        window_indexes.insert(w, 3);
        *listed_active = Some(w);
        closed_windows.insert(TmuxWindowId(5));
        window_panes.insert(w, vec![tp]);
        orphaned_panes.insert(w, vec![PaneId::alloc()]);
        pane_to_local.insert(tp, local);
        local_to_pane.insert(local, (w, tp));
        user_closed_windows.insert(TmuxWindowId(8));
        user_killed.insert(TmuxPaneId(8), UserKill::Owed);
        rehydrate.insert(TmuxPaneId(7));
        *listing = Listing::Owed;
        *listing_errors = 2;
        window_layouts.insert(w, (l, true));
        relisted_unplaced.insert(w);
        channels.insert(tp, ch);
        pre_layout.push(TmuxPaneId(6), b"x");
        inflight.insert(CommandId(9999), InflightKind::Resize);
        hydrated_panes.insert(tp);
        hydrating_tails.insert(tp, VecDeque::new());
        hydrating_pre_fallback.insert(tp, Bytes::from_static(b"x"));
        paused_panes.insert(tp);
        continue_sent.insert(tp);
        retry_continue.insert(tp);
        input_queue.push_back((tp, b"x".to_vec()));
        *input_queued_bytes = 1;
        *resize_failure_reported = true;
        *applying_inbound_layout = true;
        last_sent_size.insert(w, (1, 1));
        pending_resizes.insert(
            w,
            PendingResize {
                cols: 1,
                rows: 1,
                due_at: Instant::now(),
            },
        );
    }

    /// Finding 6: attach, session switch and teardown each clear every session field: after each,
    /// a dirtied controller is in the same state as a clean one that took the same path.
    #[test]
    fn every_session_reset_path_clears_all_session_state() {
        // Teardown.
        let (mut ctl, _) = attach_one_pane();
        dirty(&mut ctl);
        let _ = ctl.teardown(SessionEnd::Exited(0));
        let mut fresh = TmuxController::new(None);
        let _ = fresh.teardown(SessionEnd::Exited(0));
        assert_eq!(session_state(&ctl), session_state(&fresh), "teardown");

        // Attach (after a teardown the client is idle again).
        dirty(&mut ctl);
        let _ = ctl.feed_wire_bytes(b"\x1bP1000p");
        let mut fresh = TmuxController::new(None);
        let _ = fresh.feed_wire_bytes(b"\x1bP1000p");
        assert_eq!(session_state(&ctl), session_state(&fresh), "attach");

        // Session switch.
        let _ = ctl.feed_wire_bytes(b"%session-changed $1 one\n");
        let _ = fresh.feed_wire_bytes(b"%session-changed $1 one\n");
        dirty(&mut ctl);
        ctl.current_session = Some(TmuxSessionId(1));
        let _ = ctl.feed_wire_bytes(b"%session-changed $2 two\n");
        let _ = fresh.feed_wire_bytes(b"%session-changed $2 two\n");
        assert_eq!(session_state(&ctl), session_state(&fresh), "session switch");
    }

    #[test]
    fn moving_paused_pane_to_another_window_sends_continue_instead_of_dropping_pause() {
        let l12 = lay("160x24,0,0{80x24,0,0,1,79x24,81,0,2}");
        let l1 = lay("80x24,0,0,1");
        let l2 = lay("80x24,0,0,2");

        // Case 1: target window @2 layout arrives first (`moved_from_other_window` branch).
        let mut ctl = TmuxController::new(None);
        ctl.channel_cap_override = Some((4, 4096, 1));
        let _ =
            ctl.feed_wire_bytes(format!("\x1bP1000p%layout-change @1 {l12} {l12} *\n").as_bytes());
        // Queue > low_water (1) chunks so `%pause %1` defers continue until drained or moved.
        let _ = ctl.feed_wire_bytes(b"%output %1 aaa\n%output %1 bbb\n%output %1 ccc\n");
        let pause_actions = ctl.feed_wire_bytes(b"%pause %1\n");
        assert!(
            !pause_actions
                .iter()
                .any(|a| matches!(a, TmuxUiAction::Outbound(_))),
            "channel is above low-water so continue is not sent yet"
        );
        assert!(ctl.paused_panes.contains(&TmuxPaneId(1)));
        assert!(!ctl.continue_sent.contains(&TmuxPaneId(1)));

        let move_actions =
            ctl.feed_wire_bytes(format!("%layout-change @2 {l1} {l1} *\n").as_bytes());
        let outbound: String = move_actions
            .iter()
            .filter_map(|a| match a {
                TmuxUiAction::Outbound(b) => Some(String::from_utf8_lossy(b).into_owned()),
                _ => None,
            })
            .collect();
        assert!(
            outbound.contains("refresh-client -A %1:continue\n"),
            "moving paused pane must send continue: {outbound:?}"
        );
        assert!(ctl.paused_panes.contains(&TmuxPaneId(1)));
        assert!(ctl.continue_sent.contains(&TmuxPaneId(1)));
        let _ = ctl.feed_wire_bytes(b"%continue %1\n");
        assert!(!ctl.paused_panes.contains(&TmuxPaneId(1)));
        assert!(!ctl.continue_sent.contains(&TmuxPaneId(1)));

        // Case 2: source window @1 layout arrives first (`old_panes` removal branch).
        let mut ctl = TmuxController::new(None);
        ctl.channel_cap_override = Some((4, 4096, 1));
        let _ =
            ctl.feed_wire_bytes(format!("\x1bP1000p%layout-change @1 {l12} {l12} *\n").as_bytes());
        let _ = ctl.feed_wire_bytes(b"%output %1 aaa\n%output %1 bbb\n%output %1 ccc\n");
        let _ = ctl.feed_wire_bytes(b"%pause %1\n");
        assert!(ctl.paused_panes.contains(&TmuxPaneId(1)));
        assert!(!ctl.continue_sent.contains(&TmuxPaneId(1)));

        let leave_actions =
            ctl.feed_wire_bytes(format!("%layout-change @1 {l2} {l2} *\n").as_bytes());
        let outbound: String = leave_actions
            .iter()
            .filter_map(|a| match a {
                TmuxUiAction::Outbound(b) => Some(String::from_utf8_lossy(b).into_owned()),
                _ => None,
            })
            .collect();
        assert!(
            outbound.contains("refresh-client -A %1:continue\n"),
            "leaving paused pane must send continue: {outbound:?}"
        );
        assert!(ctl.paused_panes.contains(&TmuxPaneId(1)));
        assert!(ctl.continue_sent.contains(&TmuxPaneId(1)));
        let _ = ctl.feed_wire_bytes(b"%continue %1\n");
        assert!(!ctl.paused_panes.contains(&TmuxPaneId(1)));
        assert!(!ctl.continue_sent.contains(&TmuxPaneId(1)));
    }

    #[test]
    fn layout_change_for_new_window_with_only_user_killed_pane_does_not_leak_tab_id() {
        let mut ctl = TmuxController::new(None);
        let l12 = lay("160x24,0,0{80x24,0,0,1,79x24,81,0,2}");
        let l1 = lay("80x24,0,0,1");
        let _ =
            ctl.feed_wire_bytes(format!("\x1bP1000p%layout-change @1 {l12} {l12} *\n").as_bytes());
        let local1 = ctl.pane_to_local[&TmuxPaneId(1)];
        let _ = ctl.close_pane_by_user(local1);
        assert!(ctl.user_killed.contains_key(&TmuxPaneId(1)));

        let actions = ctl.feed_wire_bytes(format!("%layout-change @2 {l1} {l1} *\n").as_bytes());
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, TmuxUiAction::WindowSynced { window, .. } if *window == TmuxWindowId(2))),
            "window with only user-killed pane must not emit WindowSynced"
        );
        assert!(!ctl.window_to_tab.contains_key(&TmuxWindowId(2)));
        assert_eq!(ctl.window_to_tab.len(), 1);
        assert_eq!(ctl.tab_to_window.len(), 1);
        assert!(!ctl.last_sent_size.contains_key(&TmuxWindowId(2)));
    }

    #[test]
    fn dead_paused_pane_continue_error_clears_paused_tracking() {
        let l12 = lay("160x24,0,0{80x24,0,0,1,79x24,81,0,2}");
        let l2 = lay("80x24,0,0,2");

        let mut ctl = TmuxController::new(None);
        ctl.channel_cap_override = Some((4, 4096, 1));
        let _ =
            ctl.feed_wire_bytes(format!("\x1bP1000p%layout-change @1 {l12} {l12} *\n").as_bytes());
        // Queue > low_water chunks so `%pause %1` leaves %1 paused without immediate continue.
        let _ = ctl.feed_wire_bytes(b"%output %1 aaa\n%output %1 bbb\n%output %1 ccc\n");
        let _ = ctl.feed_wire_bytes(b"%pause %1\n");
        assert_eq!(ctl.gateway_summary().paused_panes, 1);

        // Remove %1 from @1 (as if %1 exited rather than moving): continue_pane is sent and tracked.
        let prior_inflight = ctl.inflight.len();
        let _ = ctl.feed_wire_bytes(format!("%layout-change @1 {l2} {l2} *\n").as_bytes());
        let continue_cmd_id = ctl
            .inflight
            .iter()
            .find_map(|(&id, &kind)| {
                (kind == InflightKind::ContinuePane(TmuxPaneId(1))).then_some(id)
            })
            .expect("continue_pane command tracked in inflight");

        // Drain the earlier attach/hydration commands so the FIFO reaches continue_pane.
        for i in 1..=prior_inflight {
            let _ = ctl.feed_wire_bytes(format!("%begin {i} {i} 1\n%end {i} {i} 1\n").as_bytes());
        }
        assert!(
            ctl.inflight.contains_key(&continue_cmd_id),
            "continue_pane should now be next in FIFO"
        );
        assert_eq!(ctl.gateway_summary().paused_panes, 1);

        // Tmux replies with %error because %1 no longer exists.
        let n = prior_inflight + 1;
        let _ = ctl.feed_wire_bytes(
            format!("%begin {n} {n} 1\ncan't find pane: %1\n%error {n} {n} 1\n").as_bytes(),
        );
        assert_eq!(ctl.gateway_summary().paused_panes, 0);
        assert!(!ctl.paused_panes.contains(&TmuxPaneId(1)));
        assert!(!ctl.continue_sent.contains(&TmuxPaneId(1)));
    }
}
