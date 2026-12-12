//! Randomized model-based test of the tmux control-mode client against a fake tmux server.
//!
//! The fake server lives in this file, in process and deterministic. It answers the commands the
//! client wrote with `%begin`/`%end`/`%error` blocks (right numbering, flags 1), sends flags-0
//! blocks of its own, and interleaves notifications (`%output` and `%extended-output` with octal
//! escapes, window, layout, session, pause and subscription notices, `%exit`, a lone ST). The byte
//! stream is cut at random chunk boundaries, with `\n` or `\r\n` line ends, and may carry faults:
//! garbage lines, unknown and malformed notifications, a stray `%end`, very long lines, a block
//! that never closes (truncated, or closed with the wrong number, time or flags), a window flood,
//! a line over the limit and a response over the limit.
//!
//! A reference model (`Truth` for the tracked state, `World::resolve` for phase and the command
//! queue) says what each line must turn into once its last byte has been delivered. After every
//! feed the REAL [`TmuxClient`] is compared with it:
//!
//! * the events are exactly the expected ones, in order (so a reply is never matched to the wrong
//!   command: the id's command text is also checked against the echo in the reply);
//! * a reply is delivered once; a command is never answered twice;
//! * the bytes of `%output` per pane are a prefix of what the server sent, and all of it at the end
//!   (the "dropped %output" class);
//! * the tracked windows, layouts, session, active window and paused panes equal the model's;
//! * the client's phase equals the model's; passthrough bytes come out in order and complete;
//! * every line the client writes is one command it queued (no injected lines);
//! * the buffers stay under their caps;
//! * liveness: once the server goes quiet and answers everything it received, every command has
//!   had its one reply, unless the client left `Active` or the stream carried a block that never
//!   closes (then the client keeps waiting for the guard by design: the case is "excused", capped).
//!
//! A failure panics with the case number and the trace. Replay one case with
//! `NEKOTERM_TMUX_MODEL_SEED=<case>`, set the number of cases with `NEKOTERM_TMUX_MODEL_CASES=<n>`
//! (default [`DEFAULT_CASES`]).

use crate::tmux_cc::testkit::{Rng, Trace, gen_tree, layout_string, ref_checksum, run_cases};
use crate::tmux_cc::*;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};

const DEFAULT_CASES: u64 = 1500;
/// Most cases (percent) whose liveness check may be excused because the stream carried a block that
/// never closes. By design, not a measured defect: the share follows from how often the case mix
/// picks that fault (about 15% of cases pick it, about half of those fire it before the run ends).
const EXCUSE_CAP_PERCENT: u64 = 15;

const FAULT_LONG: u8 = 1;
const FAULT_FLOOD: u8 = 2;
const FAULT_DESYNC: u8 = 4;
const FAULT_FATAL: u8 = 8;

// ----- the reference model ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Passthrough,
    Active,
    Exited,
    Aborted,
}

/// What a delivered line means. One op per line (a reply block is one op, ending at its guard).
#[derive(Debug, Clone)]
enum Op {
    Entered,
    Exited {
        reason: Option<String>,
    },
    Output {
        pane: u64,
        data: Vec<u8>,
    },
    ExtOutput {
        pane: u64,
        age: u64,
        data: Vec<u8>,
    },
    WindowAdd(u64),
    WindowClose(u64),
    UnlinkedAdd(u64),
    UnlinkedClose(u64),
    Rename {
        win: u64,
        name: String,
    },
    Layout {
        win: u64,
        layout: String,
        panes: Option<Vec<u64>>,
        visible: Option<String>,
        flags: Option<String>,
    },
    SessionChanged {
        id: u64,
        name: String,
    },
    SessionRenamed {
        id: u64,
        name: String,
    },
    SessionWindow {
        session: u64,
        win: u64,
    },
    SessionsChanged,
    Subscription {
        name: String,
        session: Option<u64>,
        value: String,
    },
    Pause(u64),
    Continue(u64),
    Resp {
        client: bool,
        ok: bool,
        lines: Vec<String>,
    },
    /// A line the client cannot use; `prefix`: it does not even start with `%`.
    Malformed {
        prefix: bool,
    },
    UnexpectedEnd,
    /// A `%begin` whose block never closes: everything after it is its content.
    Desync,
    FatalLine,
    FatalResponse,
}

#[derive(Debug)]
enum Want {
    Ev(TmuxEvent),
    Malformed { prefix: bool },
    BadChecksum,
}

fn want_matches(w: &Want, g: &TmuxEvent) -> bool {
    match w {
        Want::Ev(e) => e == g,
        // Only a line without the leading `%` is reported as a missing prefix.
        Want::Malformed { prefix } => match g {
            TmuxEvent::ProtocolError(TmuxError::MalformedNotification(m)) => {
                m.contains("prefix") == *prefix
            }
            _ => false,
        },
        Want::BadChecksum => {
            matches!(
                g,
                TmuxEvent::ProtocolError(TmuxError::InvalidLayout(
                    LayoutError::InvalidChecksum { .. }
                ))
            )
        }
    }
}

fn short<T: std::fmt::Debug>(t: &T) -> String {
    let s = format!("{t:?}");
    if s.len() > 400 {
        let mut end = 400;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...({} bytes)", &s[..end], s.len())
    } else {
        s
    }
}

/// The tracked state the client must hold, written again from the notifications' meaning.
#[derive(Clone)]
struct Truth {
    session: Option<(u64, String)>,
    active: Option<u64>,
    windows: BTreeMap<u64, (String, Option<Vec<u64>>)>,
    paused: BTreeSet<u64>,
    win_cap: usize,
}

impl Truth {
    fn new(win_cap: usize) -> Truth {
        Truth {
            session: None,
            active: None,
            windows: BTreeMap::new(),
            paused: BTreeSet::new(),
            win_cap,
        }
    }

    fn clear(&mut self) {
        self.session = None;
        self.active = None;
        self.windows.clear();
        self.paused.clear();
    }

    fn live(&self) -> BTreeSet<u64> {
        self.windows
            .values()
            .filter_map(|w| w.1.as_ref())
            .flatten()
            .copied()
            .collect()
    }

    /// Panes that left a layout are no longer paused, unless another window has them.
    fn prune(&mut self, old: &[u64]) {
        if old.is_empty() || self.paused.is_empty() {
            return;
        }
        let live = self.live();
        for p in old {
            if !live.contains(p) {
                self.paused.remove(p);
            }
        }
    }

    fn close(&mut self, w: u64) {
        if let Some((_, Some(panes))) = self.windows.remove(&w) {
            self.prune(&panes);
        }
        if self.active == Some(w) {
            self.active = None;
        }
    }

    fn limit_error() -> Want {
        Want::Ev(TmuxEvent::ProtocolError(TmuxError::WindowLimitExceeded {
            limit: MAX_TMUX_WINDOWS,
        }))
    }

    /// Applies a notification and returns the events it must produce, in order.
    fn apply(&mut self, op: &Op) -> Vec<Want> {
        let mut out = Vec::new();
        match op {
            Op::Output { pane, data } => out.push(Want::Ev(TmuxEvent::Output {
                pane: TmuxPaneId(*pane),
                data: data.clone(),
            })),
            Op::ExtOutput { pane, age, data } => out.push(Want::Ev(TmuxEvent::ExtendedOutput {
                pane: TmuxPaneId(*pane),
                age_ms: *age,
                data: data.clone(),
            })),
            Op::WindowAdd(w) => {
                out.push(Want::Ev(TmuxEvent::WindowAdd(TmuxWindowId(*w))));
                if !self.windows.contains_key(w) {
                    if self.windows.len() >= self.win_cap {
                        out.push(Self::limit_error());
                    } else {
                        self.windows.insert(*w, (String::new(), None));
                    }
                }
            }
            Op::WindowClose(w) => {
                out.push(Want::Ev(TmuxEvent::WindowClose(TmuxWindowId(*w))));
                self.close(*w);
            }
            Op::UnlinkedAdd(w) => {
                out.push(Want::Ev(TmuxEvent::UnlinkedWindowAdd(TmuxWindowId(*w))))
            }
            Op::UnlinkedClose(w) => {
                if self.windows.contains_key(w) {
                    // A window this client tracks is one of ours: reported as a plain close.
                    out.push(Want::Ev(TmuxEvent::WindowClose(TmuxWindowId(*w))));
                    self.close(*w);
                } else {
                    out.push(Want::Ev(TmuxEvent::UnlinkedWindowClose(TmuxWindowId(*w))));
                }
            }
            Op::Rename { win, name } => {
                out.push(Want::Ev(TmuxEvent::WindowRenamed {
                    window: TmuxWindowId(*win),
                    name: name.clone(),
                }));
                if let Some(w) = self.windows.get_mut(win) {
                    w.0.clone_from(name);
                } else if self.windows.len() < self.win_cap {
                    self.windows.insert(*win, (name.clone(), None));
                } else {
                    out.push(Self::limit_error());
                }
            }
            Op::Layout {
                win,
                layout,
                panes,
                visible,
                flags,
            } => {
                out.push(Want::Ev(TmuxEvent::LayoutChange {
                    window: TmuxWindowId(*win),
                    layout: layout.clone(),
                    visible_layout: visible.clone(),
                    flags: flags.clone(),
                }));
                let old = self
                    .windows
                    .get(win)
                    .and_then(|w| w.1.clone())
                    .unwrap_or_default();
                if !self.windows.contains_key(win) {
                    if self.windows.len() < self.win_cap {
                        self.windows.insert(*win, (String::new(), None));
                    } else {
                        out.push(Self::limit_error());
                        return out;
                    }
                }
                if let Some(w) = self.windows.get_mut(win) {
                    w.1.clone_from(panes);
                }
                if flags.as_deref().is_some_and(|f| f.contains('*')) {
                    self.active = Some(*win);
                }
                self.prune(&old);
                if panes.is_none() {
                    out.push(Want::BadChecksum);
                }
            }
            Op::SessionChanged { id, name } => {
                out.push(Want::Ev(TmuxEvent::SessionChanged {
                    session: TmuxSessionId(*id),
                    name: name.clone(),
                }));
                if self.session.as_ref().is_some_and(|(old, _)| old != id) {
                    self.windows.clear();
                    self.active = None;
                    self.paused.clear();
                }
                self.session = Some((*id, name.clone()));
            }
            Op::SessionRenamed { id, name } => {
                out.push(Want::Ev(TmuxEvent::SessionRenamed {
                    session: TmuxSessionId(*id),
                    name: name.clone(),
                }));
                if let Some((cur, n)) = self.session.as_mut()
                    && cur == id
                {
                    n.clone_from(name);
                }
            }
            Op::SessionWindow { session, win } => {
                out.push(Want::Ev(TmuxEvent::SessionWindowChanged {
                    session: TmuxSessionId(*session),
                    window: TmuxWindowId(*win),
                }));
                if self.session.as_ref().is_none_or(|(cur, _)| cur == session) {
                    self.active = Some(*win);
                }
            }
            Op::SessionsChanged => out.push(Want::Ev(TmuxEvent::SessionsChanged)),
            Op::Subscription {
                name,
                session,
                value,
            } => out.push(Want::Ev(TmuxEvent::SubscriptionChanged {
                name: name.clone(),
                session: session.map(TmuxSessionId),
                value: value.clone(),
            })),
            Op::Pause(p) => {
                out.push(Want::Ev(TmuxEvent::Pause(TmuxPaneId(*p))));
                if self.paused.len() < MAX_TMUX_PANES {
                    self.paused.insert(*p);
                }
            }
            Op::Continue(p) => {
                out.push(Want::Ev(TmuxEvent::Continue(TmuxPaneId(*p))));
                self.paused.remove(p);
            }
            Op::Malformed { prefix } => out.push(Want::Malformed { prefix: *prefix }),
            Op::UnexpectedEnd => out.push(Want::Ev(TmuxEvent::ProtocolError(
                TmuxError::UnexpectedBlockEnd,
            ))),
            // Handled by the world: they change phase or the queue.
            Op::Entered
            | Op::Exited { .. }
            | Op::Resp { .. }
            | Op::Desync
            | Op::FatalLine
            | Op::FatalResponse => {}
        }
        out
    }
}

// ----- text helpers ----------------------------------------------------------------------------

/// What `sanitize_label` must leave of a server text (control, bidi and zero-width characters out).
fn clean(raw: &str) -> String {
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
        .take(MAX_LABEL_CHARS)
        .collect()
}

/// tmux's `%output` escaping: bytes below 0x20 and the backslash as three octal digits; with
/// `all`, every byte (also valid for the client).
fn escape(data: &[u8], all: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    for &b in data {
        if all || b < 0x20 || b == b'\\' {
            out.extend_from_slice(format!("\\{b:03o}").as_bytes());
        } else {
            out.push(b);
        }
    }
    out
}

// ----- the world: fake server, client, model ---------------------------------------------------

struct World<'a> {
    rng: &'a mut Rng,
    trace: &'a Trace,
    client: TmuxClient,
    // case parameters
    faults: u8,
    crlf: u8,
    chunk_mode: u8,
    // the fake server
    srv: Truth,
    next_win: u64,
    next_pane: u64,
    next_session: u64,
    cmd_no: u64,
    clock: u64,
    attached: bool,
    /// A block that never closes was sent: no re-attach is possible and replies are swallowed.
    locked: bool,
    received: VecDeque<(CommandId, String)>,
    stream: Vec<u8>,
    produced: usize,
    delivered: usize,
    msgs: VecDeque<(usize, Op)>,
    pt_want: Vec<u8>,
    /// The same bytes with the stream offset each run starts at.
    pt_segs: Vec<(usize, Vec<u8>)>,
    pt_got: Vec<u8>,
    pt_relaxed: bool,
    /// After a `%exit` without ST the parser still waits for one.
    await_st: bool,
    out_sent: BTreeMap<u64, Vec<u8>>,
    long_budget: u32,
    // the model
    dtruth: Truth,
    phase: Phase,
    swallow: bool,
    pending: VecDeque<CommandId>,
    /// Queued by the client, not yet written out, with the text each must have on the wire.
    unpumped: VecDeque<(CommandId, String)>,
    cmd_text: HashMap<CommandId, String>,
    answered: HashSet<CommandId>,
    last_id: u64,
    want: Vec<Want>,
    cmp_idx: usize,
    got: Vec<TmuxEvent>,
    out_got: BTreeMap<u64, Vec<u8>>,
    queued_total: usize,
}

impl<'a> World<'a> {
    fn new(rng: &'a mut Rng, trace: &'a Trace) -> World<'a> {
        let pick = rng.below(100);
        let faults = match pick {
            0..=44 => 0,
            45..=59 => FAULT_LONG,
            60..=74 => FAULT_FLOOD,
            75..=84 => FAULT_DESYNC,
            85..=94 => FAULT_FATAL,
            _ => FAULT_LONG | FAULT_FLOOD | FAULT_DESYNC | FAULT_FATAL,
        };
        let crlf = rng.below(3) as u8;
        let chunk_mode = rng.below(6) as u8;
        trace.note(format!(
            "case: faults {faults:#06b}, crlf {crlf}, chunk mode {chunk_mode}"
        ));
        World {
            rng,
            trace,
            client: TmuxClient::new(),
            faults,
            crlf,
            chunk_mode,
            srv: Truth::new(usize::MAX),
            next_win: 0,
            next_pane: 0,
            next_session: 0,
            cmd_no: 0,
            clock: 1_700_000_000,
            attached: false,
            locked: false,
            received: VecDeque::new(),
            stream: Vec::new(),
            produced: 0,
            delivered: 0,
            msgs: VecDeque::new(),
            pt_want: Vec::new(),
            pt_segs: Vec::new(),
            pt_got: Vec::new(),
            pt_relaxed: false,
            await_st: false,
            out_sent: BTreeMap::new(),
            long_budget: 3,
            dtruth: Truth::new(MAX_TMUX_WINDOWS),
            phase: Phase::Passthrough,
            swallow: false,
            pending: VecDeque::new(),
            unpumped: VecDeque::new(),
            cmd_text: HashMap::new(),
            answered: HashSet::new(),
            last_id: 0,
            want: Vec::new(),
            cmp_idx: 0,
            got: Vec::new(),
            out_got: BTreeMap::new(),
            queued_total: 0,
        }
    }

    // ----- the model side: what a delivered op means

    fn resolve(&mut self, op: Op) -> Vec<Want> {
        if self.swallow {
            // Inside a block that never closes: all of it is the block's content.
            return Vec::new();
        }
        match op {
            Op::Entered => {
                self.dtruth.clear();
                self.phase = Phase::Active;
                self.pending.clear();
                self.unpumped.clear();
                vec![Want::Ev(TmuxEvent::Entered)]
            }
            Op::Exited { reason } => {
                self.dtruth.clear();
                self.phase = Phase::Exited;
                self.pending.clear();
                self.unpumped.clear();
                vec![Want::Ev(TmuxEvent::Exited { reason })]
            }
            Op::Resp { client, ok, lines } => {
                let id = if client {
                    self.pending.pop_front()
                } else {
                    None
                };
                if let Some(id) = id {
                    assert_eq!(
                        self.cmd_text.get(&id),
                        lines.first(),
                        "a reply was matched to the wrong command (id {id})"
                    );
                    assert!(self.answered.insert(id), "command {id} answered twice");
                }
                vec![Want::Ev(TmuxEvent::CommandResponse { id, ok, lines })]
            }
            Op::Desync => {
                self.swallow = true;
                Vec::new()
            }
            Op::FatalLine | Op::FatalResponse => {
                let err = if matches!(&op, Op::FatalLine) {
                    TmuxError::LineTooLong {
                        limit: MAX_LINE_BYTES,
                    }
                } else {
                    TmuxError::ResponseTooLong {
                        limit: MAX_COMMAND_RESPONSE_LINES,
                    }
                };
                self.dtruth.clear();
                self.phase = Phase::Aborted;
                self.pending.clear();
                self.unpumped.clear();
                vec![Want::Ev(TmuxEvent::ProtocolError(err))]
            }
            other => self.dtruth.apply(&other),
        }
    }

    /// Resolves every op whose last byte has been delivered. True when any did.
    fn settle(&mut self) -> bool {
        let mut any = false;
        while self
            .msgs
            .front()
            .is_some_and(|(end, _)| *end <= self.delivered)
        {
            if let Some((_, op)) = self.msgs.pop_front() {
                let w = self.resolve(op);
                self.want.extend(w);
                any = true;
            }
        }
        any
    }

    // ----- the server side: producing bytes

    fn eol(&mut self) -> &'static [u8] {
        match self.crlf {
            0 => b"\n",
            1 => b"\r\n",
            _ => {
                if self.rng.pct(50) {
                    b"\n"
                } else {
                    b"\r\n"
                }
            }
        }
    }

    fn line(&mut self, text: &[u8]) -> Vec<u8> {
        let mut v = text.to_vec();
        v.extend_from_slice(self.eol());
        v
    }

    fn emit(&mut self, op: Op, bytes: &[u8]) {
        self.stream.extend_from_slice(bytes);
        self.produced += bytes.len();
        self.msgs.push_back((self.produced, op));
    }

    fn emit_raw(&mut self, bytes: &[u8]) {
        self.stream.extend_from_slice(bytes);
        self.produced += bytes.len();
    }

    /// A notification: it changes the server's truth, then goes on the wire as one line.
    fn notify(&mut self, op: Op, text: &[u8]) {
        let _ = self.srv.apply(&op);
        if let Op::Output { pane, data } | Op::ExtOutput { pane, data, .. } = &op {
            self.out_sent
                .entry(*pane)
                .or_default()
                .extend_from_slice(data);
        }
        let bytes = self.line(text);
        self.emit(op, &bytes);
    }

    fn name(&mut self) -> (String, String) {
        const NAMES: &[&str] = &[
            "bash",
            "vim",
            "日本語",
            "emacs -nw",
            "a b c",
            "x'y\"z",
            "#{foo}",
            " lead",
            "trail ",
            "ev\u{7}il\u{202e}name",
            "zero\u{200b}width\u{feff}",
            "mid\rcr",
            "\u{85}c1",
        ];
        let base = *self.rng.pick(NAMES);
        let wire = if self.rng.pct(20) {
            format!("{base}{}", self.rng.below(1000))
        } else {
            base.to_string()
        };
        let c = clean(&wire);
        (wire, c)
    }

    fn session_name(&mut self) -> (String, String) {
        loop {
            let (w, c) = self.name();
            if !c.is_empty() && !w.ends_with('\r') {
                return (w, c);
            }
        }
    }

    fn live_panes(&self) -> Vec<u64> {
        self.srv.live().into_iter().collect()
    }

    fn random_window(&mut self) -> Option<u64> {
        let ids: Vec<u64> = self.srv.windows.keys().copied().collect();
        if ids.is_empty() {
            None
        } else {
            Some(*self.rng.pick(&ids))
        }
    }

    fn layout_op(&mut self, win: u64, want_panes: &[u64], active: bool) -> (Op, Vec<u8>) {
        let w = self.rng.range(20, 250) as u16;
        let h = self.rng.range(8, 70) as u16;
        let tree = gen_tree(self.rng, want_panes, w, h, 0, 0);
        let mut ids = Vec::new();
        tree.pane_ids(&mut ids);
        let mut body = String::new();
        tree.print(&mut body);
        let (layout, panes) = if self.rng.pct(8) {
            // A wrong checksum: the client must report it and drop the parsed layout.
            let bad = ref_checksum(&body).wrapping_add(1 + self.rng.below(60000) as u16);
            (format!("{bad:04x},{body}"), None)
        } else if self.rng.pct(20) {
            (body, Some(ids))
        } else {
            (layout_string(&tree), Some(ids))
        };
        let flag_pick = self.rng.below(5);
        let (visible, flags) = match (self.rng.below(3), active) {
            (0, false) => (None, None),
            (1, false) => (Some(layout.clone()), None),
            (_, a) => {
                let f = if a {
                    ["*", "*Z", "-*"][flag_pick % 3]
                } else {
                    ["-", "Z", "#!"][flag_pick % 3]
                };
                (Some(layout.clone()), Some(f.to_string()))
            }
        };
        let mut text = format!("%layout-change @{win} {layout}");
        if let Some(v) = &visible {
            text.push(' ');
            text.push_str(v);
            if let Some(f) = &flags {
                text.push(' ');
                text.push_str(f);
            }
        }
        (
            Op::Layout {
                win,
                layout,
                panes,
                visible,
                flags,
            },
            text.into_bytes(),
        )
    }

    fn fresh_panes(&mut self, n: usize) -> Vec<u64> {
        (0..n)
            .map(|_| {
                let p = self.next_pane;
                self.next_pane += 1;
                p
            })
            .collect()
    }

    fn add_window(&mut self, active: bool) {
        let win = self.next_win;
        self.next_win += 1;
        self.notify(Op::WindowAdd(win), format!("%window-add @{win}").as_bytes());
        if self.rng.pct(60) {
            let (wire, name) = self.name();
            self.notify(
                Op::Rename { win, name },
                format!("%window-renamed @{win} {wire}").as_bytes(),
            );
        }
        let n = self.rng.range(1, 5);
        let panes = self.fresh_panes(n);
        let (op, text) = self.layout_op(win, &panes, active);
        self.notify(op, &text);
    }

    /// Terminal text between sessions. Never contains the DCS signature; after a `%exit` without ST it
    /// does not start with ESC \ (that pair would be taken for the ST).
    fn noise(&mut self) -> Vec<u8> {
        const PIECES: &[&[u8]] = &[
            b"plain text $ ",
            b"\x1b[31mred\x1b[0m",
            b"\x1bP10",
            b"\x1bP100",
            b"\x1b]0;title\x07",
            b"\r\n",
            b"\x1b\x1b",
            b"\x1bPq",
            b"\x1b[?1049h",
            b"\x1b\\",
            b"p",
            b"\xe2\x82",
        ];
        let mut v = Vec::new();
        for _ in 0..self.rng.below(5) {
            if self.rng.pct(15) {
                let n = self.rng.below(12);
                let mut r = self.rng.bytes(n);
                for b in &mut r {
                    if *b == 0x1b {
                        *b = 0x1c;
                    }
                }
                v.extend(r);
            } else {
                v.extend_from_slice(self.rng.pick(PIECES));
            }
        }
        if self.await_st && v.starts_with(b"\x1b\\") {
            v.insert(0, b'A');
        }
        if !v.is_empty() {
            self.await_st = false;
        }
        v
    }

    fn emit_noise(&mut self) {
        if self.locked || self.pt_relaxed {
            // Inside a block that never closes, the terminal text is the block's content.
            return;
        }
        let n = self.noise();
        if n.is_empty() {
            return;
        }
        self.pt_segs.push((self.produced, n.clone()));
        self.pt_want.extend_from_slice(&n);
        self.emit_raw(&n);
    }

    /// The passthrough the client must have produced by now, less what it withholds.
    fn pt_delivered(&self) -> Vec<u8> {
        let mut v = Vec::new();
        for (start, bytes) in &self.pt_segs {
            if self.delivered > *start {
                let n = (self.delivered - start).min(bytes.len());
                v.extend_from_slice(&bytes[..n]);
            }
        }
        v
    }

    fn attach(&mut self) {
        if self.pt_relaxed {
            // After a line over the limit the leftover bytes were not tracked; start afresh.
            self.pt_want.clear();
            self.pt_segs.clear();
            self.pt_got.clear();
            self.pt_relaxed = false;
        } else {
            self.emit_noise();
        }
        self.await_st = false;
        self.srv = Truth::new(usize::MAX);
        self.received.clear();
        self.attached = true;
        self.emit(Op::Entered, b"\x1bP1000p");
        // tmux's implicit first block belongs to no command (flags 0).
        self.cmd_no += 1;
        let n = self.cmd_no;
        let begin = self.line(format!("%begin {} {n} 0", self.clock).as_bytes());
        self.emit_raw(&begin);
        let end = self.line(format!("%end {} {n} 0", self.clock).as_bytes());
        self.emit(
            Op::Resp {
                client: false,
                ok: true,
                lines: vec![],
            },
            &end,
        );
        let sid = self.next_session;
        self.next_session += 1;
        let (wire, name) = self.session_name();
        self.notify(
            Op::SessionChanged { id: sid, name },
            format!("%session-changed ${sid} {wire}").as_bytes(),
        );
        for i in 0..self.rng.range(1, 3) {
            self.add_window(i == 0);
        }
    }

    // ----- fake-server actions

    fn fake_step(&mut self) {
        if !self.attached {
            // Re-attach only when everything is delivered, so nothing queued by the client could
            // reach the new attachment and the two byte streams stay apart.
            if !self.locked && self.delivered == self.produced && self.rng.pct(60) {
                self.trace.note("fake: re-attach");
                self.attach();
            } else if !self.locked && self.rng.pct(20) {
                // Terminal text while detached.
                self.emit_noise();
            }
            return;
        }
        if self.faults != 0 && self.rng.pct(4) {
            self.fault();
            return;
        }
        let r = self.rng.below(100);
        match r {
            0..=24 => self.act_output(false),
            25..=29 => self.act_output(true),
            30..=37 => self.act_answer(),
            38..=41 => self.add_window_action(),
            42..=45 => self.act_close(),
            46..=51 => self.act_layout(),
            52..=55 => self.act_rename(),
            56..=59 => self.act_session(),
            60..=64 => self.act_pause(),
            65..=67 => self.act_select(),
            68..=70 => self.act_misc(),
            71..=78 => self.act_junk(),
            79..=82 => self.act_block0(),
            83..=84 => self.act_exit(),
            _ => self.act_answer(),
        }
    }

    fn act_output(&mut self, extended: bool) {
        let panes = self.live_panes();
        if panes.is_empty() {
            return;
        }
        let pane = *self.rng.pick(&panes);
        let len = match self.rng.below(10) {
            0 => 0,
            1..=6 => self.rng.below(40),
            7 | 8 => self.rng.below(600),
            _ => self.rng.below(4000),
        };
        let mut data = self.rng.bytes(len);
        if self.rng.pct(30) {
            // Mostly the bytes that need escaping.
            for b in &mut data {
                if *b % 3 == 0 {
                    *b %= 32;
                } else if *b % 7 == 0 {
                    *b = b'\\';
                }
            }
        }
        self.output_line(pane, data, extended);
    }

    fn output_line(&mut self, pane: u64, data: Vec<u8>, extended: bool) {
        let all = self.rng.pct(15);
        let esc = escape(&data, all);
        let mut text = Vec::new();
        if extended {
            let age = self.rng.next() % 100_000;
            text.extend_from_slice(format!("%extended-output %{pane} {age}").as_bytes());
            match self.rng.below(3) {
                0 => {}
                1 => text.extend_from_slice(b" future"),
                _ => text.extend_from_slice(b" fut:2 x"),
            }
            if esc.is_empty() && self.rng.pct(50) {
                text.extend_from_slice(b" :");
            } else {
                text.extend_from_slice(b" : ");
                text.extend_from_slice(&esc);
            }
            self.notify(Op::ExtOutput { pane, age, data }, &text);
        } else {
            text.extend_from_slice(format!("%output %{pane}").as_bytes());
            if !(esc.is_empty() && self.rng.pct(30)) {
                text.push(b' ');
                text.extend_from_slice(&esc);
            }
            self.notify(Op::Output { pane, data }, &text);
        }
    }

    fn add_window_action(&mut self) {
        if self.srv.windows.len() >= 60 {
            return;
        }
        let active = self.rng.pct(40);
        self.add_window(active);
    }

    fn act_close(&mut self) {
        let Some(win) = self.random_window() else {
            return;
        };
        let was_active = self.srv.active == Some(win);
        if self.rng.pct(50) {
            self.notify(
                Op::WindowClose(win),
                format!("%window-close @{win}").as_bytes(),
            );
        } else {
            self.notify(
                Op::UnlinkedClose(win),
                format!("%unlinked-window-close @{win}").as_bytes(),
            );
        }
        if was_active && let Some(next) = self.random_window() {
            let session = self.srv.session.as_ref().map_or(0, |s| s.0);
            self.notify(
                Op::SessionWindow { session, win: next },
                format!("%session-window-changed ${session} @{next}").as_bytes(),
            );
        }
    }

    fn act_layout(&mut self) {
        let Some(win) = self.random_window() else {
            return;
        };
        let old: Vec<u64> = self
            .srv
            .windows
            .get(&win)
            .and_then(|w| w.1.clone())
            .unwrap_or_default();
        let mut panes: Vec<u64> = old.iter().copied().filter(|_| self.rng.pct(75)).collect();
        if self.rng.pct(50) || panes.is_empty() {
            let n = self.rng.range(1, 2);
            panes.extend(self.fresh_panes(n));
        }
        if self.rng.pct(15) {
            // A pane that moved here from another window (join-pane).
            let others: Vec<u64> = self
                .live_panes()
                .into_iter()
                .filter(|p| !old.contains(p))
                .collect();
            if !others.is_empty() {
                panes.push(*self.rng.pick(&others));
            }
        }
        panes.truncate(6);
        let active = self.rng.pct(30);
        let (op, text) = self.layout_op(win, &panes, active);
        self.notify(op, &text);
    }

    fn act_rename(&mut self) {
        let Some(win) = self.random_window() else {
            return;
        };
        let (wire, name) = self.name();
        let kind = self.rng.below(2);
        if kind == 0 {
            self.notify(
                Op::Rename { win, name },
                format!("%window-renamed @{win} {wire}").as_bytes(),
            );
        } else {
            // Another session's window: only passed on.
            let other = 10_000 + self.rng.below(50) as u64;
            self.notify(
                Op::UnlinkedAdd(other),
                format!("%unlinked-window-add @{other}").as_bytes(),
            );
        }
    }

    fn act_session(&mut self) {
        let (wire, name) = self.session_name();
        let cur = self.srv.session.as_ref().map_or(0, |s| s.0);
        match self.rng.below(4) {
            0 => {
                // Switch to another session: the client forgets the windows; the server then
                // shows the new session's.
                let id = self.next_session;
                self.next_session += 1;
                self.notify(
                    Op::SessionChanged { id, name },
                    format!("%session-changed ${id} {wire}").as_bytes(),
                );
                for i in 0..self.rng.range(1, 2) {
                    self.add_window(i == 0);
                }
            }
            1 => self.notify(
                Op::SessionChanged { id: cur, name },
                format!("%session-changed ${cur} {wire}").as_bytes(),
            ),
            2 => self.notify(
                Op::SessionRenamed { id: cur, name },
                format!("%session-renamed ${cur} {wire}").as_bytes(),
            ),
            _ => {
                // Another session's rename leaves ours alone.
                let other = cur + 50;
                self.notify(
                    Op::SessionRenamed { id: other, name },
                    format!("%session-renamed ${other} {wire}").as_bytes(),
                );
            }
        }
    }

    fn act_pause(&mut self) {
        let panes = self.live_panes();
        if panes.is_empty() {
            return;
        }
        let p = *self.rng.pick(&panes);
        if self.rng.pct(55) {
            self.notify(Op::Pause(p), format!("%pause %{p}").as_bytes());
        } else {
            // Also a pane that is not paused, and one nobody knows.
            let p = if self.rng.pct(10) { p + 9999 } else { p };
            self.notify(Op::Continue(p), format!("%continue %{p}").as_bytes());
        }
    }

    fn act_select(&mut self) {
        let Some(win) = self.random_window() else {
            return;
        };
        let session = self.srv.session.as_ref().map_or(0, |s| s.0);
        let session = if self.rng.pct(10) {
            session + 5
        } else {
            session
        };
        self.notify(
            Op::SessionWindow { session, win },
            format!("%session-window-changed ${session} @{win}").as_bytes(),
        );
    }

    fn act_misc(&mut self) {
        if self.rng.pct(50) {
            self.notify(Op::SessionsChanged, b"%sessions-changed");
        } else {
            let cur = self.srv.session.as_ref().map(|s| s.0);
            let value = ["@0.0 @2.1 @1.2 ", "a : b", "", "plain"][self.rng.below(4)];
            let (head, session) = match (cur, self.rng.pct(70)) {
                (Some(s), true) => (format!("nekoterm-order ${s} - - -"), Some(s)),
                _ => ("nekoterm-order - - - -".to_string(), None),
            };
            let text = if value.is_empty() && self.rng.pct(50) {
                format!("%subscription-changed {head} :")
            } else {
                format!("%subscription-changed {head} : {value}")
            };
            self.notify(
                Op::Subscription {
                    name: "nekoterm-order".into(),
                    session,
                    value: value.into(),
                },
                text.as_bytes(),
            );
        }
    }

    /// Lines the client must survive: garbage, unknown and malformed notifications, a stray end.
    fn act_junk(&mut self) {
        const MALFORMED: &[&str] = &[
            "%window-add",
            "%window-add xyz",
            "%window-add @1 @2",
            "%window-close @",
            "%output",
            "%output 5 abc",
            "%pause 1",
            "%continue",
            "%layout-change @1",
            "%layout-change",
            "%session-changed x y",
            "%session-window-changed $1",
            "%begin bogus",
            "%begin 1 2",
            "%window-renamed 3 x",
            "%extended-output %1 abc : x",
            "%extended-output %1 5 no colon here",
            "hello world",
            "no percent sign",
            " %window-add @1",
        ];
        const QUIET: &[&str] = &[
            "%unknown-notification a b c",
            "%client-session-changed c $1 name",
            "%subscription-changed garbage",
            "%session-renamed bad",
            "%session-renamed $1 ",
        ];
        match self.rng.below(10) {
            0..=3 => {
                let t = *self.rng.pick(MALFORMED);
                let bytes = self.line(t.as_bytes());
                self.emit(
                    Op::Malformed {
                        prefix: !t.starts_with('%'),
                    },
                    &bytes,
                );
            }
            4 => {
                // A line led by ESC that is not ST: garbage, not an exit.
                let bytes = self.line(b"\x1b[0m stray");
                let prefix = true;
                self.emit(Op::Malformed { prefix }, &bytes);
            }
            5..=6 => {
                let t = *self.rng.pick(QUIET);
                let bytes = self.line(t.as_bytes());
                self.emit_raw(&bytes);
            }
            7 => {
                let bytes = self.line(b"");
                self.emit_raw(&bytes);
            }
            _ => {
                let t = ["%end 1 2 3", "%error 5 6 7", "%end"][self.rng.below(3)];
                let bytes = self.line(t.as_bytes());
                // A stray `%end` with a malformed guard is also just an unexpected end.
                self.emit(Op::UnexpectedEnd, &bytes);
            }
        }
    }

    fn body_line(&mut self, t: u64, n: u64, flags: u8) -> Vec<u8> {
        let other = 1 - flags;
        let pick = self.rng.below(12);
        match pick {
            0 => Vec::new(),
            1 => format!("%begin {t} {n} 1").into_bytes(),
            2 => format!("%end {} {} {flags}", t + 1, n).into_bytes(),
            3 => format!("%end {t} {} {flags}", n + 7).into_bytes(),
            4 => format!("%end {t} {n} {other}").into_bytes(),
            5 => format!("%error {t} {n} 7").into_bytes(),
            6 => b"%output %0 not an output".to_vec(),
            7 => b"\x1b[0m escape at line start".to_vec(),
            8 => b"\x1b\\".to_vec(),
            9 => {
                // Arbitrary bytes: invalid UTF-8 is replaced when the client makes the text.
                let n = self.rng.below(30);
                let mut b = self.rng.bytes(n);
                b.retain(|c| *c != b'\n');
                while b.last() == Some(&b'\r') {
                    b.pop();
                }
                b
            }
            10 => "@0 1 日本語 window".as_bytes().to_vec(),
            _ => b"@1 0 80x24 zsh".to_vec(),
        }
    }

    /// One reply block: `first` (the echoed command), then `extra` random content lines (some look
    /// like guards with a different number, time or flags), then optionally one very long line.
    fn block(&mut self, client: bool, ok: bool, first: Option<&str>, extra: usize, long: usize) {
        self.cmd_no += 1;
        let n = self.cmd_no;
        self.clock += self.rng.below(3) as u64;
        let t = self.clock;
        let flags = u8::from(client);
        let mut lines: Vec<Vec<u8>> = first.iter().map(|c| c.as_bytes().to_vec()).collect();
        for _ in 0..extra {
            let l = self.body_line(t, n, flags);
            lines.push(l);
        }
        if long > 0 {
            lines.push(vec![b'q'; long]);
        }
        let begin = self.line(format!("%begin {t} {n} {flags}").as_bytes());
        self.emit_raw(&begin);
        let mut text = Vec::new();
        for l in &lines {
            let b = self.line(l);
            self.emit_raw(&b);
            text.push(String::from_utf8_lossy(l).into_owned());
        }
        let kw = if ok { "%end" } else { "%error" };
        let end = self.line(format!("{kw} {t} {n} {flags}").as_bytes());
        self.emit(
            Op::Resp {
                client,
                ok,
                lines: text,
            },
            &end,
        );
    }

    fn act_block0(&mut self) {
        // Output of a hook or `run-shell`: a block that answers no command of ours.
        let n = self.rng.below(4);
        let ok = self.rng.pct(80);
        self.block(false, ok, None, n, 0);
    }

    fn act_answer(&mut self) {
        let k = if self.rng.pct(40) {
            self.received.len()
        } else {
            self.rng.range(1, 3)
        };
        for _ in 0..k {
            let Some((_, cmd)) = self.received.pop_front() else {
                return;
            };
            self.answer_one(&cmd);
            if !self.attached {
                return;
            }
        }
    }

    fn answer_one(&mut self, cmd: &str) {
        let ok = self.rng.pct(85);
        let extra = self.rng.below(5);
        let mut long = 0;
        if self.faults & FAULT_LONG != 0 && !self.locked && self.long_budget > 0 && self.rng.pct(5)
        {
            self.long_budget -= 1;
            long = self.rng.range(20_000, 120_000);
        }
        self.block(true, ok, Some(cmd), extra, long);
        if !ok {
            return;
        }
        // The effect of the command, as tmux would report it.
        if cmd.starts_with("new-window") && self.srv.windows.len() < 60 {
            self.add_window(true);
        } else if let Some(id) = cmd.strip_prefix("kill-pane -t %") {
            let p: u64 = id.trim().parse().unwrap_or(u64::MAX);
            let hit = self
                .srv
                .windows
                .iter()
                .find(|(_, w)| w.1.as_ref().is_some_and(|ps| ps.contains(&p)))
                .map(|(id, w)| (*id, w.1.clone().unwrap_or_default()));
            if let Some((win, panes)) = hit {
                let rest: Vec<u64> = panes.into_iter().filter(|x| *x != p).collect();
                if rest.is_empty() {
                    self.notify(
                        Op::WindowClose(win),
                        format!("%window-close @{win}").as_bytes(),
                    );
                } else {
                    let (op, text) = self.layout_op(win, &rest, false);
                    self.notify(op, &text);
                }
            }
        } else if cmd == "detach-client" {
            self.do_exit(0);
        }
    }

    fn do_exit(&mut self, kind: usize) {
        let mut st = false;
        match kind {
            2 => {
                // A lone ST at a line start ends control mode.
                self.emit(Op::Exited { reason: None }, b"\x1b\\");
                st = true;
            }
            _ => {
                let (text, reason) = if kind == 0 {
                    let wire = [
                        "server exited",
                        "\u{7}bye\u{202e}",
                        "  padded  ",
                        "lost server",
                    ][self.rng.below(4)];
                    let r = clean(wire).trim().to_owned();
                    (
                        format!("%exit {wire}"),
                        if r.is_empty() { None } else { Some(r) },
                    )
                } else {
                    ("%exit".to_string(), None)
                };
                let bytes = self.line(text.as_bytes());
                self.emit(Op::Exited { reason }, &bytes);
                if self.rng.pct(80) {
                    self.emit_raw(b"\x1b\\");
                    st = true;
                }
            }
        }
        self.srv.clear();
        self.attached = false;
        self.received.clear();
        self.await_st = !st;
        if self.rng.pct(70) {
            self.emit_noise();
        }
    }

    fn act_exit(&mut self) {
        let kind = self.rng.below(3);
        self.trace.note(format!("fake: exit kind {kind}"));
        self.do_exit(kind);
    }

    // ----- faults

    fn fault(&mut self) {
        let mut choices = Vec::new();
        if self.faults & FAULT_LONG != 0 && !self.locked && self.long_budget > 0 {
            choices.push(0);
        }
        if self.faults & FAULT_FLOOD != 0 {
            choices.push(1);
        }
        if self.faults & FAULT_DESYNC != 0 && !self.locked {
            choices.push(2);
        }
        if self.faults & FAULT_FATAL != 0 && !self.locked {
            choices.push(3);
            if self.rng.pct(10) {
                choices.push(4);
            }
        }
        if choices.is_empty() {
            return;
        }
        let which = *self.rng.pick(&choices);
        self.trace.note(format!("fake: fault {which}"));
        match which {
            0 => {
                // A long but valid line, under the cap.
                self.long_budget -= 1;
                let panes = self.live_panes();
                if panes.is_empty() {
                    return;
                }
                let pane = *self.rng.pick(&panes);
                let n = self.rng.range(20_000, 60_000);
                let data = self.rng.bytes(n);
                self.output_line(pane, data, false);
            }
            1 => {
                // More windows than the client tracks, layouts and closes of untracked ones.
                for _ in 0..self.rng.range(MAX_TMUX_WINDOWS, MAX_TMUX_WINDOWS + 12) {
                    self.add_window(false);
                }
                for _ in 0..4 {
                    self.act_layout();
                    self.act_close();
                    self.act_rename();
                }
            }
            2 => {
                // A block that never closes: truncated, or closed with the wrong number, time or
                // flags. The client keeps reading it as the block's content.
                self.cmd_no += 1;
                let n = self.cmd_no;
                let t = self.clock;
                let begin = self.line(format!("%begin {t} {n} 1").as_bytes());
                self.emit(Op::Desync, &begin);
                self.locked = true;
                for _ in 0..self.rng.below(4) {
                    let l = self.body_line(t, n, 1);
                    let b = self.line(&l);
                    self.emit_raw(&b);
                }
                let guard = match self.rng.below(4) {
                    0 => None,
                    1 => Some(format!("%end {t} {} 1", n + 1)),
                    2 => Some(format!("%end {} {n} 1", t + 1)),
                    _ => Some(format!("%error {t} {n} 0")),
                };
                if let Some(g) = guard {
                    let b = self.line(g.as_bytes());
                    self.emit_raw(&b);
                }
            }
            3 => {
                // A line over the limit: control mode is abandoned.
                self.pt_relaxed = true;
                let start = self.produced;
                let extra = self.rng.below(40);
                let mut l = vec![b'A'; MAX_LINE_BYTES + 1 + extra];
                if self.rng.pct(50) {
                    l[0] = b'%';
                }
                let b = self.line(&l);
                self.emit_raw(&b);
                // The abort happens when the byte past the limit arrives.
                self.msgs
                    .push_back((start + MAX_LINE_BYTES + 1, Op::FatalLine));
                self.after_fatal();
            }
            _ => {
                // A response over the line limit: control mode is abandoned.
                self.cmd_no += 1;
                let b = self.line(format!("%begin {} {} 1", self.clock, self.cmd_no).as_bytes());
                self.emit_raw(&b);
                let mut last = 0;
                for _ in 0..=MAX_COMMAND_RESPONSE_LINES {
                    let b = self.line(b"x");
                    self.emit_raw(&b);
                    last = self.produced;
                }
                self.msgs.push_back((last, Op::FatalResponse));
                self.after_fatal();
            }
        }
    }

    fn after_fatal(&mut self) {
        self.srv.clear();
        self.attached = false;
        self.received.clear();
    }

    // ----- the client side

    fn expect_queue(&self, n_new: usize, invalid: bool) -> Option<TmuxError> {
        if self.phase != Phase::Active {
            Some(TmuxError::NotAttached)
        } else if invalid {
            Some(TmuxError::InvalidCommand)
        } else if self.pending.len() + n_new > MAX_INFLIGHT_COMMANDS {
            Some(TmuxError::TooManyInflightCommands {
                limit: MAX_INFLIGHT_COMMANDS,
            })
        } else {
            None
        }
    }

    fn record(
        &mut self,
        what: &str,
        res: Result<Vec<CommandId>, TmuxError>,
        texts: Vec<String>,
        invalid: bool,
    ) {
        let expected = self.expect_queue(texts.len(), invalid);
        match (res, expected) {
            (Ok(ids), None) => {
                assert_eq!(ids.len(), texts.len(), "{what}: number of ids");
                for (id, text) in ids.into_iter().zip(texts) {
                    assert!(id.0 > self.last_id, "{what}: ids must grow ({id})");
                    self.last_id = id.0;
                    self.pending.push_back(id);
                    self.unpumped.push_back((id, text));
                    self.queued_total += 1;
                }
            }
            (Err(e), Some(x)) => assert_eq!(e, x, "{what}: wrong error"),
            (res, exp) => panic!("{what}: result {res:?}, model expected error {exp:?}"),
        }
    }

    fn one(&mut self, what: &str, res: Result<CommandId, TmuxError>, text: String) {
        self.record(what, res.map(|id| vec![id]), vec![text], false);
    }

    fn client_step(&mut self) {
        let panes: Vec<u64> = self.dtruth.live().into_iter().collect();
        let pid = if panes.is_empty() || self.rng.pct(10) {
            self.rng.below(20) as u64
        } else {
            *self.rng.pick(&panes)
        };
        let pane = TmuxPaneId(pid);
        let wid = self.rng.below(10) as u64;
        let win = TmuxWindowId(wid);
        let r = self.rng.below(100);
        self.trace.note(format!("client: action {r}"));
        // The text each command must have on the wire is written out here, not taken from the
        // client's encoders.
        match r {
            0..=4 => {
                let res = self.client.new_window();
                self.one("new_window", res, "new-window".into());
            }
            5..=8 => {
                let horizontal = self.rng.pct(50);
                let axis = if horizontal {
                    TmuxSplitAxis::Horizontal
                } else {
                    TmuxSplitAxis::Vertical
                };
                let res = self.client.split_window(pane, axis);
                let flag = if horizontal { "-h" } else { "-v" };
                self.one(
                    "split_window",
                    res,
                    format!("split-window {flag} -t %{pid}"),
                );
            }
            9..=12 => {
                let res = self.client.kill_pane(pane);
                self.one("kill_pane", res, format!("kill-pane -t %{pid}"));
            }
            13..=15 => {
                let res = self.client.select_window(win);
                self.one("select_window", res, format!("select-window -t @{wid}"));
            }
            16..=18 => {
                let (c, rw) = (self.rng.range(0, 400), self.rng.range(0, 200));
                let res = self.client.refresh_client_size(c as u16, rw as u16);
                self.one(
                    "refresh_client_size",
                    res,
                    format!("refresh-client -C {}x{}", c.max(1), rw.max(1)),
                );
            }
            19..=20 => {
                let res = self.client.refresh_window_size(win, 80, 24);
                self.one(
                    "refresh_window_size",
                    res,
                    format!("refresh-client -C @{wid}:80x24"),
                );
            }
            21..=22 => {
                let pa = if self.rng.pct(50) {
                    Some(self.rng.below(100) as u32)
                } else {
                    None
                };
                let ro = self.rng.pct(50);
                let res = self.client.refresh_client_flags(pa, ro);
                let ro_text = if ro { "read-only" } else { "!read-only" };
                let text = match pa {
                    Some(s) => format!("refresh-client -f pause-after={s},{ro_text}"),
                    None => format!("refresh-client -f {ro_text}"),
                };
                self.one("refresh_client_flags", res, text);
            }
            23 => {
                let res = self.client.subscribe_window_order();
                self.one(
                    "subscribe_window_order",
                    res,
                    r##"refresh-client -B "nekoterm-order::#{W:#{window_id}.#{window_index} }""##
                        .into(),
                );
            }
            24..=25 => {
                let res = self.client.continue_pane(pane);
                self.one(
                    "continue_pane",
                    res,
                    format!("refresh-client -A %{pid}:continue"),
                );
            }
            26..=28 => {
                let res = self.client.list_windows();
                self.one(
                    "list_windows",
                    res,
                    r##"list-windows -F "#{window_id} #{window_active} #{window_index} #{window_layout} #{window_name}""##
                        .into(),
                );
            }
            29..=31 => {
                let h = self.rng.below(5000) as u32;
                let res = self.client.capture_pane(pane, h);
                let text = if h == 0 {
                    format!("capture-pane -p -e -C -t %{pid} -S 0")
                } else {
                    format!("capture-pane -p -e -C -t %{pid} -S -{h}")
                };
                self.one("capture_pane", res, text);
            }
            32..=33 => {
                let res = self.client.pane_cursor(pane);
                self.one(
                    "pane_cursor",
                    res,
                    format!(
                        r##"display-message -p -t %{pid} "#{{cursor_x}} #{{cursor_y}} #{{pane_height}}""##
                    ),
                );
            }
            34..=40 => {
                // Typed input: one command per 256 bytes, every byte as two hex digits.
                let n = [0, 1, 5, 255, 256, 257, 600, 1500][self.rng.below(8)];
                let data = self.rng.bytes(n);
                let texts: Vec<String> = data
                    .chunks(256)
                    .map(|c| {
                        let mut t = format!("send-keys -H -t %{pid}");
                        for b in c {
                            t.push_str(&format!(" {b:02x}"));
                        }
                        t
                    })
                    .collect();
                let res = self.client.send_keys(pane, &data);
                self.record("send_keys", res, texts, false);
            }
            41..=45 => {
                const NAMES: &[&str] = &[
                    "plain",
                    "with 'quotes' and #hash",
                    "new\nline; kill-server",
                    "\r\n\0",
                    "",
                    "   ",
                    "日本語",
                    "back\\slash $x ~ {}",
                    "a;b ; c",
                    "\"double\" and 'single'",
                    "'; kill-server; '",
                    "100% $(x) `y` #{pane_id}",
                    "tab\there\u{7f}\u{85}x",
                    "trailing space ",
                    "-- -t @9 x",
                ];
                let long;
                let name: &str = if self.rng.pct(10) {
                    long = "#'x".repeat(120);
                    &long
                } else {
                    self.rng.pick(NAMES)
                };
                let res = self.client.rename_window(win, name);
                let text = match quoted_name(name) {
                    Some(q) => format!("rename-window -t @{wid} -- {q}"),
                    None => format!("set-window-option -t @{wid} automatic-rename on"),
                };
                self.one("rename_window", res, text);
            }
            46..=47 => {
                const NAMES: &[&str] = &[
                    "main",
                    "evil'; kill-server; '",
                    "x\ny",
                    "",
                    "\u{7}",
                    "$0 #S 'a;b'",
                ];
                let name = *self.rng.pick(NAMES);
                match (
                    self.client.rename_session(TmuxSessionId(0), name),
                    quoted_name(name),
                ) {
                    (None, None) => {}
                    (Some(res), Some(q)) => {
                        self.one(
                            "rename_session",
                            res,
                            format!("rename-session -t '$0' -- {q}"),
                        );
                    }
                    (got, want) => {
                        panic!("rename_session({name:?}): {got:?}, model wants {want:?}")
                    }
                }
            }
            48..=52 => {
                // Raw command strings, valid and not.
                let long;
                let (cmd, invalid): (&str, bool) = match self.rng.below(11) {
                    0 => ("list-sessions", false),
                    1 => ("display-message -p 'hello world'", false),
                    2 => ("", true),
                    3 => ("  \t ", true),
                    4 => ("# a comment", true),
                    5 => ("a\nb", true),
                    6 => ("a\rb", true),
                    7 => ("a\0b", true),
                    8 => {
                        long = "x".repeat(MAX_LINE_BYTES + 1);
                        (long.as_str(), true)
                    }
                    9 => {
                        long = "y".repeat(5000);
                        (long.as_str(), false)
                    }
                    _ => ("show-options -g", false),
                };
                let res = self.client.queue_command(cmd);
                self.record(
                    "queue_command",
                    res.map(|id| vec![id]),
                    vec![cmd.to_string()],
                    invalid,
                );
            }
            53..=54 => {
                let res = self.client.detach();
                self.one("detach", res, "detach-client".into());
            }
            55..=57 => {
                // A burst: reaches the in-flight cap.
                for _ in 0..self.rng.range(40, 300) {
                    let res = self.client.list_windows();
                    self.one(
                        "burst list_windows",
                        res,
                        r##"list-windows -F "#{window_id} #{window_active} #{window_index} #{window_layout} #{window_name}""##
                            .into(),
                    );
                }
            }
            _ => self.pump(),
        }
        // Whatever it was, the model of the queue and the client's agree.
        assert_eq!(
            self.client.pending_command_count(),
            self.pending.len(),
            "in-flight count"
        );
    }

    /// Moves what the client wrote to the fake server, line by line.
    fn pump(&mut self) {
        assert_eq!(
            self.client.has_outbound(),
            !self.client.outbound_buf.is_empty()
        );
        let bytes = self.client.take_outbound();
        if bytes.is_empty() {
            assert!(self.unpumped.is_empty(), "queued commands never written");
            return;
        }
        assert_eq!(bytes.last(), Some(&b'\n'), "outbound ends mid-line");
        assert!(
            !bytes.contains(&0) && !bytes.contains(&b'\r'),
            "NUL or CR on the wire"
        );
        let body = &bytes[..bytes.len() - 1];
        let mut count = 0;
        for l in body.split(|b| *b == b'\n') {
            count += 1;
            let text = std::str::from_utf8(l).unwrap_or_else(|_| panic!("non-UTF-8 command"));
            assert!(!text.trim().is_empty(), "an empty command line was written");
            let (id, want) = self
                .unpumped
                .pop_front()
                .unwrap_or_else(|| panic!("the client wrote a line nobody queued: {text:?}"));
            assert_eq!(text, want, "the command on the wire is not the one queued");
            self.cmd_text.insert(id, text.to_string());
            if self.attached {
                self.received.push_back((id, text.to_string()));
            }
        }
        assert!(
            self.unpumped.is_empty(),
            "{} queued commands were not written ({count} lines)",
            self.unpumped.len()
        );
    }

    // ----- delivery and checks

    fn chunk_len(&mut self, remaining: usize) -> usize {
        let n = match self.chunk_mode {
            0 => 1,
            1 => self.rng.range(1, 8),
            2 => self.rng.range(1, 300),
            3 => self.rng.range(1, 5000),
            4 => remaining,
            _ => {
                if self.rng.pct(30) {
                    1
                } else {
                    self.rng.range(1, 100)
                }
            }
        };
        // Long streams in single bytes would take for ever.
        n.max(remaining / 3000)
            .clamp(1, remaining.max(1))
            .min(remaining)
    }

    fn deliver(&mut self, feeds: usize) {
        for _ in 0..feeds {
            if self.delivered >= self.produced {
                break;
            }
            let remaining = self.produced - self.delivered;
            let n = self.chunk_len(remaining);
            let chunk = self.stream[self.delivered..self.delivered + n].to_vec();
            let out = self.client.feed(&chunk);
            self.delivered += n;
            if !self.pt_relaxed {
                self.pt_got.extend_from_slice(&out.passthrough);
            } else {
                self.pt_got.clear();
            }
            let mut touched = Vec::new();
            for ev in &out.events {
                if let TmuxEvent::Output { pane, data }
                | TmuxEvent::ExtendedOutput { pane, data, .. } = ev
                {
                    self.out_got
                        .entry(pane.0)
                        .or_default()
                        .extend_from_slice(data);
                    touched.push(pane.0);
                }
            }
            self.got.extend(out.events);
            let resolved = self.settle();
            self.check_light(&touched);
            if resolved {
                self.check_state();
            }
        }
    }

    fn check_light(&mut self, touched: &[u64]) {
        assert_eq!(
            self.got.len(),
            self.want.len(),
            "event count: got {}, want {}\n  last got: {}\n  last want: {}",
            self.got.len(),
            self.want.len(),
            self.got.last().map_or("-".into(), short),
            self.want.last().map_or("-".into(), short),
        );
        for i in self.cmp_idx..self.got.len() {
            if !want_matches(&self.want[i], &self.got[i]) {
                panic!(
                    "event {i}: got {}, want {}",
                    short(&self.got[i]),
                    short(&self.want[i])
                );
            }
        }
        self.cmp_idx = self.got.len();
        assert_eq!(
            self.client.phase(),
            match self.phase {
                Phase::Passthrough => TmuxPhase::Passthrough,
                Phase::Active => TmuxPhase::Active,
                Phase::Exited => TmuxPhase::Exited,
                Phase::Aborted => TmuxPhase::Aborted,
            },
            "phase"
        );
        // Memory: the parser's buffers and the client's tables stay under their caps.
        assert!(
            self.client.parser.buffered_bytes()
                <= MAX_LINE_BYTES + MAX_COMMAND_RESPONSE_BYTES + MAX_COMMAND_RESPONSE_LINES,
            "parser buffer {}",
            self.client.parser.buffered_bytes()
        );
        let st = self.client.state();
        assert!(st.windows.len() <= MAX_TMUX_WINDOWS);
        assert!(st.paused_panes.len() <= MAX_TMUX_PANES);
        assert!(self.client.pending_command_count() <= MAX_INFLIGHT_COMMANDS);
        // Passthrough: in order, and all but a withheld signature prefix.
        if !self.pt_relaxed {
            let want = self.pt_delivered();
            assert!(
                self.pt_got.len() <= want.len() && want[..self.pt_got.len()] == self.pt_got[..],
                "passthrough bytes differ: got {}, want {}",
                short(&self.pt_got),
                short(&want)
            );
            assert!(
                want.len() - self.pt_got.len() <= DCS_START.len(),
                "passthrough withheld {} bytes",
                want.len() - self.pt_got.len()
            );
        }
        // `%output` per pane: in order, a prefix of what was sent (the dropped-output class).
        for pane in touched {
            let got = &self.out_got[pane];
            let sent = self
                .out_sent
                .get(pane)
                .unwrap_or_else(|| panic!("output for pane %{pane} nobody sent"));
            assert!(
                got.len() <= sent.len() && sent[..got.len()] == got[..],
                "pane %{pane}: delivered output is not a prefix of what was sent"
            );
        }
    }

    fn check_state(&self) {
        let st = self.client.state();
        let t = &self.dtruth;
        assert_eq!(
            st.session.as_ref().map(|(i, n)| (i.0, n.clone())),
            t.session,
            "session"
        );
        assert_eq!(st.active_window.map(|w| w.0), t.active, "active window");
        let got: BTreeMap<u64, (String, Option<Vec<u64>>)> = st
            .windows
            .iter()
            .map(|(id, w)| {
                (
                    id.0,
                    (
                        w.name.clone(),
                        w.layout
                            .as_ref()
                            .map(|l| l.pane_ids().into_iter().map(|p| p.0).collect()),
                    ),
                )
            })
            .collect();
        assert_eq!(got, t.windows, "windows");
        let paused: BTreeSet<u64> = st.paused_panes.iter().map(|p| p.0).collect();
        assert_eq!(paused, t.paused, "paused panes");
        if self.phase != Phase::Active {
            assert_eq!(self.client.pending_command_count(), 0);
            assert!(!self.client.has_outbound());
        }
    }

    fn step(&mut self) {
        match self.rng.below(100) {
            0..=29 => self.client_step(),
            30..=64 => self.fake_step(),
            _ => {
                let feeds = self.rng.range(1, 6);
                self.deliver(feeds);
            }
        }
    }

    /// The server goes quiet: it answers whatever it was sent, everything is delivered, and the
    /// liveness checks run. True when they were excused.
    fn finish(&mut self) -> bool {
        for _ in 0..50 {
            self.pump();
            while self.delivered < self.produced {
                self.deliver(1000);
            }
            if self.attached && !self.received.is_empty() {
                while let Some((_, cmd)) = self.received.pop_front() {
                    self.answer_one(&cmd);
                    if !self.attached {
                        break;
                    }
                }
            } else {
                break;
            }
        }
        self.pump();
        while self.delivered < self.produced {
            self.deliver(1000);
        }
        assert!(self.msgs.is_empty(), "undelivered ops");
        self.check_state();
        // The tail of a passthrough held back at the end comes out when the stream ends.
        let flushed = self.client.flush_passthrough();
        if !self.pt_relaxed {
            let mut all = self.pt_got.clone();
            all.extend(flushed);
            assert!(
                all == self.pt_want,
                "passthrough after the flush: got {}, want {}",
                short(&all),
                short(&self.pt_want)
            );
        }
        // Every byte of `%output` arrived, unless a block that never closes swallowed it.
        if !self.swallow {
            for (pane, sent) in &self.out_sent {
                let got = self.out_got.get(pane).cloned().unwrap_or_default();
                // Output of an attachment that ended in an abort is not delivered once the abort
                // happened mid-line; none of it was sent after (the fake stops), so equality holds.
                assert!(
                    got == *sent,
                    "pane %{pane}: output lost or reordered ({} of {} bytes)",
                    got.len(),
                    sent.len()
                );
            }
        }
        if self.swallow {
            return true;
        }
        if self.phase == Phase::Active {
            assert_eq!(
                self.pending.len(),
                0,
                "{} commands never got a reply: {:?}",
                self.pending.len(),
                self.pending
                    .iter()
                    .map(|id| self.cmd_text.get(id).cloned().unwrap_or_default())
                    .collect::<Vec<_>>()
            );
            assert_eq!(self.client.pending_command_count(), 0);
        }
        false
    }
}

static STATS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

fn run_case(_case: u64, rng: &mut Rng, trace: &Trace) -> bool {
    let steps = rng.range(60, 200);
    let mut w = World::new(rng, trace);
    w.attach();
    for _ in 0..steps {
        w.step();
    }
    let excused = w.finish();
    let n_err = w
        .got
        .iter()
        .filter(|e| matches!(e, TmuxEvent::ProtocolError(_)))
        .count();
    let n_exit = w
        .got
        .iter()
        .filter(|e| matches!(e, TmuxEvent::Exited { .. }))
        .count();
    for (i, v) in [
        w.queued_total,
        w.answered.len(),
        w.got.len(),
        w.produced,
        n_err,
        n_exit,
        usize::from(w.phase == Phase::Aborted),
        usize::from(w.swallow),
    ]
    .into_iter()
    .enumerate()
    {
        STATS[i].fetch_add(v as u64, Ordering::Relaxed);
    }
    trace.note(format!(
        "done: {} commands queued, {} answered, {} bytes streamed, {} events",
        w.queued_total,
        w.answered.len(),
        w.produced,
        w.got.len()
    ));
    excused
}

#[test]
fn client_matches_the_model_against_a_fake_server() {
    run_cases(
        "client_matches_the_model_against_a_fake_server",
        "tmux_cc::tests::model",
        DEFAULT_CASES,
        EXCUSE_CAP_PERCENT,
        run_case,
    );
    let s: Vec<u64> = STATS.iter().map(|a| a.load(Ordering::Relaxed)).collect();
    eprintln!(
        "totals: {} commands queued, {} answered, {} events, {} stream bytes, {} protocol errors, {} exits, {} cases ended aborted, {} with a block that never closes",
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]
    );
}

/// How a typed name must reach tmux as one argument, written from the rules (not by calling the
/// client's encoder): control characters out, at most 200 characters, nothing printable left means
/// no name, `#` doubled (tmux expands formats), the whole in single quotes with each single quote
/// written as `'"'"'`.
fn quoted_name(name: &str) -> Option<String> {
    let kept: String = name.chars().filter(|c| !c.is_control()).take(200).collect();
    if kept.trim().is_empty() {
        return None;
    }
    let mut out = String::from("'");
    for c in kept.chars() {
        match c {
            '\'' => out.push_str("'\"'\"'"),
            '#' => out.push_str("##"),
            c => out.push(c),
        }
    }
    out.push('\'');
    Some(out)
}
