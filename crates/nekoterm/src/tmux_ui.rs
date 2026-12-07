//! Native `tmux -CC` workspace integration controller, virtual pane `Session`/`EventSource`,
//! flow control, resize oscillation guard, and settings helpers.
//!
//! Pure protocol framing and parsing live in `nekoterm_core::tmux_cc`; this module bridges
//! `TmuxClient` to NekoTerm's `Workspace` (`PaneId` / tab ids) and `TerminalView` (`Session` /
//! `EventSource`) with zero GPUI dependencies so every invariant is unit tested directly.

use crate::session::{Connected, EventSource, Session, SessionEnd, SessionEvent};
use crate::ui::display::tab_title_text;
use crate::ui::panes::{self, Axis, Layout, PaneId};
use bytes::Bytes;
use nekoterm_core::tmux_cc::{
    CommandId, MAX_TMUX_PANES, TmuxClient, TmuxEvent, TmuxLayout, TmuxLayoutNode, TmuxPaneId,
    TmuxPhase, TmuxSplitAxis, TmuxWindowId, parse_layout, unescape_octal,
};
use nekoterm_store::settings::AppSettings;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Generic `ui.*` settings key for `tmux -CC` handling (`off` | `ask` | `auto`; absent = `ask`).
pub const SETTING_KEY: &str = "ui.tmux_cc_mode";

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

/// Maximum unescaped bytes hydrated from a single `capture-pane` response.
pub const MAX_CAPTURE_BYTES: usize = 512 * 1024;

/// `pause-after` flow-control threshold in seconds sent on attach (`refresh-client -f pause-after=2`).
pub const PAUSE_AFTER_SECS: u32 = 2;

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
    mode: Arc<AtomicU8>,
    active: Arc<AtomicBool>,
    inband_user_enabled: Arc<AtomicBool>,
    cmd_tx: tokio::sync::mpsc::UnboundedSender<TmuxGateCmd>,
}

impl TmuxAdapterControl {
    pub(crate) fn new(
        initial_mode: TmuxCcMode,
        inband_user_enabled: bool,
    ) -> (Self, tokio::sync::mpsc::UnboundedReceiver<TmuxGateCmd>) {
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        (
            Self {
                mode: Arc::new(AtomicU8::new(initial_mode.to_u8())),
                active: Arc::new(AtomicBool::new(false)),
                inband_user_enabled: Arc::new(AtomicBool::new(inband_user_enabled)),
                cmd_tx,
            },
            cmd_rx,
        )
    }

    /// Update the configured `ui.tmux_cc_mode` live.
    pub fn set_mode(&self, m: TmuxCcMode) {
        self.mode.store(m.to_u8(), Ordering::SeqCst);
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

/// One parsed line from `list-windows -F "#{window_id} #{window_active} #{window_layout} #{window_name}"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedWindow {
    pub window: TmuxWindowId,
    pub active: bool,
    pub layout: TmuxLayout,
    pub name: String,
}

/// Parse one output line from `codec::encode_list_windows()`.
pub fn parse_list_windows_line(line: &str) -> Option<ListedWindow> {
    let mut parts = line.splitn(4, ' ');
    let win_tok = parts.next()?;
    let active_tok = parts.next()?;
    let layout_tok = parts.next()?;
    let raw_name = parts.next().unwrap_or("");

    let window = TmuxWindowId::parse(win_tok)?;
    let active = active_tok == "1";
    let layout = parse_layout(layout_tok).ok()?;
    let name = tab_title_text(raw_name, &window.to_string());
    Some(ListedWindow {
        window,
        active,
        layout,
        name,
    })
}

/// Unescape octal `capture-pane -p -e -C` response lines into terminal output bytes, trimming
/// trailing empty lines and enforcing a hard `max_bytes` cap.
pub fn unescape_capture_lines(lines: &[String], max_bytes: usize) -> Vec<u8> {
    let last_non_empty = lines.iter().rposition(|l| !l.is_empty());
    let Some(end_idx) = last_non_empty else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (idx, line) in lines[..=end_idx].iter().enumerate() {
        if out.len() >= max_bytes {
            break;
        }
        let decoded = unescape_octal(line.as_bytes());
        let rem = max_bytes.saturating_sub(out.len());
        if decoded.len() >= rem {
            out.extend_from_slice(&decoded[..rem]);
            break;
        }
        out.extend_from_slice(&decoded);
        if idx < end_idx && out.len().saturating_add(2) <= max_bytes {
            out.extend_from_slice(b"\r\n");
        }
    }
    out
}

/// Newly created virtual tmux pane ready for `Root` to wrap in a `TerminalView`.
pub struct NewTmuxPane {
    pub tmux_pane: TmuxPaneId,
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
    /// Session metadata updated (`%session-changed`).
    SessionChanged { name: String },
    /// A tmux window was added or its layout changed; `Root` creates or updates its native tab.
    WindowSynced {
        window: TmuxWindowId,
        tab_id: u64,
        name: String,
        layout: Layout,
        active: bool,
        added_panes: Vec<NewTmuxPane>,
        removed_panes: Vec<PaneId>,
    },
    /// A tmux window was renamed (`%window-renamed`).
    WindowRenamed {
        window: TmuxWindowId,
        tab_id: u64,
        name: String,
    },
    /// A tmux window was closed (`%window-close`).
    WindowClosed {
        window: TmuxWindowId,
        tab_id: u64,
        pane_ids: Vec<PaneId>,
    },
    /// Active tmux window changed (`%session-window-changed`).
    ActiveWindowChanged { window: TmuxWindowId, tab_id: u64 },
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
    /// Bytes outside tmux control mode (e.g., after `%exit`) to feed back to the gateway terminal.
    Passthrough(Vec<u8>),
    /// Serialized tmux control-mode commands to write to the gateway session.
    Outbound(Vec<u8>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InflightKind {
    FlowControl,
    ListWindows,
    CapturePane(TmuxPaneId),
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
    window_to_tab: HashMap<TmuxWindowId, u64>,
    tab_to_window: HashMap<u64, TmuxWindowId>,
    window_names: HashMap<TmuxWindowId, String>,
    window_panes: HashMap<TmuxWindowId, Vec<TmuxPaneId>>,
    pane_to_local: HashMap<TmuxPaneId, PaneId>,
    local_to_pane: HashMap<PaneId, (TmuxWindowId, TmuxPaneId)>,
    channels: HashMap<TmuxPaneId, Arc<PaneChannel>>,
    pre_layout: PreLayoutBuffer,
    inflight: HashMap<CommandId, InflightKind>,
    hydrated_panes: HashSet<TmuxPaneId>,
    paused_panes: BTreeSet<TmuxPaneId>,
    continue_sent: HashSet<TmuxPaneId>,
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
            window_to_tab: HashMap::new(),
            tab_to_window: HashMap::new(),
            window_names: HashMap::new(),
            window_panes: HashMap::new(),
            pane_to_local: HashMap::new(),
            local_to_pane: HashMap::new(),
            channels: HashMap::new(),
            pre_layout: PreLayoutBuffer::new(),
            inflight: HashMap::new(),
            hydrated_panes: HashSet::new(),
            paused_panes: BTreeSet::new(),
            continue_sent: HashSet::new(),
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

    pub fn phase(&self) -> TmuxPhase {
        self.client.phase()
    }

    pub fn is_active(&self) -> bool {
        self.client.is_active()
    }

    pub fn tab_id_for_window(&self, window: TmuxWindowId) -> Option<u64> {
        self.window_to_tab.get(&window).copied()
    }

    pub fn window_for_tab(&self, tab_id: u64) -> Option<TmuxWindowId> {
        self.tab_to_window.get(&tab_id).copied()
    }

    pub fn tmux_pane_for_local(&self, pane_id: PaneId) -> Option<(TmuxWindowId, TmuxPaneId)> {
        self.local_to_pane.get(&pane_id).copied()
    }

    pub fn local_pane_for_tmux(&self, pane: TmuxPaneId) -> Option<PaneId> {
        self.pane_to_local.get(&pane).copied()
    }

    pub fn all_virtual_tab_ids(&self) -> Vec<u64> {
        self.window_to_tab.values().copied().collect()
    }

    pub fn applying_inbound_layout(&self) -> bool {
        self.applying_inbound_layout
    }

    /// Suppress outbound resize requests while `Root` applies an inbound `%layout-change`.
    pub fn set_applying_inbound_layout(&mut self, applying: bool) {
        self.applying_inbound_layout = applying;
    }

    /// Snapshot of gateway health and active windows for rendering the gateway status view.
    pub fn gateway_summary(&self) -> GatewaySummary {
        let active_win = self.client.state().active_window;
        let session_name = self
            .client
            .state()
            .session
            .as_ref()
            .map(|(_, name)| tab_title_text(name, "tmux"));
        let mut windows: Vec<GatewayWindowInfo> = self
            .window_to_tab
            .iter()
            .map(|(&window, &tab_id)| {
                let name = self
                    .window_names
                    .get(&window)
                    .cloned()
                    .unwrap_or_else(|| window.to_string());
                let pane_count = self.window_panes.get(&window).map_or(0, Vec::len);
                GatewayWindowInfo {
                    window,
                    tab_id,
                    name,
                    pane_count,
                    active: active_win == Some(window),
                }
            })
            .collect();
        windows.sort_by_key(|w| w.window);
        GatewaySummary {
            session_name,
            windows,
            total_panes: self.pane_to_local.len(),
            paused_panes: self.paused_panes.len(),
        }
    }

    /// Feed raw wire bytes from the gateway stream into `TmuxClient` and produce workspace actions.
    pub fn feed_wire_bytes(&mut self, data: &[u8]) -> Vec<TmuxUiAction> {
        let mut actions = Vec::new();
        let out = self.client.feed(data);

        for ev in out.events {
            match ev {
                TmuxEvent::Entered => {
                    self.inflight.clear();
                    self.hydrated_panes.clear();
                    self.paused_panes.clear();
                    self.continue_sent.clear();
                    // Enable tmux 3.2+ flow control (`pause-after=2`) and query initial windows.
                    if let Ok(id) = self
                        .client
                        .refresh_client_flags(Some(PAUSE_AFTER_SECS), false)
                    {
                        self.inflight.insert(id, InflightKind::FlowControl);
                    }
                    if let Ok(id) = self.client.list_windows() {
                        self.inflight.insert(id, InflightKind::ListWindows);
                    }
                    actions.push(TmuxUiAction::Entered);
                }
                TmuxEvent::SessionChanged { name, .. } => {
                    let clean = tab_title_text(&name, "tmux");
                    actions.push(TmuxUiAction::SessionChanged { name: clean });
                }
                TmuxEvent::Output { pane, data } | TmuxEvent::ExtendedOutput { pane, data, .. } => {
                    if let Some(ch) = self.channels.get(&pane) {
                        let _ = ch.try_push_output(Bytes::from(data));
                    } else {
                        self.pre_layout.push(pane, &data);
                    }
                }
                TmuxEvent::WindowAdd(window) => {
                    self.window_names
                        .entry(window)
                        .or_insert_with(|| window.to_string());
                }
                TmuxEvent::WindowRenamed { window, name } => {
                    let clean = tab_title_text(&name, &window.to_string());
                    self.window_names.insert(window, clean.clone());
                    if let Some(&tab_id) = self.window_to_tab.get(&window) {
                        actions.push(TmuxUiAction::WindowRenamed {
                            window,
                            tab_id,
                            name: clean,
                        });
                    }
                }
                TmuxEvent::WindowClose(window) => {
                    if let Some(closed) = self.close_window_mapping(window, SessionEnd::Exited(0)) {
                        actions.push(TmuxUiAction::WindowClosed {
                            window: closed.window,
                            tab_id: closed.tab_id,
                            pane_ids: closed.pane_ids,
                        });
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
                    if let Some(&tab_id) = self.window_to_tab.get(&window) {
                        actions.push(TmuxUiAction::ActiveWindowChanged { window, tab_id });
                    }
                }
                TmuxEvent::Pause(pane) => {
                    self.paused_panes.insert(pane);
                    let ready_now = self
                        .channels
                        .get(&pane)
                        .is_none_or(|ch| ch.mark_server_paused());
                    if ready_now && self.continue_sent.insert(pane) {
                        let _ = self.client.continue_pane(pane);
                    }
                }
                TmuxEvent::Continue(pane) => {
                    self.paused_panes.remove(&pane);
                    self.continue_sent.remove(&pane);
                    if let Some(ch) = self.channels.get(&pane) {
                        ch.clear_server_paused();
                    }
                }
                TmuxEvent::CommandResponse { id, ok, lines } => {
                    if let Some(cmd_id) = id
                        && let Some(kind) = self.inflight.remove(&cmd_id)
                        && ok
                    {
                        match kind {
                            InflightKind::FlowControl => {}
                            InflightKind::ListWindows => {
                                for line in &lines {
                                    if let Some(listed) = parse_list_windows_line(line) {
                                        self.window_names.insert(listed.window, listed.name);
                                        if let Some(sync) = self.apply_window_layout(
                                            listed.window,
                                            &listed.layout,
                                            listed.active,
                                            true,
                                        ) {
                                            actions.push(sync);
                                        }
                                    }
                                }
                            }
                            InflightKind::CapturePane(pane) => {
                                if let Some(ch) = self.channels.get(&pane) {
                                    let bytes = unescape_capture_lines(&lines, MAX_CAPTURE_BYTES);
                                    if !bytes.is_empty() {
                                        let _ = ch.try_push_output(Bytes::from(bytes));
                                    }
                                }
                            }
                        }
                    }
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
            }
        }

        if self.client.has_outbound() {
            actions.push(TmuxUiAction::Outbound(self.client.take_outbound()));
        }
        if !out.passthrough.is_empty() {
            actions.push(TmuxUiAction::Passthrough(out.passthrough));
        }
        actions
    }

    /// Drain queued commands from virtual panes (`SendKeys` and `PaneDrained`) and return outbound
    /// bytes to write to the gateway session (empty if nothing queued).
    pub fn drain_pane_cmds(&mut self) -> Vec<u8> {
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            match cmd {
                TmuxPaneCmd::SendKeys { pane, data } => {
                    if self.client.is_active() && self.pane_to_local.contains_key(&pane) {
                        let _ = self.client.send_keys(pane, &data);
                    }
                }
                TmuxPaneCmd::PaneDrained(pane) => {
                    if self.client.is_active()
                        && self.paused_panes.contains(&pane)
                        && self.continue_sent.insert(pane)
                    {
                        let _ = self.client.continue_pane(pane);
                    }
                }
            }
        }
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
            if self.client.refresh_window_size(window, cols, rows).is_ok() {
                self.last_sent_size.insert(window, (cols, rows));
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
        let _ = self.client.split_window(pane, axis);
        self.client.take_outbound()
    }

    /// Request tmux to kill `pane` (`kill-pane -t %id`).
    pub fn kill_pane(&mut self, pane: TmuxPaneId) -> Vec<u8> {
        if !self.client.is_active() {
            return Vec::new();
        }
        let _ = self.client.kill_pane(pane);
        self.client.take_outbound()
    }

    /// Request tmux to open a new window (`new-window`).
    pub fn new_window(&mut self) -> Vec<u8> {
        if !self.client.is_active() {
            return Vec::new();
        }
        let _ = self.client.new_window();
        self.client.take_outbound()
    }

    /// Request tmux to select `window` (`select-window -t @id`).
    pub fn select_window(&mut self, window: TmuxWindowId) -> Vec<u8> {
        if !self.client.is_active() {
            return Vec::new();
        }
        let _ = self.client.select_window(window);
        self.client.take_outbound()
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

    /// Close every virtual `PaneChannel` with `end` and clear all controller maps so zero zombie
    /// panes or dangling `PaneId`s remain.
    pub fn teardown(&mut self, end: SessionEnd) -> Vec<TmuxTeardownWindow> {
        for ch in self.channels.values() {
            ch.close_with(end.clone());
        }
        let mut torn_down = Vec::with_capacity(self.window_to_tab.len());
        for (window, tab_id) in self.window_to_tab.drain() {
            let pane_ids = self
                .window_panes
                .remove(&window)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|tp| self.pane_to_local.get(&tp).copied())
                .collect();
            torn_down.push(TmuxTeardownWindow {
                window,
                tab_id,
                pane_ids,
            });
        }
        self.tab_to_window.clear();
        self.window_names.clear();
        self.window_panes.clear();
        self.pane_to_local.clear();
        self.local_to_pane.clear();
        self.channels.clear();
        self.pre_layout.clear();
        self.inflight.clear();
        self.hydrated_panes.clear();
        self.paused_panes.clear();
        self.continue_sent.clear();
        self.applying_inbound_layout = false;
        self.last_sent_size.clear();
        self.pending_resizes.clear();
        self.client.reset();
        torn_down
    }

    fn apply_window_layout(
        &mut self,
        window: TmuxWindowId,
        parsed: &TmuxLayout,
        active: bool,
        hydrate_new_panes: bool,
    ) -> Option<TmuxUiAction> {
        let tab_id = *self.window_to_tab.entry(window).or_insert_with(|| {
            let id = panes::alloc_tab_id();
            self.tab_to_window.insert(id, window);
            id
        });
        let new_tmux_panes = parsed.pane_ids();
        let new_set: HashSet<TmuxPaneId> = new_tmux_panes.iter().copied().collect();

        // Remove panes that left this window's layout.
        let old_panes = self.window_panes.get(&window).cloned().unwrap_or_default();
        let mut removed_panes = Vec::new();
        for old_tp in old_panes {
            if !new_set.contains(&old_tp) {
                if let Some(ch) = self.channels.remove(&old_tp) {
                    ch.close_with(SessionEnd::Exited(0));
                }
                if let Some(local_id) = self.pane_to_local.remove(&old_tp) {
                    self.local_to_pane.remove(&local_id);
                    removed_panes.push(local_id);
                }
                self.paused_panes.remove(&old_tp);
                self.continue_sent.remove(&old_tp);
                self.hydrated_panes.remove(&old_tp);
            }
        }

        // Create channels and virtual sessions for newly introduced panes.
        let mut added_panes = Vec::new();
        for &tp in &new_tmux_panes {
            if !self.pane_to_local.contains_key(&tp) {
                let local_id = PaneId::alloc();
                let ch = match self.channel_cap_override {
                    Some((cap, max_bytes, low)) => {
                        PaneChannel::with_limits(tp, cap, max_bytes, low, self.cmd_tx.clone())
                    }
                    None => PaneChannel::new(tp, self.cmd_tx.clone()),
                };
                if let Some(pre) = self.pre_layout.take(tp) {
                    let _ = ch.try_push_output(pre);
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
                    tmux_pane: tp,
                    pane_id: local_id,
                    connected: Connected { session, events },
                });

                if hydrate_new_panes
                    && self.hydrated_panes.insert(tp)
                    && let Ok(cmd_id) = self.client.capture_pane(tp, CAPTURE_HISTORY_LINES)
                {
                    self.inflight.insert(cmd_id, InflightKind::CapturePane(tp));
                }
            } else if let Some(&local_id) = self.pane_to_local.get(&tp) {
                self.local_to_pane.insert(local_id, (window, tp));
            }
        }

        self.window_panes.insert(window, new_tmux_panes);

        // Record the window dimensions tmux just reported if no user resize is pending so we never
        // echo an identical `refresh-client -C` back after applying the layout.
        if !self.pending_resizes.contains_key(&window) {
            self.last_sent_size
                .insert(window, (parsed.root.width(), parsed.root.height()));
        }

        let layout = tmux_layout_to_panes_layout(&parsed.root, &self.pane_to_local)?;
        let name = self
            .window_names
            .get(&window)
            .cloned()
            .unwrap_or_else(|| window.to_string());

        Some(TmuxUiAction::WindowSynced {
            window,
            tab_id,
            name,
            layout,
            active,
            added_panes,
            removed_panes,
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
        self.last_sent_size.remove(&window);
        self.pending_resizes.remove(&window);
        let tpanes = self.window_panes.remove(&window).unwrap_or_default();
        let mut pane_ids = Vec::with_capacity(tpanes.len());
        for tp in tpanes {
            if let Some(ch) = self.channels.remove(&tp) {
                ch.close_with(end.clone());
            }
            if let Some(local_id) = self.pane_to_local.remove(&tp) {
                self.local_to_pane.remove(&local_id);
                pane_ids.push(local_id);
            }
            self.paused_panes.remove(&tp);
            self.continue_sent.remove(&tp);
            self.hydrated_panes.remove(&tp);
        }
        Some(TmuxTeardownWindow {
            window,
            tab_id,
            pane_ids,
        })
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
        assert_eq!(pane.tmux_pane, TmuxPaneId(7));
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
        assert_eq!(pane1.tmux_pane, TmuxPaneId(1));
        assert_eq!(pane2.tmux_pane, TmuxPaneId(2));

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
            "%begin 1 1 0\n%end 1 1 0\n%begin 2 2 1\n%end 2 2 1\n%begin 3 3 1\n@1 1 {lay5} main shell\n%end 3 3 1\n"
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

        // Step 3: capture-pane reply with octal-escaped ANSI SGR color.
        let cap = "%begin 4 4 1\n\\033[32mhello\\033[0m\nworld\n\n%end 4 4 1\n";
        let _ = ctl.feed_wire_bytes(cap.as_bytes());
        assert_eq!(
            pane5.connected.events.try_recv(),
            Some(SessionEvent::Output(Bytes::from_static(
                b"\x1b[32mhello\x1b[0m\r\nworld"
            )))
        );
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
}
