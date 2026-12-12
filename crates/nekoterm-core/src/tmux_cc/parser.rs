//! Streaming byte parser for the `tmux -CC` control-mode wire protocol.
//!
//! Detects the DCS entry sequence `\x1bP1000p` across arbitrary chunk boundaries, parses
//! control-mode notifications and `%begin`/`%end`/`%error` command blocks with strict
//! [`MAX_LINE_BYTES`], [`MAX_COMMAND_RESPONSE_LINES`], and [`MAX_COMMAND_RESPONSE_BYTES`] caps,
//! unescapes octal `%output` / `%extended-output` payloads safely, and cleanly returns to
//! passthrough mode on `%exit` or standalone ST (`\x1b\\`).

use super::{
    MAX_COMMAND_RESPONSE_BYTES, MAX_COMMAND_RESPONSE_LINES, MAX_LABEL_CHARS, MAX_LINE_BYTES,
    TmuxError, TmuxEvent, TmuxPaneId, TmuxSessionId, TmuxWindowId, parse_ascii_i64,
    parse_ascii_u64, sanitize_label,
};

/// Wire DCS sequence emitted by `tmux -CC` upon entering control mode.
pub const DCS_START: &[u8] = b"\x1bP1000p";

/// Wire ST sequence emitted by `tmux -CC` upon leaving control mode.
pub const ST_END: &[u8] = b"\x1b\\";

const MAX_FLAGS_CHARS: usize = 32;

/// Result of feeding a chunk of bytes into [`Parser::feed`] or [`super::TmuxClient::feed`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FeedOutput {
    /// Bytes outside tmux control mode (before `\x1bP1000p` or after `%exit` / `\x1b\\`).
    pub passthrough: Vec<u8>,
    /// Control-mode events parsed from this chunk, in exact wire order.
    pub events: Vec<TmuxEvent>,
}

/// Internal event emitted by [`Parser::feed_with_sink`] before `TmuxClient` correlates command IDs.
#[derive(Debug)]
pub(crate) enum ParsedEvent {
    Event(TmuxEvent),
    Aborted(TmuxError),
    CommandBlock {
        flags: i64,
        ok: bool,
        lines: Vec<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Normal terminal byte stream; matching prefix of [`DCS_START`].
    Passthrough { dcs_matched: usize },
    /// Inside tmux control mode; buffering protocol lines and watching for [`ST_END`].
    Control { in_esc: bool },
    /// Immediately after `%exit [reason]\n`, absorbing an optional trailing `\x1b\\`.
    AwaitOptionalSt { saw_esc: bool },
}

#[derive(Debug)]
struct ActiveBlock {
    time: u64,
    number: u64,
    flags: i64,
    lines: Vec<String>,
    total_bytes: usize,
}

/// Stateful, chunk-boundary-invariant parser for the `tmux -CC` wire protocol.
#[derive(Debug)]
pub struct Parser {
    mode: Mode,
    line_buf: Vec<u8>,
    active_block: Option<ActiveBlock>,
}

impl Default for Parser {
    fn default() -> Self {
        Self::new()
    }
}

impl Parser {
    /// Creates a new parser starting in passthrough mode.
    pub fn new() -> Self {
        Self {
            mode: Mode::Passthrough { dcs_matched: 0 },
            line_buf: Vec::new(),
            active_block: None,
        }
    }

    /// Returns `true` when currently inside tmux control mode (`\x1bP1000p` seen and not yet
    /// exited or aborted).
    pub fn is_control_mode(&self) -> bool {
        matches!(self.mode, Mode::Control { .. })
    }

    /// Bytes this parser holds for an unfinished line or command block (test support for the
    /// memory bound: the real caps are [`MAX_LINE_BYTES`] and [`MAX_COMMAND_RESPONSE_BYTES`]).
    #[cfg(test)]
    pub(crate) fn buffered_bytes(&self) -> usize {
        self.line_buf.len()
            + self
                .active_block
                .as_ref()
                .map_or(0, |b| b.total_bytes + b.lines.len())
    }

    /// Resets the parser back to initial passthrough state, discarding buffered data.
    pub fn reset(&mut self) {
        self.mode = Mode::Passthrough { dcs_matched: 0 };
        self.clear_line_buf();
        self.active_block = None;
    }

    /// Flushes any partial DCS prefix or pending ESC held at EOF back to passthrough bytes.
    pub fn flush_passthrough(&mut self) -> Vec<u8> {
        match self.mode {
            Mode::Passthrough { dcs_matched } if dcs_matched > 0 => {
                self.mode = Mode::Passthrough { dcs_matched: 0 };
                DCS_START[..dcs_matched].to_vec()
            }
            Mode::AwaitOptionalSt { saw_esc: true } => {
                self.mode = Mode::Passthrough { dcs_matched: 0 };
                vec![0x1b]
            }
            Mode::AwaitOptionalSt { saw_esc: false } => {
                self.mode = Mode::Passthrough { dcs_matched: 0 };
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// Feeds raw bytes from the PTY or SSH stream, returning any passthrough bytes and parsed
    /// control-mode events.
    ///
    /// Standalone [`Parser::feed`] does not track outbound commands, so `CommandResponse` events
    /// have `id: None`. Use [`super::TmuxClient::feed`] for FIFO command correlation.
    pub fn feed(&mut self, data: &[u8]) -> FeedOutput {
        let mut out = FeedOutput::default();
        self.feed_with_sink(data, &mut out.passthrough, |ev| match ev {
            ParsedEvent::Event(e) => out.events.push(e),
            ParsedEvent::Aborted(err) => out.events.push(TmuxEvent::ProtocolError(err)),
            ParsedEvent::CommandBlock { ok, lines, .. } => {
                out.events.push(TmuxEvent::CommandResponse {
                    id: None,
                    ok,
                    lines,
                });
            }
        });
        out
    }

    pub(crate) fn feed_with_sink<F>(
        &mut self,
        data: &[u8],
        passthrough: &mut Vec<u8>,
        mut on_event: F,
    ) where
        F: FnMut(ParsedEvent),
    {
        let mut i = 0;
        while i < data.len() {
            match self.mode {
                Mode::Passthrough { dcs_matched: 0 } => {
                    match memchr::memchr(DCS_START[0], &data[i..]) {
                        None => {
                            passthrough.extend_from_slice(&data[i..]);
                            return;
                        }
                        Some(off) => {
                            passthrough.extend_from_slice(&data[i..i + off]);
                            i += off + 1;
                            self.mode = Mode::Passthrough { dcs_matched: 1 };
                        }
                    }
                }
                Mode::Passthrough { dcs_matched } => {
                    let b = data[i];
                    i += 1;
                    if b == DCS_START[dcs_matched] {
                        let next = dcs_matched + 1;
                        if next == DCS_START.len() {
                            self.enter_control_mode(&mut on_event);
                        } else {
                            self.mode = Mode::Passthrough { dcs_matched: next };
                        }
                    } else {
                        passthrough.extend_from_slice(&DCS_START[..dcs_matched]);
                        if b == DCS_START[0] {
                            self.mode = Mode::Passthrough { dcs_matched: 1 };
                        } else {
                            passthrough.push(b);
                            self.mode = Mode::Passthrough { dcs_matched: 0 };
                        }
                    }
                }
                Mode::AwaitOptionalSt { saw_esc: false } => {
                    let b = data[i];
                    i += 1;
                    if b == 0x1b {
                        self.mode = Mode::AwaitOptionalSt { saw_esc: true };
                    } else {
                        self.mode = Mode::Passthrough { dcs_matched: 0 };
                        passthrough.push(b);
                    }
                }
                Mode::AwaitOptionalSt { saw_esc: true } => {
                    let b = data[i];
                    i += 1;
                    if b == b'\\' {
                        // Consumed optional ST immediately following `%exit`.
                        self.mode = Mode::Passthrough { dcs_matched: 0 };
                    } else if b == DCS_START[1] {
                        // `\x1bP` could begin a fresh `\x1bP1000p` immediately after `%exit`.
                        self.mode = Mode::Passthrough { dcs_matched: 2 };
                    } else if b == DCS_START[0] {
                        passthrough.push(0x1b);
                        self.mode = Mode::Passthrough { dcs_matched: 1 };
                    } else {
                        passthrough.push(0x1b);
                        passthrough.push(b);
                        self.mode = Mode::Passthrough { dcs_matched: 0 };
                    }
                }
                Mode::Control { in_esc: true } => {
                    // `in_esc` is only ever entered outside an active block at line start
                    // (`self.active_block.is_none() && self.line_buf.is_empty()`).
                    let b = data[i];
                    i += 1;
                    if b == b'\\' {
                        self.handle_st(&mut on_event);
                    } else {
                        self.line_buf.push(0x1b);
                        self.mode = Mode::Control { in_esc: false };
                        // Reprocess `b` in normal Control mode.
                        i -= 1;
                    }
                }
                Mode::Control { in_esc: false } => {
                    // Recognize standalone ST (`\x1b\\`) only outside an active `%begin` block
                    // and at the very beginning of a line so OSC 8 hyperlinks or mid-line escapes
                    // can never prematurely break out of control mode.
                    if self.active_block.is_none() && self.line_buf.is_empty() && data[i] == 0x1b {
                        i += 1;
                        self.mode = Mode::Control { in_esc: true };
                        continue;
                    }
                    match memchr::memchr(b'\n', &data[i..]) {
                        Some(off) => {
                            let chunk = &data[i..i + off];
                            if self.line_buf.len() + chunk.len() > MAX_LINE_BYTES {
                                let take = MAX_LINE_BYTES.saturating_sub(self.line_buf.len());
                                i += take;
                                self.abort_control_mode(
                                    TmuxError::LineTooLong {
                                        limit: MAX_LINE_BYTES,
                                    },
                                    &mut on_event,
                                );
                                continue;
                            }
                            self.line_buf.extend_from_slice(chunk);
                            i += off + 1;
                            if self.line_buf.last() == Some(&b'\r') {
                                self.line_buf.pop();
                            }
                            self.process_buffered_line(&mut on_event);
                        }
                        None => {
                            let chunk = &data[i..];
                            if self.line_buf.len() + chunk.len() > MAX_LINE_BYTES {
                                let take = MAX_LINE_BYTES.saturating_sub(self.line_buf.len());
                                i += take;
                                self.abort_control_mode(
                                    TmuxError::LineTooLong {
                                        limit: MAX_LINE_BYTES,
                                    },
                                    &mut on_event,
                                );
                                continue;
                            }
                            self.line_buf.extend_from_slice(chunk);
                            return;
                        }
                    }
                }
            }
        }
    }

    fn clear_line_buf(&mut self) {
        if self.line_buf.capacity() > 4096 {
            self.line_buf = Vec::new();
        } else {
            self.line_buf.clear();
        }
    }

    fn enter_control_mode<F: FnMut(ParsedEvent)>(&mut self, on_event: &mut F) {
        self.mode = Mode::Control { in_esc: false };
        self.clear_line_buf();
        self.active_block = None;
        on_event(ParsedEvent::Event(TmuxEvent::Entered));
    }

    fn abort_control_mode<F: FnMut(ParsedEvent)>(&mut self, err: TmuxError, on_event: &mut F) {
        self.mode = Mode::Passthrough { dcs_matched: 0 };
        self.clear_line_buf();
        self.active_block = None;
        on_event(ParsedEvent::Aborted(err));
    }

    fn handle_st<F: FnMut(ParsedEvent)>(&mut self, on_event: &mut F) {
        self.active_block = None;
        self.clear_line_buf();
        self.mode = Mode::Passthrough { dcs_matched: 0 };
        on_event(ParsedEvent::Event(TmuxEvent::Exited { reason: None }));
    }

    fn process_buffered_line<F: FnMut(ParsedEvent)>(&mut self, on_event: &mut F) {
        let mut line = std::mem::take(&mut self.line_buf);
        self.process_line(&line, on_event);
        if line.capacity() <= 4096 {
            line.clear();
            self.line_buf = line;
        }
    }

    fn process_line<F: FnMut(ParsedEvent)>(&mut self, line: &[u8], on_event: &mut F) {
        if self.active_block.is_some() {
            // Inside an active `%begin..%end` block, ONLY close when `%end` or `%error` matches
            // the active `(time, number, flags)` guard exactly. Any other line (including literal
            // `%begin ...` or non-matching `%end ...` in captured pane output) is preserved
            // verbatim as command output.
            if let Some((kind @ (GuardKind::End | GuardKind::Error), time, number, flags)) =
                parse_block_guard(line)
            {
                let matches_active = self
                    .active_block
                    .as_ref()
                    .is_some_and(|b| b.time == time && b.number == number && b.flags == flags);
                if matches_active {
                    if let Some(block) = self.active_block.take() {
                        on_event(ParsedEvent::CommandBlock {
                            flags: block.flags,
                            ok: kind == GuardKind::End,
                            lines: block.lines,
                        });
                    }
                    return;
                }
            }

            if let Some(block) = self.active_block.as_mut() {
                if block.lines.len() >= MAX_COMMAND_RESPONSE_LINES {
                    self.abort_control_mode(
                        TmuxError::ResponseTooLong {
                            limit: MAX_COMMAND_RESPONSE_LINES,
                        },
                        on_event,
                    );
                    return;
                }
                let text = String::from_utf8_lossy(line).into_owned();
                let next_bytes = block.total_bytes.saturating_add(text.len());
                if next_bytes > MAX_COMMAND_RESPONSE_BYTES {
                    self.abort_control_mode(
                        TmuxError::ResponseTooLarge {
                            limit: MAX_COMMAND_RESPONSE_BYTES,
                        },
                        on_event,
                    );
                    return;
                }
                block.total_bytes = next_bytes;
                block.lines.push(text);
            }
            return;
        }

        if line.is_empty() {
            return;
        }
        if line[0] != b'%' {
            on_event(ParsedEvent::Event(TmuxEvent::ProtocolError(
                TmuxError::MalformedNotification(String::from("expected '%' notification prefix")),
            )));
            return;
        }

        let (tag, rest) = match memchr::memchr(b' ', line) {
            Some(sp) => (&line[..sp], Some(&line[sp + 1..])),
            None => (line, None),
        };

        match tag {
            b"%begin" => match parse_block_guard(line) {
                Some((GuardKind::Begin, time, number, flags)) => {
                    self.active_block = Some(ActiveBlock {
                        time,
                        number,
                        flags,
                        lines: Vec::new(),
                        total_bytes: 0,
                    });
                }
                _ => on_event(ParsedEvent::Event(TmuxEvent::ProtocolError(
                    TmuxError::MalformedNotification(String::from("malformed %begin header")),
                ))),
            },
            b"%end" | b"%error" => {
                on_event(ParsedEvent::Event(TmuxEvent::ProtocolError(
                    TmuxError::UnexpectedBlockEnd,
                )));
            }
            b"%output" => {
                if let Some(ev) = parse_output(rest) {
                    on_event(ParsedEvent::Event(ev));
                } else {
                    on_event(ParsedEvent::Event(TmuxEvent::ProtocolError(
                        TmuxError::MalformedNotification(String::from(
                            "malformed %output notification",
                        )),
                    )));
                }
            }
            b"%extended-output" => {
                if let Some(ev) = parse_extended_output(rest) {
                    on_event(ParsedEvent::Event(ev));
                } else {
                    on_event(ParsedEvent::Event(TmuxEvent::ProtocolError(
                        TmuxError::MalformedNotification(String::from(
                            "malformed %extended-output notification",
                        )),
                    )));
                }
            }
            b"%window-add" => match parse_single_window(rest) {
                Some(w) => on_event(ParsedEvent::Event(TmuxEvent::WindowAdd(w))),
                None => malformed(on_event, "malformed %window-add notification"),
            },
            b"%window-close" => match parse_single_window(rest) {
                Some(w) => on_event(ParsedEvent::Event(TmuxEvent::WindowClose(w))),
                None => malformed(on_event, "malformed %window-close notification"),
            },
            b"%window-renamed" => match parse_window_and_name(rest) {
                Some((window, name)) => {
                    on_event(ParsedEvent::Event(TmuxEvent::WindowRenamed {
                        window,
                        name,
                    }));
                }
                None => malformed(on_event, "malformed %window-renamed notification"),
            },
            b"%unlinked-window-add" => match parse_single_window(rest) {
                Some(w) => on_event(ParsedEvent::Event(TmuxEvent::UnlinkedWindowAdd(w))),
                None => malformed(on_event, "malformed %unlinked-window-add notification"),
            },
            b"%unlinked-window-close" => match parse_single_window(rest) {
                Some(w) => on_event(ParsedEvent::Event(TmuxEvent::UnlinkedWindowClose(w))),
                None => malformed(on_event, "malformed %unlinked-window-close notification"),
            },
            b"%unlinked-window-renamed" => match parse_window_and_name(rest) {
                Some((window, name)) => {
                    on_event(ParsedEvent::Event(TmuxEvent::UnlinkedWindowRenamed {
                        window,
                        name,
                    }));
                }
                None => malformed(on_event, "malformed %unlinked-window-renamed notification"),
            },
            b"%layout-change" => match parse_layout_change(rest) {
                Some(ev) => on_event(ParsedEvent::Event(ev)),
                None => malformed(on_event, "malformed %layout-change notification"),
            },
            b"%session-changed" => match parse_session_and_name(rest) {
                Some((session, name)) => {
                    on_event(ParsedEvent::Event(TmuxEvent::SessionChanged {
                        session,
                        name,
                    }));
                }
                None => malformed(on_event, "malformed %session-changed notification"),
            },
            b"%session-renamed" => {
                // A garbled id or an empty name is ignored: a rename is cosmetic.
                if let Some((session, name)) = parse_session_and_name(rest)
                    && !name.is_empty()
                {
                    on_event(ParsedEvent::Event(TmuxEvent::SessionRenamed {
                        session,
                        name,
                    }));
                }
            }
            b"%subscription-changed" => {
                // A notice that does not parse is ignored: a subscription is only a hint.
                if let Some(ev) = parse_subscription_changed(rest) {
                    on_event(ParsedEvent::Event(ev));
                }
            }
            b"%sessions-changed" => {
                on_event(ParsedEvent::Event(TmuxEvent::SessionsChanged));
            }
            b"%session-window-changed" => match parse_session_window_changed(rest) {
                Some((session, window)) => {
                    on_event(ParsedEvent::Event(TmuxEvent::SessionWindowChanged {
                        session,
                        window,
                    }));
                }
                None => malformed(on_event, "malformed %session-window-changed notification"),
            },
            b"%pause" => match parse_single_pane(rest) {
                Some(p) => on_event(ParsedEvent::Event(TmuxEvent::Pause(p))),
                None => malformed(on_event, "malformed %pause notification"),
            },
            b"%continue" => match parse_single_pane(rest) {
                Some(p) => on_event(ParsedEvent::Event(TmuxEvent::Continue(p))),
                None => malformed(on_event, "malformed %continue notification"),
            },
            b"%exit" => {
                let reason = rest
                    .map(|r| sanitize_label(&String::from_utf8_lossy(r), MAX_LABEL_CHARS))
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
                self.mode = Mode::AwaitOptionalSt { saw_esc: false };
                on_event(ParsedEvent::Event(TmuxEvent::Exited { reason }));
            }
            // Unknown `%future-notification` lines are gracefully ignored per tmux control mode spec.
            _ => {}
        }
    }
}

fn malformed<F: FnMut(ParsedEvent)>(on_event: &mut F, msg: &str) {
    on_event(ParsedEvent::Event(TmuxEvent::ProtocolError(
        TmuxError::MalformedNotification(String::from(msg)),
    )));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GuardKind {
    Begin,
    End,
    Error,
}

fn parse_block_guard(line: &[u8]) -> Option<(GuardKind, u64, u64, i64)> {
    if !line.starts_with(b"%") {
        return None;
    }
    let mut parts = line.split(|&b| b == b' ');
    let kind = match parts.next()? {
        b"%begin" => GuardKind::Begin,
        b"%end" => GuardKind::End,
        b"%error" => GuardKind::Error,
        _ => return None,
    };
    let time = parse_ascii_u64(parts.next()?)?;
    let number = parse_ascii_u64(parts.next()?)?;
    let flags = parse_ascii_i64(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some((kind, time, number, flags))
}

fn parse_output(rest: Option<&[u8]>) -> Option<TmuxEvent> {
    let rest = rest?;
    let (pane_bytes, payload_bytes) = match memchr::memchr(b' ', rest) {
        Some(sp) => (&rest[..sp], &rest[sp + 1..]),
        None => (rest, &[][..]),
    };
    let pane = TmuxPaneId::parse_bytes(pane_bytes)?;
    let data = unescape_octal(payload_bytes);
    Some(TmuxEvent::Output { pane, data })
}

fn parse_extended_output(rest: Option<&[u8]>) -> Option<TmuxEvent> {
    let rest = rest?;
    let sp1 = memchr::memchr(b' ', rest)?;
    let pane = TmuxPaneId::parse_bytes(&rest[..sp1])?;

    let after_pane = &rest[sp1 + 1..];
    let sp2 = memchr::memchr(b' ', after_pane)?;
    let age_ms = parse_ascii_u64(&after_pane[..sp2])?;

    // Remaining slice starts with the space after `age_ms`, followed by zero or more optional
    // future tokens, then a standalone `:` token, then an optional space and the octal payload.
    let rem = &after_pane[sp2..];
    let colon_idx = find_standalone_colon(rem)?;
    let payload_bytes = if colon_idx + 1 < rem.len() {
        // Guaranteed by `find_standalone_colon` that `rem[colon_idx + 1] == b' '`.
        &rem[colon_idx + 2..]
    } else {
        &[][..]
    };
    let data = unescape_octal(payload_bytes);
    Some(TmuxEvent::ExtendedOutput { pane, age_ms, data })
}

/// Finds the first `:` byte in `rem` that is preceded by `b' '` and either followed by `b' '`
/// or at the very end of `rem`.
fn find_standalone_colon(rem: &[u8]) -> Option<usize> {
    let mut start = 0;
    while start < rem.len() {
        let rel = memchr::memchr(b':', &rem[start..])?;
        let idx = start + rel;
        let prev_is_space = idx > 0 && rem[idx - 1] == b' ';
        let next_ok = idx + 1 == rem.len() || rem[idx + 1] == b' ';
        if prev_is_space && next_ok {
            return Some(idx);
        }
        start = idx + 1;
    }
    None
}

fn parse_single_window(rest: Option<&[u8]>) -> Option<TmuxWindowId> {
    let rest = rest?;
    let mut parts = rest.split(|&b| b == b' ').filter(|p| !p.is_empty());
    let win = TmuxWindowId::parse_bytes(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some(win)
}

fn parse_single_pane(rest: Option<&[u8]>) -> Option<TmuxPaneId> {
    let rest = rest?;
    let mut parts = rest.split(|&b| b == b' ').filter(|p| !p.is_empty());
    let pane = TmuxPaneId::parse_bytes(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some(pane)
}

fn parse_window_and_name(rest: Option<&[u8]>) -> Option<(TmuxWindowId, String)> {
    let rest = rest?;
    let (win_bytes, name_bytes) = match memchr::memchr(b' ', rest) {
        Some(sp) => (&rest[..sp], &rest[sp + 1..]),
        None => (rest, &[][..]),
    };
    let window = TmuxWindowId::parse_bytes(win_bytes)?;
    let name = sanitize_label(&String::from_utf8_lossy(name_bytes), MAX_LABEL_CHARS);
    Some((window, name))
}

fn parse_session_and_name(rest: Option<&[u8]>) -> Option<(TmuxSessionId, String)> {
    let rest = rest?;
    let (sess_bytes, name_bytes) = match memchr::memchr(b' ', rest) {
        Some(sp) => (&rest[..sp], &rest[sp + 1..]),
        None => (rest, &[][..]),
    };
    let session = TmuxSessionId::parse_bytes(sess_bytes)?;
    let name = sanitize_label(&String::from_utf8_lossy(name_bytes), MAX_LABEL_CHARS);
    Some((session, name))
}

/// `name session window index pane : value`: the five header fields are ids (or `-`), so the
/// first " :" ends them and the value may hold anything, including that separator.
fn parse_subscription_changed(rest: Option<&[u8]>) -> Option<TmuxEvent> {
    let rest = rest?;
    let sep = rest
        .windows(2)
        .position(|w| w == b" :")
        .filter(|&i| i + 2 == rest.len() || rest[i + 2] == b' ')?;
    let value_bytes = rest.get(sep + 3..).unwrap_or(&[]);
    let mut header = rest[..sep].split(|&b| b == b' ');
    let name_bytes = header.next().filter(|n| !n.is_empty())?;
    let session = match header.next()? {
        b"-" => None,
        token => Some(TmuxSessionId::parse_bytes(token)?),
    };
    Some(TmuxEvent::SubscriptionChanged {
        name: sanitize_label(&String::from_utf8_lossy(name_bytes), MAX_LABEL_CHARS),
        session,
        value: sanitize_label(&String::from_utf8_lossy(value_bytes), MAX_LINE_BYTES),
    })
}

fn parse_session_window_changed(rest: Option<&[u8]>) -> Option<(TmuxSessionId, TmuxWindowId)> {
    let rest = rest?;
    let mut parts = rest.split(|&b| b == b' ').filter(|p| !p.is_empty());
    let session = TmuxSessionId::parse_bytes(parts.next()?)?;
    let window = TmuxWindowId::parse_bytes(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some((session, window))
}

fn parse_layout_change(rest: Option<&[u8]>) -> Option<TmuxEvent> {
    let rest = rest?;
    let text = std::str::from_utf8(rest).ok()?;
    let mut parts = text.split(' ');
    let window = TmuxWindowId::parse(parts.next()?)?;
    let layout_str = parts.next()?;
    if layout_str.is_empty() {
        return None;
    }
    let layout = layout_str.to_owned();
    let visible_layout = parts.next().filter(|s| !s.is_empty()).map(str::to_owned);
    let flags = parts
        .next()
        .map(|s| sanitize_label(s, MAX_FLAGS_CHARS))
        .filter(|s| !s.is_empty());
    Some(TmuxEvent::LayoutChange {
        window,
        layout,
        visible_layout,
        flags,
    })
}

/// Strictly unescapes tmux octal sequences (`\ooo` where each digit is `'0'..='7'` and the
/// decoded value is `<= 255`).
///
/// Malformed escapes (non-octal digits such as `\999`, values `> 255` such as `\400`, or
/// truncated trailing escapes such as `\01` or `\`) never panic and preserve the raw bytes
/// verbatim.
pub fn unescape_octal(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'\\' && i + 3 < input.len() {
            let d0 = input[i + 1];
            let d1 = input[i + 2];
            let d2 = input[i + 3];
            if is_octal_digit(d0) && is_octal_digit(d1) && is_octal_digit(d2) {
                let val =
                    u16::from(d0 - b'0') * 64 + u16::from(d1 - b'0') * 8 + u16::from(d2 - b'0');
                if val <= 255 {
                    out.push(val as u8);
                    i += 4;
                    continue;
                }
            }
        }
        out.push(input[i]);
        i += 1;
    }
    out
}

#[inline]
fn is_octal_digit(b: u8) -> bool {
    matches!(b, b'0'..=b'7')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed_one_byte_at_a_time(input: &[u8]) -> FeedOutput {
        let mut parser = Parser::new();
        let mut combined = FeedOutput::default();
        for &b in input {
            let step = parser.feed(&[b]);
            combined.passthrough.extend_from_slice(&step.passthrough);
            combined.events.extend(step.events);
        }
        combined.passthrough.extend(parser.flush_passthrough());
        combined
    }

    fn feed_whole(input: &[u8]) -> FeedOutput {
        let mut parser = Parser::new();
        let mut out = parser.feed(input);
        out.passthrough.extend(parser.flush_passthrough());
        out
    }

    #[test]
    fn octal_unescape_valid_and_malformed() {
        assert_eq!(unescape_octal(br"\015\012"), b"\r\n");
        assert_eq!(
            unescape_octal(br"\033[31mred\033[0m"),
            b"\x1b[31mred\x1b[0m"
        );
        assert_eq!(unescape_octal(br"\134"), b"\\");
        assert_eq!(unescape_octal(br"\000"), b"\x00");
        assert_eq!(unescape_octal(br"\377"), b"\xff");
        // Does not double-unescape `\\` followed by octal digits.
        assert_eq!(unescape_octal(br"\134012"), b"\\012");
        // Overflow > 255 preserved verbatim.
        assert_eq!(unescape_octal(br"\400\777"), br"\400\777");
        // Non-octal digits preserved verbatim.
        assert_eq!(unescape_octal(br"\999\08a"), br"\999\08a");
        // Truncated escapes preserved verbatim.
        assert_eq!(unescape_octal(br"\01"), br"\01");
        assert_eq!(unescape_octal(br"\0"), br"\0");
        assert_eq!(unescape_octal(br"\"), br"\");
        // Raw high bytes pass through untouched.
        assert_eq!(unescape_octal(&[0x80, 0xfe, 0xff]), &[0x80, 0xfe, 0xff]);
    }

    #[test]
    fn split_chunk_dcs_and_st_identical_to_whole_feed() {
        let stream = concat!(
            "before\x1b[32mgreen\x1bP10\x1bP1000p\n",
            "%begin 1700000000 1 0\n",
            "%end 1700000000 1 0\n",
            "%session-changed $0 main\n",
            "%window-add @0\n",
            "%output %0 hello\\015\\012\n",
            "%extended-output %0 42 future1 future:2 : \\033[1mbold\\033[0m\n",
            "%future-notification some new fields 123\n",
            "%exit server exited\n",
            "\x1b\\after\x1b[0m"
        )
        .as_bytes();

        let whole = feed_whole(stream);
        let byte_by_byte = feed_one_byte_at_a_time(stream);
        assert_eq!(whole, byte_by_byte);

        assert_eq!(whole.passthrough, b"before\x1b[32mgreen\x1bP10after\x1b[0m");
        assert_eq!(
            whole.events,
            vec![
                TmuxEvent::Entered,
                TmuxEvent::CommandResponse {
                    id: None,
                    ok: true,
                    lines: vec![],
                },
                TmuxEvent::SessionChanged {
                    session: TmuxSessionId(0),
                    name: String::from("main"),
                },
                TmuxEvent::WindowAdd(TmuxWindowId(0)),
                TmuxEvent::Output {
                    pane: TmuxPaneId(0),
                    data: b"hello\r\n".to_vec(),
                },
                TmuxEvent::ExtendedOutput {
                    pane: TmuxPaneId(0),
                    age_ms: 42,
                    data: b"\x1b[1mbold\x1b[0m".to_vec(),
                },
                TmuxEvent::Exited {
                    reason: Some(String::from("server exited")),
                },
            ]
        );
    }

    #[test]
    fn st_without_exit_and_exit_without_st_both_preserve_trailing_bytes() {
        // Direct ST exit without `%exit`.
        let st_only = b"pre\x1bP1000p%window-add @1\n\x1b\\post";
        assert_eq!(feed_whole(st_only), feed_one_byte_at_a_time(st_only));
        let out = feed_whole(st_only);
        assert_eq!(out.passthrough, b"prepost");
        assert_eq!(
            out.events,
            vec![
                TmuxEvent::Entered,
                TmuxEvent::WindowAdd(TmuxWindowId(1)),
                TmuxEvent::Exited { reason: None },
            ]
        );

        // `%exit` followed immediately by ANSI SGR (not ST).
        let exit_sgr = b"\x1bP1000p%exit\n\x1b[31mprompt$ ";
        assert_eq!(feed_whole(exit_sgr), feed_one_byte_at_a_time(exit_sgr));
        let out2 = feed_whole(exit_sgr);
        assert_eq!(out2.passthrough, b"\x1b[31mprompt$ ");
        assert_eq!(
            out2.events,
            vec![TmuxEvent::Entered, TmuxEvent::Exited { reason: None }]
        );

        // `%exit` followed immediately by a fresh `\x1bP1000p` (re-entry without ST).
        let reenter = b"\x1bP1000p%exit\n\x1bP1000p%window-add @9\n\x1b\\done";
        assert_eq!(feed_whole(reenter), feed_one_byte_at_a_time(reenter));
        let out3 = feed_whole(reenter);
        assert_eq!(out3.passthrough, b"done");
        assert_eq!(
            out3.events,
            vec![
                TmuxEvent::Entered,
                TmuxEvent::Exited { reason: None },
                TmuxEvent::Entered,
                TmuxEvent::WindowAdd(TmuxWindowId(9)),
                TmuxEvent::Exited { reason: None },
            ]
        );
    }

    #[test]
    fn parses_all_notifications_and_sanitizes_untrusted_labels() {
        let wire = concat!(
            "\x1bP1000p",
            "%window-add @1\r\n",
            "%window-renamed @1 my \x1b[31m\u{202e}win\x07\r\n",
            "%window-close @1\r\n",
            "%unlinked-window-add @2\n",
            "%unlinked-window-renamed @2 other name\n",
            "%unlinked-window-close @2\n",
            "%layout-change @3 b25d,80x24,0,0,0 b25d,80x24,0,0,0 *Z\n",
            "%layout-change @4 b25d,80x24,0,0,0\n",
            "%sessions-changed\n",
            "%session-window-changed $5 @3\n",
            "%pause %7\n",
            "%continue %7\n",
            "%extended-output %7 0 :  leading space\n",
            "%extended-output %7 99 :\n",
            "%exit \x07bye\u{202e}\n",
            "\x1b\\"
        )
        .as_bytes();

        let whole = feed_whole(wire);
        assert_eq!(whole, feed_one_byte_at_a_time(wire));
        assert!(whole.passthrough.is_empty());
        assert_eq!(
            whole.events,
            vec![
                TmuxEvent::Entered,
                TmuxEvent::WindowAdd(TmuxWindowId(1)),
                TmuxEvent::WindowRenamed {
                    window: TmuxWindowId(1),
                    name: String::from("my [31mwin"),
                },
                TmuxEvent::WindowClose(TmuxWindowId(1)),
                TmuxEvent::UnlinkedWindowAdd(TmuxWindowId(2)),
                TmuxEvent::UnlinkedWindowRenamed {
                    window: TmuxWindowId(2),
                    name: String::from("other name"),
                },
                TmuxEvent::UnlinkedWindowClose(TmuxWindowId(2)),
                TmuxEvent::LayoutChange {
                    window: TmuxWindowId(3),
                    layout: String::from("b25d,80x24,0,0,0"),
                    visible_layout: Some(String::from("b25d,80x24,0,0,0")),
                    flags: Some(String::from("*Z")),
                },
                TmuxEvent::LayoutChange {
                    window: TmuxWindowId(4),
                    layout: String::from("b25d,80x24,0,0,0"),
                    visible_layout: None,
                    flags: None,
                },
                TmuxEvent::SessionsChanged,
                TmuxEvent::SessionWindowChanged {
                    session: TmuxSessionId(5),
                    window: TmuxWindowId(3),
                },
                TmuxEvent::Pause(TmuxPaneId(7)),
                TmuxEvent::Continue(TmuxPaneId(7)),
                TmuxEvent::ExtendedOutput {
                    pane: TmuxPaneId(7),
                    age_ms: 0,
                    data: b" leading space".to_vec(),
                },
                TmuxEvent::ExtendedOutput {
                    pane: TmuxPaneId(7),
                    age_ms: 99,
                    data: Vec::new(),
                },
                TmuxEvent::Exited {
                    reason: Some(String::from("bye")),
                },
            ]
        );
    }

    #[test]
    fn rejects_stray_end_and_preserves_non_matching_or_indented_guards_in_block() {
        let wire = concat!(
            "\x1bP1000p",
            "%end 1 1 1\n",
            "%error 1 2 1\n",
            "%begin 10 20 1\n",
            "line one\n",
            "    %begin 10 21 1\n",
            "  %end 10 20 1\n",
            "%end  10 20 1\n",
            "%begin 10 21 1\n",
            "%end 10 99 1\n",
            "line two\n",
            "%end 10 20 1\n",
            "%exit\n"
        )
        .as_bytes();

        let out = feed_whole(wire);
        assert_eq!(out, feed_one_byte_at_a_time(wire));
        assert_eq!(
            out.events,
            vec![
                TmuxEvent::Entered,
                TmuxEvent::ProtocolError(TmuxError::UnexpectedBlockEnd),
                TmuxEvent::ProtocolError(TmuxError::UnexpectedBlockEnd),
                TmuxEvent::CommandResponse {
                    id: None,
                    ok: true,
                    lines: vec![
                        String::from("line one"),
                        String::from("    %begin 10 21 1"),
                        String::from("  %end 10 20 1"),
                        String::from("%end  10 20 1"),
                        String::from("%begin 10 21 1"),
                        String::from("%end 10 99 1"),
                        String::from("line two"),
                    ],
                },
                TmuxEvent::Exited { reason: None },
            ]
        );
    }

    #[test]
    fn aborts_control_mode_on_oversized_line_dos() {
        let mut wire = Vec::with_capacity(DCS_START.len() + MAX_LINE_BYTES + 16);
        wire.extend_from_slice(DCS_START);
        wire.resize(wire.len() + MAX_LINE_BYTES + 10, b'A');

        let mut parser = Parser::new();
        let out = parser.feed(&wire);
        assert!(!parser.is_control_mode());
        assert!(parser.line_buf.capacity() <= 4096);
        assert_eq!(
            out.events,
            vec![
                TmuxEvent::Entered,
                TmuxEvent::ProtocolError(TmuxError::LineTooLong {
                    limit: MAX_LINE_BYTES
                }),
            ]
        );
        assert_eq!(out.passthrough, vec![b'A'; 10]);

        // Byte-by-byte produces identical result on the boundary.
        let mut small_chunks = FeedOutput::default();
        let mut p2 = Parser::new();
        for chunk in wire.chunks(4096) {
            let step = p2.feed(chunk);
            small_chunks
                .passthrough
                .extend_from_slice(&step.passthrough);
            small_chunks.events.extend(step.events);
        }
        assert!(!p2.is_control_mode());
        assert!(p2.line_buf.capacity() <= 4096);
        assert_eq!(out, small_chunks);
    }

    #[test]
    fn aborts_control_mode_on_response_line_cap() {
        let mut wire = Vec::new();
        wire.extend_from_slice(DCS_START);
        wire.extend_from_slice(b"%begin 1 1 1\n");
        for _ in 0..=MAX_COMMAND_RESPONSE_LINES {
            wire.extend_from_slice(b"x\n");
        }

        let mut parser = Parser::new();
        let out = parser.feed(&wire);
        assert!(!parser.is_control_mode());
        assert_eq!(
            out.events,
            vec![
                TmuxEvent::Entered,
                TmuxEvent::ProtocolError(TmuxError::ResponseTooLong {
                    limit: MAX_COMMAND_RESPONSE_LINES
                }),
            ]
        );
    }

    #[test]
    fn aborts_control_mode_on_cumulative_response_byte_cap_and_shrinks_line_buf() {
        let line_len = 128 * 1024;
        let line_count = (MAX_COMMAND_RESPONSE_BYTES / line_len) + 1;
        let mut line = vec![b'B'; line_len];
        line.push(b'\n');

        let mut parser = Parser::new();
        parser.feed(DCS_START);
        parser.feed(b"%begin 1 1 1\n");
        let mut saw_abort = false;
        for _ in 0..line_count {
            let out = parser.feed(&line);
            if out
                .events
                .contains(&TmuxEvent::ProtocolError(TmuxError::ResponseTooLarge {
                    limit: MAX_COMMAND_RESPONSE_BYTES,
                }))
            {
                saw_abort = true;
                break;
            }
        }
        assert!(saw_abort);
        assert!(!parser.is_control_mode());
        assert!(parser.line_buf.capacity() <= 4096);

        // Also verify `reset()` drops oversized `line_buf` capacity.
        parser.feed(DCS_START);
        parser.feed(&vec![b'C'; 64 * 1024]);
        assert!(parser.line_buf.capacity() > 4096);
        parser.reset();
        assert!(parser.line_buf.capacity() <= 4096);
    }

    #[test]
    fn osc8_and_mid_line_st_do_not_break_out_of_control_mode() {
        // OSC 8 hyperlinks containing `\x1b\\` inside `%begin..%end` AND inside `%window-renamed`
        // must NOT prematurely terminate control mode; standalone `\x1b\\` at line start outside
        // a block still exits cleanly.
        let osc8 = "\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\";
        let wire = format!(
            "\x1bP1000p%begin 1 1 1\n{osc8}\n\x1b\\\n\n%end 1 1 1\n%window-renamed @1 a{osc8}b\n%window-add @2\n\x1b\\back_to_shell"
        );
        let bytes = wire.as_bytes();

        let whole = feed_whole(bytes);
        assert_eq!(whole, feed_one_byte_at_a_time(bytes));
        assert_eq!(whole.passthrough, b"back_to_shell");
        assert_eq!(
            whole.events,
            vec![
                TmuxEvent::Entered,
                TmuxEvent::CommandResponse {
                    id: None,
                    ok: true,
                    lines: vec![String::from(osc8), String::from("\x1b\\"), String::new()],
                },
                TmuxEvent::WindowRenamed {
                    window: TmuxWindowId(1),
                    name: String::from("a]8;;https://example.com\\link]8;;\\b"),
                },
                TmuxEvent::WindowAdd(TmuxWindowId(2)),
                TmuxEvent::Exited { reason: None },
            ]
        );
    }

    #[test]
    fn handles_malformed_notifications_and_raw_output_bytes_without_panic() {
        let mut wire = Vec::new();
        wire.extend_from_slice(DCS_START);
        wire.extend_from_slice(b"%output %0  \x80\xff\\012\n");
        wire.extend_from_slice(b"%output badpane hi\n");
        wire.extend_from_slice(b"%extended-output %0 10 missing_colon\n");
        wire.extend_from_slice(b"%extended-output %0 notanumber : hi\n");
        wire.extend_from_slice(b"bare line without percent\n");
        wire.extend_from_slice(b"%window-add notawindow\n");
        wire.extend_from_slice(b"%exit\n");

        let whole = feed_whole(&wire);
        assert_eq!(whole, feed_one_byte_at_a_time(&wire));
        assert_eq!(whole.events.len(), 8);
        assert_eq!(whole.events[0], TmuxEvent::Entered);
        assert_eq!(
            whole.events[1],
            TmuxEvent::Output {
                pane: TmuxPaneId(0),
                data: vec![b' ', 0x80, 0xff, b'\n'],
            }
        );
        for ev in &whole.events[2..7] {
            assert!(matches!(
                ev,
                TmuxEvent::ProtocolError(TmuxError::MalformedNotification(_))
            ));
        }
        assert_eq!(whole.events[7], TmuxEvent::Exited { reason: None });
    }

    mod props;
}
