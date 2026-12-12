//! Pure-Rust `tmux -CC` control-mode protocol engine.
//!
//! Works identically over SSH channels and local PTYs with zero UI or runtime dependencies.
//!
//! # Architecture
//! - [`parser`]: chunk-boundary-invariant DCS (`\x1bP1000p`) / ST (`\x1b\\`) framing, strict
//!   line-length and response-length bounds, octal unescaping, and complete notification parsing.
//! - [`layout`]: bounded recursive-descent parser for tmux layout strings (`checksum,WxH,X,Y{...}`)
//!   with 16-bit checksum verification and normalized split ratios.
//! - [`codec`]: injection-safe encoders for `send-keys -H`, client/window sizing, flow control,
//!   pane capture, and window/pane management commands.
//! - [`TmuxClient`] / [`TmuxState`]: high-level state machine coordinating [`Parser`], FIFO
//!   command correlation (including the implicit initial attach `%begin`/`%end` block), bounded
//!   window/pane tracking, and an outbound wire buffer.

pub mod codec;
pub mod layout;
pub mod parser;
#[cfg(test)]
mod testkit;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

pub use layout::{
    LayoutError, TmuxLayout, TmuxLayoutNode, TmuxSplitAxis, parse_layout, tmux_layout_checksum,
};
pub use parser::{DCS_START, FeedOutput, Parser, ST_END, unescape_octal};

use parser::ParsedEvent;

/// Maximum wire bytes accepted in a single control-mode line (256 KiB).
pub const MAX_LINE_BYTES: usize = 256 * 1024;
/// Maximum lines accepted inside a single `%begin`..`%end`/`%error` command response.
pub const MAX_COMMAND_RESPONSE_LINES: usize = 65_536;
/// Maximum cumulative UTF-8 bytes accepted inside a single `%begin`..`%end`/`%error` command response (16 MiB).
pub const MAX_COMMAND_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum concurrent in-flight commands queued for FIFO correlation.
pub const MAX_INFLIGHT_COMMANDS: usize = 256;
/// Maximum nesting depth allowed in a parsed tmux layout tree.
pub const MAX_LAYOUT_DEPTH: usize = 32;
/// Maximum leaf panes allowed in a single tmux layout or paused-pane set.
pub const MAX_TMUX_PANES: usize = 128;
/// Maximum tracked windows per attached tmux session.
pub const MAX_TMUX_WINDOWS: usize = 64;
/// Maximum raw input bytes encoded into a single `send-keys -H` command.
pub const MAX_SEND_KEYS_CHUNK_BYTES: usize = 256;
/// Maximum Unicode scalar values preserved in untrusted server labels (window/session names, exit reasons).
pub const MAX_LABEL_CHARS: usize = 256;

/// Typed tmux window identifier (`@<id>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TmuxWindowId(pub u64);

impl TmuxWindowId {
    /// Returns the numeric window ID without the `@` prefix.
    pub const fn as_u64(self) -> u64 {
        self.0
    }

    /// Parses a tmux window ID token of the form `@<digits>`.
    pub fn parse(s: &str) -> Option<Self> {
        Self::parse_bytes(s.as_bytes())
    }

    pub(crate) fn parse_bytes(bytes: &[u8]) -> Option<Self> {
        parse_prefixed_u64(bytes, b'@').map(Self)
    }
}

impl fmt::Display for TmuxWindowId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "@{}", self.0)
    }
}

/// Typed tmux pane identifier (`%<id>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TmuxPaneId(pub u64);

impl TmuxPaneId {
    /// Returns the numeric pane ID without the `%` prefix.
    pub const fn as_u64(self) -> u64 {
        self.0
    }

    /// Parses a tmux pane ID token of the form `%<digits>`.
    pub fn parse(s: &str) -> Option<Self> {
        Self::parse_bytes(s.as_bytes())
    }

    pub(crate) fn parse_bytes(bytes: &[u8]) -> Option<Self> {
        parse_prefixed_u64(bytes, b'%').map(Self)
    }
}

impl fmt::Display for TmuxPaneId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "%{}", self.0)
    }
}

/// Typed tmux session identifier (`$<id>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TmuxSessionId(pub u64);

impl TmuxSessionId {
    /// Returns the numeric session ID without the `$` prefix.
    pub const fn as_u64(self) -> u64 {
        self.0
    }

    /// Parses a tmux session ID token of the form `$<digits>`.
    pub fn parse(s: &str) -> Option<Self> {
        Self::parse_bytes(s.as_bytes())
    }

    pub(crate) fn parse_bytes(bytes: &[u8]) -> Option<Self> {
        parse_prefixed_u64(bytes, b'$').map(Self)
    }
}

impl fmt::Display for TmuxSessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "${}", self.0)
    }
}

/// Client-assigned monotonically increasing identifier for FIFO correlation of tmux commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CommandId(pub u64);

impl CommandId {
    /// Returns the raw numeric command ID.
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

impl fmt::Display for CommandId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Errors raised by the tmux control-mode parser, layout engine, or client command queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TmuxError {
    /// A single control-mode line exceeded [`MAX_LINE_BYTES`]; control mode was aborted.
    LineTooLong { limit: usize },
    /// A `%begin`..`%end` response exceeded [`MAX_COMMAND_RESPONSE_LINES`]; control mode was aborted.
    ResponseTooLong { limit: usize },
    /// A `%begin`..`%end` response exceeded [`MAX_COMMAND_RESPONSE_BYTES`]; control mode was aborted.
    ResponseTooLarge { limit: usize },
    /// Caller attempted to enqueue more than [`MAX_INFLIGHT_COMMANDS`] pending commands.
    TooManyInflightCommands { limit: usize },
    /// Tracked window count reached [`MAX_TMUX_WINDOWS`].
    WindowLimitExceeded { limit: usize },
    /// Received a stray `%end`/`%error` outside an active command block.
    UnexpectedBlockEnd,
    /// A control-mode notification line was syntactically invalid.
    MalformedNotification(String),
    /// A tmux window layout string failed validation.
    InvalidLayout(LayoutError),
    /// Outbound command was empty/whitespace, a `#` comment, over [`MAX_LINE_BYTES`], or contained `\n`, `\r`, or `\0`.
    InvalidCommand,
    /// Attempted to enqueue an outbound tmux command while not actively in control mode.
    NotAttached,
}

impl From<LayoutError> for TmuxError {
    fn from(err: LayoutError) -> Self {
        Self::InvalidLayout(err)
    }
}

impl fmt::Display for TmuxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TmuxError::LineTooLong { limit } => {
                write!(f, "tmux control-mode line exceeded {limit} bytes")
            }
            TmuxError::ResponseTooLong { limit } => {
                write!(f, "tmux command response exceeded {limit} lines")
            }
            TmuxError::ResponseTooLarge { limit } => {
                write!(f, "tmux command response exceeded {limit} bytes")
            }
            TmuxError::TooManyInflightCommands { limit } => {
                write!(f, "too many in-flight tmux commands (limit {limit})")
            }
            TmuxError::WindowLimitExceeded { limit } => {
                write!(f, "tmux window count exceeded limit ({limit})")
            }
            TmuxError::UnexpectedBlockEnd => {
                write!(f, "unexpected %end/%error outside active command block")
            }
            TmuxError::MalformedNotification(msg) => {
                write!(f, "malformed tmux notification: {msg}")
            }
            TmuxError::InvalidLayout(err) => write!(f, "invalid tmux layout: {err}"),
            TmuxError::InvalidCommand => write!(f, "invalid tmux control-mode command"),
            TmuxError::NotAttached => write!(f, "tmux control mode is not active"),
        }
    }
}

impl std::error::Error for TmuxError {}

/// Events emitted by the tmux control-mode protocol engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TmuxEvent {
    Entered,
    Output {
        pane: TmuxPaneId,
        data: Vec<u8>,
    },
    ExtendedOutput {
        pane: TmuxPaneId,
        age_ms: u64,
        data: Vec<u8>,
    },
    WindowAdd(TmuxWindowId),
    WindowClose(TmuxWindowId),
    WindowRenamed {
        window: TmuxWindowId,
        name: String,
    },
    UnlinkedWindowAdd(TmuxWindowId),
    UnlinkedWindowClose(TmuxWindowId),
    UnlinkedWindowRenamed {
        window: TmuxWindowId,
        name: String,
    },
    LayoutChange {
        window: TmuxWindowId,
        layout: String,
        visible_layout: Option<String>,
        flags: Option<String>,
    },
    SessionChanged {
        session: TmuxSessionId,
        name: String,
    },
    /// `%session-renamed $id name`. Sent for any session on the server.
    SessionRenamed {
        session: TmuxSessionId,
        name: String,
    },
    /// `%subscription-changed name session window index pane : value` for a subscription made
    /// with `refresh-client -B`. `session` is `None` when the notice names none (`-`). The
    /// value is server text: cleaned of control characters and bounded, never trusted.
    SubscriptionChanged {
        name: String,
        session: Option<TmuxSessionId>,
        value: String,
    },
    SessionsChanged,
    SessionWindowChanged {
        session: TmuxSessionId,
        window: TmuxWindowId,
    },
    Pause(TmuxPaneId),
    Continue(TmuxPaneId),
    CommandResponse {
        id: Option<CommandId>,
        ok: bool,
        lines: Vec<String>,
    },
    Exited {
        reason: Option<String>,
    },
    ProtocolError(TmuxError),
}

/// Lifecycle phase of [`TmuxClient`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TmuxPhase {
    /// Waiting for `\x1bP1000p`; all bytes pass through untouched.
    Passthrough,
    /// Actively attached in tmux control mode.
    Active,
    /// Exited control mode cleanly via `%exit` or ST (`\x1b\\`).
    Exited,
    /// Aborted control mode due to a fatal framing/DoS protocol error (`LineTooLong` / `ResponseTooLong`).
    Aborted,
}

/// Tracked state of a single linked tmux window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmuxWindowState {
    pub id: TmuxWindowId,
    pub name: String,
    pub layout: Option<TmuxLayout>,
    pub raw_layout: Option<String>,
    pub visible_layout: Option<String>,
    pub flags: Option<String>,
}

impl TmuxWindowState {
    fn new(id: TmuxWindowId) -> Self {
        Self {
            id,
            name: String::new(),
            layout: None,
            raw_layout: None,
            visible_layout: None,
            flags: None,
        }
    }
}

/// Bounded snapshot of the currently attached tmux session's windows, layouts, and paused panes.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TmuxState {
    pub session: Option<(TmuxSessionId, String)>,
    pub active_window: Option<TmuxWindowId>,
    pub windows: BTreeMap<TmuxWindowId, TmuxWindowState>,
    pub paused_panes: BTreeSet<TmuxPaneId>,
}

impl TmuxState {
    /// Clears all tracked session, window, and pane state.
    pub fn clear(&mut self) {
        self.session = None;
        self.active_window = None;
        self.windows.clear();
        self.paused_panes.clear();
    }

    /// Collects all known pane IDs across all tracked windows' parsed layouts.
    pub fn all_pane_ids(&self) -> Vec<TmuxPaneId> {
        let mut panes = Vec::new();
        for win in self.windows.values() {
            if let Some(layout) = &win.layout {
                panes.extend(layout.pane_ids());
            }
        }
        panes
    }
}

/// High-level `tmux -CC` control-mode state machine coordinating [`Parser`], FIFO command
/// correlation, tracked [`TmuxState`], and an outbound command buffer.
#[derive(Debug)]
pub struct TmuxClient {
    parser: Parser,
    phase: TmuxPhase,
    state: TmuxState,
    next_command_id: u64,
    pending_commands: VecDeque<CommandId>,
    outbound_buf: Vec<u8>,
}

impl Default for TmuxClient {
    fn default() -> Self {
        Self::new()
    }
}

impl TmuxClient {
    /// Creates a new client starting in [`TmuxPhase::Passthrough`].
    pub fn new() -> Self {
        Self {
            parser: Parser::new(),
            phase: TmuxPhase::Passthrough,
            state: TmuxState::default(),
            next_command_id: 1,
            pending_commands: VecDeque::new(),
            outbound_buf: Vec::new(),
        }
    }

    /// Returns the current protocol lifecycle phase.
    pub fn phase(&self) -> TmuxPhase {
        self.phase
    }

    /// Returns `true` when actively in tmux control mode.
    pub fn is_active(&self) -> bool {
        self.phase == TmuxPhase::Active
    }

    /// Returns the current tracked session/window/pane state.
    pub fn state(&self) -> &TmuxState {
        &self.state
    }

    /// Returns the number of outbound commands still awaiting a `%begin`..`%end`/`%error` reply.
    pub fn pending_command_count(&self) -> usize {
        self.pending_commands.len()
    }

    /// Returns `true` if serialized command bytes are waiting to be written to the transport.
    pub fn has_outbound(&self) -> bool {
        !self.outbound_buf.is_empty()
    }

    /// Drains and returns all queued outbound command bytes ready to write to the PTY/SSH stream.
    pub fn take_outbound(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.outbound_buf)
    }

    /// Flushes any partial DCS prefix or pending ESC held at EOF back to passthrough bytes.
    pub fn flush_passthrough(&mut self) -> Vec<u8> {
        self.parser.flush_passthrough()
    }

    /// Resets the client completely back to [`TmuxPhase::Passthrough`].
    pub fn reset(&mut self) {
        self.parser.reset();
        self.phase = TmuxPhase::Passthrough;
        self.state.clear();
        self.pending_commands.clear();
        self.outbound_buf.clear();
    }

    /// Feeds raw bytes from the remote/local stream, updating [`TmuxState`] and correlating
    /// command responses against the FIFO queue in exact wire order.
    pub fn feed(&mut self, data: &[u8]) -> FeedOutput {
        let mut out = FeedOutput::default();
        let phase = &mut self.phase;
        let state = &mut self.state;
        let pending = &mut self.pending_commands;
        let outbound = &mut self.outbound_buf;

        self.parser
            .feed_with_sink(data, &mut out.passthrough, |parsed| match parsed {
                ParsedEvent::CommandBlock { flags, ok, lines } => {
                    // In real tmux (`cmd-queue.c`), commands sent by the control-mode client over
                    // stdin set `CMDQ_STATE_CONTROL` -> `flags = 1` (`(flags & 1) != 0`), whereas
                    // the implicit initial attach/new-session block and non-control hooks carry
                    // `flags = 0` (`(flags & 1) == 0`). Only client-originated blocks pop from
                    // the FIFO queue.
                    let id = if (flags & 1) != 0 {
                        pending.pop_front()
                    } else {
                        None
                    };
                    out.events
                        .push(TmuxEvent::CommandResponse { id, ok, lines });
                }
                ParsedEvent::Aborted(err) => {
                    *phase = TmuxPhase::Aborted;
                    state.clear();
                    pending.clear();
                    outbound.clear();
                    out.events.push(TmuxEvent::ProtocolError(err));
                }
                ParsedEvent::Event(ev) => {
                    // tmux writes a window's close notification after unlinking it, so a closed
                    // window of the attached session (`kill-window`, its last shell exiting)
                    // arrives as `%unlinked-window-close` (seen with tmux 3.5a). A window this
                    // client tracks is one of ours: report it as a plain close. A window it never
                    // tracked belongs to another session and stays unlinked.
                    let ev = match ev {
                        TmuxEvent::UnlinkedWindowClose(window)
                            if state.windows.contains_key(&window) =>
                        {
                            TmuxEvent::WindowClose(window)
                        }
                        other => other,
                    };
                    let extra_err = apply_event(phase, state, pending, outbound, &ev);
                    out.events.push(ev);
                    if let Some(err) = extra_err {
                        out.events.push(TmuxEvent::ProtocolError(err));
                    }
                }
            });

        out
    }

    /// Enqueues a raw single-line tmux control-mode command for FIFO response correlation.
    ///
    /// Rejects commands when not [`TmuxPhase::Active`], when [`MAX_INFLIGHT_COMMANDS`] would be
    /// exceeded, or when `cmd` is empty, exceeds [`MAX_LINE_BYTES`], or contains `\n`, `\r`, or
    /// `\0` (which would split the wire line and desynchronize FIFO correlation).
    pub fn queue_command(&mut self, cmd: &str) -> Result<CommandId, TmuxError> {
        if self.phase != TmuxPhase::Active {
            return Err(TmuxError::NotAttached);
        }
        validate_outbound_command(cmd)?;
        if self.pending_commands.len() >= MAX_INFLIGHT_COMMANDS {
            return Err(TmuxError::TooManyInflightCommands {
                limit: MAX_INFLIGHT_COMMANDS,
            });
        }
        let id = self.alloc_command_id();
        self.pending_commands.push_back(id);
        self.outbound_buf.extend_from_slice(cmd.as_bytes());
        self.outbound_buf.push(b'\n');
        Ok(id)
    }

    /// Atomically enqueues one or more `send-keys -H` commands for `data`.
    ///
    /// Fails with [`TmuxError::TooManyInflightCommands`] without enqueueing any partial chunks
    /// if the chunk count would exceed [`MAX_INFLIGHT_COMMANDS`].
    pub fn send_keys(
        &mut self,
        pane: TmuxPaneId,
        data: &[u8],
    ) -> Result<Vec<CommandId>, TmuxError> {
        if self.phase != TmuxPhase::Active {
            return Err(TmuxError::NotAttached);
        }
        let cmds = codec::encode_send_keys_hex(pane, data);
        if self.pending_commands.len().saturating_add(cmds.len()) > MAX_INFLIGHT_COMMANDS {
            return Err(TmuxError::TooManyInflightCommands {
                limit: MAX_INFLIGHT_COMMANDS,
            });
        }
        let mut ids = Vec::with_capacity(cmds.len());
        for cmd in cmds {
            let id = self.alloc_command_id();
            self.pending_commands.push_back(id);
            self.outbound_buf.extend_from_slice(cmd.as_bytes());
            self.outbound_buf.push(b'\n');
            ids.push(id);
        }
        Ok(ids)
    }

    /// Enqueues `refresh-client -C <cols>x<rows>`.
    pub fn refresh_client_size(&mut self, cols: u16, rows: u16) -> Result<CommandId, TmuxError> {
        let cmd = codec::encode_refresh_client_size(cols, rows);
        self.queue_command(&cmd)
    }

    /// Enqueues `refresh-client -C @<window>:<cols>x<rows>`.
    pub fn refresh_window_size(
        &mut self,
        window: TmuxWindowId,
        cols: u16,
        rows: u16,
    ) -> Result<CommandId, TmuxError> {
        let cmd = codec::encode_refresh_window_size(window, cols, rows);
        self.queue_command(&cmd)
    }

    /// Enqueues `refresh-client -f <flags>`.
    pub fn refresh_client_flags(
        &mut self,
        pause_after_secs: Option<u32>,
        read_only: bool,
    ) -> Result<CommandId, TmuxError> {
        let cmd = codec::encode_refresh_client_flags(pause_after_secs, read_only);
        self.queue_command(&cmd)
    }

    /// Enqueues the window-order subscription (`refresh-client -B`, tmux 3.2+).
    pub fn subscribe_window_order(&mut self) -> Result<CommandId, TmuxError> {
        let cmd = codec::encode_subscribe_window_order();
        self.queue_command(&cmd)
    }

    /// Enqueues `refresh-client -A %<pane>:continue`.
    pub fn continue_pane(&mut self, pane: TmuxPaneId) -> Result<CommandId, TmuxError> {
        let cmd = codec::encode_continue_pane(pane);
        self.queue_command(&cmd)
    }

    /// Enqueues `list-windows` in machine-parseable format.
    pub fn list_windows(&mut self) -> Result<CommandId, TmuxError> {
        let cmd = codec::encode_list_windows();
        self.queue_command(&cmd)
    }

    /// Enqueues `capture-pane -p -e -C -t %<pane> -S ...`.
    pub fn capture_pane(
        &mut self,
        pane: TmuxPaneId,
        history_lines: u32,
    ) -> Result<CommandId, TmuxError> {
        let cmd = codec::encode_capture_pane(pane, history_lines);
        self.queue_command(&cmd)
    }

    /// Enqueues a `display-message` query for `pane`'s cursor and height
    /// ([`codec::encode_pane_cursor`]).
    pub fn pane_cursor(&mut self, pane: TmuxPaneId) -> Result<CommandId, TmuxError> {
        let cmd = codec::encode_pane_cursor(pane);
        self.queue_command(&cmd)
    }

    /// Enqueues `new-window`.
    pub fn new_window(&mut self) -> Result<CommandId, TmuxError> {
        let cmd = codec::encode_new_window();
        self.queue_command(&cmd)
    }

    /// Enqueues `split-window -h|-v -t %<pane>`.
    pub fn split_window(
        &mut self,
        pane: TmuxPaneId,
        axis: TmuxSplitAxis,
    ) -> Result<CommandId, TmuxError> {
        let cmd = codec::encode_split_window(pane, axis);
        self.queue_command(&cmd)
    }

    /// Enqueues `kill-pane -t %<pane>`.
    pub fn kill_pane(&mut self, pane: TmuxPaneId) -> Result<CommandId, TmuxError> {
        let cmd = codec::encode_kill_pane(pane);
        self.queue_command(&cmd)
    }

    /// Enqueues `select-window -t @<window>`.
    pub fn select_window(&mut self, window: TmuxWindowId) -> Result<CommandId, TmuxError> {
        let cmd = codec::encode_select_window(window);
        self.queue_command(&cmd)
    }

    /// Enqueues `rename-window -t @<window> '<name>'`, or, for a name with nothing printable,
    /// `automatic-rename on` (tmux names the window after its running program again).
    pub fn rename_window(
        &mut self,
        window: TmuxWindowId,
        name: &str,
    ) -> Result<CommandId, TmuxError> {
        let cmd = codec::encode_rename_window(window, name)
            .unwrap_or_else(|| codec::encode_automatic_rename(window));
        self.queue_command(&cmd)
    }

    /// Enqueues `rename-session -t '$<session>' '<name>'`; None (nothing sent) for a name with
    /// nothing printable: a tmux session always has a name.
    pub fn rename_session(
        &mut self,
        session: TmuxSessionId,
        name: &str,
    ) -> Option<Result<CommandId, TmuxError>> {
        let cmd = codec::encode_rename_session(session, name)?;
        Some(self.queue_command(&cmd))
    }

    /// Enqueues `detach-client`.
    pub fn detach(&mut self) -> Result<CommandId, TmuxError> {
        let cmd = codec::encode_detach_client();
        self.queue_command(&cmd)
    }

    fn alloc_command_id(&mut self) -> CommandId {
        let id = CommandId(self.next_command_id);
        self.next_command_id = self.next_command_id.wrapping_add(1).max(1);
        id
    }
}

fn validate_outbound_command(cmd: &str) -> Result<(), TmuxError> {
    if cmd.len() > MAX_LINE_BYTES {
        return Err(TmuxError::InvalidCommand);
    }
    if cmd.bytes().any(|b| matches!(b, b'\n' | b'\r' | 0)) {
        return Err(TmuxError::InvalidCommand);
    }
    let trimmed = cmd.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return Err(TmuxError::InvalidCommand);
    }
    Ok(())
}

fn apply_event(
    phase: &mut TmuxPhase,
    state: &mut TmuxState,
    pending: &mut VecDeque<CommandId>,
    outbound: &mut Vec<u8>,
    ev: &TmuxEvent,
) -> Option<TmuxError> {
    match ev {
        TmuxEvent::Entered => {
            *phase = TmuxPhase::Active;
            state.clear();
            pending.clear();
            outbound.clear();
        }
        TmuxEvent::Exited { .. } => {
            *phase = TmuxPhase::Exited;
            state.clear();
            pending.clear();
            outbound.clear();
        }
        TmuxEvent::WindowAdd(window) => {
            if !state.windows.contains_key(window) {
                if state.windows.len() >= MAX_TMUX_WINDOWS {
                    return Some(TmuxError::WindowLimitExceeded {
                        limit: MAX_TMUX_WINDOWS,
                    });
                }
                state.windows.insert(*window, TmuxWindowState::new(*window));
            }
        }
        TmuxEvent::WindowClose(window) => {
            if let Some(removed) = state.windows.remove(window)
                && let Some(layout) = removed.layout
            {
                prune_removed_paused_panes(state, &layout.pane_ids());
            }
            if state.active_window == Some(*window) {
                state.active_window = None;
            }
        }
        TmuxEvent::WindowRenamed { window, name } => {
            if let Some(w) = state.windows.get_mut(window) {
                w.name.clone_from(name);
            } else if state.windows.len() < MAX_TMUX_WINDOWS {
                let mut w = TmuxWindowState::new(*window);
                w.name.clone_from(name);
                state.windows.insert(*window, w);
            } else {
                return Some(TmuxError::WindowLimitExceeded {
                    limit: MAX_TMUX_WINDOWS,
                });
            }
        }
        TmuxEvent::LayoutChange {
            window,
            layout,
            visible_layout,
            flags,
        } => {
            let (parsed_layout, layout_err) = match parse_layout(layout) {
                Ok(parsed) => (Some(parsed), None),
                Err(err) => (None, Some(TmuxError::InvalidLayout(err))),
            };
            let old_panes: Vec<TmuxPaneId> = state
                .windows
                .get(window)
                .and_then(|w| w.layout.as_ref())
                .map(TmuxLayout::pane_ids)
                .unwrap_or_default();
            let entry = if let Some(existing) = state.windows.get_mut(window) {
                existing
            } else if state.windows.len() < MAX_TMUX_WINDOWS {
                state
                    .windows
                    .entry(*window)
                    .or_insert_with(|| TmuxWindowState::new(*window))
            } else {
                return Some(TmuxError::WindowLimitExceeded {
                    limit: MAX_TMUX_WINDOWS,
                });
            };
            entry.raw_layout = Some(layout.clone());
            entry.layout = parsed_layout;
            entry.visible_layout.clone_from(visible_layout);
            entry.flags.clone_from(flags);
            if flags.as_deref().is_some_and(|f| f.contains('*')) {
                state.active_window = Some(*window);
            }
            prune_removed_paused_panes(state, &old_panes);
            if let Some(err) = layout_err {
                return Some(err);
            }
        }
        TmuxEvent::SessionChanged { session, name } => {
            let switched_session = state
                .session
                .as_ref()
                .is_some_and(|(old_id, _)| *old_id != *session);
            if switched_session {
                state.windows.clear();
                state.active_window = None;
                state.paused_panes.clear();
            }
            state.session = Some((*session, name.clone()));
        }
        TmuxEvent::SessionRenamed { session, name } => {
            // The notification covers every session on the server; only ours counts.
            if let Some((cur_id, cur_name)) = state.session.as_mut()
                && *cur_id == *session
            {
                cur_name.clone_from(name);
            }
        }
        TmuxEvent::SessionWindowChanged { session, window } => {
            if state
                .session
                .as_ref()
                .is_none_or(|(cur_id, _)| *cur_id == *session)
            {
                state.active_window = Some(*window);
            }
        }
        TmuxEvent::Pause(pane) => {
            if state.paused_panes.len() < MAX_TMUX_PANES {
                state.paused_panes.insert(*pane);
            }
        }
        TmuxEvent::Continue(pane) => {
            state.paused_panes.remove(pane);
        }
        TmuxEvent::Output { .. }
        | TmuxEvent::ExtendedOutput { .. }
        | TmuxEvent::UnlinkedWindowAdd(_)
        | TmuxEvent::UnlinkedWindowClose(_)
        | TmuxEvent::UnlinkedWindowRenamed { .. }
        | TmuxEvent::SessionsChanged
        | TmuxEvent::SubscriptionChanged { .. }
        | TmuxEvent::CommandResponse { .. }
        | TmuxEvent::ProtocolError(_) => {}
    }
    None
}

fn prune_removed_paused_panes(state: &mut TmuxState, old_panes: &[TmuxPaneId]) {
    if old_panes.is_empty() || state.paused_panes.is_empty() {
        return;
    }
    // Only a pane that is paused and just left a layout can need to be forgotten; looking for it
    // in the other windows' layouts is what costs, so it is skipped when there is none (a server
    // sending small layout changes would otherwise make every one cost the whole table).
    let mut gone: BTreeSet<TmuxPaneId> = old_panes
        .iter()
        .copied()
        .filter(|p| state.paused_panes.contains(p))
        .collect();
    if gone.is_empty() {
        return;
    }
    for win in state.windows.values() {
        if let Some(layout) = &win.layout {
            for pane in layout.pane_ids() {
                gone.remove(&pane);
            }
            if gone.is_empty() {
                return;
            }
        }
    }
    for pane in gone {
        state.paused_panes.remove(&pane);
    }
}

pub(crate) fn parse_prefixed_u64(bytes: &[u8], prefix: u8) -> Option<u64> {
    if bytes.len() < 2 || bytes[0] != prefix {
        return None;
    }
    parse_ascii_u64(&bytes[1..])
}

pub(crate) fn parse_ascii_u64(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() {
        return None;
    }
    let mut acc: u64 = 0;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add(u64::from(b - b'0'))?;
    }
    Some(acc)
}

pub(crate) fn parse_ascii_i64(bytes: &[u8]) -> Option<i64> {
    if bytes.is_empty() {
        return None;
    }
    let (neg, digits) = if bytes[0] == b'-' {
        (true, &bytes[1..])
    } else {
        (false, bytes)
    };
    if digits.is_empty() {
        return None;
    }
    let mut acc: i64 = 0;
    for &b in digits {
        if !b.is_ascii_digit() {
            return None;
        }
        let d = i64::from(b - b'0');
        acc = if neg {
            acc.checked_mul(10)?.checked_sub(d)?
        } else {
            acc.checked_mul(10)?.checked_add(d)?
        };
    }
    Some(acc)
}

/// Sanitizes untrusted display text from a tmux server (strips control, bidi, and zero-width
/// characters, and caps length at `max_chars` scalar values).
pub(crate) fn sanitize_label(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(
                    *c,
                    '\u{200b}'..='\u{200f}'
                        | '\u{202a}'..='\u{202e}'
                        | '\u{2066}'..='\u{2069}'
                        | '\u{feff}'
                )
        })
        .take(max_chars)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_ids_parse_and_display() {
        assert_eq!(TmuxWindowId::parse("@0"), Some(TmuxWindowId(0)));
        assert_eq!(
            TmuxWindowId::parse("@42").map(|w| w.to_string()),
            Some("@42".into())
        );
        assert_eq!(TmuxWindowId::parse("%0"), None);
        assert_eq!(TmuxWindowId::parse("@"), None);
        assert_eq!(TmuxWindowId::parse("@-1"), None);
        assert_eq!(TmuxWindowId::parse("@+1"), None);

        assert_eq!(TmuxPaneId::parse("%15"), Some(TmuxPaneId(15)));
        assert_eq!(
            TmuxPaneId::parse("%15").map(|p| p.to_string()),
            Some("%15".into())
        );
        assert_eq!(TmuxPaneId::parse("@15"), None);

        assert_eq!(TmuxSessionId::parse("$3"), Some(TmuxSessionId(3)));
        assert_eq!(
            TmuxSessionId::parse("$3").map(|s| s.to_string()),
            Some("$3".into())
        );
        assert_eq!(TmuxSessionId::parse("$abc"), None);
    }

    #[test]
    fn fifo_correlation_handles_initial_attach_block_and_errors() {
        let mut client = TmuxClient::new();
        assert_eq!(client.phase(), TmuxPhase::Passthrough);
        assert_eq!(client.list_windows(), Err(TmuxError::NotAttached));

        // Enter control mode.
        let entered = client.feed(DCS_START);
        assert_eq!(entered.events, vec![TmuxEvent::Entered]);
        assert!(client.is_active());

        // Pipeline two client commands BEFORE tmux's implicit initial attach block (`flags = 0`) arrives.
        let id1 = client.list_windows().expect("queue list-windows");
        let id2 = client
            .refresh_client_size(120, 40)
            .expect("queue refresh-client");
        assert_eq!(client.pending_command_count(), 2);
        let wire_out = String::from_utf8(client.take_outbound()).expect("utf8 outbound");
        assert!(wire_out.contains("list-windows -F"));
        assert!(wire_out.contains("refresh-client -C 120x40\n"));
        assert!(!client.has_outbound());

        // Real tmux sends implicit initial attach block with `flags = 0`, followed by client
        // command replies with `flags = 1` (`CMDQ_STATE_CONTROL`).
        let replies = concat!(
            "%begin 1700000000 1 0\n",
            "%end 1700000000 1 0\n",
            "%begin 1700000000 2 1\n",
            "@0 1 b25d,80x24,0,0,0 bash\n",
            "%end 1700000000 2 1\n",
            "%begin 1700000000 3 1\n",
            "bad size\n",
            "%error 1700000000 3 1\n"
        );
        let out = client.feed(replies.as_bytes());
        assert_eq!(client.pending_command_count(), 0);
        assert_eq!(
            out.events,
            vec![
                TmuxEvent::CommandResponse {
                    id: None,
                    ok: true,
                    lines: vec![],
                },
                TmuxEvent::CommandResponse {
                    id: Some(id1),
                    ok: true,
                    lines: vec![String::from("@0 1 b25d,80x24,0,0,0 bash")],
                },
                TmuxEvent::CommandResponse {
                    id: Some(id2),
                    ok: false,
                    lines: vec![String::from("bad size")],
                },
            ]
        );
    }

    #[test]
    fn implicit_initial_block_with_flags_zero_before_first_command() {
        let mut client = TmuxClient::new();
        let out = client.feed(b"\x1bP1000p\n%begin 1 1 0\n%end 1 1 0\n");
        assert_eq!(
            out.events,
            vec![
                TmuxEvent::Entered,
                TmuxEvent::CommandResponse {
                    id: None,
                    ok: true,
                    lines: vec![],
                },
            ]
        );

        let id1 = client.new_window().expect("queue new-window");
        let reply = client.feed(b"%begin 1 2 1\n%end 1 2 1\n");
        assert_eq!(
            reply.events,
            vec![TmuxEvent::CommandResponse {
                id: Some(id1),
                ok: true,
                lines: vec![],
            }]
        );
    }

    #[test]
    fn enforces_max_inflight_commands_and_atomic_send_keys() {
        let mut client = TmuxClient::new();
        client.feed(DCS_START);

        for _ in 0..MAX_INFLIGHT_COMMANDS - 1 {
            client.new_window().expect("under cap");
        }
        // 600 bytes needs 3 send-keys chunks, which would exceed MAX_INFLIGHT_COMMANDS (255 + 3 > 256).
        // Must fail atomically without enqueueing ANY partial chunks.
        let big = vec![b'x'; 600];
        let before_outbound_len = client.outbound_buf.len();
        assert_eq!(
            client.send_keys(TmuxPaneId(0), &big),
            Err(TmuxError::TooManyInflightCommands {
                limit: MAX_INFLIGHT_COMMANDS
            })
        );
        assert_eq!(client.pending_command_count(), MAX_INFLIGHT_COMMANDS - 1);
        assert_eq!(client.outbound_buf.len(), before_outbound_len);

        // One final single command fills the cap.
        client.detach().expect("fills exact cap");
        assert_eq!(
            client.detach(),
            Err(TmuxError::TooManyInflightCommands {
                limit: MAX_INFLIGHT_COMMANDS
            })
        );
    }

    #[test]
    fn rejects_newline_nul_blank_and_comment_in_queue_command() {
        let mut client = TmuxClient::new();
        client.feed(DCS_START);
        assert_eq!(client.queue_command(""), Err(TmuxError::InvalidCommand));
        assert_eq!(client.queue_command("   "), Err(TmuxError::InvalidCommand));
        assert_eq!(
            client.queue_command("\t \t"),
            Err(TmuxError::InvalidCommand)
        );
        assert_eq!(
            client.queue_command("# tmux comment"),
            Err(TmuxError::InvalidCommand)
        );
        assert_eq!(
            client.queue_command("   # indented comment"),
            Err(TmuxError::InvalidCommand)
        );
        assert_eq!(
            client.queue_command("list-windows\nkill-server"),
            Err(TmuxError::InvalidCommand)
        );
        assert_eq!(
            client.queue_command("list-windows\rkill-server"),
            Err(TmuxError::InvalidCommand)
        );
        assert_eq!(
            client.queue_command("list-windows\0"),
            Err(TmuxError::InvalidCommand)
        );
        assert_eq!(client.pending_command_count(), 0);
    }

    #[test]
    fn exit_and_reentry_in_same_chunk_clears_stale_pending_commands() {
        let mut client = TmuxClient::new();
        client.feed(DCS_START);
        let _old_id = client.list_windows().expect("old cmd");
        assert_eq!(client.pending_command_count(), 1);

        // Session exits and immediately re-enters with a `flags = 1` block in ONE chunk.
        let combined = b"%exit\n\x1b\\\x1bP1000p\n%begin 9 1 1\n%end 9 1 1\n";
        let out = client.feed(combined);
        assert_eq!(client.phase(), TmuxPhase::Active);
        assert_eq!(client.pending_command_count(), 0);
        // The new session's block must NOT correlate with `_old_id`!
        assert_eq!(
            out.events,
            vec![
                TmuxEvent::Exited { reason: None },
                TmuxEvent::Entered,
                TmuxEvent::CommandResponse {
                    id: None,
                    ok: true,
                    lines: vec![],
                },
            ]
        );
    }

    #[test]
    fn subscription_changed_carries_name_session_and_value() {
        let mut client = TmuxClient::new();
        client.feed(b"\x1bP1000p%session-changed $0 main\n");
        let out = client.feed(b"%subscription-changed nekoterm-order $0 - - - : @0.0 @2.1 @1.2 \n");
        assert!(out.events.contains(&TmuxEvent::SubscriptionChanged {
            name: String::from("nekoterm-order"),
            session: Some(TmuxSessionId(0)),
            value: String::from("@0.0 @2.1 @1.2 "),
        }));
        // A client-wide subscription has no session; an empty value is a value.
        let out = client
            .feed(b"%subscription-changed x - - - - : \n%subscription-changed y $3 @1 0 - :\n");
        assert!(out.events.contains(&TmuxEvent::SubscriptionChanged {
            name: String::from("x"),
            session: None,
            value: String::new(),
        }));
        assert!(out.events.contains(&TmuxEvent::SubscriptionChanged {
            name: String::from("y"),
            session: Some(TmuxSessionId(3)),
            value: String::new(),
        }));
        // A value may itself contain " : ".
        let out = client.feed(b"%subscription-changed z $0 - - - : a : b\n");
        assert!(out.events.contains(&TmuxEvent::SubscriptionChanged {
            name: String::from("z"),
            session: Some(TmuxSessionId(0)),
            value: String::from("a : b"),
        }));
        // Garbled lines are ignored: no event, no protocol error.
        for bad in [
            "%subscription-changed\n",
            "%subscription-changed name\n",
            "%subscription-changed name $0 - - -\n",
            "%subscription-changed name $x - - - : v\n",
            "%subscription-changed  $0 - - - : v\n",
        ] {
            let out = client.feed(bad.as_bytes());
            assert!(out.events.is_empty(), "{bad:?}: {:?}", out.events);
        }
    }

    #[test]
    fn session_renamed_updates_only_the_attached_session() {
        let mut client = TmuxClient::new();
        client.feed(b"\x1bP1000p%session-changed $0 main\n");
        // Another session on the server being renamed leaves ours alone.
        client.feed(b"%session-renamed $7 elsewhere\n");
        assert_eq!(
            client.state().session,
            Some((TmuxSessionId(0), String::from("main")))
        );
        let out = client.feed(b"%session-renamed $0 work\n");
        assert!(out.events.contains(&TmuxEvent::SessionRenamed {
            session: TmuxSessionId(0),
            name: String::from("work"),
        }));
        assert_eq!(
            client.state().session,
            Some((TmuxSessionId(0), String::from("work")))
        );
        // Garbled id, missing name or no argument: ignored, no error, no change.
        for bad in [
            "%session-renamed\n",
            "%session-renamed work\n",
            "%session-renamed $x work\n",
            "%session-renamed $0\n",
            "%session-renamed $0 \n",
        ] {
            let out = client.feed(bad.as_bytes());
            assert!(
                !out.events
                    .iter()
                    .any(|e| matches!(e, TmuxEvent::ProtocolError(_))),
                "{bad:?}"
            );
            assert_eq!(
                client.state().session,
                Some((TmuxSessionId(0), String::from("work"))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn tracks_windows_layouts_paused_panes_and_bounds() {
        let mut client = TmuxClient::new();
        let stream = concat!(
            "\x1bP1000p",
            "%session-changed $0 work\n",
            "%window-add @1\n",
            "%window-renamed @1 editor\n",
            "%layout-change @1 adc3,159x48,0,0{79x48,0,0,0,79x48,80,0[79x24,80,0,1,79x23,80,25,2]} adc3,159x48,0,0{79x48,0,0,0,79x48,80,0[79x24,80,0,1,79x23,80,25,2]} *\n",
            "%pause %1\n",
            "%pause %2\n",
            "%continue %1\n"
        );
        client.feed(stream.as_bytes());
        assert_eq!(
            client.state().session,
            Some((TmuxSessionId(0), String::from("work")))
        );
        assert_eq!(client.state().active_window, Some(TmuxWindowId(1)));
        assert_eq!(
            client.state().all_pane_ids(),
            vec![TmuxPaneId(0), TmuxPaneId(1), TmuxPaneId(2)]
        );
        assert!(!client.state().paused_panes.contains(&TmuxPaneId(1)));
        assert!(client.state().paused_panes.contains(&TmuxPaneId(2)));

        // Closing window @1 clears active_window and removes its panes from paused_panes.
        client.feed(b"%window-close @1\n");
        assert!(client.state().windows.is_empty());
        assert_eq!(client.state().active_window, None);
        assert!(client.state().paused_panes.is_empty());

        // tmux reports a closed window of the attached session as `%unlinked-window-close`
        // (the window is unlinked before the notification is written). A known window is
        // closed; an unknown one (another session's) is passed through untouched.
        client.feed(b"%window-add @5\n");
        let out = client.feed(b"%unlinked-window-close @5\n");
        assert_eq!(out.events, vec![TmuxEvent::WindowClose(TmuxWindowId(5))]);
        assert!(client.state().windows.is_empty());
        let out = client.feed(b"%unlinked-window-close @6\n");
        assert_eq!(
            out.events,
            vec![TmuxEvent::UnlinkedWindowClose(TmuxWindowId(6))]
        );

        // Window count cap is enforced without unbounded growth.
        for i in 0..=MAX_TMUX_WINDOWS {
            let line = format!("%window-add @{i}\n");
            let res = client.feed(line.as_bytes());
            if i == MAX_TMUX_WINDOWS {
                assert!(res.events.contains(&TmuxEvent::ProtocolError(
                    TmuxError::WindowLimitExceeded {
                        limit: MAX_TMUX_WINDOWS
                    }
                )));
            }
        }
        assert_eq!(client.state().windows.len(), MAX_TMUX_WINDOWS);

        // Switching to a different session clears previous session's windows.
        client.feed(b"%session-changed $1 other\n");
        assert!(client.state().windows.is_empty());
        assert_eq!(
            client.state().session,
            Some((TmuxSessionId(1), String::from("other")))
        );

        // Corrupted layout in `%layout-change` reports InvalidLayout and leaves parsed layout None.
        let bad = client.feed(b"%layout-change @5 0000,80x24,0,0,0\n");
        assert!(
            bad.events
                .iter()
                .any(|e| matches!(e, TmuxEvent::ProtocolError(TmuxError::InvalidLayout(_))))
        );
        assert_eq!(
            client
                .state()
                .windows
                .get(&TmuxWindowId(5))
                .and_then(|w| w.layout.as_ref()),
            None
        );

        // Fatal LineTooLong aborts client cleanly and clears pending commands.
        client.list_windows().expect("queue cmd before abort");
        assert_eq!(client.pending_command_count(), 1);
        let bomb = vec![b'Z'; MAX_LINE_BYTES + 1];
        let aborted = client.feed(&bomb);
        assert_eq!(client.phase(), TmuxPhase::Aborted);
        assert_eq!(client.pending_command_count(), 0);
        assert!(!client.has_outbound());
        assert_eq!(client.list_windows(), Err(TmuxError::NotAttached));
        assert_eq!(
            aborted.events,
            vec![TmuxEvent::ProtocolError(TmuxError::LineTooLong {
                limit: MAX_LINE_BYTES
            })]
        );
    }

    #[test]
    fn layout_change_prunes_killed_paused_panes_but_preserves_joined_panes() {
        let mut client = TmuxClient::new();
        client.feed(DCS_START);

        // Window @1 starts with panes %0, %1, %2; pause %1 and %2.
        client.feed(
            b"%layout-change @1 adc3,159x48,0,0{79x48,0,0,0,79x48,80,0[79x24,80,0,1,79x23,80,25,2]}\n",
        );
        client.feed(b"%pause %1\n%pause %2\n");
        assert!(client.state().paused_panes.contains(&TmuxPaneId(1)));
        assert!(client.state().paused_panes.contains(&TmuxPaneId(2)));

        // Pane %1 moves to window @2 (`join-pane`) before @1's layout shrinks to only %0
        // (pane %2 was killed).
        let w2_layout = format!("{:04x},80x24,0,0,1", tmux_layout_checksum("80x24,0,0,1"));
        client.feed(format!("%layout-change @2 {w2_layout}\n").as_bytes());
        client.feed(b"%layout-change @1 b25d,80x24,0,0,0\n");

        // %2 is gone everywhere -> pruned; %1 still lives in @2 -> preserved!
        assert!(client.state().paused_panes.contains(&TmuxPaneId(1)));
        assert!(!client.state().paused_panes.contains(&TmuxPaneId(2)));
    }

    #[test]
    fn client_aborts_exhaustively_on_response_too_large() {
        let mut client = TmuxClient::new();
        client.feed(DCS_START);
        client.list_windows().expect("queue cmd");
        client.feed(b"%begin 1 1 1\n");

        let line_len = 128 * 1024;
        let line_count = (MAX_COMMAND_RESPONSE_BYTES / line_len) + 1;
        let mut line = vec![b'X'; line_len];
        line.push(b'\n');

        let mut saw_err = false;
        for _ in 0..line_count {
            let out = client.feed(&line);
            if out
                .events
                .contains(&TmuxEvent::ProtocolError(TmuxError::ResponseTooLarge {
                    limit: MAX_COMMAND_RESPONSE_BYTES,
                }))
            {
                saw_err = true;
                break;
            }
        }
        assert!(saw_err);
        assert_eq!(client.phase(), TmuxPhase::Aborted);
        assert_eq!(client.pending_command_count(), 0);
        assert!(!client.has_outbound());
        assert_eq!(client.list_windows(), Err(TmuxError::NotAttached));
    }

    mod model;
}
